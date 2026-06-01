//! Pixel decoding and lossless image export.
//!
//! Two render intents:
//!
//!   * [`RenderMode::RawLossless`] — the raw *stored* pixel values at their
//!     native bit depth, with NO modality LUT, VOI window, or rescale applied.
//!     This is the faithful archival copy: every bit of intensity information is
//!     preserved, which is what hypo/hyper-intensity interpretation depends on.
//!     Signed samples are shifted into the unsigned range by a recorded offset.
//!
//!   * [`RenderMode::Windowed`] — modality LUT + the file's VOI window applied
//!     and the result expanded across the full 16-bit range, MONOCHROME1
//!     inverted. This is what a human actually needs to *see* the image; it is
//!     still encoded losslessly (16-bit PNG / FlateDecode in PDF), just mapped
//!     for display.
//!
//! Grayscale is preserved at 16 bits. Colour images (rare for CT/MR/XR — some
//! XA/secondary-capture) fall back to lossless 8-bit RGB.
//!
//! All access is read-only; nothing is ever written back to a source file.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use dicom::dictionary_std::tags;
use dicom::pixeldata::{
    ConvertOptions, ModalityLutOption, PhotometricInterpretation, PixelDecoder, PixelRepresentation,
};
use printpdf::{RawImage, RawImageData, RawImageFormat};

use crate::error::{Error, Result};

/// Upper bound on a single decoded frame's uncompressed size. Guards against a
/// malformed/hostile header declaring absurd dimensions that would make the
/// decoder attempt a huge allocation (a 4k×4k 16-bit frame is only 32 MiB).
const MAX_FRAME_BYTES: i64 = 512 * 1024 * 1024;

/// Reject a frame whose header-declared dimensions imply an implausibly large
/// allocation, before handing the bytes to the decoder. Untrusted-input guard.
fn check_frame_size(path: &Path, obj: &dicom::object::InMemDicomObject) -> Result<()> {
    let rows = crate::dcm::int_of(obj, tags::ROWS).unwrap_or(0);
    let cols = crate::dcm::int_of(obj, tags::COLUMNS).unwrap_or(0);
    let spp = crate::dcm::int_of(obj, tags::SAMPLES_PER_PIXEL).unwrap_or(1).max(1);
    let ba = crate::dcm::int_of(obj, tags::BITS_ALLOCATED).unwrap_or(16).max(1);
    let bytes = rows
        .saturating_mul(cols)
        .saturating_mul(spp)
        .saturating_mul((ba + 7) / 8);
    if rows <= 0 || cols <= 0 || bytes <= 0 || bytes > MAX_FRAME_BYTES {
        return Err(Error::PixelDecode {
            path: path.to_path_buf(),
            reason: format!(
                "implausible frame dimensions ({cols}×{rows}, {ba}-bit, {spp} sample(s) ⇒ {bytes} bytes); refusing to decode"
            ),
        });
    }
    Ok(())
}

/// Run a pixel-decode step, containing BOTH its error and any panic the decoder
/// raises on malformed/hostile pixel data, as a clean [`Error::PixelDecode`].
/// (Decompression — RLE / JPEG / JPEG 2000 / JPEG-LS — is the highest-risk
/// untrusted-input surface.) Relies on the unwinding panic strategy.
fn guarded_pix<T>(
    path: &Path,
    f: impl FnOnce() -> std::result::Result<T, dicom::pixeldata::Error>,
) -> Result<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Error::PixelDecode {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }),
        Err(_) => Err(Error::PixelDecode {
            path: path.to_path_buf(),
            reason: "decoder panicked on malformed pixel data".into(),
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    /// Raw stored values, native bit depth, no windowing. Faithful/archival.
    RawLossless,
    /// Modality + VOI window applied, expanded to 16-bit, for human viewing.
    Windowed,
}

/// How to choose the window/level for [`RenderMode::Windowed`]. Window
/// center/width are in modality-rescaled units — for CT that is Hounsfield
/// units, so the named presets below are the standard radiology CT windows.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowSpec {
    /// Use the file's WindowCenter/WindowWidth; fall back to data min/max.
    Default,
    /// Always auto-window to the data's min/max.
    Auto,
    /// An explicit center/width.
    Custom { center: f64, width: f64 },
    /// A named CT preset (see [`preset_window`]).
    Preset(String),
}

/// Resolve a named CT window preset (center, width) in Hounsfield units.
/// Returns `None` for an unknown name. Common synonyms are accepted.
pub fn preset_window(name: &str) -> Option<(f64, f64)> {
    let key = name.trim().to_ascii_lowercase().replace([' ', '_'], "-");
    let v = match key.as_str() {
        "brain" | "head" => (40.0, 80.0),
        "subdural" => (75.0, 215.0),
        "stroke" => (35.0, 35.0),
        "bone" | "spine-bone" => (400.0, 1800.0),
        "lung" | "chest" => (-600.0, 1500.0),
        "soft" | "soft-tissue" | "spine-soft" => (40.0, 400.0),
        "abdomen" => (40.0, 350.0),
        "mediastinum" => (50.0, 350.0),
        "liver" => (60.0, 160.0),
        "angio" | "cta" => (300.0, 600.0),
        _ => return None,
    };
    Some(v)
}

