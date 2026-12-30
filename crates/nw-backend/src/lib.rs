//! Neurowatch backend: camera ingest and recording, desktop view decoders,
//! configuration, IPC, shared-memory frame rings, playback, export, discovery,
//! statistics, and NeuroWatch Cloud ([`cloud`]). The `nw-backend` binary
//! runs [`runtime::main`].

pub mod accounts;
pub mod alerts;
pub mod app_state;
pub mod assignment;
pub mod audit;
mod camera_auth;
mod camera_credentials;
pub mod camera_identity;
pub mod camera_recovery;
pub mod camera_security;
pub mod camera_tls;
pub mod cli;
pub mod cloud;
pub mod config;
pub mod db;
pub mod debug_monitor;
pub mod discovery;
pub mod disk_optimization;
pub mod edition;
pub mod event_sources;
pub mod events;
pub mod export;
pub mod first_password;
pub mod floor_plans;
pub mod ipc;
pub mod license;
pub mod liveness;
pub mod local_time;
pub mod logging;
pub mod mqtt;
pub mod onvif_events;
pub mod picture_health;
pub mod pipeline;
pub mod playback;
pub mod plugin_host;
pub mod ptz;
pub mod recording;
pub mod resource_guard;
pub mod resource_limits;
pub mod restream;
pub mod run_marker;
pub mod runtime;
pub mod self_restart;
pub mod shm;
pub mod snapshot;
pub mod start_failure;
pub mod stats;
pub mod storage_drives;
pub mod storage_guard;
pub mod streams;
pub mod supervise;
pub mod talk;
pub mod taps;
pub mod viewer;
