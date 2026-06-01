//! Domain error type for dicom-mcp.
//!
//! Mirrors the triage model used across this family of MCP servers: every error
//! carries a stable `kind()`, a `Category` (user_input / user_data / unexpected)
//! that tells the calling LLM how to react, and an optional static `hint()` with
//! an actionable next step. Errors cross the MCP boundary as tool-result content
//! (not JSON-RPC errors), so Claude always sees the category + hint.

use std::path::PathBuf;

use thiserror::Error;

#[allow(dead_code)] // some variants are wired ahead of the call sites that build them
#[derive(Debug, Error)]
pub enum Error {
    // ---- user input -------------------------------------------------------
    #[error("no study path provided")]
    NoPath,

    #[error("path {path} does not exist")]
    PathMissing { path: PathBuf },

    #[error("invalid path {path}: {reason}")]
    PathInvalid { path: PathBuf, reason: String },

    #[error(
        "path {path} is not under any allowed root. Allowed: {allowed:?}. Restart the server without --allowed-root to remove this restriction."
    )]
    PathNotAllowed { path: PathBuf, allowed: Vec<PathBuf> },

    #[error("study {0:?} not found")]
    StudyNotFound(String),

    #[error("series {series:?} not found in study {study:?}")]
    SeriesNotFound { study: String, series: String },

    #[error(
        "image index {index} is out of range for series {series:?} (which has {count} image(s), 1-based)"
    )]
    ImageOutOfRange {
        series: String,
        index: usize,
        count: usize,
    },

    #[error(
        "frame {frame} is out of range for this image (which has {count} frame(s), 1-based)"
    )]
    FrameOutOfRange { frame: u32, count: u32 },

    #[error("unknown window preset {0:?}")]
    InvalidWindow(String),

    #[error(
        "modality {modality:?} is not accessible; dicom-mcp only reads CT, MR, and XR (CR/DX/XA/RF) studies"
    )]
    ModalityNotAllowed { modality: String },

    #[error("no studies are loaded yet; scan a folder first")]
    NoStudies,

    #[error("invalid layout {0:?}: expected \"adjacency\" or \"grid\"")]
    InvalidLayout(String),

    #[error("requested image range is empty or reversed: {from}..={to}")]
    InvalidImageRange { from: usize, to: usize },

    #[error("pixel coordinate ({x}, {y}) is outside the {width}×{height} image")]
    PixelOutOfRange { x: i64, y: i64, width: u32, height: u32 },

    #[error("measurement is not supported for this image: {0}")]
    MeasurementUnsupported(String),

    #[error("series cannot be reconstructed into a volume: {0}")]
    Reconstruct(String),

    // ---- user data --------------------------------------------------------
    #[error("no DICOMDIR files were found under {path} (scanned {scanned} folder(s))")]
    NoDicomdir { path: PathBuf, scanned: usize },

    #[error(
        "no readable DICOM data found under {path}: no DICOMDIR index, and no loose DICOM files (scanned {scanned} folder(s))"
    )]
    NoDicomData { path: PathBuf, scanned: usize },

    #[error("failed to read DICOMDIR at {path}: {reason}")]
    DicomdirRead { path: PathBuf, reason: String },

    #[error("referenced image file {path} could not be opened: {reason}")]
    ImageOpen { path: PathBuf, reason: String },

    #[error("DICOM object at {path} has no pixel data")]
    NoPixelData { path: PathBuf },

    #[error("failed to decode pixel data in {path}: {reason}")]
    PixelDecode { path: PathBuf, reason: String },

    // ---- unexpected -------------------------------------------------------
    #[error("state file error at {path}: {message}")]
    StateFile { path: PathBuf, message: String },

    #[error("failed to encode PNG: {0}")]
    PngEncode(String),

    #[error("failed to build PDF document: {0}")]
    PdfBuild(String),

    #[error("failed to write output file {path}: {source}")]
    OutputWrite {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Triage hint for the calling LLM. Tells Claude whether to help the user fix
/// their input, help them diagnose a data/environment problem, or offer a bug
/// report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// User-side input mistake — bad path, unknown study/series, out-of-range
    /// index, disallowed modality. Don't offer bug reports for these.
    UserInput,
    /// User-side data or environment problem — unreadable DICOMDIR, missing
    /// referenced file, undecodable pixels. Tell the user what to check.
    UserData,
    /// Something internal dicom-mcp didn't expect — encode failure, state-file
    /// IO error, an unhandled edge case. Worth offering to file a bug.
    Unexpected,
}

