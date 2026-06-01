//! In-memory data model for loaded imaging studies.
//!
//! Populated by the DICOMDIR scanner (`scan.rs`) and held by the registry
//! (`registry.rs`). Study and series IDs are short, stable, NON-identifying
//! hashes of their DICOM UIDs — we never surface a raw StudyInstanceUID or
//! patient identifier to the model or the user. File paths are retained
//! internally (the server must open them to read pixels) but are treated as
//! strictly read-only and are not part of the anonymized image metadata.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The modalities dicom-mcp is allowed to read. Everything else is filtered out
/// at scan time. `Xr` groups the projection-radiography families (plain X-ray):
/// CR (computed radiography), DX (digital radiography), XA (angiography), RF
/// (fluoroscopy) and the generic `XR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Modality {
    Ct,
    Mr,
    Xr,
}

impl Modality {
    /// Map a raw DICOM Modality (0008,0060) code to an allowed modality, or
    /// `None` if dicom-mcp must not read it.
    pub fn from_dicom_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_uppercase().as_str() {
            "CT" => Some(Modality::Ct),
            "MR" => Some(Modality::Mr),
            "XR" | "CR" | "DX" | "XA" | "RF" => Some(Modality::Xr),
            _ => None,
        }
    }

    /// Derive an allowed modality from the SOP Class UID, for de-identified
    /// files that have had the Modality (0008,0060) element stripped (common in
    /// RSNA / Kaggle and other research exports). Covers the standard image
    /// Storage SOP classes for CT, MR, and the projection-radiography family.
    pub fn from_sop_class_uid(uid: &str) -> Option<Self> {
        match uid.trim() {
            // CT Image Storage / Enhanced CT / Legacy Converted Enhanced CT.
            "1.2.840.10008.5.1.4.1.1.2"
            | "1.2.840.10008.5.1.4.1.1.2.1"
            | "1.2.840.10008.5.1.4.1.1.2.2" => Some(Modality::Ct),
            // MR Image Storage / Enhanced MR / Legacy Converted Enhanced MR.
            "1.2.840.10008.5.1.4.1.1.4"
            | "1.2.840.10008.5.1.4.1.1.4.1"
            | "1.2.840.10008.5.1.4.1.1.4.4" => Some(Modality::Mr),
            // CR; DX (for-presentation / for-processing); XA / Enhanced XA;
            // RF / Enhanced RF.
            "1.2.840.10008.5.1.4.1.1.1"
            | "1.2.840.10008.5.1.4.1.1.1.1"
            | "1.2.840.10008.5.1.4.1.1.1.1.1"
            | "1.2.840.10008.5.1.4.1.1.12.1"
            | "1.2.840.10008.5.1.4.1.1.12.1.1"
            | "1.2.840.10008.5.1.4.1.1.12.2"
            | "1.2.840.10008.5.1.4.1.1.12.2.1" => Some(Modality::Xr),
            _ => None,
        }
    }

    /// Short display label used in filenames and PDF captions.
    pub fn label(self) -> &'static str {
        match self {
            Modality::Ct => "CT",
            Modality::Mr => "MR",
            Modality::Xr => "XR",
        }
    }
}

/// What kind of report a [`ReportRef`] points at. Reports live in SR / DOC
/// series that the CT/MR/XR image filter drops, so they are captured separately
/// and attached to their study.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReportKind {
    /// DICOM Structured Report (renderable to text).
    StructuredReport,
    /// Encapsulated document (typically a PDF) embedded in a DICOM file.
    EncapsulatedPdf,
    /// Key Object Selection document (SR-like).
    KeyObjectSelection,
    /// Some other report-type record we recognized but can't classify.
    Other,
}

impl ReportKind {
    pub fn label(self) -> &'static str {
        match self {
            ReportKind::StructuredReport => "structured report",
            ReportKind::EncapsulatedPdf => "encapsulated PDF",
            ReportKind::KeyObjectSelection => "key object selection",
            ReportKind::Other => "report",
        }
    }
}

/// A report document attached to a study (radiologist's report, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportRef {
    /// Short, stable, non-identifying id.
    pub id: String,
    pub kind: ReportKind,
    /// Absolute path to the referenced DICOM file (read-only; not surfaced).
    pub path: PathBuf,
    /// Referenced SOP Class UID of the document, if known (internal).
    pub sop_class_uid: String,
    /// Human-friendly title (DocumentTitle / concept name / record type).
    pub title: String,
    /// Content date, normalized to `YYYY-MM-DD`, if present.
    pub date: Option<String>,
}

/// One referenced image instance within a series.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRef {
    /// 1-based position within its series, in instance-number order.
    pub index: usize,
    /// Absolute path to the referenced DICOM file (read-only; not surfaced).
    pub path: PathBuf,
    /// SOP Instance UID — kept internally for stable ordering; never surfaced.
    pub sop_uid: String,
    /// InstanceNumber (0020,0013) if present; used for ordering.
    pub instance_number: Option<i64>,
}

