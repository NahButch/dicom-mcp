//! Build script: stamp the binary with build provenance so the `build_info`
//! tool (and `--version`) can report exactly which build is running and when it
//! was compiled.
//!
//! Stamps three values:
//!   * `DICOM_MCP_BUILD`     — git commit count (a monotonic build number)
//!   * `DICOM_MCP_COMMIT`    — short git SHA
//!   * `DICOM_MCP_BUILD_DT`  — RFC 3339 UTC timestamp of this compile
//!
//! Re-runs whenever `.git/HEAD` (and the ref it points at) changes, and also on
//! every build so the compile timestamp stays current. If git isn't available
//! or this isn't a checkout, the git values fall back to `0` / `unknown` so the
//! build still succeeds.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // HEAD changes on branch switches.
    println!("cargo:rerun-if-changed=.git/HEAD");
    if let Ok(head) = std::fs::read_to_string(".git/HEAD") {
        if let Some(rest) = head.trim().strip_prefix("ref: ") {
            println!("cargo:rerun-if-changed=.git/{rest}");
        }
    }

    let commit_count = run_git(&["rev-list", "--count", "HEAD"]).unwrap_or_else(|| "0".to_string());
    let short_sha =
        run_git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=DICOM_MCP_BUILD={commit_count}");
    println!("cargo:rustc-env=DICOM_MCP_COMMIT={short_sha}");
    println!("cargo:rustc-env=DICOM_MCP_BUILD_DT={}", build_timestamp());

    // Cargo exports TARGET to build scripts; surface it for `build_info`.
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=DICOM_MCP_TARGET={target}");

    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let rustc_v = Command::new(&rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=DICOM_MCP_RUSTC={rustc_v}");
}

fn run_git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// RFC 3339 UTC timestamp (e.g. `2026-05-30T14:22:05Z`) of this compile,
/// computed from the Unix epoch with a small civil-date conversion so we don't
/// pull a date crate into the build.
fn build_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Convert Unix seconds to a UTC civil date/time. Algorithm from Howard
/// Hinnant's `civil_from_days` (public domain), valid for all reasonable dates.
fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, h, mi, s)
}
