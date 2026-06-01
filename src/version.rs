//! Build provenance, stamped at compile time by `build.rs`.
//!
//! Centralized here so every module reports the exact same version string and
//! the `build_info` tool can surface the compile timestamp the user asks about.

/// Semver from Cargo + git build number + short SHA, e.g. `0.1.0+build.7.a1b2c3d`.
pub const FULL_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "+build.",
    env!("DICOM_MCP_BUILD"),
    ".",
    env!("DICOM_MCP_COMMIT"),
);

/// Bare semver (e.g. `0.1.0`).
pub const SEMVER: &str = env!("CARGO_PKG_VERSION");

/// Git commit count used as a monotonic build number (`0` outside a checkout).
pub const BUILD_NUMBER: &str = env!("DICOM_MCP_BUILD");

/// Short git SHA of the build (`unknown` outside a checkout).
pub const COMMIT: &str = env!("DICOM_MCP_COMMIT");

/// RFC 3339 UTC timestamp of the compile, e.g. `2026-05-30T14:22:05Z`.
pub const BUILD_DATETIME: &str = env!("DICOM_MCP_BUILD_DT");

/// Target triple the binary was compiled for.
pub const TARGET: &str = env!("DICOM_MCP_TARGET");

/// rustc version that built the binary.
pub const RUSTC: &str = env!("DICOM_MCP_RUSTC");

/// Structured build info for the `build_info` tool.
pub fn build_info() -> serde_json::Value {
    serde_json::json!({
        "name": "dicom-mcp",
        "version": FULL_VERSION,
        "semver": SEMVER,
        "build_number": BUILD_NUMBER,
        "commit": COMMIT,
        "compiled_utc": BUILD_DATETIME,
        "target": TARGET,
        "rustc": RUSTC,
        "modalities": ["CT", "MR", "XR (CR/DX/XA/RF)"],
        "access": "read-only",
        // Whether this build includes the native (C/C++) image codecs. When
        // false, JPEG 2000 / JPEG-LS frames return a clean decode error; all
        // other transfer syntaxes still decode. See get_image_info's
        // transfer_syntax field to diagnose a specific image.
        "native_codecs": cfg!(feature = "native-codecs"),
    })
}