impl Category {
    pub fn as_str(&self) -> &'static str {
        match self {
            Category::UserInput => "user_input",
            Category::UserData => "user_data",
            Category::Unexpected => "unexpected",
        }
    }
}

impl Error {
    /// Tag this error for the LLM's triage heuristic. New variants must opt in
    /// explicitly here so categorization stays auditable.
    pub fn category(&self) -> Category {
        match self {
            Error::NoPath
            | Error::PathMissing { .. }
            | Error::PathInvalid { .. }
            | Error::PathNotAllowed { .. }
            | Error::StudyNotFound(_)
            | Error::SeriesNotFound { .. }
            | Error::ImageOutOfRange { .. }
            | Error::FrameOutOfRange { .. }
            | Error::InvalidWindow(_)
            | Error::ModalityNotAllowed { .. }
            | Error::NoStudies
            | Error::InvalidLayout(_)
            | Error::InvalidImageRange { .. }
            | Error::PixelOutOfRange { .. }
            | Error::MeasurementUnsupported(_)
            | Error::Reconstruct(_) => Category::UserInput,

            Error::NoDicomdir { .. }
            | Error::NoDicomData { .. }
            | Error::DicomdirRead { .. }
            | Error::ImageOpen { .. }
            | Error::NoPixelData { .. }
            | Error::PixelDecode { .. } => Category::UserData,

            Error::StateFile { .. }
            | Error::PngEncode(_)
            | Error::PdfBuild(_)
            | Error::OutputWrite { .. }
            | Error::Internal(_) => Category::Unexpected,
        }
    }

