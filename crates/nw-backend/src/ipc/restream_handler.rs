//! IPC handler for `restream.*` ([`crate::restream`]).
//!
//! Methods:
//!   restream.get    — {} → {config, streams, urls, lan_address,
//!                     video_formats, status} (viewers)
//!                     `config` is the `restream` section without its
//!                     combined streams, the stored password as
//!                     `KEPT_SECRET` (empty when none is set); `streams` the
//!                     combined streams that can be read, passwords likewise
//!                     (the others are in the status); `urls` every RTSP
//!                     address (the combined streams, each camera's main and
//!                     sub stream) for the advertised host; `lan_address` the
//!                     detected LAN IPv4 address; `video_formats` the `codec`
//!                     values this computer can encode.
//!   restream.update — {config: {..}} or the bare section → the same as
//!                     `restream.get` (administrators). Fields left out keep
//!                     their saved value; a password sent as `KEPT_SECRET`
//!                     keeps the stored one. Saved, then applied at once.
//!   restream.add_stream    — {stream: {name, kind, path?, cameras?, access?,
//!                     width?, …}} → as `restream.get`, with `id` the new
//!                     stream's (administrators)
//!   restream.update_stream — {id, stream: {..}} → as `restream.get`; fields
//!                     left out keep their saved value (administrators)
//!   restream.remove_stream — {id} → as `restream.get` (administrators)
//!   restream.watch  — {client_id, ids, open, make, ttl_ms} → {tiles: [{id, name,
//!                     key, position, playing, play, cameras}], opened}: a
//!                     desktop shows the
//!                     smart streams `ids` on its video wall for `ttl_ms`
//!                     (none: it shows no more); `tiles` are all those
//!                     switched on for the wall, `key` the frame ring with
//!                     its picture while it is `playing`: made for a player,
//!                     a browser, or its tile, when the user plays it there
//!                     (`play`); `cameras` how many it shows.
//!                     `make`: those of `ids` to make the picture of
//!                     meanwhile though they are not set to play.
//!                     `opened`: for `open`, laid out by the desktop, {id,
//!                     cameras, forward, enlarged, show_names} (viewers;
//!                     [`crate::restream::wall`])
//!   restream.place_tiles   — {tiles: [{id, position}]} → {placed}: where
//!                     they are on the wall (operators). Nothing restarts.
//!   restream.play_tile     — {id, play} → {play}: play it in its tile on the
//!                     wall, or stop (operators). Kept in the settings.
//!   restream.status — {} → RestreamStatus {state off|starting|running|error,
//!                     detail, bind, host, port, total_clients, streams} (viewers)
//!
//! For users who are not administrators, and users limited to some cameras,
//! [`crate::accounts::access::filter_result`] trims what these return.

use std::sync::Arc;
use std::time::Duration;

use nw_core::ipc::RpcError;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::restream::composite::encoder;
use crate::restream::composite::tiles::Snapshot;
use crate::restream::config::{RestreamConfig, VideoFormat};
use crate::restream::relay::{forwards, not_forwarded};
use crate::restream::streams::{
    self, CombinedStream, Entry, StreamChanges, TilePosition, MAX_STREAMS,
};
use crate::restream::{net, urls, wall, RestreamChanges, RestreamStatus};

pub struct RestreamHandler {
    state: Arc<RwLock<AppState>>,
}

