//! Root-owned locations of the install engine, never caller-influenced so an untrusted invocation cannot redirect them.

#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
const STATE_DIR: &str = "/Library/Application Support/GnosisVPN";
#[cfg(target_os = "macos")]
const CACHE_DIR: &str = "/Library/Caches/GnosisVPN";
#[cfg(target_os = "macos")]
const LOG_DIR: &str = "/Library/Logs/GnosisVPN";

/// Downloaded packages; deleted after a successful install.
#[cfg(target_os = "macos")]
pub fn download_dir() -> PathBuf {
    Path::new(CACHE_DIR).join("updates")
}

/// Where an unprivileged `download` run keeps the package until `install` copies it into [`download_dir`].
#[cfg(target_os = "macos")]
pub fn user_download_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(Path::new(&home).join("Library/Caches/GnosisVPN/updates"))
}

#[cfg(target_os = "macos")]
pub fn attempt_state_path() -> PathBuf {
    Path::new(STATE_DIR).join("last_update_attempt.json")
}

/// The `update` run's log plus one `status=` line per finished update, rotated by newsyslog like the service log.
#[cfg(target_os = "macos")]
pub fn audit_log_path() -> PathBuf {
    Path::new(LOG_DIR).join("updates.log")
}

pub use gnosis_vpn_toolkit_common::package_version::installed_version_path;

/// The loader app polls this for `updating <pid>` and `done`.
#[cfg(target_os = "macos")]
pub fn update_status_path() -> PathBuf {
    Path::new(STATE_DIR).join("installer").join("update_status")
}

/// The pkg postinstall skips reopening the app once when this exists, and deletes it.
#[cfg(target_os = "macos")]
pub fn no_launch_marker_path() -> PathBuf {
    Path::new(STATE_DIR).join("installer").join("no_launch")
}
