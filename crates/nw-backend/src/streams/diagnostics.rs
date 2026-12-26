//! Bounded, credential-free diagnostics of existing shared camera connections.
use super::{health, lock, queue::ConsumerKind, Hub, Phase, SourceKey, StreamHubs, VideoFormat};
use nw_core::camera::CameraConfig;
use nw_core::json::ValueExt;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Instant;

use crate::restream::composite::tiles::{Pictures, Use};

#[derive(Debug, Clone, Serialize)]
pub struct StreamConnection {
    pub camera_id: String,
    pub stream: String,
    pub state: &'static str,
    pub consumers: u32,
    pub roles: BTreeMap<ConsumerKind, u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_bps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_bps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    pub buffer_bytes: usize,
    pub buffer_units: usize,
    pub queue_drops: u64,
    /// `h264` or `h265`: the latest keyframe's codec, while connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<&'static str>,
    /// How the plugins on this stream get their video, counted (what portals
    /// before plugin names read). See [`with_plugins`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_paths: Option<PluginPaths>,
    /// The plugins on this stream: name, path and the decoder they report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<StreamPlugin>,
    /// The recorder keeps a decoder running on this stream for plugins
    /// (`always_decode`), whether or not a desktop shows it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub always_decoded: bool,
    /// Desktop views showing the always-on decoder's pictures (no decoder of
    /// their own; not counted in `roles.desktop`).
    #[serde(skip_serializing_if = "is_zero")]
    pub shared_views: u32,
    /// Cloud Backup is copying this stream in real time.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cloud_backup: bool,
    /// RTSP restreaming forwards this stream to players on the LAN (one
    /// subscription, however many players).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restreamed: bool,
    /// RTSP players play this stream itself, passed on as the camera sends
    /// it (`restreamed` also covers a combined stream decoding it).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub relayed: bool,
    /// The combined streams showing pictures of this one. See
    /// [`with_combined`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub combined: Vec<StreamCombined>,
    /// Restreaming's subscriptions, those of combined streams included.
    #[serde(skip)]
    restream_subscriptions: u32,
    /// The decoded pictures of its connection (only compared).
    #[serde(skip)]
    channel: Option<Weak<super::decoded::Channel>>,
    /// A transcode (H.265 to H.264 or VP8, for browsers) reads this stream.
    /// Not a role: its own subscription counts under `browser`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcode: Option<super::transcode::StreamTranscode>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// One plugin on a stream, for Diagnostics (desktop and portal).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamPlugin {
    pub name: String,
    pub pictures: crate::plugin_host::PluginPictures,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    /// Pictures shared with it a second, while it uses the video wall's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_fps: Option<f32>,
    /// Who decoded those pictures and on what (`always_on` / `video_wall`;
    /// `VA-API`, `NVDEC`, …, `CPU`), once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_source: Option<super::decoded::SharedSource>,
}

/// A combined stream (stitched, motion or smart) on a stream, for Diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamCombined {
    pub name: String,
    /// `stitched`, `motion` or `smart`.
    pub kind: &'static str,
    /// `shared`: pictures decoded already (the video wall's or the always-on
    /// decoder's); `own`: decoded for it.
    pub pictures: &'static str,
}

/// Longest plugin name or decoder text a stream row carries (characters).
const PLUGIN_TEXT: usize = 96;

fn short(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(PLUGIN_TEXT)
        .collect()
}

/// Plugin bindings of a stream by how their video reaches them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PluginPaths {
    /// Compressed video, decoded by the plugin itself.
    pub compressed: u32,
    /// The video wall's decoded pictures (no decoder of the plugin's own).
    pub shared: u32,
}

