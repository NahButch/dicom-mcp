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

use std::path::Path;

use dicom::dictionary_std::tags;
use dicom::object::{OpenFileOptions, open_file};
use dicom::pixeldata::{
    ConvertOptions, ModalityLutOption, PhotometricInterpretation, PixelDecoder, PixelRepresentation,
};
use printpdf::{RawImage, RawImageData, RawImageFormat};

use crate::error::{Error, Result};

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
    OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .open_file(path)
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
    let obj = open_file(path).map_err(|e| Error::ImageOpen {
        path: path.to_path_buf(),
        reason: e.to_string(),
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

    let dec = obj.decode_pixel_data_frame(frame).map_err(|e| Error::PixelDecode {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;

    let width = dec.columns();
    let height = dec.rows();
    let samples = dec.samples_per_pixel();
    let bits_stored = dec.bits_stored().max(1);
    let signed = dec.pixel_representation() == PixelRepresentation::Signed;

    let map_err = |e: dicom::pixeldata::Error| Error::PixelDecode {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };

    // decode_pixel_data_frame returns a single-frame object, so the frame index
    // into to_vec_frame_with_options is always 0 here.
    if samples > 1 {
        // Colour: lossless 8-bit RGB. Default options perform the photometric
        // conversion (e.g. YBR → RGB).
        let opts = ConvertOptions::new();
        let rgb: Vec<u8> = dec.to_vec_frame_with_options(0, &opts).map_err(map_err)?;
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
            let raw: Vec<i32> = dec.to_vec_frame_with_options(0, &opts).map_err(map_err)?;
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
            let raw: Vec<f64> = dec.to_vec_frame_with_options(0, &opts).map_err(map_err)?;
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
        _ => {
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for &v in raw {
                let m = v * slope + intercept;
                if m < lo {
                    lo = m;
                }
                if m > hi {
                    hi = m;
                }
            }
            if !lo.is_finite() || !hi.is_finite() || hi <= lo {
                (0.0, 1.0)
            } else {
                ((lo + hi) / 2.0, (hi - lo).max(1.0))
            }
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

/// Encode a decoded image to lossless PNG with maximum compression
/// (`Compression::High`). 16-bit grayscale is written big-endian as the PNG
/// spec requires; bit depth and intensity values are preserved exactly.
pub fn encode_png(img: &DecodedImage) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, img.width, img.height);
        encoder.set_compression(png::Compression::High);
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
        let png = encode_png(&img).expect("encode png");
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
