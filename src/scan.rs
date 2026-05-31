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
use std::path::{Path, PathBuf};

use dicom::dictionary_std::tags;
use dicom::object::open_file;

use crate::dcm::{int_of, multi_str_of, str_of};
use crate::error::{Error, Result};
use crate::study::{
    ImageRef, Modality, ReportKind, ReportRef, Series, Study, normalize_da, short_id,
};

/// Hard cap on how many directories we'll descend into, so a user who pastes
/// `C:\` doesn't hang the server. Generous for any real disc/export tree.
const MAX_DIRS: usize = 50_000;

/// Outcome of a scan: how much was traversed and what was found.
pub struct ScanReport {
    pub scanned_dirs: usize,
    pub dicomdirs: Vec<PathBuf>,
    pub studies: Vec<Study>,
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
    if dicomdirs.is_empty() {
        return Err(Error::NoDicomdir {
            path: root.to_path_buf(),
            scanned: scanned_dirs,
        });
    }

    // Merge studies across all DICOMDIRs, keyed by StudyInstanceUID so the same
    // study referenced from two indexes (or a disc + its copy) coalesces.
    let mut by_uid: BTreeMap<String, Study> = BTreeMap::new();
    for dd in &dicomdirs {
        match parse_dicomdir(dd) {
            Ok(studies) => {
                for s in studies {
                    merge_study(&mut by_uid, s);
                }
            }
            Err(e) => {
                // One bad index shouldn't sink the others; log and continue.
                tracing::warn!(error = %e, "skipping unreadable DICOMDIR");
            }
        }
    }

    if by_uid.is_empty() {
        return Err(Error::NoDicomdir {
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

/// Parse one DICOMDIR into its (CT/MR/XR-only) studies.
fn parse_dicomdir(path: &Path) -> Result<Vec<Study>> {
    let obj = open_file(path).map_err(|e| Error::DicomdirRead {
        path: path.to_path_buf(),
        reason: e.to_string(),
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
                    continue; // not CT/MR/XR — drop the whole series
                };
                let uid = str_of(item, tags::SERIES_INSTANCE_UID).unwrap_or_default();
                let series = Series {
                    id: short_id("SE", &uid),
                    uid,
                    modality,
                    modality_code: modality_code.to_ascii_uppercase(),
                    number: int_of(item, tags::SERIES_NUMBER),
                    description: str_of(item, tags::SERIES_DESCRIPTION).unwrap_or_default(),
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
                let Some(p) = resolve_file_id(base, item) else { continue };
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
}