impl RestreamHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "restream.get" => self.current().await,
            "restream.status" => serde_json::to_value(self.status().await)
                .map_err(|e| RpcError::internal(e.to_string())),
            "restream.update" => self.update(params).await,
            "restream.add_stream" => self.add_stream(params).await,
            "restream.update_stream" => self.update_stream(params).await,
            "restream.remove_stream" => self.remove_stream(params).await,
            "restream.watch" => self.watch(params).await,
            "restream.place_tiles" => self.place_tiles(params).await,
            "restream.play_tile" => self.play_tile(params).await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    async fn status(&self) -> RestreamStatus {
        status_of(&*self.state.read().await)
    }

    async fn current(&self) -> Result<Value, RpcError> {
        let (config, cameras, status, unavailable) = {
            let st = self.state.read().await;
            // Per camera: why its main and sub streams cannot be played.
            let unavailable: Vec<[Option<&str>; 2]> = st
                .config
                .cameras
                .iter()
                .map(|camera| {
                    ["main", "sub"].map(|stream| {
                        camera
                            .stream_url(stream)
                            .filter(|url| !forwards(&st.streams, camera, url))
                            .map(|url| not_forwarded(&url))
                    })
                })
                .collect();
            (
                st.config.restream.clone(),
                st.config.cameras.clone(),
                status_of(&st),
                unavailable,
            )
        };
        // The route probe and interface scan run off the async threads.
        let (lan, formats) = tokio::task::spawn_blocking(|| (net::lan_ipv4(), video_formats()))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        let host = config
            .advertise_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map_or_else(|| lan.to_string(), net::bracketed);
        let entries = streams::read(&config.streams);
        let combined: Vec<&CombinedStream> = entries
            .iter()
            .filter_map(|entry| entry.stream.as_ref().ok())
            .collect();
        let mut addresses = urls::build_urls(&host, config.port, &cameras, &combined);
        for (address, [main, sub]) in addresses.cameras.iter_mut().zip(unavailable) {
            address.main_unavailable = main.map(str::to_owned);
            address.sub_unavailable = address.sub.as_ref().and(sub).map(str::to_owned);
        }
        Ok(json!({
            "config": config.masked(),
            "streams": combined.iter().map(|stream| stream.masked()).collect::<Vec<_>>(),
            "urls": addresses,
            "lan_address": lan.to_string(),
            "video_formats": formats,
            "status": status,
        }))
    }

    async fn update(&self, params: &Value) -> Result<Value, RpcError> {
        self.change(|saved| {
            let changes = parse(saved, params)?;
            saved.replaced_by(changes).map_err(RpcError::invalid_params)
        })
        .await?;
        self.current().await
    }

    async fn add_stream(&self, params: &Value) -> Result<Value, RpcError> {
        let id = uuid::Uuid::new_v4().to_string();
        self.change(|saved| {
            if saved.streams.len() >= MAX_STREAMS {
                return Err(RpcError::invalid_params(format!(
                    "There can be at most {MAX_STREAMS} combined streams"
                )));
            }
            let entries = streams::read(&saved.streams);
            let stream = combined(stream_param(params)?.clone(), &id, None, &entries)?;
            let mut next = saved.clone();
            next.streams.push(stream);
            Ok(next)
        })
        .await?;
        let mut reply = self.current().await?;
        if let Some(reply) = reply.as_object_mut() {
            reply.insert("id".into(), id.into());
        }
        Ok(reply)
    }

    async fn update_stream(&self, params: &Value) -> Result<Value, RpcError> {
        self.change(|saved| {
            let (at, entries) = find(saved, params)?;
            let entry = entries.get(at).ok_or_else(no_such_stream)?;
            let previous = entry.stream.as_ref().ok();
            // Over what is saved; a damaged one is written anew.
            let mut merged = previous.map_or_else(|| json!({}), CombinedStream::masked);
            merge(&mut merged, stream_param(params)?);
            let stream = combined(merged, &entry.id, previous, &entries)?;
            let mut next = saved.clone();
            if let Some(slot) = next.streams.get_mut(at) {
                *slot = stream;
            }
            Ok(next)
        })
        .await?;
        self.current().await
    }

    async fn remove_stream(&self, params: &Value) -> Result<Value, RpcError> {
        self.change(|saved| {
            let (at, _) = find(saved, params)?;
            let mut next = saved.clone();
            next.streams.remove(at);
            Ok(next)
        })
        .await?;
        self.current().await
    }

    async fn watch(&self, params: &Value) -> Result<Value, RpcError> {
        let request: Watch = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("Invalid request: {e}")))?;
        if request.client_id.is_empty() || request.client_id.len() > 128 {
            return Err(RpcError::invalid_params("Invalid client_id"));
        }
        let (service, on_wall, cameras, shows) = {
            let st = self.state.read().await;
            let on_wall: Vec<CombinedStream> = streams::read(&st.config.restream.streams)
                .into_iter()
                .filter_map(|entry| entry.stream.ok())
                .filter(wall::on_wall)
                .collect();
            let shows: Vec<usize> = on_wall
                .iter()
                .map(|stream| stream.shown_of(&st.config.cameras).0)
                .collect();
            // Only an opened stream is laid out.
            let cameras = request.open.as_ref().map(|_| st.config.cameras.clone());
            (
                Arc::clone(&st.restream),
                on_wall,
                cameras.unwrap_or_default(),
                shows,
            )
        };
        let shown: Vec<CombinedStream> = on_wall
            .iter()
            .filter(|stream| request.ids.contains(&stream.id))
            .cloned()
            .collect();
        let open = on_wall
            .iter()
            .find(|stream| Some(&stream.id) == request.open.as_ref())
            .map(|stream| {
                let settings = stream.view.clone();
                (stream, Snapshot { cameras, settings })
            });
        let opened = service.wall.watch(
            &request.client_id,
            &shown,
            open.as_ref().map(|(stream, snapshot)| (*stream, snapshot)),
            Duration::from_millis(request.ttl_ms),
        );
        service.wall.make(&request.client_id, request.make);
        for stream in shown.iter().filter(|_| request.ttl_ms > 0) {
            let played = stream.wall.play || service.wall.makes(&stream.id);
            service.play_on_wall(&stream.id, played, &self.state);
        }
        let tiles: Vec<Value> = on_wall
            .iter()
            .zip(shows)
            .map(|(stream, cameras)| {
                json!({"id": stream.id, "name": stream.name,
                    "key": wall::ring_key(&stream.id), "position": stream.wall.position,
                    "playing": service.plays(&stream.id), "play": stream.wall.play,
                    "cameras": cameras})
            })
            .collect();
        Ok(json!({"tiles": tiles, "opened": opened}))
    }

    async fn place_tiles(&self, params: &Value) -> Result<Value, RpcError> {
        let request: Places = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("Invalid tiles: {e}")))?;
        for place in &request.tiles {
            place
                .position
                .validate()
                .map_err(RpcError::invalid_params)?;
        }
        let mut st = self.state.write().await;
        let mut next = st.config.restream.streams.clone();
        let mut placed = 0;
        for (raw, entry) in next
            .iter_mut()
            .zip(streams::read(&st.config.restream.streams))
        {
            let place = request.tiles.iter().find(|place| place.id == entry.id);
            if let (Some(place), Ok(mut stream)) = (place, entry.stream) {
                stream.wall.position = Some(place.position);
                *raw =
                    serde_json::to_value(&stream).map_err(|e| RpcError::internal(e.to_string()))?;
                placed += 1;
            }
        }
        if next != st.config.restream.streams {
            let previous = std::mem::replace(&mut st.config.restream.streams, next);
            if let Err(error) = st.save_config() {
                st.config.restream.streams = previous;
                return Err(RpcError::internal(error.to_string()));
            }
        }
        Ok(json!({"placed": placed}))
    }

    async fn play_tile(&self, params: &Value) -> Result<Value, RpcError> {
        let request: PlayTile = serde_json::from_value(params.clone())
            .map_err(|e| RpcError::invalid_params(format!("Invalid request: {e}")))?;
        let mut st = self.state.write().await;
        let (at, entries) = find(&st.config.restream, params)?;
        let stream = entries.into_iter().nth(at).and_then(|e| e.stream.ok());
        let mut stream = stream.filter(wall::on_wall).ok_or_else(no_such_stream)?;
        if stream.wall.play != request.play {
            stream.wall.play = request.play;
            let saved =
                serde_json::to_value(&stream).map_err(|e| RpcError::internal(e.to_string()))?;
            let previous = st.config.restream.streams.clone();
            if let Some(slot) = st.config.restream.streams.get_mut(at) {
                *slot = saved;
            }
            if let Err(error) = st.save_config() {
                st.config.restream.streams = previous;
                return Err(RpcError::internal(error.to_string()));
            }
        }
        if !request.play {
            // At once; it starts when a desktop next says that it shows it.
            st.restream
                .play_on_wall(&stream.id, request.play, &self.state);
        }
        Ok(json!({"play": request.play}))
    }

    /// Save what `edit` makes of the settings and apply it.
    async fn change(
        &self,
        edit: impl FnOnce(&RestreamConfig) -> Result<RestreamConfig, RpcError>,
    ) -> Result<(), RpcError> {
        let service = {
            let mut st = self.state.write().await;
            let next = edit(&st.config.restream)?;
            let previous = std::mem::replace(&mut st.config.restream, next);
            if let Err(error) = st.save_config() {
                st.config.restream = previous;
                return Err(RpcError::internal(error.to_string()));
            }
            // Never the user name or password.
            tracing::info!(
                enabled = st.config.restream.enabled,
                port = st.config.restream.port,
                login = st.config.restream.access.require_login,
                combined_streams = st.config.restream.streams.len(),
                "Restreaming settings changed"
            );
            Arc::clone(&st.restream)
        };
        service.reconfigured();
        Ok(())
    }
}