/// Resolve a [`WindowSpec`] to an explicit `(center, width)` pair, given the
/// file's own values for `Default`. `None`/`None` means "auto-window to min/max".
fn resolve_window(
    spec: &WindowSpec,
    file_wc: Option<f64>,
    file_ww: Option<f64>,
) -> Result<(Option<f64>, Option<f64>)> {
    match spec {
        WindowSpec::Default => Ok((file_wc, file_ww)),
        WindowSpec::Auto => Ok((None, None)),
        WindowSpec::Custom { center, width } => Ok((Some(*center), Some(*width))),
        WindowSpec::Preset(name) => match preset_window(name) {
            Some((c, w)) => Ok((Some(c), Some(w))),
            None => Err(Error::InvalidWindow(name.clone())),
        },
    }
}

/// Decoded pixels for one frame, ready to encode.
pub enum Pixels {
    /// 16-bit grayscale, row-major, length = width·height.
    Gray16(Vec<u16>),
    /// 8-bit RGB, row-major interleaved, length = width·height·3.
    Rgb8(Vec<u8>),
}

pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    /// For signed RawLossless grayscale: the offset added to every sample to
    /// move it into the unsigned range (subtract it to recover the original
    /// signed stored value). 0 otherwise.
    pub applied_offset: i32,
}

/// Number of frames in a DICOM file (NumberOfFrames, 0028,0008), defaulting to
/// 1. Reads only the header, so it's cheap. Returns 1 on any read error.
pub fn frame_count(path: &Path) -> u32 {
    crate::dcm::open_lenient(path, Some(tags::PIXEL_DATA))
        .ok()
        .and_then(|obj| crate::dcm::int_of(&obj, tags::NUMBER_OF_FRAMES))
        .map(|n| n.max(1) as u32)
        .unwrap_or(1)
}

/// Decode one frame (0-based) of a DICOM file under the requested render intent.
/// `window` is consulted only for [`RenderMode::Windowed`].
pub fn decode(
    path: &Path,
    mode: RenderMode,
    frame: u32,
    window: &WindowSpec,
) -> Result<DecodedImage> {
    let obj = crate::dcm::open_lenient(path, None).map_err(|reason| Error::ImageOpen {
        path: path.to_path_buf(),
        reason,
    })?;

    if obj.get(tags::PIXEL_DATA).is_none() {
        return Err(Error::NoPixelData { path: path.to_path_buf() });
    }

    let nframes = crate::dcm::int_of(&obj, tags::NUMBER_OF_FRAMES)
        .unwrap_or(1)
        .max(1) as u32;
    if frame >= nframes {
        return Err(Error::FrameOutOfRange {
            frame: frame + 1, // report 1-based
            count: nframes,
        });
    }

    check_frame_size(path, &obj)?;
    let dec = guarded_pix(path, || obj.decode_pixel_data_frame(frame))?;

    let width = dec.columns();
    let height = dec.rows();
    let samples = dec.samples_per_pixel();
    let bits_stored = dec.bits_stored().max(1);
    let signed = dec.pixel_representation() == PixelRepresentation::Signed;

    // decode_pixel_data_frame returns a single-frame object, so the frame index
    // into to_vec_frame_with_options is always 0 here.
    if samples > 1 {
        // Colour: lossless 8-bit RGB. Default options perform the photometric
        // conversion (e.g. YBR → RGB).
        let opts = ConvertOptions::new();
        let rgb: Vec<u8> = guarded_pix(path, || dec.to_vec_frame_with_options(0, &opts))?;
        return Ok(DecodedImage {
            width,
            height,
            pixels: Pixels::Rgb8(rgb),
            applied_offset: 0,
        });
    }

    let (gray, applied_offset) = match mode {
        RenderMode::RawLossless => {
            let opts = ConvertOptions::new().with_modality_lut(ModalityLutOption::None);
            let raw: Vec<i32> = guarded_pix(path, || dec.to_vec_frame_with_options(0, &opts))?;
            let offset = if signed { 1i32 << (bits_stored - 1) } else { 0 };
            let gray: Vec<u16> = raw
                .iter()
                .map(|&v| (v + offset).clamp(0, u16::MAX as i32) as u16)
                .collect();
            (gray, offset)
        }
        RenderMode::Windowed => {
            // Manual windowing for robustness: the library's VOI-LUT path can
            // fail ("Could not create LUT for target data type") on signed
            // 16-bit input. We take RAW stored values, apply the modality
            // rescale ourselves, then a linear window/level into the full
            // 16-bit range — inverting MONOCHROME1 for display.
            let opts = ConvertOptions::new().with_modality_lut(ModalityLutOption::None);
            let raw: Vec<f64> = guarded_pix(path, || dec.to_vec_frame_with_options(0, &opts))?;
            let (slope, intercept) = dec
                .rescale()
                .ok()
                .and_then(|r| r.first().copied())
                .map(|r| (r.slope, r.intercept))
                .unwrap_or((1.0, 0.0));
            let (wc, ww) = resolve_window(
                window,
                crate::dcm::float_of(&obj, tags::WINDOW_CENTER),
                crate::dcm::float_of(&obj, tags::WINDOW_WIDTH),
            )?;
            let inverted =
                dec.photometric_interpretation() == &PhotometricInterpretation::Monochrome1;
            (window_to_u16(&raw, slope, intercept, wc, ww, inverted), 0)
        }
    };

    Ok(DecodedImage {
        width,
        height,
        pixels: Pixels::Gray16(gray),
        applied_offset,
    })
}