/// Each stream's active plugin bindings: named, and counted by path.
pub fn with_plugins(
    rows: &mut [StreamConnection],
    consumers: &[crate::plugin_host::PluginStreamConsumer],
) {
    for row in rows.iter_mut() {
        let mut paths = PluginPaths::default();
        for consumer in consumers
            .iter()
            .filter(|c| c.camera_id == row.camera_id && c.stream == row.stream)
        {
            match consumer.pictures {
                crate::plugin_host::PluginPictures::Compressed => paths.compressed += 1,
                crate::plugin_host::PluginPictures::Shared => paths.shared += 1,
            }
            row.plugins.push(StreamPlugin {
                name: short(&consumer.name),
                pictures: consumer.pictures,
                decoder: consumer
                    .decoder
                    .as_deref()
                    .map(short)
                    .filter(|text| !text.trim().is_empty()),
                shared_fps: consumer.shared_fps.filter(|fps| fps.is_finite()),
                shared_source: consumer.shared_source,
            });
        }
        if paths != PluginPaths::default() {
            row.plugin_paths = Some(paths);
        }
    }
}
/// The combined streams showing each stream, and whether players read it too.
pub(crate) fn with_combined(rows: &mut [StreamConnection], uses: &[Use]) {
    // A camera with one address has one row, whichever stream was asked for.
    let with_sub: HashSet<String> = rows
        .iter()
        .filter(|row| row.stream == "sub")
        .map(|row| row.camera_id.clone())
        .collect();
    for row in rows.iter_mut() {
        let only = matches!(row.stream.as_str(), "main" | "main+sub")
            && !with_sub.contains(&row.camera_id);
        let mut own = 0u32;
        for used in uses.iter().filter(|used| used.camera_id == row.camera_id) {
            let pictures = match &used.pictures {
                Pictures::Shared(from) => row
                    .channel
                    .as_ref()
                    .is_some_and(|channel| channel.ptr_eq(from))
                    .then_some("shared"),
                Pictures::Own(stream) => (row.stream == *stream || only).then_some("own"),
            };
            let Some(pictures) = pictures else { continue };
            own = own.saturating_add(u32::from(pictures == "own"));
            row.combined.push(StreamCombined {
                name: short(&used.name),
                kind: used.kind,
                pictures,
            });
        }
        row.combined
            .sort_by(|a, b| (&a.name, a.pictures).cmp(&(&b.name, b.pictures)));
        row.relayed = row.restream_subscriptions > own;
    }
}
impl StreamHubs {
    /// The picture size and measured rates of `camera`'s main and sub
    /// streams, as last seen since the recorder started (reading opens
    /// nothing). A stream not seen yet is left out; one closed since keeps
    /// what was seen. Only sizes and rates: never an address or credential.
    pub fn video_formats(&self, camera: &CameraConfig) -> BTreeMap<&'static str, VideoFormat> {
        let open: Vec<_> = lock(&self.hubs)
            .iter()
            .map(|(key, hub)| (key.clone(), hub.clone()))
            .collect();
        let now = Instant::now();
        let mut sources = vec![("main", SourceKey::of(camera))];
        if let Some(url) = camera.sub_url.as_ref().filter(|url| !url.trim().is_empty()) {
            let mut sub = camera.clone();
            sub.url = url.clone();
            sources.push(("sub", SourceKey::of(&sub)));
        }
        let mut remembered = lock(&self.formats);
        let mut formats = BTreeMap::new();
        for (stream, key) in sources {
            if let Some((_, hub)) = open.iter().find(|(source, _)| source == &key) {
                let core = lock(&hub.core);
                let size = core.size();
                let (_, rates, _) = core.metrics(now);
                let average = core.average_video_bps();
                drop(core);
                let seen = remembered.entry(key.clone()).or_default();
                if let Some((width, height)) = size {
                    seen.width = Some(width);
                    seen.height = Some(height);
                }
                if let Some(rates) = rates.filter(|rates| rates.fps > 0.0) {
                    seen.fps = Some(rates.fps);
                    seen.video_bps = Some(rates.video_bps);
                }
                // The minute's average, once there is one: a single second
                // swings with every keyframe, and backup prices follow it.
                if let Some(average) = average.filter(|bps| *bps > 0) {
                    seen.video_bps = Some(average);
                }
            }
            if let Some(format) = remembered
                .get(&key)
                .filter(|format| **format != VideoFormat::default())
            {
                formats.insert(stream, *format);
            }
        }
        formats
    }

    /// Reading never subscribes, opens a source, or resets another reader's rates.
    pub fn diagnostics(&self, cameras: &[CameraConfig]) -> Vec<StreamConnection> {
        let open: Vec<_> = lock(&self.hubs)
            .iter()
            .map(|(key, hub)| (key.clone(), hub.clone()))
            .collect();
        let now = Instant::now();
        let mut rows = Vec::new();
        for camera in cameras {
            for (key, stream) in sources(camera, &open) {
                let mut row = StreamConnection {
                    camera_id: camera.id.clone(),
                    stream,
                    state: if super::enabled() && super::shareable(camera) {
                        "disconnected"
                    } else {
                        "unavailable"
                    },
                    consumers: 0,
                    roles: BTreeMap::new(),
                    video_bps: None,
                    audio_bps: None,
                    fps: None,
                    buffer_bytes: 0,
                    buffer_units: 0,
                    queue_drops: 0,
                    codec: None,
                    plugin_paths: None,
                    plugins: Vec::new(),
                    always_decoded: false,
                    shared_views: 0,
                    cloud_backup: false,
                    restreamed: false,
                    relayed: false,
                    combined: Vec::new(),
                    restream_subscriptions: 0,
                    channel: None,
                    transcode: self.transcodes.row(&key),
                };
                if let Some((_, hub)) = open.iter().find(|(source, _)| source == &key) {
                    let core = lock(&hub.core);
                    let (mut roles, rates, drops) = core.metrics(now);
                    row.always_decoded = roles.remove(&ConsumerKind::AlwaysDecode).is_some();
                    row.shared_views = roles.remove(&ConsumerKind::SharedView).unwrap_or(0);
                    row.cloud_backup = roles.remove(&ConsumerKind::CloudBackup).is_some();
                    row.restream_subscriptions = roles.remove(&ConsumerKind::Restream).unwrap_or(0);
                    row.restreamed = row.restream_subscriptions > 0;
                    row.channel = Some(Arc::downgrade(&hub.decoded));
                    row.consumers = roles.values().copied().fold(0u32, u32::saturating_add);
                    row.roles = roles;
                    (row.buffer_units, row.buffer_bytes) = core.cached();
                    row.queue_drops = drops;
                    row.codec = core.codec();
                    drop(core);
                    row.state = match hub.state().phase {
                        Phase::Connecting => "connecting",
                        Phase::Retrying => "retrying",
                        Phase::Closed => "disconnected",
                        Phase::Streaming if row.consumers == 0 => "idle",
                        Phase::Streaming => "streaming",
                    };
                    if let Some(rates) = rates {
                        row.video_bps = Some(rates.video_bps);
                        row.audio_bps = Some(rates.audio_bps);
                        row.fps = Some(rates.fps);
                    }
                }
                rows.push(row);
            }
        }
        rows
    }

    /// Each camera's stream health check, from what its open connections
    /// already measured. `rows` are this moment's [`Self::diagnostics`] (for
    /// each stream's state, desktop readers and codec); `viewed_cameras` is
    /// how many cameras the desktop shows (2 or more: a grid); `record_all`:
    /// every camera records (for retention estimates, from each camera's own
    /// size limit). Like `diagnostics`, reading opens, subscribes to and
    /// drains nothing, and reads no file; each hub's lock is held only to
    /// copy its measurements.
    pub fn health(
        &self,
        cameras: &[CameraConfig],
        rows: &[StreamConnection],
        viewed_cameras: usize,
        record_all: bool,
    ) -> Vec<health::CameraHealth> {
        let mut open: HashMap<String, Vec<(SourceKey, Arc<Hub>)>> = HashMap::new();
        for (key, hub) in lock(&self.hubs).iter() {
            open.entry(key.camera_id.clone())
                .or_default()
                .push((key.clone(), Arc::clone(hub)));
        }
        let mut by_camera: HashMap<&str, Vec<&StreamConnection>> = HashMap::new();
        for row in rows {
            by_camera.entry(&row.camera_id).or_default().push(row);
        }
        let now = Instant::now();
        let mut report = Vec::with_capacity(cameras.len());
        for camera in cameras {
            let open = open.get(&camera.id).map_or(&[][..], Vec::as_slice);
            let rows = by_camera
                .get(camera.id.as_str())
                .map_or(&[][..], Vec::as_slice);
            let mut streams = Vec::new();
            for (key, stream) in sources(camera, open) {
                let Some(row) = rows.iter().find(|row| row.stream == stream) else {
                    continue;
                };
                let mut input = health::StreamInput {
                    stream,
                    state: row.state,
                    desktop_views: row.roles.get(&ConsumerKind::Desktop).copied().unwrap_or(0),
                    codec: row.codec,
                    queue_drops: row.queue_drops,
                    ..health::StreamInput::default()
                };
                if let Some((_, hub)) = open.iter().find(|(source, _)| source == &key) {
                    let core = lock(&hub.core);
                    input.snapshot = core.health(now);
                    input.size = core.size();
                    drop(core);
                    input.audio = lock(&hub.audio_label).clone();
                }
                streams.push(input);
            }
            let current = self.current(camera);
            report.push(health::evaluate(&health::EvalInput {
                camera_id: camera.id.clone(),
                reencoded: current.is_masked() || super::local::is_device(camera),
                viewed_cameras,
                retention_budget_bytes: health::retention_budget(camera, record_all),
                streams,
            }));
        }
        report
    }
}

