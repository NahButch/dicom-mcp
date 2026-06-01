//! Recursive DICOMDIR discovery and parsing.
//!
//! Given a folder the user pasted, we walk it and every subfolder looking for
//! DICOMDIR index files (a file literally named `DICOMDIR`, no extension — the
//! standard for DICOM discs and exports). Every DICOMDIR found (including one at
//! a disc root) is parsed. We reconstruct the PATIENT → STUDY → SERIES → IMAGE
//! hierarchy from the flat, depth-first Directory Record Sequence, keeping only
//! CT / MR / XR series, and resolve each IMAGE record's Referenced File ID to an
//! absolute path under the DICOMDIR's own directory.
//!
//! All file access here is strictly read-only.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use dicom::dictionary_std::tags;

use crate::dcm::{int_of, multi_str_of, str_of};
use crate::error::{Error, Result};
use crate::study::{
    ImageRef, Modality, ReportKind, ReportRef, Series, Study, normalize_da, short_id,
};

/// Hard cap on how many directories we'll descend into, so a user who pastes
/// `C:\` doesn't hang the server. Generous for any real disc/export tree.
const MAX_DIRS: usize = 50_000;

/// Hard cap on how many loose DICOM files we'll open-and-index when there is no
/// DICOMDIR. Generous for any real export (a long CT series is a few thousand),
/// but bounds the work if a huge unrelated tree is pasted.
const MAX_LOOSE_FILES: usize = 200_000;

/// How the studies in a [`ScanReport`] were discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// Loaded from one or more DICOMDIR index files.
    Dicomdir,
    /// No usable DICOMDIR — reconstructed by reading loose DICOM file headers.
    Loose,
}

/// Outcome of a scan: how much was traversed and what was found.
pub struct ScanReport {
    pub scanned_dirs: usize,
    pub dicomdirs: Vec<PathBuf>,
    pub studies: Vec<Study>,
    /// How the studies were discovered (DICOMDIR index vs. loose-file walk).
    pub mode: ScanMode,
    /// In `Loose` mode, how many candidate DICOM files were opened and indexed.
    pub indexed_files: usize,
    /// What the scan deliberately left out or couldn't use — so an empty or
    /// partial result is diagnosable instead of looking like "nothing here".
    pub skipped: ScanStats,
}

/// Tallies of records the scan excluded or couldn't resolve. These are raw
/// directory-record counts across every DICOMDIR found (a disc copied twice can
/// double-count); they exist to explain a thin result, not as exact inventory.
#[derive(Default)]
pub struct ScanStats {
    /// DICOMDIR index files that failed to parse and were skipped.
    pub unreadable_dicomdirs: usize,
    /// SERIES records dropped because their modality isn't CT/MR/XR, keyed by
    /// the raw modality code (e.g. "US", "PT", "(unspecified)").
    pub excluded_series_by_modality: BTreeMap<String, usize>,
    /// IMAGE records with no usable Referenced File ID.
    pub unresolved_image_records: usize,
    /// Referenced image files that resolved to a path not present on disk
    /// (typically a partially-copied disc/export).
    pub missing_referenced_files: usize,
    /// Loose-mode only: candidate DICOM files that couldn't be opened/parsed
    /// (truncated, no File Meta, or not actually DICOM despite the signature).
    pub unreadable_files: usize,
}

impl ScanStats {
    /// True when nothing was excluded or unresolved — a perfectly clean scan.
    pub fn is_clean(&self) -> bool {
        self.unreadable_dicomdirs == 0
            && self.excluded_series_by_modality.is_empty()
            && self.unresolved_image_records == 0
            && self.missing_referenced_files == 0
            && self.unreadable_files == 0
    }
}

/// Is this filename a DICOMDIR index? Matches `DICOMDIR` and `DICOMDIR.`
/// (a trailing dot some burners add), case-insensitively, with no real
/// extension.
fn is_dicomdir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("DICOMDIR") || name.eq_ignore_ascii_case("DICOMDIR.")
}

