//! Small, defensive accessors over `dicom` in-memory objects.
//!
//! DICOM string values are routinely padded with a trailing space or NUL and
//! numeric strings can carry surrounding whitespace; these helpers normalize
//! that away. Everything is `Option`-returning — absent or unconvertible
//! elements are simply `None`, never a hard error, because real-world exports
//! are full of missing optional attributes.

use dicom::core::Tag;
use dicom::object::InMemDicomObject;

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
