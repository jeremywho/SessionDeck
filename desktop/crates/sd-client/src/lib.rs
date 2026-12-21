//! Async daemon REST/WS client and direct loopback host WebSocket manager.

pub mod discover;
pub mod error;
pub mod events;
pub mod host_ws;
pub mod rest;

pub use discover::{
    DaemonEndpoint, backend_exe_candidates, ensure_daemon, ensure_daemon_with, live_endpoint, locate_backend_exe, probe_health,
    read_gateway_record, request_quit, resolve_data_dir, spawn_daemon, stop_daemon,
};
pub use error::{ClientError, Result};
pub use events::{DaemonEventStream, DaemonStreamEvent, EndpointSource};
pub use host_ws::{HostConnection, HostEvent, HostPool, HostSender, HostStreamEvent};
pub use rest::DaemonClient;