/// Walk `root` and all subdirectories, collecting DICOMDIR paths and counting
/// directories visited. Symlinks are not followed (avoids cycles); unreadable
/// directories are skipped silently — a permission hiccup on one branch
/// shouldn't abort the whole scan.
fn find_dicomdirs(root: &Path) -> (usize, Vec<PathBuf>) {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut scanned = 0usize;

    while let Some(dir) = stack.pop() {
        if scanned >= MAX_DIRS {
            break;
        }
        scanned += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if is_dicomdir_name(name) {
                        found.push(path);
                    }
                }
            }
        }
    }
    found.sort();
    (scanned, found)
}

/// Is `path` worth opening as a DICOM instance? True if it has a DICOM-ish
/// extension, or carries the standard `DICM` signature at byte offset 128.
/// Reading 132 bytes is far cheaper than attempting a full parse on every file
/// in a tree, and the signature check catches the very common extensionless
/// DICOM instances (e.g. `IM000001`, `I10`).
fn is_dicom_candidate(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        let e = ext.to_ascii_lowercase();
        if e == "dcm" || e == "dicom" {
            return true;
        }
    }
    // Skip a DICOMDIR index itself (handled separately) and check the magic.
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        if is_dicomdir_name(name) {
            return false;
        }
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 132];
    match f.read_exact(&mut buf) {
        Ok(()) => &buf[128..132] == b"DICM",
        Err(_) => false, // shorter than 132 bytes — not a standard DICOM file
    }
}

/// Walk `root` for candidate DICOM files (used only when no DICOMDIR exists).
/// Same traversal rules as [`find_dicomdirs`]: bounded, no symlink following,
/// unreadable branches skipped. Capped at [`MAX_LOOSE_FILES`].
fn find_dicom_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut scanned = 0usize;

    while let Some(dir) = stack.pop() {
        if scanned >= MAX_DIRS || found.len() >= MAX_LOOSE_FILES {
            break;
        }
        scanned += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() && is_dicom_candidate(&path) {
                found.push(path);
                if found.len() >= MAX_LOOSE_FILES {
                    break;
                }
            }
        }
    }
    found.sort();
    found
}

/// Classify an instance as a report (and which kind) from its SOP Class UID,
/// falling back to its Modality code. Returns `None` for ordinary images.
///
/// SR family is `1.2.840.10008.5.1.4.1.1.88.*` (`.59` = Key Object Selection);
/// encapsulated documents are `1.2.840.10008.5.1.4.1.1.104.*` (`.1` = PDF).
fn classify_report(sop_class: &str, modality: &str) -> Option<ReportKind> {
    let sc = sop_class.trim();
    if sc == "1.2.840.10008.5.1.4.1.1.88.59" {
        return Some(ReportKind::KeyObjectSelection);
    }
    if sc.starts_with("1.2.840.10008.5.1.4.1.1.88.") {
        return Some(ReportKind::StructuredReport);
    }
    if sc.starts_with("1.2.840.10008.5.1.4.1.1.104.") {
        return Some(ReportKind::EncapsulatedPdf);
    }
    match modality.trim().to_ascii_uppercase().as_str() {
        "SR" => Some(ReportKind::StructuredReport),
        "KO" => Some(ReportKind::KeyObjectSelection),
        "DOC" => Some(ReportKind::EncapsulatedPdf),
        _ => None,
    }
}

/// Last-resort modality inference for a file stripped of BOTH Modality and SOP
/// Class UID (e.g. RSNA / Kaggle CT). We only ever infer **CT**, from a
/// signature that is essentially diagnostic of it: 16-bit MONOCHROME2 pixels
/// that are EITHER signed (signed grayscale is characteristic of CT — MR/XR
/// store unsigned) OR carry a Hounsfield-unit rescale (a clearly negative
/// intercept, e.g. −1024, present in CT whether the pixels are signed or
/// unsigned). MR/XR can't be reliably told apart from pixels, so they're left
/// excluded rather than guessed.
fn looks_like_ct(obj: &dicom::object::InMemDicomObject) -> bool {
    let bits16 = int_of(obj, tags::BITS_ALLOCATED) == Some(16);
    let mono2 = str_of(obj, tags::PHOTOMETRIC_INTERPRETATION)
        .map(|p| p.eq_ignore_ascii_case("MONOCHROME2"))
        .unwrap_or(false);
    if !(bits16 && mono2) {
        return false;
    }
    let signed = int_of(obj, tags::PIXEL_REPRESENTATION) == Some(1);
    let hu_offset = crate::dcm::float_of(obj, tags::RESCALE_INTERCEPT)
        .map(|v| v <= -200.0)
        .unwrap_or(false);
    signed || hu_offset
}