/// The sources diagnostics reports for `camera`, with each one's stream
/// name: `main` (`main+sub` when the sub stream has the same URL), `sub`,
/// its other streams, then any previous source of the camera still open.
fn sources(camera: &CameraConfig, open: &[(SourceKey, Arc<Hub>)]) -> Vec<(SourceKey, String)> {
    let mut sources = vec![(SourceKey::of(camera), "main".to_owned())];
    if let Some(url) = camera.sub_url.as_ref().filter(|url| !url.is_empty()) {
        if url == &camera.url {
            if let Some(main) = sources.first_mut() {
                main.1 = "main+sub".into();
            }
        } else {
            let mut sub = camera.clone();
            sub.url = url.clone();
            sources.push((SourceKey::of(&sub), "sub".into()));
        }
    }
    for (index, stream) in camera.streams.iter().enumerate() {
        let mut source = camera.clone();
        source.url = stream.url.clone();
        let key = SourceKey::of(&source);
        if !sources.iter().any(|(known, _)| known == &key) {
            sources.push((key, format!("other_{}", index + 1)));
        }
    }
    // Include a previous source still lingering after a stream/configuration change.
    for (key, _) in open.iter().filter(|(key, _)| key.camera_id == camera.id) {
        if !sources.iter().any(|(known, _)| known == key) {
            sources.push((key.clone(), format!("other_{}", sources.len() + 1)));
        }
    }
    sources
}

