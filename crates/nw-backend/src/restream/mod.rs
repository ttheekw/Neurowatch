//! Restreaming: a built-in RTSP 1.0 server that offers every camera, and
//! the combined streams a user added, to other players on the
//! LAN (a TV, a streaming box, VLC, a dashboard).
//!
//! - Per-camera addresses (`/cameras/<slug>[/main|/sub]`) forward the
//!   compressed units from [`crate::streams`] without re-encoding: the
//!   camera is never asked for a second connection ([`relay`]).
//! - The server is pure Rust on Tokio ([`server`], [`session`]): OPTIONS,
//!   DESCRIBE, SETUP (RTP over the RTSP connection or over UDP), PLAY,
//!   PAUSE, TEARDOWN and GET_PARAMETER, with an optional Basic or Digest
//!   login ([`auth`]).
//! - Every source runs only while a client watches it ([`source`]).
//! - The combined streams (`/views/<path>`, [`streams`]) compose their
//!   cameras into one grid, as a Stitched, Motion or Smart View, only while
//!   a player watches them ([`composite`], [`activity`], [`layout`]).
//!
//! Settings: `config.json` `restream` ([`config`]). The server follows them
//! live ([`service`]): off by default, nothing runs then.
//!
//! IPC (`crate::ipc::restream_handler`):
//! - `restream.get` (viewers): masked settings, combined streams, addresses,
//!   LAN address, status
//! - `restream.update` (administrators): change the settings, applied at once
//! - `restream.add_stream`, `restream.update_stream`, `restream.remove_stream`
//!   (administrators): the combined streams
//! - `restream.status` (viewers): [`RestreamStatus`]

pub mod activity;
pub mod auth;
pub mod composite;
pub mod config;
pub mod layout;
pub mod net;
pub mod protocol;
pub mod relay;
pub mod rtp;
pub mod sdp;
pub mod server;
pub mod service;
pub mod session;
pub mod source;
pub mod streams;
pub mod transport;
pub mod urls;
pub mod wall;

#[cfg(test)]
mod tests;

pub use config::{RestreamChanges, RestreamConfig, RestreamConfigView};
pub use service::{RestreamService, RestreamStatus, StreamStatus};