/// Resolve a loose image's modality, returning `(modality, inferred)`.
/// Precedence: the Modality code, then the SOP Class UID (for de-identified
/// files missing Modality), then — only when both are absent — the guarded CT
/// pixel heuristic. `None` means "exclude" (a real non-CT/MR/XR modality, or
/// unidentifiable).
fn resolve_loose_modality(
    obj: &dicom::object::InMemDicomObject,
    modality_code: &str,
    sop_class: &str,
) -> Option<(Modality, bool)> {
    if let Some(m) = Modality::from_dicom_code(modality_code) {
        return Some((m, false));
    }
    // A present-but-unrecognized modality (e.g. "US") is a deliberate exclude.
    if !modality_code.trim().is_empty() {
        return None;
    }
    if let Some(m) = Modality::from_sop_class_uid(sop_class) {
        return Some((m, false));
    }
    if sop_class.trim().is_empty() && looks_like_ct(obj) {
        return Some((Modality::Ct, true));
    }
    None
}

/// Reconstruct studies from loose DICOM files by reading each file's header
/// (stopping at Pixel Data — fast, no decode). Images are grouped
/// STUDY → SERIES by their Instance UIDs; CT/MR/XR series are kept and SR/DOC
/// instances are attached as reports, mirroring the DICOMDIR path. Files that
/// can't be opened, or carry no Study UID to group by, are tallied in `stats`.
fn scan_loose(root: &Path, files: &[PathBuf], stats: &mut ScanStats) -> Vec<Study> {
    let mut by_uid: BTreeMap<String, Study> = BTreeMap::new();

    for path in files {
        let Ok(obj) = crate::dcm::open_lenient(path, Some(tags::PIXEL_DATA)) else {
            stats.unreadable_files += 1;
            continue;
        };

        let study_uid = str_of(&obj, tags::STUDY_INSTANCE_UID).unwrap_or_default();
        if study_uid.is_empty() {
            // No Study UID to group by — can't place it in the hierarchy.
            stats.unreadable_files += 1;
            continue;
        }
        let modality_code = str_of(&obj, tags::MODALITY).unwrap_or_default();
        let sop_class = str_of(&obj, tags::SOP_CLASS_UID).unwrap_or_default();

        let study = by_uid.entry(study_uid.clone()).or_insert_with(|| Study {
            id: short_id("S", &study_uid),
            uid: study_uid.clone(),
            description: str_of(&obj, tags::STUDY_DESCRIPTION).unwrap_or_default(),
            date: str_of(&obj, tags::STUDY_DATE).and_then(|d| normalize_da(&d)),
            series: Vec::new(),
            reports: Vec::new(),
            source_dicomdir: root.to_path_buf(),
            disc_label: None,
        });
        // Backfill study description/date from any instance that carries them.
        if study.description.is_empty() {
            if let Some(d) = str_of(&obj, tags::STUDY_DESCRIPTION) {
                study.description = d;
            }
        }
        if study.date.is_none() {
            study.date = str_of(&obj, tags::STUDY_DATE).and_then(|d| normalize_da(&d));
        }

        // Report-bearing instance (SR / encapsulated PDF / KO) → attach to study.
        if let Some(kind) = classify_report(&sop_class, &modality_code) {
            let sop_uid = str_of(&obj, tags::SOP_INSTANCE_UID).unwrap_or_default();
            let id = short_id("R", &format!("{}|{}", path.display(), sop_uid));
            if !study.reports.iter().any(|r| r.id == id) {
                let title = str_of(&obj, tags::DOCUMENT_TITLE)
                    .or_else(|| str_of(&obj, tags::SERIES_DESCRIPTION))
                    .or_else(|| str_of(&obj, tags::STUDY_DESCRIPTION))
                    .unwrap_or_else(|| kind.label().to_string());
                let date = str_of(&obj, tags::CONTENT_DATE)
                    .or_else(|| str_of(&obj, tags::STUDY_DATE))
                    .and_then(|d| normalize_da(&d));
                study.reports.push(ReportRef {
                    id,
                    kind,
                    path: path.clone(),
                    sop_class_uid: sop_class.clone(),
                    title,
                    date,
                });
            }
            continue;
        }

        // Ordinary image: keep only CT/MR/XR, tallying anything excluded.
        // Modality comes from the Modality code, the SOP Class UID (for files
        // with Modality stripped), or — when both are gone — a guarded CT pixel
        // heuristic.
        let Some((modality, inferred)) = resolve_loose_modality(&obj, &modality_code, &sop_class)
        else {
            let key = {
                let c = modality_code.trim().to_ascii_uppercase();
                if c.is_empty() { "(unspecified)".to_string() } else { c }
            };
            *stats.excluded_series_by_modality.entry(key).or_insert(0) += 1;
            continue;
        };

        let series_uid = str_of(&obj, tags::SERIES_INSTANCE_UID).unwrap_or_default();
        let sei = match study.series.iter().position(|s| s.uid == series_uid) {
            Some(i) => i,
            None => {
                let code = if modality_code.trim().is_empty() {
                    modality.label().to_string()
                } else {
                    modality_code.to_ascii_uppercase()
                };
                study.series.push(Series {
                    id: short_id("SE", &series_uid),
                    uid: series_uid.clone(),
                    modality,
                    modality_code: code,
                    number: int_of(&obj, tags::SERIES_NUMBER),
                    description: str_of(&obj, tags::SERIES_DESCRIPTION).unwrap_or_default(),
                    modality_inferred: inferred,
                    images: Vec::new(),
                });
                study.series.len() - 1
            }
        };
        let sop = str_of(&obj, tags::SOP_INSTANCE_UID).unwrap_or_default();
        // Guard against the same file being walked twice (e.g. a disc + copy).
        if study.series[sei].images.iter().any(|i| i.path == *path) {
            continue;
        }
        study.series[sei].images.push(ImageRef {
            index: 0, // assigned in finalize_study
            path: path.clone(),
            sop_uid: sop,
            instance_number: int_of(&obj, tags::INSTANCE_NUMBER),
        });
    }

    by_uid.into_values().collect()
}

