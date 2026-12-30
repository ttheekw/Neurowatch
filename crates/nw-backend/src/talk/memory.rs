//! What is known about each camera's speaker, and the sound format chosen for
//! it: a small JSON file of its own in the recorder's state folder, never the
//! camera's configuration. A missing or unreadable file counts as empty.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use nw_core::camera::CameraConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{lock, Format, Way};

/// The file in the recorder's state folder.
pub const FILE_NAME: &str = "camera-talk.json";
/// Larger files are not read (a corrupt or foreign file).
const LIMIT: u64 = 1024 * 1024;

/// Whether a camera has a speaker NeuroWatch can talk to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    Yes,
    No,
    /// Not asked yet, or the camera did not say.
    #[default]
    Unknown,
}

/// The answer to `talk.probe` with `known`, and to `talk.choose`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Known {
    pub speaker: Speaker,
    pub format: Format,
    pub way: Way,
    /// The sound format last agreed with the camera.
    pub codec: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    format: Format,
    way: Way,
    speaker: Speaker,
    codec: Option<String>,
    /// The address the answer came from (a digest: addresses may hold secrets).
    address: String,
}

type Entries = HashMap<String, Entry>;

#[derive(Default)]
struct Inner {
    cameras: Mutex<Entries>,
    /// Unset (tests): kept in memory only.
    store: OnceLock<PathBuf>,
    /// One write at a time.
    writing: Mutex<()>,
}

#[derive(Clone, Default)]
pub(super) struct Memory(Arc<Inner>);

/// `camera`'s address without its login, as a digest.
fn address(camera: &CameraConfig) -> String {
    let url = match camera.url.split_once("://") {
        Some((scheme, rest)) => {
            let end = rest.find('/').unwrap_or(rest.len());
            let host = rest.get(..end).unwrap_or(rest);
            let path = rest.get(end..).unwrap_or("");
            let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
            format!("{scheme}://{host}{path}")
        }
        None => camera.url.clone(),
    };
    Sha256::digest(url.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read(path: &Path) -> Entries {
    let Ok(file) = std::fs::File::open(path) else {
        return Entries::default();
    };
    let mut text = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut text).is_err() || text.len() as u64 > LIMIT {
        return Entries::default();
    }
    serde_json::from_slice(&text).unwrap_or_default()
}

/// Written beside `path` and renamed over it.
fn write(path: &Path, cameras: &Entries) -> std::io::Result<()> {
    let text = serde_json::to_vec_pretty(cameras).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    let written = std::fs::File::create(&temporary).and_then(|mut file| {
        file.write_all(&text)?;
        file.sync_all()
    });
    if let Err(error) = written.and_then(|()| std::fs::rename(&temporary, path)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

impl Memory {
    /// Read the file at `path`, and save there from now on. What was learned
    /// before stays.
    pub async fn load(&self, path: PathBuf) {
        let from = path.clone();
        let saved = tokio::task::spawn_blocking(move || read(&from))
            .await
            .unwrap_or_default();
        let mut cameras = lock(&self.0.cameras);
        for (id, entry) in saved {
            cameras.entry(id).or_insert(entry);
        }
        let _ = self.0.store.set(path);
    }

    async fn save(&self) -> std::io::Result<()> {
        let inner = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let Some(path) = inner.store.get() else {
                return Ok(());
            };
            let _one = lock(&inner.writing);
            let cameras = lock(&inner.cameras).clone();
            write(path, &cameras)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub fn known(&self, camera: &CameraConfig) -> Known {
        let cameras = lock(&self.0.cameras);
        let Some(entry) = cameras.get(&camera.id) else {
            return Known::default();
        };
        let same = entry.address == address(camera);
        Known {
            format: entry.format,
            way: entry.way,
            speaker: if same {
                entry.speaker
            } else {
                Speaker::Unknown
            },
            codec: entry.codec.clone().filter(|_| same),
        }
    }

    /// What the camera just answered: the format agreed, or no speaker.
    pub async fn learn(&self, camera: &CameraConfig, codec: Option<&str>) {
        let news = {
            let mut cameras = lock(&self.0.cameras);
            let entry = cameras.entry(camera.id.clone()).or_default();
            let next = Entry {
                format: entry.format,
                way: entry.way,
                speaker: match codec {
                    Some(_) => Speaker::Yes,
                    None => Speaker::No,
                },
                codec: codec.map(str::to_owned),
                address: address(camera),
            };
            let news = *entry != next;
            *entry = next;
            news
        };
        if news {
            if let Err(error) = self.save().await {
                tracing::warn!(%error, "What cameras' speakers take was not saved");
            }
        }
    }

    /// Keep the user's choices; what is `None` stays as it is.
    pub async fn choose(
        &self,
        camera: &CameraConfig,
        format: Option<Format>,
        way: Option<Way>,
    ) -> std::io::Result<()> {
        {
            let mut cameras = lock(&self.0.cameras);
            let entry = cameras.entry(camera.id.clone()).or_default();
            let format = format.unwrap_or(entry.format);
            let way = way.unwrap_or(entry.way);
            if (entry.format, entry.way) != (format, way) {
                (entry.format, entry.way) = (format, way);
                entry.codec = None; // agreed for the choice before
            }
        }
        self.save().await
    }

    /// Forget cameras that were removed.
    pub async fn retain(&self, keep: impl Fn(&str) -> bool) {
        let removed = {
            let mut cameras = lock(&self.0.cameras);
            let before = cameras.len();
            cameras.retain(|id, _| keep(id));
            cameras.len() != before
        };
        if removed {
            if let Err(error) = self.save().await {
                tracing::warn!(%error, "What cameras' speakers take was not saved");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(url: &str) -> CameraConfig {
        let mut camera = CameraConfig::new("Gate", url);
        camera.id = "gate".into();
        camera
    }

    #[tokio::test]
    async fn the_choice_and_the_answer_survive_a_restart_without_the_address() {
        let dir = std::env::temp_dir().join(format!("nw-talk-{}", uuid::Uuid::new_v4()));
        let path = dir.join(FILE_NAME);
        let gate = camera("rtsp://admin:s3cret@10.0.0.9/1");
        let memory = Memory::default();
        memory.load(path.clone()).await;
        assert_eq!(memory.known(&gate), Known::default());
        memory.choose(&gate, Some(Format::Aac), None).await.unwrap();
        memory.choose(&gate, None, Some(Way::Video)).await.unwrap();
        memory.learn(&gate, Some("AAC")).await;
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("s3cret") && !text.contains("10.0.0.9"),
            "{text}"
        );

        let again = Memory::default();
        again.load(path.clone()).await;
        let known = Known {
            speaker: Speaker::Yes,
            format: Format::Aac,
            way: Way::Video,
            codec: Some("AAC".into()),
        };
        assert_eq!(again.known(&gate), known);
        // A new password is the same camera; another address is not.
        assert_eq!(again.known(&camera("rtsp://admin:new@10.0.0.9/1")), known);
        let moved = again.known(&camera("rtsp://10.0.0.8/1"));
        assert_eq!(
            (moved.speaker, moved.format),
            (Speaker::Unknown, Format::Aac)
        );
        assert_eq!(moved.codec, None);

        again.retain(|_| false).await;
        let last = Memory::default();
        last.load(path.clone()).await;
        assert_eq!(last.known(&gate), Known::default());
        std::fs::write(&path, b"{not json").unwrap();
        last.load(path).await;
        assert_eq!(last.known(&gate), Known::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
