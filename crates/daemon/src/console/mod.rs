//! Authenticated product sessions. The standalone composition owns listener lifetime.
mod assets;
pub mod auth;
pub(crate) mod authority;
mod capture_storage;
mod content_capture;
mod contexts;
mod gateway_instances;
pub mod control;
mod host_settings;
mod http;
mod origin;
mod server;
mod transport;
mod upstream_capture;
pub use server::ConsoleService;

#[cfg(all(test, unix))]
mod listener_tests;
#[cfg(all(test, unix))]
mod tests;