/// Public entry point: scan `root` for DICOMDIRs and build the study list.
pub fn scan(root: &Path) -> Result<ScanReport> {
    if !root.exists() {
        return Err(Error::PathMissing { path: root.to_path_buf() });
    }
    if !root.is_dir() {
        return Err(Error::PathInvalid {
            path: root.to_path_buf(),
            reason: "expected a folder (the directory that contains a DICOMDIR), not a file".into(),
        });
    }

    let (scanned_dirs, dicomdirs) = find_dicomdirs(root);

    // Merge studies across all DICOMDIRs, keyed by StudyInstanceUID so the same
    // study referenced from two indexes (or a disc + its copy) coalesces.
    let mut by_uid: BTreeMap<String, Study> = BTreeMap::new();
    let mut stats = ScanStats::default();
    for dd in &dicomdirs {
        match parse_dicomdir(dd, &mut stats) {
            Ok(studies) => {
                for s in studies {
                    merge_study(&mut by_uid, s);
                }
            }
            Err(e) => {
                // One bad index shouldn't sink the others; log and continue.
                stats.unreadable_dicomdirs += 1;
                tracing::warn!(error = %e, "skipping unreadable DICOMDIR");
            }
        }
    }

    // Loose-file fallback: no DICOMDIR was found (or none parsed into studies),
    // which is the norm for portal exports, TCIA downloads, and research sets.
    // Walk for DICOM files and reconstruct the hierarchy from their headers.
    let mut mode = ScanMode::Dicomdir;
    let mut indexed_files = 0usize;
    if by_uid.is_empty() {
        mode = ScanMode::Loose;
        let files = find_dicom_files(root);
        indexed_files = files.len();
        for s in scan_loose(root, &files, &mut stats) {
            merge_study(&mut by_uid, s);
        }
    }

    if by_uid.is_empty() {
        return Err(Error::NoDicomData {
            path: root.to_path_buf(),
            scanned: scanned_dirs,
        });
    }

    let mut studies: Vec<Study> = by_uid.into_values().collect();
    for s in &mut studies {
        finalize_study(s);
    }
    // After finalizing, drop any study left with no imaging and no reports.
    studies.retain(|s| !s.series.is_empty() || !s.reports.is_empty());

    Ok(ScanReport {
        scanned_dirs,
        dicomdirs,
        studies,
        mode,
        indexed_files,
        skipped: stats,
    })
}