/// One decoded grayscale frame as floating-point *stored* values plus the
/// modality rescale (slope/intercept) needed to turn them into real-world units
/// (Hounsfield units for CT). Used for pixel-value sampling / measurement.
pub struct ValueFrame {
    pub width: u32,
    pub height: u32,
    /// Raw stored sample values (pre-rescale), row-major, length width·height.
    pub stored: Vec<f64>,
    pub slope: f64,
    pub intercept: f64,
}

impl ValueFrame {
    /// Stored sample at 0-based (x = column, y = row), or `None` if out of range.
    pub fn stored_at(&self, x: u32, y: u32) -> Option<f64> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.stored.get((y as usize) * (self.width as usize) + x as usize).copied()
    }

    /// Apply the modality rescale to a stored value (HU for CT).
    pub fn rescaled(&self, stored: f64) -> f64 {
        stored * self.slope + self.intercept
    }
}

/// Decode one frame as floating-point stored values for measurement. Applies NO
/// VOI window and NO modality LUT — the caller rescales explicitly. Errors with
/// [`Error::MeasurementUnsupported`] for colour / multi-channel images.
pub fn decode_values(path: &Path, frame: u32) -> Result<ValueFrame> {
    let obj = crate::dcm::open_lenient(path, None).map_err(|reason| Error::ImageOpen {
        path: path.to_path_buf(),
        reason,
    })?;
    if obj.get(tags::PIXEL_DATA).is_none() {
        return Err(Error::NoPixelData { path: path.to_path_buf() });
    }
    let nframes = crate::dcm::int_of(&obj, tags::NUMBER_OF_FRAMES)
        .unwrap_or(1)
        .max(1) as u32;
    if frame >= nframes {
        return Err(Error::FrameOutOfRange { frame: frame + 1, count: nframes });
    }
    check_frame_size(path, &obj)?;
    let dec = guarded_pix(path, || obj.decode_pixel_data_frame(frame))?;
    if dec.samples_per_pixel() > 1 {
        return Err(Error::MeasurementUnsupported(
            "colour / multi-channel image".into(),
        ));
    }
    let opts = ConvertOptions::new().with_modality_lut(ModalityLutOption::None);
    let stored: Vec<f64> = guarded_pix(path, || dec.to_vec_frame_with_options(0, &opts))?;
    let (slope, intercept) = dec
        .rescale()
        .ok()
        .and_then(|r| r.first().copied())
        .map(|r| (r.slope, r.intercept))
        .unwrap_or((1.0, 0.0));
    Ok(ValueFrame {
        width: dec.columns(),
        height: dec.rows(),
        stored,
        slope,
        intercept,
    })
}

/// Apply a linear window/level to rescaled stored values, mapping the window
/// `[center - width/2, center + width/2]` onto the full 16-bit range. Uses the
/// file's WindowCenter/WindowWidth when present, otherwise auto-windows to the
/// data's min/max. Inverts for MONOCHROME1.
fn window_to_u16(
    raw: &[f64],
    slope: f64,
    intercept: f64,
    wc: Option<f64>,
    ww: Option<f64>,
    inverted: bool,
) -> Vec<u16> {
    let (center, width) = match (wc, ww) {
        (Some(c), Some(w)) if w > 0.0 => (c, w),
        // No usable window in the file (common for MR and plain X-ray, which
        // have no standardized intensity scale): auto-window robustly to the
        // 1st–99th percentile of the data so a few stray bright/dark pixels
        // don't wash out the image, as a raw min/max stretch would.
        _ => {
            let (lo, hi) = robust_lo_hi(raw, slope, intercept);
            ((lo + hi) / 2.0, (hi - lo).max(1.0))
        }
    };
    let lo = center - width / 2.0;
    let scale = 65535.0 / width;
    raw.iter()
        .map(|&v| {
            let m = v * slope + intercept;
            let mut t = ((m - lo) * scale).clamp(0.0, 65535.0);
            if inverted {
                t = 65535.0 - t;
            }
            t as u16
        })
        .collect()
}