/// Fit the additive stream details inside the existing signed snapshot size limit.
/// A truncation marker makes missing entries explicit on large installations.
pub fn attach(snapshot: &mut serde_json::Value, rows: Vec<StreamConnection>, max_bytes: usize) {
    let mut output = Vec::new();
    let mut used = serde_json::to_vec(snapshot)
        .map_or(max_bytes, |bytes| bytes.len())
        .saturating_add(100);
    if used > max_bytes {
        return;
    }
    let mut truncated = false;
    for row in rows {
        let Ok(value) = serde_json::to_value(row) else {
            truncated = true;
            continue;
        };
        let length = serde_json::to_vec(&value)
            .map_or(max_bytes, |bytes| bytes.len())
            .saturating_add(1);
        if used.saturating_add(length) > max_bytes {
            truncated = true;
            break;
        }
        used += length;
        output.push(value);
    }
    snapshot.set("stream_connections", serde_json::Value::Array(output));
    snapshot.set(
        "stream_connections_truncated",
        serde_json::Value::Bool(truncated),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reading_disconnected_main_and_sub_never_opens_them_or_exposes_source_details() {
        let hubs = StreamHubs::default();
        let mut camera = CameraConfig::new(
            "private camera name",
            "rtsp://private-user:private-password@private-host/main",
        );
        camera.sub_url = Some("rtsp://private-host/sub".into());
        let rows = hubs.diagnostics(&[camera.clone()]);
        assert_eq!(hubs.open_count(), 0);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.state == "disconnected"
            && row.consumers == 0
            && row.video_bps.is_none()));
        let text = serde_json::to_string(&rows).unwrap();
        assert!(!text.contains("private"));
        camera.sub_url = Some(camera.url.clone());
        assert_eq!(hubs.diagnostics(&[camera])[0].stream, "main+sub");
    }
    /// Real H.264 through a shared connection: the parser's size and the
    /// measured frame rate are reported, and kept once the stream closes.
    #[tokio::test]
    async fn a_streams_size_and_rate_are_reported_and_kept_after_it_closes() {
        use super::super::{testing::CameraFile, SubscriberPolicy};
        use std::time::Duration;
        let fixture = CameraFile::sized(150, 640, 360);
        let hubs = StreamHubs::default();
        let camera = fixture.camera.clone();
        assert!(hubs.video_formats(&camera).is_empty(), "nothing seen yet");
        assert_eq!(hubs.open_count(), 0, "and asking opened nothing");
        let watcher = hubs
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let reader = hubs.clone();
        let read = camera.clone();
        let format = tokio::task::spawn_blocking(move || {
            // Long enough for a measured rate (one second of pictures).
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let _ = watcher.recv(Duration::from_millis(200));
                if let Some(format) = reader.video_formats(&read).get("main").copied() {
                    if format.fps.is_some() {
                        drop(watcher);
                        return Some(format);
                    }
                }
            }
            drop(watcher);
            None
        })
        .await
        .unwrap()
        .expect("a size and frame rate within 10 s");
        assert_eq!((format.width, format.height), (Some(640), Some(360)));
        assert!(
            format.fps.unwrap() > 1.0 && format.video_bps.unwrap() > 0,
            "{format:?}"
        );
        // Closed: still known.
        for _ in 0..100 {
            if hubs.open_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(hubs.open_count(), 0);
        assert_eq!(hubs.video_formats(&camera).get("main"), Some(&format));
    }

    #[test]
    fn health_reading_never_opens_a_stream_or_exposes_source_details() {
        let hubs = StreamHubs::default();
        let mut camera = CameraConfig::new(
            "private camera name",
            "rtsp://private-user:private-password@private-host:554/main",
        );
        camera.sub_url = Some("rtsp://private-host/sub".into());
        let rows = hubs.diagnostics(std::slice::from_ref(&camera));
        let report = hubs.health(std::slice::from_ref(&camera), &rows, 4, true);
        assert_eq!(hubs.open_count(), 0, "reading opened nothing");
        assert_eq!(report.len(), 1);
        let health = &report[0];
        assert_eq!(health.camera_id, camera.id);
        assert_eq!(health.status, health::Status::Unknown, "waiting for data");
        assert!(health.findings.is_empty(), "no false alarms");
        assert!(
            health.suggestions.is_empty(),
            "nothing measured, nothing suggested"
        );
        let streams: Vec<_> = health
            .streams
            .iter()
            .map(|s| (s.stream.as_str(), s.state))
            .collect();
        assert_eq!(streams, [("main", "disconnected"), ("sub", "disconnected")]);
        let text = serde_json::to_string(&report).unwrap();
        for forbidden in ["private", "rtsp", "554", "password", "user"] {
            assert!(!text.contains(forbidden), "{forbidden}: {text}");
        }
    }

    #[test]
    fn stream_connection_wire_keys_are_unchanged() {
        let hubs = StreamHubs::default();
        let camera = CameraConfig::new("test", "rtsp://example.invalid/main");
        let rows = hubs.diagnostics(&[camera]);
        let value = serde_json::to_value(&rows[0]).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "buffer_bytes",
                "buffer_units",
                "camera_id",
                "consumers",
                "queue_drops",
                "roles",
                "state",
                "stream"
            ]
        );
    }

    #[test]
    fn signed_snapshot_bounds_are_preserved_with_explicit_truncation() {
        let hubs = StreamHubs::default();
        let camera = CameraConfig::new("test", "rtsp://example.invalid/main");
        let rows = hubs.diagnostics(&[camera]);
        let mut value = serde_json::json!({"cameras":[]});
        attach(&mut value, rows, 200);
        assert!(value["stream_connections_truncated"].as_bool().unwrap());
        assert!(serde_json::to_vec(&value).unwrap().len() <= 200);
    }
}