/// `restream.watch`.
#[derive(Debug, Deserialize)]
struct Watch {
    client_id: String,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    open: Option<String>,
    #[serde(default)]
    make: Vec<String>,
    #[serde(default)]
    ttl_ms: u64,
}

/// `restream.play_tile`; its `id` as for the other changes.
#[derive(Debug, Deserialize)]
struct PlayTile {
    play: bool,
}

/// `restream.place_tiles`.
#[derive(Debug, Deserialize)]
struct Places {
    tiles: Vec<Place>,
}

#[derive(Debug, Deserialize)]
struct Place {
    id: String,
    position: TilePosition,
}

fn no_such_stream() -> RpcError {
    RpcError::invalid_params("This combined stream does not exist any more")
}

fn stream_param(params: &Value) -> Result<&Value, RpcError> {
    params
        .get("stream")
        .filter(|stream| stream.is_object())
        .ok_or_else(|| RpcError::invalid_params("Invalid combined stream: expected an object"))
}

/// Where the stream `params` names is, and every entry.
fn find(saved: &RestreamConfig, params: &Value) -> Result<(usize, Vec<Entry>), RpcError> {
    let id = params.get("id").and_then(Value::as_str).unwrap_or_default();
    let entries = streams::read(&saved.streams);
    let at = entries
        .iter()
        .position(|entry| entry.id == id)
        .ok_or_else(no_such_stream)?;
    Ok((at, entries))
}

/// The entry to save for what a client sent as stream `id`.
fn combined(
    sent: Value,
    id: &str,
    previous: Option<&CombinedStream>,
    entries: &[Entry],
) -> Result<Value, RpcError> {
    let changes: StreamChanges = serde_json::from_value(sent)
        .map_err(|e| RpcError::invalid_params(format!("Invalid combined stream: {e}")))?;
    let stream = changes
        .into_stream(id.to_owned(), previous, entries)
        .map_err(RpcError::invalid_params)?;
    // Only a new choice is refused: other settings can still be saved when a
    // graphics driver has gone.
    let format = stream.view.codec;
    if previous.is_none_or(|previous| previous.view.codec != format) && !encoder::available(format)
    {
        return Err(RpcError::invalid_params(encoder::none_left(format)));
    }
    serde_json::to_value(&stream).map_err(|e| RpcError::internal(e.to_string()))
}

