//! Authenticated product sessions. The standalone composition owns listener lifetime.
mod assets;
pub mod auth;
pub(crate) mod authority;
mod capture_storage;
mod cluster_workspaces;
mod content_capture;
mod contexts;
pub mod control;
mod gateway_instances;
mod host_settings;
mod http;
mod model_test;
mod origin;
mod server;
#[cfg(all(test, unix))]
pub(crate) use server::proxy_tests::{exercise_online_test, node_access_console};
mod transport;
mod upstream_capture;
pub use server::ConsoleService;

#[cfg(all(test, unix))]
mod listener_tests;
#[cfg(all(test, unix))]
mod tests;