/// Window already-rescaled values (e.g. Hounsfield units from a reconstructed
/// MPR/MIP plane) to display 16-bit grayscale. `wc`/`ww` are the window
/// center/width; `None`/`None` auto-windows to the data's min/max. Assumes
/// MONOCHROME2 (no inversion) — reconstructions come from CT/MR stacks.
pub fn window_rescaled_to_gray16(values: &[f64], wc: Option<f64>, ww: Option<f64>) -> Vec<u16> {
    window_to_u16(values, 1.0, 0.0, wc, ww, false)
}

/// Encode already-rescaled values (HU for CT) into lossless 16-bit grayscale by
/// rounding to the nearest integer and shifting any negatives up by a recorded
/// offset (subtract it to recover the rescaled value). No windowing — preserves
/// the actual reconstructed intensities for a faithful MPR/MIP export. Values
/// beyond the 16-bit range after the shift are clamped.
pub fn rescaled_to_gray16_with_offset(values: &[f64]) -> (Vec<u16>, i32) {
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let offset = if min.is_finite() && min < 0.0 {
        (-min).ceil() as i32
    } else {
        0
    };
    let gray = values
        .iter()
        .map(|&v| (v.round() as i32 + offset).clamp(0, u16::MAX as i32) as u16)
        .collect();
    (gray, offset)
}

/// Robust intensity range for auto-windowing: the 1st–99th percentile of the
/// rescaled values, found via a single-pass histogram. Outlier-resistant, which
/// matters for MR / X-ray where a few hot pixels would otherwise flatten the
/// useful contrast. Falls back to full min/max for degenerate input.
fn robust_lo_hi(raw: &[f64], slope: f64, intercept: f64) -> (f64, f64) {
    let (mut mn, mut mx) = (f64::INFINITY, f64::NEG_INFINITY);
    for &v in raw {
        let m = v * slope + intercept;
        if m < mn {
            mn = m;
        }
        if m > mx {
            mx = m;
        }
    }
    if !mn.is_finite() || !mx.is_finite() || mx <= mn || raw.is_empty() {
        return (0.0, 1.0);
    }

    const BINS: usize = 1024;
    let mut hist = [0u64; BINS];
    let scale = (BINS as f64) / (mx - mn);
    for &v in raw {
        let m = v * slope + intercept;
        let b = (((m - mn) * scale) as isize).clamp(0, BINS as isize - 1) as usize;
        hist[b] += 1;
    }

    let total = raw.len() as f64;
    let lo_target = (total * 0.01) as u64;
    let hi_target = (total * 0.99).ceil() as u64;
    let bin_w = (mx - mn) / BINS as f64;
    let (mut acc, mut got_lo) = (0u64, false);
    let (mut lo, mut hi) = (mn, mx);
    for (i, &c) in hist.iter().enumerate() {
        acc += c;
        if !got_lo && acc >= lo_target {
            lo = mn + i as f64 * bin_w;
            got_lo = true;
        }
        if acc >= hi_target {
            hi = mn + (i as f64 + 1.0) * bin_w;
            break;
        }
    }
    if hi <= lo { (mn, mx) } else { (lo, hi) }
}

/// Map a caller-supplied compression name to a [`png::Compression`] level.
/// All levels are lossless; they trade encode speed against file size.
/// `None`/empty/unknown → [`png::Compression::Balanced`], a good default that
/// is markedly faster than `High` on large radiographs. Accepted: "fast",
/// "balanced"/"default", "high"/"best"/"max".
pub fn parse_compression(name: Option<&str>) -> png::Compression {
    match name.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("fast") | Some("fastest") => png::Compression::Fast,
        Some("high") | Some("best") | Some("max") | Some("maximum") => png::Compression::High,
        _ => png::Compression::Balanced,
    }
}

/// Encode a decoded image to lossless PNG at the given compression level. All
/// levels are lossless — 16-bit grayscale is written big-endian as the PNG spec
/// requires and bit depth and intensity values are preserved exactly; only the
/// encode time and resulting file size differ.
pub fn encode_png(img: &DecodedImage, compression: png::Compression) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, img.width, img.height);
        encoder.set_compression(compression);
        match &img.pixels {
            Pixels::Gray16(v) => {
                encoder.set_color(png::ColorType::Grayscale);
                encoder.set_depth(png::BitDepth::Sixteen);
                let mut writer = encoder
                    .write_header()
                    .map_err(|e| Error::PngEncode(e.to_string()))?;
                let mut bytes = Vec::with_capacity(v.len() * 2);
                for s in v {
                    bytes.extend_from_slice(&s.to_be_bytes());
                }
                writer
                    .write_image_data(&bytes)
                    .map_err(|e| Error::PngEncode(e.to_string()))?;
            }
            Pixels::Rgb8(v) => {
                encoder.set_color(png::ColorType::Rgb);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder
                    .write_header()
                    .map_err(|e| Error::PngEncode(e.to_string()))?;
                writer
                    .write_image_data(v)
                    .map_err(|e| Error::PngEncode(e.to_string()))?;
            }
        }
    }
    Ok(out)
}

