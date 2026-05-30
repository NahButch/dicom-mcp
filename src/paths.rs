//! Platform-neutral application directories.
//!
//! All persistent and log output lives under the OS-standard per-user data
//! location via `directories::ProjectDirs`, so dicom-mcp never writes inside the
//! user's imaging folders (which it treats as strictly read-only):
//!
//!   * Windows  `%LOCALAPPDATA%\dicom-mcp\`
//!   * macOS    `~/Library/Application Support/dicom-mcp/`
//!   * Linux    `~/.local/share/dicom-mcp/`  (XDG_DATA_HOME)
//!
//! Layout under the data dir:
//!   * `state.json`        — registry of loaded studies (survives restarts)
//!   * `error.log`         — scrubbed unexpected-error JSONL
//!   * `logs/`             — rotating runtime logs (tracing)
//!   * `out/`              — exported PNGs and generated PDFs

use std::path::PathBuf;

const QUALIFIER: &str = "";
const ORGANIZATION: &str = "";
const APPLICATION: &str = "dicom-mcp";

/// The per-user data directory, creating nothing. `None` only if the platform
/// has no notion of a home directory.
pub fn data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
        .map(|p| p.data_dir().to_path_buf())
}

/// Default state-file path (`<data>/state.json`).
pub fn state_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("state.json"))
}

/// Runtime log directory (`<data>/logs`). Created on demand by the caller.
pub fn log_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("logs"))
}

/// Default output directory for exported images and generated PDFs
/// (`<data>/out`). Created on demand by the export/PDF paths.
pub fn output_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("out"))
}