    /// Actionable next-step text Claude can use verbatim or paraphrase. `None`
    /// means the `Display` message already carries enough guidance.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Error::NoPath => Some("Ask the user to paste the folder path that holds their imaging (the folder containing a DICOMDIR file, or a disc copied to disk), then call scan_folder."),
            Error::PathMissing { .. } => Some("Check the path is spelled correctly and the drive/disc is mounted. On Windows, prefer forward slashes or escaped backslashes in JSON."),
            Error::PathInvalid { .. } => Some("The path must be absolute and readable. Confirm the user has read permission to the folder."),
            Error::PathNotAllowed { .. } => Some("This server was started with --allowed-root. Either provide a path under an allowed root or restart the server without the restriction."),
            Error::StudyNotFound(_) => Some("Call list_studies to see the loaded study IDs, or scan_folder to load more."),
            Error::SeriesNotFound { .. } => Some("Call get_study to list the series in that study and their IDs."),
            Error::ImageOutOfRange { .. } => Some("Image indices are 1-based. The error shows the valid count; pick an index within it."),
            Error::FrameOutOfRange { .. } => Some("Frame indices are 1-based. This is a multiframe image; the error shows how many frames it has. get_image_info reports number_of_frames."),
            Error::InvalidWindow(_) => Some("Use a known preset (brain, subdural, stroke, bone, lung, soft-tissue, abdomen, mediastinum, liver, angio), \"default\", \"auto\", or pass window_center + window_width for a custom window."),
            Error::ModalityNotAllowed { .. } => Some("dicom-mcp intentionally reads only CT, MR, and X-ray (CR/DX/XA/RF) studies. Other modalities are filtered out at scan time."),
            Error::NoStudies => Some("Call scan_folder with the folder the user pasted before listing or reading studies."),
            Error::InvalidLayout(_) => Some("Use layout \"adjacency\" (one centered image with its neighbors) or \"grid\" (a contact sheet of a series/range)."),
            Error::InvalidImageRange { .. } => Some("Provide a 1-based inclusive range where `from` <= `to`, both within the series image count."),
            Error::PixelOutOfRange { .. } => Some("Pixel coordinates are 0-based with the origin at the top-left: x is the column (0..columns-1), y is the row (0..rows-1). get_image_info reports rows/columns."),
            Error::MeasurementUnsupported(_) => Some("Pixel-value sampling needs a single-channel grayscale image (CT/MR/XR). Colour or multi-channel images can't be measured this way."),
            Error::Reconstruct(_) => Some("MPR/MIP needs a grayscale cross-sectional series with several parallel slices (a CT or MR stack, or one multiframe object). If the volume is too large, narrow it with the from/to slice range. Projection radiographs (a single XR) can't be reconstructed."),
            Error::NoDicomdir { .. } => Some("dicom-mcp loads studies via DICOMDIR index files (named \"DICOMDIR\", no extension). Confirm the folder is a real DICOM export/disc; many start at a DICOM/ subfolder."),
            Error::NoDicomData { .. } => Some("Neither a DICOMDIR index nor any loose DICOM files (.dcm, or files with the DICM signature) were found. Confirm this is the folder that actually holds the imaging — for a burned disc, copy the whole disc to a folder and scan that."),
            Error::DicomdirRead { .. } => Some("The DICOMDIR may be truncated or not actually a DICOM file. If this came off a disc, try re-copying the whole disc to a folder and scanning that."),
            Error::ImageOpen { .. } => Some("The DICOMDIR references a file that's missing or unreadable — common when only part of a disc/export was copied. Copy the full folder tree and re-scan."),
            Error::NoPixelData { .. } => Some("This referenced object carries no image pixels (it may be a structured report or presentation state). Pick an IMAGE record from a CT/MR/XR series."),
            Error::PixelDecode { .. } => Some("The frame uses a transfer syntax the bundled pure-Rust decoders can't handle (e.g. some JPEG 2000 variants). The file may also be truncated."),
            Error::StateFile { .. } => Some("Check write permissions on the state directory, or restart with --ephemeral to skip persistence."),
            Error::OutputWrite { .. } => Some("Check the output directory exists and is writable, or pass a different output path."),
            Error::PngEncode(_) | Error::PdfBuild(_) | Error::Internal(_) => None,
        }
    }

    /// Stable identifier for the error variant — for log filtering and bug
    /// report titles.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NoPath => "NoPath",
            Error::PathMissing { .. } => "PathMissing",
            Error::PathInvalid { .. } => "PathInvalid",
            Error::PathNotAllowed { .. } => "PathNotAllowed",
            Error::StudyNotFound(_) => "StudyNotFound",
            Error::SeriesNotFound { .. } => "SeriesNotFound",
            Error::ImageOutOfRange { .. } => "ImageOutOfRange",
            Error::FrameOutOfRange { .. } => "FrameOutOfRange",
            Error::InvalidWindow(_) => "InvalidWindow",
            Error::ModalityNotAllowed { .. } => "ModalityNotAllowed",
            Error::NoStudies => "NoStudies",
            Error::InvalidLayout(_) => "InvalidLayout",
            Error::InvalidImageRange { .. } => "InvalidImageRange",
            Error::PixelOutOfRange { .. } => "PixelOutOfRange",
            Error::MeasurementUnsupported(_) => "MeasurementUnsupported",
            Error::Reconstruct(_) => "Reconstruct",
            Error::NoDicomdir { .. } => "NoDicomdir",
            Error::NoDicomData { .. } => "NoDicomData",
            Error::DicomdirRead { .. } => "DicomdirRead",
            Error::ImageOpen { .. } => "ImageOpen",
            Error::NoPixelData { .. } => "NoPixelData",
            Error::PixelDecode { .. } => "PixelDecode",
            Error::StateFile { .. } => "StateFile",
            Error::PngEncode(_) => "PngEncode",
            Error::PdfBuild(_) => "PdfBuild",
            Error::OutputWrite { .. } => "OutputWrite",
            Error::Internal(_) => "Internal",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_partition_as_expected() {
        assert_eq!(Error::NoPath.category(), Category::UserInput);
        assert_eq!(
            Error::ModalityNotAllowed { modality: "US".into() }.category(),
            Category::UserInput
        );
        assert_eq!(
            Error::NoDicomdir { path: "/x".into(), scanned: 3 }.category(),
            Category::UserData
        );
        assert_eq!(Error::PngEncode("x".into()).category(), Category::Unexpected);
    }

    #[test]
    fn kind_matches_variant_name() {
        assert_eq!(Error::NoStudies.kind(), "NoStudies");
        assert_eq!(
            Error::ImageOutOfRange { series: "s".into(), index: 9, count: 3 }.kind(),
            "ImageOutOfRange"
        );
    }
}
