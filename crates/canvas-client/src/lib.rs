//! Client discovery for the Canvas local API.
#![forbid(unsafe_code)]
pub use spectrum_local_ipc::*;
use std::path::PathBuf;

/// Overrides the discovery file location (tests, or several instances).
pub const DISCOVERY_ENV: &str = "SPECTRUM_CANVAS_API";

/// Where the running app writes its port and token. The file is readable only by the
/// user: on Unix it is created with mode 0600 in a 0700 directory; on Windows it lives
/// under the user's local application data.
pub fn discovery_path() -> Option<PathBuf> {
    spectrum_local_ipc::discovery_path(DISCOVERY_ENV, "spectrum-canvas")
}