/// Build a printpdf [`RawImage`] from a decoded image. 16-bit grayscale maps to
/// `R16` and 8-bit colour to `RGB8`; both are embedded losslessly (FlateDecode)
/// by printpdf, so full pixel fidelity survives into the PDF.
pub fn to_raw_image(img: &DecodedImage) -> RawImage {
    match &img.pixels {
        Pixels::Gray16(v) => RawImage {
            pixels: RawImageData::U16(v.clone()),
            width: img.width as usize,
            height: img.height as usize,
            data_format: RawImageFormat::R16,
            tag: Vec::new(),
        },
        Pixels::Rgb8(v) => RawImage {
            pixels: RawImageData::U8(v.clone()),
            width: img.width as usize,
            height: img.height as usize,
            data_format: RawImageFormat::RGB8,
            tag: Vec::new(),
        },
    }
}

/// Encode an 8-bit, downscaled PNG preview suitable for inline viewing by the
/// model (Claude can see 8-bit PNGs; it cannot render 16-bit). The longest side
/// is capped at `max_dim`. Intended for visual discussion only — NOT a faithful
/// export; use [`encode_png`] on a [`RenderMode::RawLossless`] decode for that.
pub fn encode_preview_png_8bit(img: &DecodedImage, max_dim: u32) -> Result<Vec<u8>> {
    use image::{DynamicImage, GrayImage, ImageFormat, RgbImage};

    let dynimg = match &img.pixels {
        Pixels::Gray16(v) => {
            // Map 16-bit display values down to 8-bit (high byte).
            let buf: Vec<u8> = v.iter().map(|&s| (s >> 8) as u8).collect();
            let gi = GrayImage::from_raw(img.width, img.height, buf)
                .ok_or_else(|| Error::PngEncode("grayscale buffer size mismatch".into()))?;
            DynamicImage::ImageLuma8(gi)
        }
        Pixels::Rgb8(v) => {
            let ri = RgbImage::from_raw(img.width, img.height, v.clone())
                .ok_or_else(|| Error::PngEncode("rgb buffer size mismatch".into()))?;
            DynamicImage::ImageRgb8(ri)
        }
    };

    let scaled = if img.width.max(img.height) > max_dim {
        dynimg.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        dynimg
    };

    let mut out = std::io::Cursor::new(Vec::new());
    scaled
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| Error::PngEncode(e.to_string()))?;
    Ok(out.into_inner())
}

/// Encode an 8-bit PNG preview resized to an exact `out_w`×`out_h` (no aspect
/// preservation — the caller has already computed physically-correct target
/// dimensions, e.g. for an anisotropic MPR/MIP reconstruction). Like
/// [`encode_preview_png_8bit`], this is for visual discussion only.
pub fn encode_preview_png_8bit_resized(
    img: &DecodedImage,
    out_w: u32,
    out_h: u32,
) -> Result<Vec<u8>> {
    use image::{DynamicImage, GrayImage, ImageFormat, RgbImage};

    let dynimg = match &img.pixels {
        Pixels::Gray16(v) => {
            let buf: Vec<u8> = v.iter().map(|&s| (s >> 8) as u8).collect();
            let gi = GrayImage::from_raw(img.width, img.height, buf)
                .ok_or_else(|| Error::PngEncode("grayscale buffer size mismatch".into()))?;
            DynamicImage::ImageLuma8(gi)
        }
        Pixels::Rgb8(v) => {
            let ri = RgbImage::from_raw(img.width, img.height, v.clone())
                .ok_or_else(|| Error::PngEncode("rgb buffer size mismatch".into()))?;
            DynamicImage::ImageRgb8(ri)
        }
    };

    let out_w = out_w.max(1);
    let out_h = out_h.max(1);
    let scaled = dynimg.resize_exact(out_w, out_h, image::imageops::FilterType::Triangle);

    let mut out = std::io::Cursor::new(Vec::new());
    scaled
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| Error::PngEncode(e.to_string()))?;
    Ok(out.into_inner())
}