/// The video formats this computer has an encoder for.
fn video_formats() -> Vec<VideoFormat> {
    VideoFormat::ALL
        .into_iter()
        .filter(|format| encoder::available(*format))
        .collect()
}

/// The server's status, with what only the configuration knows.
fn status_of(st: &AppState) -> RestreamStatus {
    st.restream
        .status(&st.config.restream, &st.config.cameras)
        .with_camera_ids(&st.config.cameras)
}

/// `params` (`{config: {..}}` or the bare section) laid over the saved
/// settings as `restream.get` shows them: what is left out stays as saved.
fn parse(saved: &RestreamConfig, params: &Value) -> Result<RestreamChanges, RpcError> {
    let raw = params.get("config").unwrap_or(params);
    if !raw.is_object() {
        return Err(RpcError::invalid_params(
            "Invalid restreaming settings: expected an object",
        ));
    }
    let mut merged =
        serde_json::to_value(saved.masked()).map_err(|e| RpcError::internal(e.to_string()))?;
    merge(&mut merged, raw);
    serde_json::from_value(merged)
        .map_err(|e| RpcError::invalid_params(format!("Invalid restreaming settings: {e}")))
}

/// `patch` laid over `base`: objects key by key, anything else replaced.
fn merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base), Value::Object(patch)) => {
            for (key, value) in patch {
                match base.get_mut(key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, patch) => *base = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::restream::config::{password_ha1, KEPT_SECRET};

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn config_with_cameras() -> AppConfig {
        let mut config = AppConfig::default();
        let mut front =
            nw_core::camera::CameraConfig::new("Front Door", "rtsp://u:cam-pw@192.0.2.5/main");
        front.id = "cam-1".into();
        front.sub_url = Some("rtsp://u:cam-pw@192.0.2.5/sub".into());
        let mut yard = nw_core::camera::CameraConfig::new("Yard", "rtsp://192.0.2.6/main");
        yard.id = "cam-2".into();
        config.cameras = vec![front, yard];
        config
    }

    fn handler_with(config: AppConfig) -> (RestreamHandler, Arc<RwLock<AppState>>, Cleanup) {
        let path =
            std::env::temp_dir().join(format!("nw-restream-ipc-{}.json", uuid::Uuid::new_v4()));
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        (
            RestreamHandler::new(Arc::clone(&state)),
            state,
            Cleanup(path),
        )
    }

    fn handler() -> (RestreamHandler, Arc<RwLock<AppState>>, Cleanup) {
        handler_with(config_with_cameras())
    }

    #[tokio::test]
    async fn the_video_format_is_saved_when_this_computer_has_it() {
        let (handler, state, _cleanup) = handler();
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        let formats = reply["video_formats"].as_array().unwrap().clone();
        for format in VideoFormat::ALL {
            let name = serde_json::to_value(format).unwrap();
            let saved = handler
                .dispatch(
                    "restream.add_stream",
                    &json!({"stream": {"name": "a", "kind": "smart", "codec": name}}),
                )
                .await;
            let mut saved_streams =
                std::mem::take(&mut state.write().await.config.restream.streams);
            if formats.contains(&name) {
                assert_eq!(saved.unwrap()["streams"][0]["codec"], name);
                assert_eq!(saved_streams.pop().unwrap()["codec"], name);
            } else {
                assert!(saved.is_err(), "{format:?} has no encoder here");
                assert!(saved_streams.is_empty());
            }
        }
        let unknown = json!({"stream": {"name": "a", "kind": "smart", "codec": "mpeg2"}});
        assert!(handler
            .dispatch("restream.add_stream", &unknown)
            .await
            .is_err());
    }

    /// Several of one kind, each with its own cameras, address and login.
    #[tokio::test]
    async fn combined_streams_are_added_changed_and_removed() {
        let (handler, state, cleanup) = handler();
        let handler = &handler;
        let call = |method: &'static str, params: Value| async move {
            handler.dispatch(method, &params).await
        };
        let empty = call("restream.get", json!({})).await.unwrap();
        assert_eq!(empty["streams"], json!([]), "none by default");
        let first = call(
            "restream.add_stream",
            json!({"stream": {"name": "Shop", "kind": "smart", "cameras": ["cam-1"], "codec": "vp8"}}),
        )
        .await;
        let Ok(first) = first else {
            assert!(!encoder::available(VideoFormat::Vp8));
            return;
        };
        let shop = first["id"].as_str().unwrap().to_owned();
        assert_eq!(first["streams"][0]["cameras"], json!(["cam-1"]));
        assert_eq!(first["streams"][0]["access"]["mode"], "page");
        let url = first["urls"]["views"][0]["url"].as_str().unwrap();
        assert!(url.ends_with(":8554/views/shop"), "{url}");
        let second = call(
            "restream.add_stream",
            json!({"stream": {"name": "Shop", "kind": "smart", "codec": "vp8", "access":
                {"mode": "own", "username": "tv", "password": "s3cret"}}}),
        )
        .await
        .unwrap();
        assert_eq!(second["streams"][1]["path"], "shop-2");
        assert_eq!(second["streams"][1]["access"]["password"], KEPT_SECRET);
        assert_eq!(second["streams"][1]["cameras"], Value::Null, "every camera");
        assert_eq!(second["status"]["streams"][1]["cameras"], 2);
        let other = second["id"].as_str().unwrap().to_owned();
        assert_ne!(shop, other);
        // Changing one leaves the other, and what is left out, alone.
        let changed = call(
            "restream.update_stream",
            json!({"id": other, "stream": {"name": "Office TV", "fps": 5, "enlarged": "sub", "show_names": false}}),
        )
        .await
        .unwrap();
        assert_eq!(changed["streams"][0], second["streams"][0]);
        assert_eq!(changed["streams"][1]["name"], "Office TV");
        assert_eq!(changed["streams"][1]["path"], "shop-2", "the address stays");
        assert_eq!(changed["streams"][0]["enlarged"], "main", "unless chosen");
        assert_eq!(changed["streams"][1]["enlarged"], "sub");
        assert_eq!(changed["streams"][0]["show_names"], true, "unless hidden");
        assert_eq!(changed["streams"][1]["show_names"], false);
        let on_disk = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert_eq!(on_disk.restream.streams.len(), 2);
        assert_eq!(
            on_disk.restream.streams[1]["access"]["password_ha1"],
            password_ha1("tv", "s3cret")
        );
        let taken = json!({"id": other, "stream": {"path": "shop"}});
        assert!(call("restream.update_stream", taken).await.is_err());
        // The page's own settings leave the streams alone.
        call("restream.update", json!({"port": 9554}))
            .await
            .unwrap();
        assert_eq!(state.read().await.config.restream.streams.len(), 2);
        let left = call("restream.remove_stream", json!({"id": shop}))
            .await
            .unwrap();
        assert_eq!(left["streams"].as_array().unwrap().len(), 1);
        assert_eq!(left["streams"][0]["id"], other.as_str());
        let gone = call("restream.remove_stream", json!({"id": shop})).await;
        assert_eq!(gone.unwrap_err().code, -32602);
    }

    #[tokio::test]
    async fn a_smart_stream_on_the_wall_is_laid_out_without_making_a_picture() {
        let mut config = config_with_cameras();
        // Restreaming stays off: the wall needs no server.
        config.restream.streams = vec![
            json!({"id": "a", "name": "Shop", "kind": "smart", "path": "shop", "enlarged": "sub", "show_names": false,
                "wall": {"shown": true}}),
            json!({"id": "b", "name": "Hidden", "kind": "smart", "path": "hidden"}),
            json!({"id": "c", "name": "Grid", "kind": "stitched", "path": "grid", "wall": {"shown": true}}),
            json!({"id": "../d", "name": "Odd", "kind": "smart", "path": "odd", "wall": {"shown": true}}),
        ];
        let (handler, state, cleanup) = handler_with(config);
        let (service, hub) = {
            let st = state.read().await;
            (Arc::clone(&st.restream), Arc::clone(&st.events))
        };
        // It follows the events, restreaming or not.
        let (_running, stop) = tokio::sync::broadcast::channel(1);
        tokio::spawn(Arc::clone(&service).run(Arc::clone(&state), stop));
        while service
            .status(&RestreamConfig::default(), &[])
            .host
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let id = "a";
        let watch = |ids: Value, open: Value| {
            let params = json!({"client_id": "ui-1", "ids": ids, "open": open, "ttl_ms": 10_000});
            let handler = &handler;
            async move { handler.dispatch("restream.watch", &params).await.unwrap() }
        };
        let reply = watch(json!(["a", "b", "../d"]), Value::Null).await;
        let tiles = reply["tiles"].as_array().unwrap();
        assert_eq!(tiles.len(), 1, "only a smart one switched on: {reply}");
        assert_eq!(tiles[0]["key"], "smart_a");
        assert_eq!(tiles[0]["position"], Value::Null);
        assert_eq!(tiles[0]["playing"], false);
        assert_eq!(reply["opened"], Value::Null);
        for not_on_the_wall in ["b", "c", "../d", "gone"] {
            let reply = watch(json!([]), json!(not_on_the_wall)).await;
            assert_eq!(reply["opened"], Value::Null, "{not_on_the_wall}");
        }

        let opened = watch(json!([]), json!("a")).await["opened"].clone();
        let calm = json!({"id": "a", "cameras": ["cam-1", "cam-2"], "forward": [], "enlarged": "sub",
            "show_names": false});
        assert_eq!(opened, calm);
        hub.start(crate::events::NewEvent::new(
            Some("cam-2".into()),
            nw_core::event::EventKind::Object,
            nw_core::event::EventSource::Onvif,
        ));
        let mut forward = Value::Null;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            forward = watch(json!([]), json!("a")).await["opened"]["forward"].clone();
            if forward == json!(["cam-2"]) {
                break;
            }
        }
        assert_eq!(
            forward,
            json!(["cam-2"]),
            "a detection brings its camera forward"
        );
        assert_eq!(service.wall.rings(), 0, "and no picture was made");

        let position = json!({"page": 1, "row": 0, "col": 2, "row_span": 2, "col_span": 2});
        let place = json!({"tiles": [{"id": id, "position": position}, {"id": "gone", "position": position}]});
        let placed = handler.dispatch("restream.place_tiles", &place).await;
        assert_eq!(placed.unwrap(), json!({"placed": 1}));
        assert_eq!(
            watch(json!([]), Value::Null).await["tiles"][0]["position"],
            position
        );
        let on_disk = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert_eq!(on_disk.restream.streams[0]["wall"]["position"], position);
        // Played in its tile: made while a desktop shows it, and only then.
        let play = |id: &'static str, play: bool| {
            let handler = &handler;
            async move {
                let asked = json!({"id": id, "play": play});
                handler.dispatch("restream.play_tile", &asked).await
            }
        };
        for not_on_the_wall in ["b", "c", "../d", "gone"] {
            assert!(
                play(not_on_the_wall, true).await.is_err(),
                "{not_on_the_wall}"
            );
        }
        play("a", true).await.unwrap();
        let elsewhere = watch(json!([]), Value::Null).await;
        assert_eq!(elsewhere["tiles"][0]["play"], true);
        assert_eq!(elsewhere["tiles"][0]["playing"], false, "nobody shows it");
        let shown = watch(json!(["a"]), Value::Null).await;
        assert_eq!(shown["tiles"][0]["playing"], true, "at once: {shown}");
        assert_eq!(shown["tiles"][0]["cameras"], 2);
        assert!(status_of(&*state.read().await).streams[0].on_wall);
        let on_disk = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert_eq!(on_disk.restream.streams[0]["wall"]["play"], true);
        assert_eq!(on_disk.restream.streams[0]["wall"]["position"], position);
        play("a", false).await.unwrap();
        let stopped = watch(json!(["a"]), Value::Null).await;
        assert_eq!(stopped["tiles"][0]["play"], false);
        assert_eq!(stopped["tiles"][0]["playing"], false);
        // Opened large as one video: made for that desktop meanwhile, also
        // while another shows the same tile not played, and saved nowhere.
        let ask = |client: &'static str, make: Value, ttl_ms: u64| {
            let handler = &handler;
            async move {
                let asked =
                    json!({"client_id": client, "ids": ["a"], "make": make, "ttl_ms": ttl_ms});
                let reply = handler.dispatch("restream.watch", &asked).await.unwrap();
                reply["tiles"][0].clone()
            }
        };
        let large = ask("ui-1", json!(["a", "gone"]), 10_000).await;
        assert_eq!(
            (&large["playing"], &large["play"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(ask("ui-2", json!([]), 10_000).await["playing"], true);
        assert_eq!(ask("ui-1", json!([]), 10_000).await["playing"], false);
        assert_eq!(ask("ui-1", json!(["a"]), 0).await["playing"], false);
        assert!(!service.wall.makes("a"), "its lease is over");
        let on_disk = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert_eq!(on_disk.restream.streams[0]["wall"]["play"], false);
        // An edit that does not name it leaves it where it is.
        let edit = json!({"id": id, "stream": {"name": "Shop 2", "wall": {"shown": false}}});
        if let Ok(edited) = handler.dispatch("restream.update_stream", &edit).await {
            assert_eq!(
                edited["streams"][0]["wall"],
                json!({"shown": false, "position": position, "play": false})
            );
        }
        let wrong = json!({"tiles": [{"id": id, "position": {"page": 0, "row": 0, "col": 0, "row_span": 0, "col_span": 1}}]});
        let wrong = handler.dispatch("restream.place_tiles", &wrong).await;
        assert_eq!(wrong.unwrap_err().code, -32602);
    }

    #[tokio::test]
    async fn a_damaged_stream_is_shown_and_can_be_removed_or_written_anew() {
        let mut config = config_with_cameras();
        config.restream.streams = vec![
            json!("nonsense"),
            json!({"id": "x", "name": "Yard",
            "kind": "smrt", "access": {"username": "secret-name", "password_ha1": "secret-hash"}}),
        ];
        let (handler, state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(reply["streams"], json!([]));
        let shown = reply["status"]["streams"].as_array().unwrap();
        assert_eq!(shown.len(), 2);
        assert!(shown
            .iter()
            .all(|s| s["state"] == "error" && s["detail"].is_string()));
        assert_eq!(shown[1]["name"], "Yard");
        assert!(!reply.to_string().contains("secret-"), "{reply}");
        let id = shown[0]["id"].clone();
        handler
            .dispatch("restream.remove_stream", &json!({"id": id}))
            .await
            .unwrap();
        let fixed = json!({"id": "x", "stream": {"name": "Yard", "kind": "smart"}});
        let fixed = handler.dispatch("restream.update_stream", &fixed).await;
        if encoder::available(VideoFormat::Auto) {
            assert_eq!(fixed.unwrap()["streams"][0]["id"], "x");
        }
        assert_eq!(state.read().await.config.restream.streams.len(), 1);
    }

    #[tokio::test]
    async fn get_returns_the_masked_settings_every_address_and_the_lan_address() {
        let mut config = config_with_cameras();
        config.restream.access.username = "tv".into();
        config.restream.access.password_ha1 = password_ha1("tv", "s3cret");
        config.restream.access.require_login = true;
        let ha1 = config.restream.access.password_ha1.clone();
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();

        assert_eq!(reply["config"]["enabled"], false);
        assert_eq!(reply["config"]["port"], 8554);
        assert_eq!(reply["config"]["access"]["password"], KEPT_SECRET);
        assert!(reply["config"]["access"].get("password_ha1").is_none());
        let text = reply.to_string();
        assert!(!text.contains(&ha1), "{text}");
        assert!(
            !text.contains("s3cret") && !text.contains("cam-pw"),
            "{text}"
        );

        let lan = reply["lan_address"].as_str().unwrap();
        let lan: std::net::Ipv4Addr = lan.parse().unwrap();
        let base = format!("rtsp://{lan}:8554");
        assert_eq!(reply["urls"]["views"], json!([]));
        let cameras = reply["urls"]["cameras"].as_array().unwrap();
        assert_eq!(cameras.len(), 2);
        assert_eq!(cameras[0]["camera_id"], "cam-1");
        assert_eq!(cameras[0]["main"], format!("{base}/cameras/front-door"));
        assert_eq!(cameras[0]["sub"], format!("{base}/cameras/front-door/sub"));
        assert_eq!(cameras[1]["main"], format!("{base}/cameras/yard"));
        assert!(cameras[1]["sub"].is_null());
        assert_eq!(reply["status"]["state"], "off");
    }

    #[tokio::test]
    async fn an_advertised_host_and_port_go_into_the_addresses() {
        let mut config = config_with_cameras();
        config.restream.advertise_host = Some("nvr.local".into());
        config.restream.port = 9554;
        config.restream.streams =
            vec![json!({"id": "a", "name": "Shop", "kind": "motion", "path": "shop"})];
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(
            reply["urls"]["views"][0]["url"],
            "rtsp://nvr.local:9554/views/shop"
        );
        assert_eq!(
            reply["urls"]["cameras"][1]["main"],
            "rtsp://nvr.local:9554/cameras/yard"
        );
        // The detected address is still reported beside it.
        assert!(reply["lan_address"]
            .as_str()
            .unwrap()
            .parse::<std::net::Ipv4Addr>()
            .is_ok());
    }

    #[tokio::test]
    async fn update_saves_to_disk_keeps_the_password_and_merges_what_is_left_out() {
        let (handler, state, cleanup) = handler();
        let saved = handler
            .dispatch(
                "restream.update",
                &json!({"config": {
                    "enabled": true, "port": 9554,
                    "access": {"require_login": true, "username": "tv", "password": "s3cret"}
                }}),
            )
            .await
            .unwrap();
        assert_eq!(saved["config"]["enabled"], true);
        assert_eq!(saved["config"]["access"]["password"], KEPT_SECRET);
        let main = saved["urls"]["cameras"][0]["main"].as_str().unwrap();
        assert!(main.contains(":9554/cameras/front-door"), "{main}");
        let expected_ha1 = password_ha1("tv", "s3cret");
        assert_eq!(
            state.read().await.config.restream.access.password_ha1,
            expected_ha1
        );

        // On disk, read back as the recorder would at start.
        let loaded = AppConfig::load_or_default(&cleanup.0).unwrap();
        assert!(loaded.restream.enabled);
        assert_eq!(loaded.restream.port, 9554);
        assert_eq!(loaded.restream.access.password_ha1, expected_ha1);
        let text = std::fs::read_to_string(&cleanup.0).unwrap();
        assert!(
            !text.contains("s3cret"),
            "the plain password is never stored"
        );

        // A toggle alone keeps every other setting, the password included.
        handler
            .dispatch("restream.update", &json!({"enabled": false}))
            .await
            .unwrap();
        let now = state.read().await.config.restream.clone();
        assert!(!now.enabled);
        assert_eq!(now.port, 9554);
        assert_eq!(now.access.password_ha1, expected_ha1);

        // Sent back as read, nothing changes.
        let read = handler.dispatch("restream.get", &json!({})).await.unwrap();
        handler
            .dispatch("restream.update", &json!({"config": read["config"]}))
            .await
            .unwrap();
        assert_eq!(state.read().await.config.restream, now);
    }

    #[tokio::test]
    async fn invalid_settings_are_refused_with_invalid_params_and_nothing_changes() {
        let (handler, state, cleanup) = handler();
        for bad in [
            json!({"port": 0}),
            json!({"port": "abc"}),
            json!({"port": 70000}),
            json!({"bind_address": "everywhere"}),
            json!({"advertise_host": "rtsp://nvr"}),
            json!({"access": {"require_login": true, "username": "tv"}}),
            json!("enabled"),
            json!({"config": 5}),
        ] {
            let refused = handler.dispatch("restream.update", &bad).await.unwrap_err();
            assert_eq!(refused.code, -32602, "{bad}: {refused:?}");
        }
        for bad in [
            json!({}),
            json!({"stream": 5}),
            json!({"stream": {"name": "a"}}),
            json!({"stream": {"name": "", "kind": "smart"}}),
            json!({"stream": {"name": "a", "kind": "smart", "fps": 0}}),
            json!({"stream": {"name": "a", "kind": "smart", "width": 1000}}),
            json!({"stream": {"name": "a", "kind": "smart", "cameras": []}}),
            json!({"stream": {"name": "a", "kind": "smart", "access": {"mode": "own"}}}),
        ] {
            let refused = handler
                .dispatch("restream.add_stream", &bad)
                .await
                .unwrap_err();
            assert_eq!(refused.code, -32602, "{bad}: {refused:?}");
        }
        assert!(state.read().await.config.restream.is_default());
        assert!(!cleanup.0.exists(), "nothing saved");
        let unknown = handler
            .dispatch("restream.nope", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(unknown.code, -32601);
    }

    #[tokio::test]
    async fn a_failed_save_rolls_the_settings_back() {
        let (handler, state, _cleanup) = handler();
        // The config's folder is a file: saving cannot work.
        let blocker =
            std::env::temp_dir().join(format!("nw-restream-blocker-{}", uuid::Uuid::new_v4()));
        std::fs::write(&blocker, b"not a folder").unwrap();
        state.write().await.config_path = blocker.join("config.json");
        let failed = handler
            .dispatch("restream.update", &json!({"enabled": true, "port": 9554}))
            .await
            .unwrap_err();
        assert_eq!(failed.code, -32603, "{failed:?}");
        assert!(
            state.read().await.config.restream.is_default(),
            "rolled back"
        );
        let _ = std::fs::remove_file(blocker);
    }

    #[tokio::test]
    async fn status_has_its_shape() {
        let (handler, _state, _cleanup) = handler();
        let status = handler
            .dispatch("restream.status", &json!({}))
            .await
            .unwrap();
        assert_eq!(status["state"], "off");
        assert!(status["detail"].is_null());
        assert!(status["bind"].is_null());
        assert_eq!(status["port"], 8554);
        assert_eq!(status["total_clients"], 0);
        assert!(status["host"].is_string());
        assert_eq!(status["streams"], json!([]));
        // `restream.get` carries the same status.
        let read = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(read["status"]["streams"], status["streams"]);
    }

    #[tokio::test]
    async fn unrecorded_usb_cameras_and_cameras_left_out_are_reported() {
        let mut config = AppConfig::default();
        config.cameras = (0..38)
            .map(|i| nw_core::camera::CameraConfig::new(format!("c{i}"), "rtsp://192.0.2.7/main"))
            .collect();
        config.cameras[0].url = "/dev/video99".into();
        config.restream.streams =
            vec![json!({"id": "a", "name": "All", "kind": "stitched", "path": "all"})];
        let (handler, _state, _cleanup) = handler_with(config);
        let reply = handler.dispatch("restream.get", &json!({})).await.unwrap();
        assert_eq!(reply["status"]["streams"][0]["cameras"], 38);
        assert_eq!(reply["status"]["streams"][0]["cameras_left_out"], 2);
        let cameras = &reply["urls"]["cameras"];
        assert!(cameras[0]["main_unavailable"]
            .as_str()
            .unwrap()
            .contains("being recorded"));
        assert!(cameras[1]["main_unavailable"].is_null());
    }

    #[test]
    fn camera_streams_in_the_status_name_their_camera() {
        let cameras = config_with_cameras().cameras;
        let stream = |path: &str| crate::restream::StreamStatus {
            path: path.into(),
            kind: "camera",
            id: None,
            view: None,
            name: String::new(),
            state: "running",
            detail: None,
            camera_id: None,
            clients: 1,
            encoder: None,
            web_encoder: None,
            on_wall: false,
            cameras: 1,
            cameras_left_out: 0,
        };
        let status = RestreamStatus {
            state: "running",
            detail: None,
            bind: None,
            host: String::new(),
            port: 8554,
            total_clients: 3,
            streams: vec![
                stream("/cameras/front-door/sub"),
                stream("/cameras/yard"),
                stream("/cameras/gone"),
                stream("/cameras/yard/sub"),
            ],
        }
        .with_camera_ids(&cameras);
        let ids: Vec<Option<&str>> = status
            .streams
            .iter()
            .map(|s| s.camera_id.as_deref())
            .collect();
        // A camera gone, or a sub stream it no longer has: no camera.
        assert_eq!(ids, [Some("cam-1"), Some("cam-2"), None, None]);
    }
}