/// Merge a freshly parsed study into the accumulator, unioning series (by UID)
/// and images (by SOP UID) so re-scans and overlapping indexes don't duplicate.
fn merge_study(acc: &mut BTreeMap<String, Study>, incoming: Study) {
    match acc.get_mut(&incoming.uid) {
        None => {
            acc.insert(incoming.uid.clone(), incoming);
        }
        Some(existing) => {
            for s in incoming.series {
                match existing.series.iter_mut().find(|e| e.uid == s.uid) {
                    None => existing.series.push(s),
                    Some(es) => {
                        for img in s.images {
                            if !es.images.iter().any(|i| i.sop_uid == img.sop_uid && !img.sop_uid.is_empty())
                                && !es.images.iter().any(|i| i.path == img.path)
                            {
                                es.images.push(img);
                            }
                        }
                    }
                }
            }
            // Union reports by id (path+SOP), so re-scans don't duplicate.
            for r in incoming.reports {
                if !existing.reports.iter().any(|e| e.id == r.id) {
                    existing.reports.push(r);
                }
            }
        }
    }
}

/// Parse one DICOMDIR into its (CT/MR/XR-only) studies, tallying what it
/// excludes or can't resolve into `stats`.
fn parse_dicomdir(path: &Path, stats: &mut ScanStats) -> Result<Vec<Study>> {
    let obj = crate::dcm::open_lenient(path, None).map_err(|reason| Error::DicomdirRead {
        path: path.to_path_buf(),
        reason,
    })?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let disc_label = base
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());

    let seq = obj.get(tags::DIRECTORY_RECORD_SEQUENCE).ok_or_else(|| Error::DicomdirRead {
        path: path.to_path_buf(),
        reason: "no Directory Record Sequence (0004,1220) — not a usable DICOMDIR".into(),
    })?;
    let Some(items) = seq.value().items() else {
        return Err(Error::DicomdirRead {
            path: path.to_path_buf(),
            reason: "Directory Record Sequence is empty".into(),
        });
    };

    let mut studies: Vec<Study> = Vec::new();
    let mut cur_study: Option<usize> = None;
    let mut cur_series: Option<usize> = None; // index into studies[cur_study].series
    let mut series_allowed = false;

    for item in items {
        let rtype = str_of(item, tags::DIRECTORY_RECORD_TYPE)
            .unwrap_or_default()
            .to_ascii_uppercase();
        match rtype.as_str() {
            "STUDY" => {
                let uid = str_of(item, tags::STUDY_INSTANCE_UID).unwrap_or_default();
                if uid.is_empty() {
                    cur_study = None;
                    cur_series = None;
                    series_allowed = false;
                    continue;
                }
                let study = Study {
                    id: short_id("S", &uid),
                    uid: uid.clone(),
                    description: str_of(item, tags::STUDY_DESCRIPTION).unwrap_or_default(),
                    date: str_of(item, tags::STUDY_DATE).and_then(|d| normalize_da(&d)),
                    series: Vec::new(),
                    reports: Vec::new(),
                    source_dicomdir: path.to_path_buf(),
                    disc_label: disc_label.clone(),
                };
                studies.push(study);
                cur_study = Some(studies.len() - 1);
                cur_series = None;
                series_allowed = false;
            }
            "SERIES" => {
                cur_series = None;
                series_allowed = false;
                let Some(si) = cur_study else { continue };
                let modality_code = str_of(item, tags::MODALITY).unwrap_or_default();
                let Some(modality) = Modality::from_dicom_code(&modality_code) else {
                    // Not CT/MR/XR — drop the whole series, but record why.
                    let key = {
                        let c = modality_code.trim().to_ascii_uppercase();
                        if c.is_empty() { "(unspecified)".to_string() } else { c }
                    };
                    *stats.excluded_series_by_modality.entry(key).or_insert(0) += 1;
                    continue;
                };
                let uid = str_of(item, tags::SERIES_INSTANCE_UID).unwrap_or_default();
                let series = Series {
                    id: short_id("SE", &uid),
                    uid,
                    modality,
                    modality_code: modality_code.to_ascii_uppercase(),
                    number: int_of(item, tags::SERIES_NUMBER),
                    description: str_of(item, tags::SERIES_DESCRIPTION).unwrap_or_default(),
                    modality_inferred: false,
                    images: Vec::new(),
                };
                studies[si].series.push(series);
                cur_series = Some(studies[si].series.len() - 1);
                series_allowed = true;
            }
            "IMAGE" => {
                if !series_allowed {
                    continue;
                }
                let (Some(si), Some(sei)) = (cur_study, cur_series) else { continue };
                let Some(p) = resolve_file_id(base, item) else {
                    stats.unresolved_image_records += 1;
                    continue;
                };
                if !p.exists() {
                    // Keep the reference (decode-time errors are clearer), but
                    // flag it so a partially-copied disc is diagnosable.
                    stats.missing_referenced_files += 1;
                }
                let sop = str_of(item, tags::REFERENCED_SOP_INSTANCE_UID_IN_FILE)
                    .or_else(|| str_of(item, tags::SOP_INSTANCE_UID))
                    .unwrap_or_default();
                studies[si].series[sei].images.push(ImageRef {
                    index: 0, // assigned in finalize_study
                    path: p,
                    sop_uid: sop,
                    instance_number: int_of(item, tags::INSTANCE_NUMBER),
                });
            }
            // Report-bearing records live under SR / DOC series (which the
            // modality filter drops), so capture them at the study level
            // regardless of the current series.
            "SR DOCUMENT" | "ENCAP DOC" | "KEY OBJECT DOC" | "KEY OBJECT SELECTION DOCUMENT" => {
                let Some(si) = cur_study else { continue };
                let Some(p) = resolve_file_id(base, item) else { continue };
                let sop_class = str_of(item, tags::REFERENCED_SOP_CLASS_UID_IN_FILE)
                    .unwrap_or_default();
                let kind = match rtype.as_str() {
                    "ENCAP DOC" => ReportKind::EncapsulatedPdf,
                    "SR DOCUMENT" => ReportKind::StructuredReport,
                    "KEY OBJECT DOC" | "KEY OBJECT SELECTION DOCUMENT" => {
                        ReportKind::KeyObjectSelection
                    }
                    _ => ReportKind::Other,
                };
                let sop_uid = str_of(item, tags::REFERENCED_SOP_INSTANCE_UID_IN_FILE)
                    .or_else(|| str_of(item, tags::SOP_INSTANCE_UID))
                    .unwrap_or_default();
                let title = str_of(item, tags::DOCUMENT_TITLE)
                    .or_else(|| str_of(item, tags::SERIES_DESCRIPTION))
                    .unwrap_or_else(|| kind.label().to_string());
                let date = str_of(item, tags::CONTENT_DATE)
                    .or_else(|| str_of(item, tags::STUDY_DATE))
                    .and_then(|d| normalize_da(&d));
                studies[si].reports.push(ReportRef {
                    id: short_id("R", &format!("{}|{}", p.display(), sop_uid)),
                    kind,
                    path: p,
                    sop_class_uid: sop_class,
                    title,
                    date,
                });
            }
            _ => {} // PATIENT, PRIVATE, etc. — not tracked here
        }
    }

    // Drop studies that ended up with neither an allowed series nor a report.
    studies.retain(|s| !s.series.is_empty() || !s.reports.is_empty());
    Ok(studies)
}