/// A solid mid-grey placeholder image of the given pixel size, used by the
/// adjacency layout where a neighbour would be off the end of the series.
pub fn grey_placeholder(width: u32, height: u32) -> RawImage {
    let n = (width as usize) * (height as usize);
    RawImage {
        pixels: RawImageData::U16(vec![0x8000; n]),
        width: width as usize,
        height: height as usize,
        data_format: RawImageFormat::R16,
        tag: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom::core::{DataElement, PrimitiveValue, VR};
    use dicom::dictionary_std::{tags, uids};
    use dicom::object::{FileMetaTableBuilder, InMemDicomObject};

    /// Write a tiny 4×4, 16-bit MONOCHROME2 CT image to a temp .dcm and return
    /// the path (and the raw pixel values used).
    fn write_synthetic_ct() -> (tempfile::TempDir, std::path::PathBuf, Vec<u16>) {
        let pixels: Vec<u16> = (0u16..16).map(|i| i * 4000).collect(); // 0..60000
        let us = |t, v: u16| DataElement::new(t, VR::US, PrimitiveValue::from(v));
        let obj = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
            DataElement::new(
                tags::SOP_INSTANCE_UID,
                VR::UI,
                "2.25.123456789012345678901234567890",
            ),
            DataElement::new(tags::MODALITY, VR::CS, "CT"),
            us(tags::SAMPLES_PER_PIXEL, 1),
            DataElement::new(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
            us(tags::ROWS, 4),
            us(tags::COLUMNS, 4),
            us(tags::BITS_ALLOCATED, 16),
            us(tags::BITS_STORED, 16),
            us(tags::HIGH_BIT, 15),
            us(tags::PIXEL_REPRESENTATION, 0),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U16(pixels.clone().into()),
            ),
        ]);
        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new().transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN),
            )
            .expect("build meta");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("img0001.dcm");
        file_obj.write_to_file(&path).expect("write dcm");
        (dir, path, pixels)
    }

    #[test]
    fn raw_lossless_roundtrips_pixel_values() {
        let (_dir, path, pixels) = write_synthetic_ct();
        let img = decode(&path, RenderMode::RawLossless, 0, &WindowSpec::Default).expect("decode raw");
        assert_eq!(img.width, 4);
        assert_eq!(img.height, 4);
        assert_eq!(img.applied_offset, 0); // unsigned → no shift
        match img.pixels {
            Pixels::Gray16(v) => assert_eq!(v, pixels, "raw stored values must survive exactly"),
            Pixels::Rgb8(_) => panic!("expected grayscale"),
        }
    }

    #[test]
    fn encodes_16bit_png_with_signature() {
        let (_dir, path, _) = write_synthetic_ct();
        let img = decode(&path, RenderMode::RawLossless, 0, &WindowSpec::Default).expect("decode");
        let png = encode_png(&img, png::Compression::Balanced).expect("encode png");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n", "PNG magic");
        // IHDR bit depth byte (offset 24) must be 16 for lossless grayscale.
        assert_eq!(png[24], 16, "expected 16-bit PNG");
    }

    #[test]
    fn windowed_decode_and_preview_succeed() {
        let (_dir, path, _) = write_synthetic_ct();
        let img = decode(&path, RenderMode::Windowed, 0, &WindowSpec::Default).expect("decode windowed");
        let preview = encode_preview_png_8bit(&img, 256).expect("preview");
        assert_eq!(&preview[0..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn presets_custom_windows_and_frame_bounds() {
        assert_eq!(preset_window("bone"), Some((400.0, 1800.0)));
        assert_eq!(preset_window("LUNG"), Some((-600.0, 1500.0)));
        assert_eq!(preset_window("soft tissue"), Some((40.0, 400.0)));
        assert_eq!(preset_window("nonsense"), None);

        let (_dir, path, _) = write_synthetic_ct();
        // A preset and a custom window both decode to 16-bit grayscale.
        let bone = decode(&path, RenderMode::Windowed, 0, &WindowSpec::Preset("bone".into())).unwrap();
        assert!(matches!(bone.pixels, Pixels::Gray16(_)));
        let custom = decode(
            &path,
            RenderMode::Windowed,
            0,
            &WindowSpec::Custom { center: 100.0, width: 500.0 },
        )
        .unwrap();
        assert!(matches!(custom.pixels, Pixels::Gray16(_)));

        // Unknown preset and out-of-range frame both error cleanly.
        assert!(matches!(
            decode(&path, RenderMode::Windowed, 0, &WindowSpec::Preset("nope".into())),
            Err(Error::InvalidWindow(_))
        ));
        assert!(matches!(
            decode(&path, RenderMode::RawLossless, 3, &WindowSpec::Default),
            Err(Error::FrameOutOfRange { count: 1, .. })
        ));
    }

    #[test]
    #[ignore = "manual visual check; needs DICOM_MCP_CT pointing at a CT DICOM file"]
    fn ct_window_visual_check() {
        let Ok(p) = std::env::var("DICOM_MCP_CT") else { return };
        let path = std::path::Path::new(&p);
        let out = std::path::Path::new("D:/code/_win_check");
        std::fs::create_dir_all(out).unwrap();
        for name in ["bone", "lung", "soft-tissue", "brain"] {
            let img =
                decode(path, RenderMode::Windowed, 0, &WindowSpec::Preset(name.into())).unwrap();
            let png = encode_preview_png_8bit(&img, 512).unwrap();
            std::fs::write(out.join(format!("{name}.png")), &png).unwrap();
        }
        println!("wrote window previews to {}", out.display());
    }

    /// Manual decode check against a real file (any transfer syntax). Set
    /// `DICOM_MCP_DECODE_FILE` to run it:
    ///   DICOM_MCP_DECODE_FILE=/path/to/JLSL_16_15_1_1F.dcm \
    ///     cargo test decode_real_file -- --nocapture
    /// No-op when the variable is unset.
    #[test]
    fn decode_real_file() {
        let Ok(p) = std::env::var("DICOM_MCP_DECODE_FILE") else { return };
        let path = std::path::Path::new(&p);
        let meta = crate::meta::extract(path).expect("meta");
        eprintln!(
            "transfer_syntax={:?} summary={:?}",
            meta.transfer_syntax, meta.summary
        );
        let img = decode(path, RenderMode::RawLossless, 0, &WindowSpec::Default)
            .expect("raw decode should succeed");
        let kind = match &img.pixels {
            Pixels::Gray16(v) => format!("Gray16 ({} samples)", v.len()),
            Pixels::Rgb8(v) => format!("Rgb8 ({} bytes)", v.len()),
        };
        eprintln!("decoded {}x{} {kind} offset={}", img.width, img.height, img.applied_offset);
        assert!(img.width > 0 && img.height > 0);
        // Also emit a windowed preview (robust auto-window when the file has no
        // WindowCenter/Width) to /tmp for a visual sanity check.
        let win = decode(path, RenderMode::Windowed, 0, &WindowSpec::Default).expect("windowed");
        let png = encode_preview_png_8bit(&win, 384).expect("preview");
        let _ = std::fs::write("/tmp/decode_windowed.png", &png);
    }

    #[test]
    fn robust_window_ignores_outliers() {
        // 1000 pixels in [100, 200], plus 5 hot outliers at 60000.
        let mut raw: Vec<f64> = (0..1000).map(|i| 100.0 + (i % 101) as f64).collect();
        raw.extend([60000.0; 5]);
        let (lo, hi) = robust_lo_hi(&raw, 1.0, 0.0);
        // The robust high must sit near the bulk (~200), nowhere near 60000.
        assert!(hi < 1000.0, "robust hi should ignore the 60000 outliers, got {hi}");
        assert!((100.0..250.0).contains(&lo), "robust lo near the bulk, got {lo}");
        // A pure min/max stretch would put hi at 60000 — confirm we beat that.
        assert!(hi < 60000.0 * 0.1);
    }

    #[test]
    fn robust_window_handles_degenerate() {
        assert_eq!(robust_lo_hi(&[], 1.0, 0.0), (0.0, 1.0));
        assert_eq!(robust_lo_hi(&[5.0, 5.0, 5.0], 1.0, 0.0), (0.0, 1.0)); // mx<=mn
    }

    /// Run the full untrusted-input pipeline on `bytes`; returns true if a panic
    /// escaped the parse/decode guards (which would be a guard gap).
    fn pipeline_panics(bytes: &[u8]) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.dcm");
        std::fs::write(&p, bytes).unwrap();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = crate::dcm::open_lenient(&p, Some(tags::PIXEL_DATA));
            let _ = crate::dcm::open_lenient(&p, None);
            let _ = crate::meta::extract(&p);
            let _ = frame_count(&p);
            let _ = decode(&p, RenderMode::RawLossless, 0, &WindowSpec::Default);
            let _ = decode(&p, RenderMode::Windowed, 0, &WindowSpec::Default);
            let _ = decode_values(&p, 0);
            let _ = crate::report::load(&p);
        }))
        .is_err()
    }

    /// Generate corrupted variants of `valid` and assert none make the pipeline
    /// panic. `density` controls how finely truncations/flips are sampled;
    /// `hostile_lengths` adds the (slow) 0xFFFFFFFF / 0 length-field class.
    fn fuzz_mutations(density: usize, hostile_lengths: bool) {
        let (_dir, path, _) = write_synthetic_ct();
        let valid = std::fs::read(&path).expect("read valid dcm");
        assert!(valid.len() > 132, "expected a real preamble+meta+dataset");

        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {})); // silence caught panics
        let mut panicked: Vec<String> = Vec::new();

        let step = (valid.len() / density).max(1);
        for len in (0..=valid.len()).step_by(step) {
            if pipeline_panics(&valid[..len]) {
                panicked.push(format!("trunc@{len}"));
            }
        }
        for pos in (0..valid.len()).step_by(step) {
            let mut m = valid.clone();
            m[pos] ^= 0xFF;
            if pipeline_panics(&m) {
                panicked.push(format!("flip@{pos}"));
            }
        }
        if hostile_lengths {
            for pos in (132..valid.len().saturating_sub(4)).step_by(step) {
                let mut hi = valid.clone();
                hi[pos..pos + 4].copy_from_slice(&[0xFF; 4]);
                if pipeline_panics(&hi) {
                    panicked.push(format!("huge@{pos}"));
                }
                let mut zero = valid.clone();
                zero[pos..pos + 4].copy_from_slice(&[0; 4]);
                if pipeline_panics(&zero) {
                    panicked.push(format!("zero@{pos}"));
                }
            }
        }
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as u8
        };
        for i in 0..density {
            let n = (next() as usize) * 13 + 1;
            let g: Vec<u8> = (0..n).map(|_| next()).collect();
            if pipeline_panics(&g) {
                panicked.push(format!("garbage{i}"));
            }
            let mut d = vec![0u8; 128];
            d.extend_from_slice(b"DICM");
            d.extend_from_slice(&g);
            if pipeline_panics(&d) {
                panicked.push(format!("dicm_garbage{i}"));
            }
        }

        std::panic::set_hook(prev);
        assert!(
            panicked.is_empty(),
            "panics escaped the parse/decode guards for {} input(s): {:?}",
            panicked.len(),
            &panicked[..panicked.len().min(10)]
        );
    }

    /// Fast mutation smoke test (truncations, bit flips, random garbage) — runs
    /// in the normal suite as a regression guard on the untrusted-input boundary.
    #[test]
    fn fuzz_parser_smoke() {
        fuzz_mutations(16, false);
    }

    /// Thorough mutation fuzz, incl. the slow hostile-length-field class
    /// (~3 min). Run on demand: `cargo test fuzz_parser_thorough -- --ignored`.
    #[test]
    #[ignore = "thorough mutation fuzz (~3 min); run with --ignored"]
    fn fuzz_parser_thorough() {
        fuzz_mutations(96, true);
    }

    #[test]
    fn rejects_implausible_frame_dimensions() {
        // A header claiming 60000×60000×16-bit would be ~6.7 GB; the size guard
        // must refuse it before any decode allocation.
        use dicom::core::{DataElement, PrimitiveValue, VR};
        use dicom::dictionary_std::uids;
        use dicom::object::{FileMetaTableBuilder, InMemDicomObject};
        let us = |t, v: u16| DataElement::new(t, VR::US, PrimitiveValue::from(v));
        let obj = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
            DataElement::new(tags::MODALITY, VR::CS, "CT"),
            us(tags::SAMPLES_PER_PIXEL, 1),
            DataElement::new(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
            us(tags::ROWS, 60000),
            us(tags::COLUMNS, 60000),
            us(tags::BITS_ALLOCATED, 16),
            us(tags::BITS_STORED, 16),
            us(tags::HIGH_BIT, 15),
            us(tags::PIXEL_REPRESENTATION, 0),
            DataElement::new(tags::PIXEL_DATA, VR::OW, PrimitiveValue::U16(vec![0u16; 4].into())),
        ]);
        let file_obj = obj
            .with_meta(FileMetaTableBuilder::new().transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("huge.dcm");
        file_obj.write_to_file(&p).unwrap();
        let r = decode(&p, RenderMode::RawLossless, 0, &WindowSpec::Default);
        assert!(matches!(r, Err(Error::PixelDecode { .. })), "huge dims must be refused");
    }

    #[test]
    fn parse_compression_maps_levels() {
        assert!(matches!(parse_compression(None), png::Compression::Balanced));
        assert!(matches!(parse_compression(Some("default")), png::Compression::Balanced));
        assert!(matches!(parse_compression(Some("FAST")), png::Compression::Fast));
        assert!(matches!(parse_compression(Some("high")), png::Compression::High));
        assert!(matches!(parse_compression(Some("best")), png::Compression::High));
        assert!(matches!(parse_compression(Some("weird")), png::Compression::Balanced));
    }

    #[test]
    fn decode_values_reads_stored_and_rescale() {
        let (_dir, path, pixels) = write_synthetic_ct();
        let vf = decode_values(&path, 0).expect("values");
        assert_eq!((vf.width, vf.height), (4, 4));
        assert_eq!(vf.slope, 1.0);
        assert_eq!(vf.intercept, 0.0);
        assert_eq!(vf.stored_at(0, 0), Some(pixels[0] as f64));
        assert_eq!(vf.stored_at(3, 3), Some(pixels[15] as f64));
        assert_eq!(vf.stored_at(4, 0), None); // x out of range
        assert_eq!(vf.stored_at(0, 4), None); // y out of range
        assert_eq!(vf.rescaled(100.0), 100.0); // identity rescale
    }

    #[test]
    fn metadata_extraction_reads_geometry() {
        let (_dir, path, _) = write_synthetic_ct();
        let meta = crate::meta::extract(&path).expect("extract meta");
        assert_eq!(meta.rows, Some(4));
        assert_eq!(meta.columns, Some(4));
        assert_eq!(meta.bits_stored, Some(16));
        assert_eq!(meta.pixel_type.as_deref(), Some("unsigned"));
        assert!(meta.summary.unwrap().contains("4×4"));
    }
}
