//! The combined streams (stitched, motion and smart) for the web portal's
//! viewers: the publisher's side of [`crate::restream::composite::web`].
//!
//! A combined stream is never a camera: its sessions come with an action of
//! their own (`MediaAction::Smart`), carry its id where a camera's would be,
//! and are opened here and nowhere else. The portal decides who may watch.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::sync::RwLock;

use super::media_publish::{EncodedSubmitter, LiveSourceRun, PublishError, SmartSourceOpener};
use crate::app_state::AppState;
use crate::restream::composite::web::WebViewer;
use crate::restream::RestreamService;
use crate::streams::transcode::TranscodeSink;

pub struct CombinedStreams {
    state: Arc<RwLock<AppState>>,
    /// Read from `state` once, right after the start: [`Self::open`] must
    /// not wait for it.
    service: Arc<OnceLock<Arc<RestreamService>>>,
}

impl CombinedStreams {
    /// Call it on the runtime.
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        let service = Arc::new(OnceLock::new());
        let (filled, app) = (Arc::clone(&service), Arc::clone(&state));
        tokio::spawn(async move {
            let _ = filled.set(Arc::clone(&app.read().await.restream));
        });
        Self { state, service }
    }
}

/// Stopped by dropping what it holds.
struct Watching(Mutex<Option<WebViewer>>);

impl LiveSourceRun for Watching {
    fn stop(&self) {
        let viewer = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(viewer);
    }
}

impl SmartSourceOpener for CombinedStreams {
    fn open(
        &self,
        stream_id: &str,
        units: Arc<EncodedSubmitter>,
    ) -> Result<Box<dyn LiveSourceRun>, PublishError> {
        let service = self.service.get().ok_or(PublishError::StreamUnavailable)?;
        let out = units as Arc<dyn TranscodeSink>;
        let viewer = service
            .watch_on_web(stream_id, &self.state, out)
            .map_err(|error| {
                tracing::warn!(stream = %stream_id, %error, "Combined stream not shown on the web");
                PublishError::StreamUnavailable
            })?;
        Ok(Box::new(Watching(Mutex::new(Some(viewer)))))
    }
}
