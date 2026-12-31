//! IPC server — JSON-RPC 2.0 over Unix domain socket.

pub mod accounts_handler;
pub mod alerts_handler;
pub mod audit_handler;
pub mod disk_use_handler;
pub mod events_handler;
pub mod export_handler;
pub mod first_password_handler;
pub mod floor_plans_handler;
pub mod handler;
pub mod mqtt_handler;
pub mod picture_health_handler;
pub mod plugins_handler;
pub mod proof_handler;
pub mod recording_handler;
pub mod restream_handler;
#[cfg(test)]
mod rtsps_smoke_tests;
pub mod server;
pub mod storage_handler;
pub mod token;
pub mod viewer_handler;
