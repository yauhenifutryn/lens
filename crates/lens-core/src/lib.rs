//! Lens core: platform-neutral capture logic and local storage.
//!
//! The platform adapters (`lens-macos`, later `lens-windows`, `lens-linux`) implement
//! [`platform::Reader`] and [`platform::SignalSource`]; everything else lives here.

pub mod attention;
pub mod boilerplate;
pub mod config;
pub mod debounce;
pub mod digest;
pub mod fill;
pub mod edits;
pub mod engine;
pub mod normalize;
pub mod platform;
pub mod privacy;
pub mod redact;
pub mod sighting;
pub mod store;
pub mod visits;

/// Seconds since the Unix epoch.
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
