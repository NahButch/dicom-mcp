//! Anonymized, allow-listed image metadata extraction.
//!
//! This module reads ONLY the technical attributes dicom-mcp is permitted to
//! surface: image dimensions / stored size / pixel type, slice geometry,
//! acquisition date-time, scanner make/model, and the intensity-mapping
//! parameters (rescale + window) a clinician needs to interpret hypo/hyper
//! intensities. It deliberately never reads PatientName, PatientID, birth date,
//! accession number, institution, referring physician, or any UID — none of
//! those are even looked up here, so they cannot leak.
//!
//! The header is read with `read_until(PIXEL_DATA)`, so metadata extraction is
//! fast and works even on files whose pixel encoding we couldn't decode.

use std::path::Path;

use dicom::dictionary_std::tags;
use serde::Serialize;

use crate::dcm::{float_of, int_of, multi_float_of, str_of};
use crate::error::{Error, Result};

/// Technical, non-identifying image attributes. All fields optional — absent
/// attributes are simply omitted from the JSON.
#[derive(Debug, Default, Serialize)]
pub struct ImageMeta {
    // ---- dimensions / stored size / pixel type ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples_per_pixel: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits_allocated: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits_stored: Option<i64>,
    /// "signed" or "unsigned" — how stored pixel samples are interpreted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photometric_interpretation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number_of_frames: Option<i64>,
    /// Transfer syntax UID of the stored pixel data (e.g. uncompressed,
    /// RLE, JPEG, JPEG 2000). Useful for diagnosing decode support.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_syntax: Option<String>,
    /// Uncompressed stored pixel size in bytes (rows·cols·samples·bytes/sample·frames).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_pixel_bytes: Option<i64>,
    /// One-line human summary of dimensions + type, e.g.
    /// "512×512, 16-bit signed grayscale (MONOCHROME2), 1 frame".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,

    // ---- slice / acquisition geometry ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slice_thickness_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slice_location_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spacing_between_slices_mm: Option<f64>,
    /// Pixel spacing [row_mm, col_mm].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_spacing_mm: Option<Vec<f64>>,
    /// Z component of ImagePositionPatient — slice position along the stack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_position_z_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kvp: Option<f64>,

    // ---- acquisition date-time ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datetime: Option<String>,

    // ---- scanner make / model ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    // ---- intensity mapping (for clinical interpretation) ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rescale_slope: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rescale_intercept: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_center: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_width: Option<f64>,
}

/// Extract anonymized technical metadata from a referenced DICOM file.
pub fn extract(path: &Path) -> Result<ImageMeta> {
    let obj = crate::dcm::open_lenient(path, Some(tags::PIXEL_DATA)).map_err(|reason| {
        Error::ImageOpen {
            path: path.to_path_buf(),
            reason,
        }
    })?;

    let transfer_syntax = {
        let ts = obj.meta().transfer_syntax().trim_matches(|c: char| c == '\0' || c == ' ');
        if ts.is_empty() { None } else { Some(ts.to_string()) }
    };

    let rows = int_of(&obj, tags::ROWS);
    let columns = int_of(&obj, tags::COLUMNS);
    let samples_per_pixel = int_of(&obj, tags::SAMPLES_PER_PIXEL).or(Some(1));
    let bits_allocated = int_of(&obj, tags::BITS_ALLOCATED);
    let bits_stored = int_of(&obj, tags::BITS_STORED);
    let pixel_rep = int_of(&obj, tags::PIXEL_REPRESENTATION);
    let pixel_type = pixel_rep.map(|r| if r == 1 { "signed".to_string() } else { "unsigned".to_string() });
    let photometric = str_of(&obj, tags::PHOTOMETRIC_INTERPRETATION);
    let number_of_frames = int_of(&obj, tags::NUMBER_OF_FRAMES).or(Some(1));

    // Dimensions are attacker-controlled; use checked arithmetic so a malformed
    // header can't overflow (panic in debug, wrap in release) — fall back to no
    // reported size rather than a bogus/negative one.
    let stored_pixel_bytes = match (rows, columns, bits_allocated) {
        (Some(r), Some(c), Some(ba)) if r >= 0 && c >= 0 && ba >= 0 => {
            let spp = samples_per_pixel.unwrap_or(1).max(1);
            let frames = number_of_frames.unwrap_or(1).max(1);
            r.checked_mul(c)
                .and_then(|v| v.checked_mul(spp))
                .and_then(|v| v.checked_mul((ba + 7) / 8))
                .and_then(|v| v.checked_mul(frames))
        }
        _ => None,
    };

    let summary = build_summary(
        rows,
        columns,
        bits_stored.or(bits_allocated),
        pixel_type.as_deref(),
        samples_per_pixel,
        photometric.as_deref(),
        number_of_frames,
    );

    let datetime = build_datetime(&obj);

    let pixel_spacing_mm = multi_float_of(&obj, tags::PIXEL_SPACING);
    let image_position_z_mm = multi_float_of(&obj, tags::IMAGE_POSITION_PATIENT)
        .and_then(|v| v.get(2).copied());

    Ok(ImageMeta {
        rows,
        columns,
        samples_per_pixel,
        bits_allocated,
        bits_stored,
        pixel_type,
        photometric_interpretation: photometric,
        number_of_frames,
        transfer_syntax,
        stored_pixel_bytes,
        summary,
        slice_thickness_mm: float_of(&obj, tags::SLICE_THICKNESS),
        slice_location_mm: float_of(&obj, tags::SLICE_LOCATION),
        spacing_between_slices_mm: float_of(&obj, tags::SPACING_BETWEEN_SLICES),
        pixel_spacing_mm,
        image_position_z_mm,
        kvp: float_of(&obj, tags::KVP),
        datetime,
        manufacturer: str_of(&obj, tags::MANUFACTURER),
        model: str_of(&obj, tags::MANUFACTURER_MODEL_NAME),
        rescale_slope: float_of(&obj, tags::RESCALE_SLOPE),
        rescale_intercept: float_of(&obj, tags::RESCALE_INTERCEPT),
        window_center: float_of(&obj, tags::WINDOW_CENTER),
        window_width: float_of(&obj, tags::WINDOW_WIDTH),
    })
}