/// A series within a study.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Series {
    /// Short, stable, non-identifying id (hash of SeriesInstanceUID).
    pub id: String,
    /// SeriesInstanceUID — internal only.
    pub uid: String,
    pub modality: Modality,
    /// Raw modality code as found in the file (e.g. "CR"), for accurate display.
    pub modality_code: String,
    pub number: Option<i64>,
    /// SeriesDescription (0008,103E) — the "seriesName".
    pub description: String,
    /// True when the modality wasn't in the file (no Modality, no SOP Class UID)
    /// and was inferred from the pixel signature (e.g. CT from Hounsfield-unit
    /// rescale). Surfaced so the caller knows it's a best-effort classification.
    #[serde(default)]
    pub modality_inferred: bool,
    pub images: Vec<ImageRef>,
}

impl Series {
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// 1-based image lookup within the series.
    pub fn image_at(&self, index_1based: usize) -> Option<&ImageRef> {
        if index_1based == 0 {
            return None;
        }
        self.images.get(index_1based - 1)
    }
}

/// A study: the unit the user references and lists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Study {
    /// Short, stable, non-identifying id (hash of StudyInstanceUID).
    pub id: String,
    /// StudyInstanceUID — internal only.
    pub uid: String,
    /// StudyDescription (0008,1030) — the "StudyName". May be empty.
    pub description: String,
    /// StudyDate (0008,0020) normalized to `YYYY-MM-DD`, if present.
    pub date: Option<String>,
    pub series: Vec<Series>,
    /// Report documents (SR / encapsulated PDF) attached to this study. These
    /// are NOT imaging series — they hold the radiologist's report text or an
    /// embedded PDF. Defaulted for back-compat with older state files.
    #[serde(default)]
    pub reports: Vec<ReportRef>,
    /// Absolute path of the DICOMDIR this study was loaded from (read-only).
    pub source_dicomdir: PathBuf,
    /// Optional disc/media label if the source looked like a burned disc.
    pub disc_label: Option<String>,
}

impl Study {
    pub fn series_count(&self) -> usize {
        self.series.len()
    }

    pub fn image_count(&self) -> usize {
        self.series.iter().map(|s| s.image_count()).sum()
    }

    /// Distinct modality labels present, in a stable order (CT, MR, XR).
    pub fn modalities(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for m in [Modality::Ct, Modality::Mr, Modality::Xr] {
            if self.series.iter().any(|s| s.modality == m) {
                out.push(m.label());
            }
        }
        out
    }

    pub fn find_series(&self, series_id: &str) -> Option<&Series> {
        self.series.iter().find(|s| s.id == series_id)
    }

    pub fn find_report(&self, report_id: &str) -> Option<&ReportRef> {
        self.reports.iter().find(|r| r.id == report_id)
    }
}

/// FNV-1a 64-bit hash, rendered as a short id with the given prefix. Stable
/// across runs and platforms, and reveals nothing about the input UID.
pub fn short_id(prefix: &str, input: &str) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for b in input.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(PRIME);
    }
    format!("{prefix}-{:08x}", (h ^ (h >> 32)) as u32)
}

/// Normalize a DICOM DA value (`YYYYMMDD`, possibly with stray separators) to
/// `YYYY-MM-DD`. Returns `None` for empty/unparseable input.
pub fn normalize_da(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 8 {
        return None;
    }
    let (y, m, d) = (&digits[0..4], &digits[4..6], &digits[6..8]);
    if y == "0000" || m == "00" || d == "00" {
        return None;
    }
    Some(format!("{y}-{m}-{d}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modality_mapping_groups_xray_family() {
        assert_eq!(Modality::from_dicom_code("ct"), Some(Modality::Ct));
        assert_eq!(Modality::from_dicom_code("MR"), Some(Modality::Mr));
        for x in ["CR", "DX", "XA", "RF", "XR"] {
            assert_eq!(Modality::from_dicom_code(x), Some(Modality::Xr), "{x}");
        }
        assert_eq!(Modality::from_dicom_code("US"), None);
        assert_eq!(Modality::from_dicom_code("PT"), None);
    }

    #[test]
    fn modality_from_sop_class_uid() {
        assert_eq!(Modality::from_sop_class_uid("1.2.840.10008.5.1.4.1.1.2"), Some(Modality::Ct));
        assert_eq!(Modality::from_sop_class_uid("1.2.840.10008.5.1.4.1.1.4"), Some(Modality::Mr));
        assert_eq!(Modality::from_sop_class_uid("1.2.840.10008.5.1.4.1.1.1.1"), Some(Modality::Xr));
        assert_eq!(Modality::from_sop_class_uid("1.2.840.10008.5.1.4.1.1.12.1"), Some(Modality::Xr));
        // Ultrasound / unrelated → not allowed.
        assert_eq!(Modality::from_sop_class_uid("1.2.840.10008.5.1.4.1.1.6.1"), None);
        assert_eq!(Modality::from_sop_class_uid(""), None);
    }

    #[test]
    fn short_id_is_stable_and_prefixed() {
        let a = short_id("S", "1.2.840.113619.2.55.3");
        assert!(a.starts_with("S-"));
        assert_eq!(a, short_id("S", "1.2.840.113619.2.55.3"));
        assert_ne!(a, short_id("S", "1.2.840.113619.2.55.4"));
    }

    #[test]
    fn normalize_da_handles_common_forms() {
        assert_eq!(normalize_da("20240115").as_deref(), Some("2024-01-15"));
        assert_eq!(normalize_da("2024.01.15").as_deref(), Some("2024-01-15"));
        assert_eq!(normalize_da("").as_deref(), None);
        assert_eq!(normalize_da("00000000").as_deref(), None);
    }
}