/// Resolve a directory record's Referenced File ID (0004,1500) — a list of
/// path components relative to the DICOMDIR's directory — to an absolute path.
fn resolve_file_id(base: &Path, item: &dicom::object::InMemDicomObject) -> Option<PathBuf> {
    let components = multi_str_of(item, tags::REFERENCED_FILE_ID)?;
    let mut p = base.to_path_buf();
    for c in &components {
        p.push(c);
    }
    Some(p)
}

/// Order series and images deterministically and assign 1-based image indices.
fn finalize_study(study: &mut Study) {
    study.series.sort_by(|a, b| {
        a.number
            .unwrap_or(i64::MAX)
            .cmp(&b.number.unwrap_or(i64::MAX))
            .then_with(|| a.id.cmp(&b.id))
    });
    for series in &mut study.series {
        series.images.sort_by(|a, b| {
            a.instance_number
                .unwrap_or(i64::MAX)
                .cmp(&b.instance_number.unwrap_or(i64::MAX))
                .then_with(|| a.path.cmp(&b.path))
        });
        for (i, img) in series.images.iter_mut().enumerate() {
            img.index = i + 1;
        }
    }
    // A series with zero resolvable images is noise; drop it, then drop the
    // study if nothing survives.
    study.series.retain(|s| !s.images.is_empty());
    // Deterministic report order: newest first, then by id.
    study.reports.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.id.cmp(&b.id)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom::core::Tag;
    use dicom::object::InMemDicomObject;

    #[test]
    fn recognizes_dicomdir_names() {
        assert!(is_dicomdir_name("DICOMDIR"));
        assert!(is_dicomdir_name("dicomdir"));
        assert!(is_dicomdir_name("DicomDir."));
        assert!(!is_dicomdir_name("DICOMDIR.dcm"));
        assert!(!is_dicomdir_name("notdicomdir"));
    }

    #[test]
    fn missing_path_errors() {
        let r = scan(Path::new("/this/does/not/exist/anywhere-xyz"));
        assert!(matches!(r, Err(Error::PathMissing { .. })));
    }

    #[test]
    fn empty_dir_reports_no_dicom_data() {
        let dir = tempfile::tempdir().unwrap();
        let r = scan(dir.path());
        assert!(matches!(r, Err(Error::NoDicomData { .. })));
    }

    #[test]
    fn classify_report_by_sop_class_then_modality() {
        // SR family by SOP Class UID.
        assert_eq!(
            classify_report("1.2.840.10008.5.1.4.1.1.88.11", ""),
            Some(ReportKind::StructuredReport)
        );
        assert_eq!(
            classify_report("1.2.840.10008.5.1.4.1.1.88.59", ""),
            Some(ReportKind::KeyObjectSelection)
        );
        // Encapsulated PDF by SOP Class UID.
        assert_eq!(
            classify_report("1.2.840.10008.5.1.4.1.1.104.1", ""),
            Some(ReportKind::EncapsulatedPdf)
        );
        // Fallback to modality code when SOP Class is absent/unknown.
        assert_eq!(classify_report("", "SR"), Some(ReportKind::StructuredReport));
        assert_eq!(classify_report("", "DOC"), Some(ReportKind::EncapsulatedPdf));
        // An ordinary CT image is not a report.
        assert_eq!(
            classify_report("1.2.840.10008.5.1.4.1.1.2", "CT"),
            None
        );
    }

    fn synth(elems: Vec<(Tag, dicom::core::VR, dicom::core::PrimitiveValue)>) -> InMemDicomObject {
        use dicom::core::DataElement;
        InMemDicomObject::from_element_iter(
            elems.into_iter().map(|(t, vr, v)| DataElement::new(t, vr, v)),
        )
    }

    #[test]
    fn ct_heuristic_matches_real_de_id_signatures() {
        use dicom::core::{PrimitiveValue, VR};
        let ct = |signed: u16, intercept: &str| {
            synth(vec![
                (tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(16u16)),
                (tags::PIXEL_REPRESENTATION, VR::US, PrimitiveValue::from(signed)),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
                (tags::RESCALE_INTERCEPT, VR::DS, PrimitiveValue::from(intercept)),
            ])
        };
        // The three RSNA encodings seen in the wild:
        assert!(looks_like_ct(&ct(1, "-1024")), "signed + HU offset");
        assert!(looks_like_ct(&ct(0, "-1024")), "unsigned + HU offset");
        assert!(looks_like_ct(&ct(1, "0")), "signed grayscale (CT-characteristic)");
        // An unsigned 16-bit MONOCHROME2 with no HU offset is ambiguous (could
        // be MR/CR) — not inferred as CT.
        assert!(!looks_like_ct(&ct(0, "0")), "unsigned + no HU offset → not inferred");
        // 8-bit is never CT.
        let eight = synth(vec![
            (tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(8u16)),
            (tags::PIXEL_REPRESENTATION, VR::US, PrimitiveValue::from(1u16)),
            (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
        ]);
        assert!(!looks_like_ct(&eight));
    }

    #[test]
    fn loose_modality_precedence() {
        use dicom::core::{PrimitiveValue, VR};
        let ct_pixels = || {
            synth(vec![
                (tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(16u16)),
                (tags::PIXEL_REPRESENTATION, VR::US, PrimitiveValue::from(1u16)),
                (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
                (tags::RESCALE_INTERCEPT, VR::DS, PrimitiveValue::from("-1024")),
            ])
        };
        // Explicit Modality wins, not inferred.
        assert_eq!(resolve_loose_modality(&ct_pixels(), "MR", ""), Some((Modality::Mr, false)));
        // A present, non-allowed modality is excluded even with CT-like pixels.
        assert_eq!(resolve_loose_modality(&ct_pixels(), "US", ""), None);
        // No modality but SOP Class identifies it → not inferred.
        assert_eq!(
            resolve_loose_modality(&ct_pixels(), "", "1.2.840.10008.5.1.4.1.1.2"),
            Some((Modality::Ct, false))
        );
        // No modality, no SOP class, CT pixel signature → inferred CT.
        assert_eq!(resolve_loose_modality(&ct_pixels(), "", ""), Some((Modality::Ct, true)));
    }

    /// Manual integration check against a real loose-file tree (no DICOMDIR),
    /// e.g. the pydicom-data corpus. Set `DICOM_MCP_SCAN_DIR` to run it:
    ///   DICOM_MCP_SCAN_DIR=/path/to/pydicom-data cargo test loose_scan -- --nocapture
    /// No-op when the variable is unset, so CI stays hermetic.
    #[test]
    fn loose_scan_real_dir() {
        let Ok(dir) = std::env::var("DICOM_MCP_SCAN_DIR") else {
            return;
        };
        let report = scan(Path::new(&dir)).expect("scan should succeed");
        eprintln!(
            "mode={:?} scanned_dirs={} dicomdirs={} indexed_files={} studies={}",
            report.mode,
            report.scanned_dirs,
            report.dicomdirs.len(),
            report.indexed_files,
            report.studies.len()
        );
        for s in &report.studies {
            eprintln!(
                "  study {} '{}' {:?} — {} series, {} images, {} reports",
                s.id,
                s.description,
                s.modalities(),
                s.series_count(),
                s.image_count(),
                s.reports.len()
            );
        }
        eprintln!(
            "  skipped: excluded_by_modality={:?} unreadable_files={}",
            report.skipped.excluded_series_by_modality, report.skipped.unreadable_files
        );
        assert!(!report.studies.is_empty(), "expected to load some studies");
    }
}