fn build_summary(
    rows: Option<i64>,
    cols: Option<i64>,
    bits: Option<i64>,
    pixel_type: Option<&str>,
    spp: Option<i64>,
    photometric: Option<&str>,
    frames: Option<i64>,
) -> Option<String> {
    let (r, c) = (rows?, cols?);
    let mut s = format!("{c}×{r}");
    if let Some(b) = bits {
        s.push_str(&format!(", {b}-bit"));
    }
    if let Some(t) = pixel_type {
        s.push(' ');
        s.push_str(t);
    }
    let channels = spp.unwrap_or(1);
    if channels > 1 {
        s.push_str(&format!(" {channels}-channel"));
    } else {
        s.push_str(" grayscale");
    }
    if let Some(p) = photometric {
        s.push_str(&format!(" ({p})"));
    }
    let f = frames.unwrap_or(1);
    s.push_str(&format!(", {f} frame{}", if f == 1 { "" } else { "s" }));
    Some(s)
}

/// Build a best-effort acquisition date-time from the available DA/TM/DT pairs,
/// preferring AcquisitionDateTime, then Acquisition date+time, then Content,
/// then Series.
fn build_datetime(obj: &dicom::object::InMemDicomObject) -> Option<String> {
    if let Some(dt) = str_of(obj, tags::ACQUISITION_DATE_TIME) {
        if let Some(fmt) = format_dt(&dt) {
            return Some(fmt);
        }
    }
    for (d_tag, t_tag) in [
        (tags::ACQUISITION_DATE, tags::ACQUISITION_TIME),
        (tags::CONTENT_DATE, tags::CONTENT_TIME),
        (tags::SERIES_DATE, tags::SERIES_TIME),
    ] {
        if let Some(d) = str_of(obj, d_tag) {
            let date = crate::study::normalize_da(&d)?;
            let time = str_of(obj, t_tag).and_then(|t| format_tm(&t));
            return Some(match time {
                Some(t) => format!("{date} {t}"),
                None => date,
            });
        }
    }
    None
}

/// Format a DICOM DT (`YYYYMMDDHHMMSS.ffffff&ZZXX`) to `YYYY-MM-DD HH:MM:SS`.
fn format_dt(raw: &str) -> Option<String> {
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 8 {
        return None;
    }
    let date = crate::study::normalize_da(&digits[0..8])?;
    if digits.len() >= 14 {
        Some(format!(
            "{date} {}:{}:{}",
            &digits[8..10],
            &digits[10..12],
            &digits[12..14]
        ))
    } else {
        Some(date)
    }
}

/// Format a DICOM TM (`HHMMSS.ffffff`) to `HH:MM:SS`.
fn format_tm(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    let h = &digits[0..2];
    let m = &digits[2..4];
    let s = if digits.len() >= 6 { &digits[4..6] } else { "00" };
    Some(format!("{h}:{m}:{s}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dt_and_tm_formatting() {
        assert_eq!(format_dt("20240115143022.123").as_deref(), Some("2024-01-15 14:30:22"));
        assert_eq!(format_dt("20240115").as_deref(), Some("2024-01-15"));
        assert_eq!(format_tm("143022.55").as_deref(), Some("14:30:22"));
        assert_eq!(format_tm("1430").as_deref(), Some("14:30:00"));
    }

    #[test]
    fn summary_reads_naturally() {
        let s = build_summary(Some(512), Some(512), Some(16), Some("signed"), Some(1), Some("MONOCHROME2"), Some(1));
        assert_eq!(s.as_deref(), Some("512×512, 16-bit signed grayscale (MONOCHROME2), 1 frame"));
    }
}
