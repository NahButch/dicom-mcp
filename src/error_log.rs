//! Append-only, scrubbed error log for `Category::Unexpected` errors.
//!
//! Writes a deliberately minimal JSON Lines record to a platform-stable path
//! (the same `directories::ProjectDirs` scheme as the state file and runtime
//! log — e.g. `%LOCALAPPDATA%\dicom-mcp\error.log` on Windows). On an Unexpected
//! error the assistant can tell the user this path and offer a `report_url`;
//! the user reviews before attaching/submitting.
//!
//! Records contain ONLY: timestamp, dicom-mcp version, error kind, category,
//! and the curated static `hint` text. No file paths, study/series names,
//! patient data, or error `Display` strings — those can carry PHI (file paths
//! especially) and are intentionally excluded. This is medical imaging; the
//! privacy bright line is strict.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::Error;
use crate::version::FULL_VERSION;

/// Platform-stable error log location, mirroring `paths::state_path`.
pub fn default_path() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("error.log"))
}

fn record_json(error: &Error) -> serde_json::Value {
    let ts_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    serde_json::json!({
        "timestamp_unix": ts_secs,
        "version": FULL_VERSION,
        "kind": error.kind(),
        "category": error.category().as_str(),
        "hint": error.hint(),
    })
}

/// Append a scrubbed record for the given error to `path`.
pub fn append_record_to(path: &Path, error: &Error) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = record_json(error).to_string();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

/// Append a scrubbed record to the default platform path. Failures are
/// warn-logged and never propagated — the underlying error is what the caller
/// is already handling; logging must never mask it.
pub fn append_record(error: &Error) {
    let Some(path) = default_path() else {
        return;
    };
    if let Err(e) = append_record_to(&path, error) {
        tracing::warn!(
            error_log_path = %path.display(),
            error = %e,
            "failed to append to error log"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "dicom-mcp-error-test-{}-{}.log",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn append_record_writes_only_safe_fields() {
        let path = temp_path("safe-fields");
        let _ = fs::remove_file(&path);

        append_record_to(&path, &Error::NoStudies).unwrap();
        append_record_to(&path, &Error::PngEncode("boom".into())).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);

        for line in &lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(v["timestamp_unix"].is_u64());
            assert!(v["kind"].is_string());
            assert!(v["category"].is_string());
            // PHI bright lines — these keys must never appear.
            for forbidden in ["message", "path", "study", "series", "patient", "args"] {
                assert!(v.get(forbidden).is_none(), "forbidden key {forbidden:?}: {v}");
            }
        }
        let _ = fs::remove_file(&path);
    }
}
