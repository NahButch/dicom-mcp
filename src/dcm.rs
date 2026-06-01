//! Small, defensive accessors over `dicom` in-memory objects.
//!
//! DICOM string values are routinely padded with a trailing space or NUL and
//! numeric strings can carry surrounding whitespace; these helpers normalize
//! that away. Everything is `Option`-returning — absent or unconvertible
//! elements are simply `None`, never a hard error, because real-world exports
//! are full of missing optional attributes.

use std::io::Cursor;
use std::path::Path;

use dicom::core::Tag;
use dicom::object::{DefaultDicomObject, InMemDicomObject, OpenFileOptions, open_file};

/// Open a DICOM file, tolerating a missing File Meta Information Group Length
/// (0002,0000). Some de-identified exports (notably RSNA / Kaggle CT) omit it;
/// pydicom reads them but dicom-rs's strict parser rejects the whole meta group.
/// We try a normal open first, then fall back to splicing the group-length
/// element in and re-reading. `until`, when set, stops parsing at that tag
/// (e.g. Pixel Data) for a fast header-only read.
pub fn open_lenient(path: &Path, until: Option<Tag>) -> Result<DefaultDicomObject, String> {
    // The parser handles untrusted binary input; a malformed/hostile file can
    // make it (or its dependencies) panic. Contain that here so it becomes a
    // clean error rather than unwinding into — or, under abort, killing — the
    // caller. Requires the unwinding panic strategy (see Cargo.toml).
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open_lenient_inner(path, until)
    }));
    match result {
        Ok(r) => r,
        Err(_) => Err(format!(
            "DICOM parser panicked on {} (file is malformed or unsupported)",
            path.display()
        )),
    }
}

fn open_lenient_inner(path: &Path, until: Option<Tag>) -> Result<DefaultDicomObject, String> {
    let strict = match until {
        Some(t) => OpenFileOptions::new().read_until(t).open_file(path),
        None => open_file(path),
    };
    match strict {
        Ok(o) => Ok(o),
        Err(e) => repair_open(path, until).ok_or_else(|| e.to_string()),
    }
}

/// VRs whose explicit-VR-LE header carries a 4-byte length (2 reserved bytes
/// after the VR), as opposed to the usual 2-byte length.
const LONG_FORM_VRS: [&[u8; 2]; 11] = [
    b"OB", b"OW", b"OF", b"OD", b"OL", b"OV", b"SQ", b"UC", b"UR", b"UT", b"UN",
];

/// Read the file, compute the File Meta group's true length by walking its
/// explicit-VR-LE elements, splice a synthesized (0002,0000) element in right
/// after `DICM`, and re-open from the corrected bytes. Returns `None` if the
/// file isn't repairable this way (already has a group length, not DICOM, or
/// the meta group is itself malformed).
fn repair_open(path: &Path, until: Option<Tag>) -> Option<DefaultDicomObject> {
    let bytes = std::fs::read(path).ok()?;
    let spliced = splice_meta_group_length(&bytes)?;
    let cur = Cursor::new(spliced);
    match until {
        Some(t) => OpenFileOptions::new().read_until(t).from_reader(cur).ok(),
        None => OpenFileOptions::new().from_reader(cur).ok(),
    }
}

/// Build a copy of `bytes` with a `(0002,0000)` File Meta Information Group
/// Length element inserted after the `DICM` magic. `None` if the file already
/// has one, isn't DICOM, or the meta group can't be walked.
fn splice_meta_group_length(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 132 || &bytes[128..132] != b"DICM" {
        return None;
    }
    // If the first meta element already is (0002,0000), this isn't the problem.
    if bytes.len() >= 136 && bytes[132..134] == [0x02, 0x00] && bytes[134..136] == [0x00, 0x00] {
        return None;
    }
    let mut i = 132usize;
    loop {
        if i + 8 > bytes.len() {
            return None;
        }
        let group = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        if group != 0x0002 {
            break; // start of the main data set
        }
        let vr = &bytes[i + 4..i + 6];
        let (header, vlen) = if LONG_FORM_VRS.iter().any(|v| *v == vr) {
            if i + 12 > bytes.len() {
                return None;
            }
            let l = u32::from_le_bytes([bytes[i + 8], bytes[i + 9], bytes[i + 10], bytes[i + 11]]);
            (12usize, l as usize)
        } else {
            let l = u16::from_le_bytes([bytes[i + 6], bytes[i + 7]]);
            (8usize, l as usize)
        };
        i = i.checked_add(header)?.checked_add(vlen)?;
        if i > bytes.len() {
            return None;
        }
    }
    let group_length = (i - 132) as u32;
    if group_length == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + 12);
    out.extend_from_slice(&bytes[0..132]);
    // (0002,0000) UL, length 4, value = group_length (explicit VR LE).
    out.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, b'U', b'L', 0x04, 0x00]);
    out.extend_from_slice(&group_length.to_le_bytes());
    out.extend_from_slice(&bytes[132..]);
    Some(out)
}

/// Read a single string value for `tag`, trimmed of DICOM padding. `None` if
/// the element is absent or not string-convertible.
pub fn str_of(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let e = obj.get(tag)?;
    let raw = e.value().to_str().ok()?;
    let trimmed = raw.trim_matches(|c: char| c == ' ' || c == '\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Read a single integer value for `tag`.
pub fn int_of(obj: &InMemDicomObject, tag: Tag) -> Option<i64> {
    let e = obj.get(tag)?;
    e.value().to_int::<i64>().ok()
}

/// Read the first floating-point value for `tag` (handles DS/FL/FD).
pub fn float_of(obj: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let e = obj.get(tag)?;
    // DS values are strings; FL/FD are numeric. Try numeric first, then parse.
    if let Ok(v) = e.value().to_float64() {
        return Some(v);
    }
    str_of(obj, tag).and_then(|s| s.split('\\').next()?.trim().parse::<f64>().ok())
}

/// Read a multi-valued string element as a vector of components, each trimmed.
/// DICOM multiplicity is encoded with `\` separators.
pub fn multi_str_of(obj: &InMemDicomObject, tag: Tag) -> Option<Vec<String>> {
    let e = obj.get(tag)?;
    let v = e.value().to_multi_str().ok()?;
    let parts: Vec<String> = v
        .iter()
        .map(|s| s.trim_matches(|c: char| c == ' ' || c == '\0').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() { None } else { Some(parts) }
}

/// Read a multi-valued numeric element (e.g. PixelSpacing `row\col`) as floats.
pub fn multi_float_of(obj: &InMemDicomObject, tag: Tag) -> Option<Vec<f64>> {
    let parts = multi_str_of(obj, tag)?;
    let nums: Vec<f64> = parts.iter().filter_map(|s| s.trim().parse::<f64>().ok()).collect();
    if nums.is_empty() { None } else { Some(nums) }
}
