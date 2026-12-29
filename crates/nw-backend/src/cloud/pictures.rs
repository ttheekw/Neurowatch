//! Small camera pictures for a paired browser's page of tiles.
//!
//! Nothing is sent to the cloud by itself: a paired browser asks for up to 16
//! cameras in one sealed request (`camera.pictures`) and gets the pictures
//! sealed back to it, so the cloud only relays what it cannot open. No request
//! starts a decoder that keeps running (see `thumbnails`).
//!
//! A picture is kept for [`REUSE`], in memory only, so several browsers (and
//! the rest of one page, asked for in a second request) share one capture.
//! A camera that is slow to give one does not hold back the others: they are
//! answered first and it is named in `more`, its capture still running.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// A camera's JPEG (base64), or `None` while it has no picture to give.
pub type PictureSource =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// Cameras in one request: a full page of tiles.
pub const PER_REQUEST: usize = 16;
/// A picture this young is given again instead of taking another.
const REUSE: Duration = Duration::from_secs(10);
/// Longest a request waits for its first picture.
const FIRST_WAIT: Duration = Duration::from_secs(8);
/// Once one is there, how long the others have to join the same answer.
const GATHER: Duration = Duration::from_millis(700);
/// A camera nobody asked about for this long is forgotten.
const FORGET: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct Picture {
    jpeg_b64: String,
    captured_at: String,
    taken: Instant,
}

#[derive(Default)]
struct Slot {
    /// Held while a picture is being taken, so one is taken at a time.
    latest: tokio::sync::Mutex<Option<Picture>>,
}

pub struct CameraPictures {
    source: PictureSource,
    slots: Mutex<HashMap<String, (Arc<Slot>, Instant)>>,
}

impl CameraPictures {
    pub fn new(source: PictureSource) -> Self {
        Self {
            source,
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn slot(&self, camera_id: &str) -> Arc<Slot> {
        let now = Instant::now();
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.retain(|_, (_, asked)| now.duration_since(*asked) < FORGET);
        let entry = slots
            .entry(camera_id.to_owned())
            .or_insert_with(|| (Arc::default(), now));
        entry.1 = now;
        Arc::clone(&entry.0)
    }

    /// `{images: {id: {jpeg_b64, captured_at}}, missing: [id], more: [id]}`:
    /// `missing` has no picture now (not streaming), `more` is to be asked for
    /// again (still being taken, or past `max_bytes` of picture data).
    pub async fn answer(&self, camera_ids: Vec<String>, max_bytes: usize) -> Value {
        let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
        for id in &camera_ids {
            let (slot, source, tell, id) = (
                self.slot(id),
                Arc::clone(&self.source),
                tell.clone(),
                id.clone(),
            );
            // Not stopped when the request is answered without it: the next
            // one finds the picture ready.
            tokio::spawn(async move {
                let mut latest = slot.latest.lock().await;
                if latest
                    .as_ref()
                    .is_none_or(|held| held.taken.elapsed() >= REUSE)
                {
                    *latest = source(id.clone()).await.map(|jpeg_b64| Picture {
                        jpeg_b64,
                        captured_at: now_text(),
                        taken: Instant::now(),
                    });
                }
                let _ = tell.send((id, latest.clone()));
            });
        }
        drop(tell);

        let mut images = Map::new();
        let mut missing = Vec::new();
        let mut waiting = camera_ids;
        let mut used = 0;
        let mut until = tokio::time::Instant::now() + FIRST_WAIT;
        while let Ok(Some((id, picture))) = tokio::time::timeout_at(until, told.recv()).await {
            match picture {
                Some(picture) => {
                    let size = picture.jpeg_b64.len();
                    if !images.is_empty() && used + size > max_bytes {
                        continue;
                    }
                    used += size;
                    if images.is_empty() {
                        until = until.min(tokio::time::Instant::now() + GATHER);
                    }
                    images.insert(
                        id.clone(),
                        json!({"jpeg_b64": picture.jpeg_b64, "captured_at": picture.captured_at}),
                    );
                }
                None => missing.push(id.clone()),
            }
            waiting.retain(|other| *other != id);
        }
        json!({"images": images, "missing": missing, "more": waiting})
    }
}

fn now_text() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted(slow: &'static str) -> (Arc<AtomicUsize>, Arc<CameraPictures>) {
        let taken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&taken);
        let pictures = CameraPictures::new(Arc::new(move |id| {
            let count = Arc::clone(&count);
            Box::pin(async move {
                count.fetch_add(1, Ordering::SeqCst);
                if id == slow {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                (id != "off").then(|| format!("{id:-<100}"))
            })
        }));
        (taken, Arc::new(pictures))
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// One capture serves every browser that asks within a few seconds, and a
    /// camera with nothing to show is said to have nothing.
    #[tokio::test(start_paused = true)]
    async fn a_picture_is_taken_once_for_everyone_who_asks_together() {
        let (taken, pictures) = counted("");
        let (one, two) = tokio::join!(
            pictures.answer(ids(&["a", "off"]), 1_000),
            pictures.answer(ids(&["a"]), 1_000)
        );
        assert_eq!(one["images"]["a"], two["images"]["a"]);
        assert_eq!(one["missing"], json!(["off"]));
        assert_eq!(one["more"], json!([]));
        assert_eq!(taken.load(Ordering::SeqCst), 2, "a once, off once");
    }

    /// A slow camera is left for the next request, which finds it taken.
    #[tokio::test(start_paused = true)]
    async fn a_slow_camera_does_not_hold_the_others_back() {
        let (taken, pictures) = counted("slow");
        let started = tokio::time::Instant::now();
        let first = pictures.answer(ids(&["slow", "a"]), 1_000).await;
        assert!(started.elapsed() <= GATHER);
        assert!(first["images"]["a"].is_object());
        assert_eq!(first["more"], json!(["slow"]));
        let second = pictures.answer(ids(&["slow"]), 1_000).await;
        assert!(second["images"]["slow"].is_object());
        assert_eq!(taken.load(Ordering::SeqCst), 2, "slow was taken once");
    }

    /// What does not fit one answer is named, never dropped, and the first
    /// picture is always given.
    #[tokio::test(start_paused = true)]
    async fn an_answer_holds_no_more_than_fits() {
        let (_, pictures) = counted("");
        let answer = pictures.answer(ids(&["a", "b", "c"]), 220).await;
        assert_eq!(answer["images"].as_object().map(Map::len), Some(2));
        assert_eq!(answer["more"].as_array().map(Vec::len), Some(1));
        let tight = pictures.answer(ids(&["a"]), 1).await;
        assert_eq!(tight["images"].as_object().map(Map::len), Some(1));
    }
}
