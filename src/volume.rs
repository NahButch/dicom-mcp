//! Volume reconstruction: multiplanar reformat (MPR) and maximum-intensity
//! projection (MIP) across a cross-sectional series.
//!
//! A CT (or MR) series is a stack of parallel slices. We assemble the stack
//! into a 3D volume of modality-rescaled values (Hounsfield units for CT), then
//! either pull out a single reformatted plane (axial / coronal / sagittal) or
//! project the maximum value along the through-plane axis over a slab. Output is
//! a windowed grayscale plane at the volume's native grid; the caller corrects
//! the (often anisotropic) physical aspect ratio when rendering.
//!
//! Two source shapes are supported: the common one slice == one file, and a
//! single enhanced multiframe object whose frames are the slices. All access is
//! read-only.

use std::path::{Path, PathBuf};

use dicom::dictionary_std::tags;

use crate::dcm::{float_of, multi_float_of};
use crate::error::{Error, Result};
use crate::imaging;
use crate::study::ImageRef;

/// Cap on total voxels held in memory at once (f32 each → ~480 MB at the cap).
/// Beyond this the caller is told to narrow the slice range with from/to.
const MAX_VOXELS: usize = 120_000_000;

/// The plane a reconstruction is taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    /// In the acquisition plane (the native slices).
    Axial,
    /// Front-to-back: through-axis is the image rows (y).
    Coronal,
    /// Left-to-right: through-axis is the image columns (x).
    Sagittal,
}

impl Plane {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "axial" | "transverse" | "z" => Some(Plane::Axial),
            "coronal" | "frontal" | "y" => Some(Plane::Coronal),
            "sagittal" | "x" => Some(Plane::Sagittal),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Plane::Axial => "axial",
            Plane::Coronal => "coronal",
            Plane::Sagittal => "sagittal",
        }
    }
}

/// Single-plane reformat or maximum-intensity projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection {
    /// One reformatted plane at `index`.
    Slice,
    /// Maximum value along the through-axis over a slab centred on `index`.
    Mip,
}

impl Projection {
    pub fn label(self) -> &'static str {
        match self {
            Projection::Slice => "slice",
            Projection::Mip => "mip",
        }
    }
}

/// A 3D volume of modality-rescaled values, slice index slowest-varying.
struct Volume {
    w: usize, // columns (x)
    h: usize, // rows (y)
    d: usize, // slices (z)
    /// Rescaled values, length w*h*d; index = z*w*h + y*w + x.
    vox: Vec<f32>,
    col_mm: f64,
    row_mm: f64,
    slice_mm: f64,
}

impl Volume {
    #[inline]
    fn at(&self, x: usize, y: usize, z: usize) -> f32 {
        self.vox[z * self.w * self.h + y * self.w + x]
    }
}

/// The result of a reconstruction: the reformatted plane's modality-rescaled
/// values (HU for CT), pre-window, at the native reconstruction grid, plus the
/// geometry the caller needs to window it, render it with correct physical
/// proportions, or export it losslessly.
pub struct Reconstruction {
    pub width: u32,
    pub height: u32,
    /// Rescaled plane values (HU for CT), row-major, length width*height.
    pub values: Vec<f32>,
    /// Physical size of one output pixel along width / height, in millimetres.
    pub px_w_mm: f64,
    pub px_h_mm: f64,
    pub slices_used: usize,
    /// Number of positions along the reconstructed through-axis.
    pub axis_len: usize,
    /// 1-based position used (slice mode) or slab centre (MIP).
    pub index: usize,
    /// Slices actually projected (MIP) or 1 (slice mode).
    pub slab: usize,
}

/// One source slice: where to read it and its position along the stack.
struct SliceRef {
    path: PathBuf,
    frame: u32,
    /// Sort key along the stack (ImagePositionPatient.z, SliceLocation, or order).
    z: f64,
}

/// Build the slice list for a series, honouring an optional 1-based `from..=to`
/// bound. Handles both one-file-per-slice and a single multiframe object.
fn slice_refs(images: &[ImageRef], from: Option<usize>, to: Option<usize>) -> Result<Vec<SliceRef>> {
    if images.is_empty() {
        return Err(Error::Reconstruct("the series has no images".into()));
    }

    // Single multiframe object → its frames are the slices.
    if images.len() == 1 {
        let path = &images[0].path;
        let nframes = imaging::frame_count(path);
        if nframes > 1 {
            let lo = from.unwrap_or(1).max(1);
            let hi = to.unwrap_or(nframes as usize).min(nframes as usize);
            if lo > hi {
                return Err(Error::Reconstruct(format!(
                    "empty frame range {lo}..={hi}"
                )));
            }
            return Ok((lo..=hi)
                .map(|f| SliceRef {
                    path: path.clone(),
                    frame: (f - 1) as u32,
                    z: f as f64,
                })
                .collect());
        }
    }

    let lo = from.unwrap_or(1).max(1);
    let hi = to.unwrap_or(images.len()).min(images.len());
    if lo > hi {
        return Err(Error::Reconstruct(format!("empty slice range {lo}..={hi}")));
    }
    let mut refs = Vec::new();
    for (i, img) in images.iter().enumerate().skip(lo - 1).take(hi - lo + 1) {
        let z = read_z(&img.path).unwrap_or(i as f64);
        refs.push(SliceRef {
            path: img.path.clone(),
            frame: 0,
            z,
        });
    }
    Ok(refs)
}

/// Read a slice's position along the stack: ImagePositionPatient.z, else
/// SliceLocation. `None` if neither is present.
fn read_z(path: &Path) -> Option<f64> {
    let obj = crate::dcm::open_lenient(path, Some(tags::PIXEL_DATA)).ok()?;
    multi_float_of(&obj, tags::IMAGE_POSITION_PATIENT)
        .and_then(|v| v.get(2).copied())
        .or_else(|| float_of(&obj, tags::SLICE_LOCATION))
}

/// Read in-plane pixel spacing `[row_mm, col_mm]` and a best-effort slice
/// spacing from a representative header.
fn read_spacing(path: &Path) -> (f64, f64, Option<f64>) {
    let obj = crate::dcm::open_lenient(path, Some(tags::PIXEL_DATA)).ok();
    let (row_mm, col_mm) = obj
        .as_ref()
        .and_then(|o| multi_float_of(o, tags::PIXEL_SPACING))
        .map(|v| (v.first().copied().unwrap_or(1.0), v.get(1).copied().unwrap_or(1.0)))
        .unwrap_or((1.0, 1.0));
    let slice = obj.as_ref().and_then(|o| {
        float_of(o, tags::SPACING_BETWEEN_SLICES).or_else(|| float_of(o, tags::SLICE_THICKNESS))
    });
    (row_mm, col_mm, slice)
}

/// Assemble the volume by decoding each slice's stored values and applying the
/// modality rescale, sorting slices by position.
fn build_volume(mut refs: Vec<SliceRef>) -> Result<Volume> {
    // Order along the stack; ties keep input order (stable sort).
    refs.sort_by(|a, b| a.z.partial_cmp(&b.z).unwrap_or(std::cmp::Ordering::Equal));

    let (row_mm, col_mm, slice_hdr) = read_spacing(&refs[0].path);

    // Slice spacing: prefer the median gap between sorted positions; fall back
    // to the header value, then 1 mm.
    let mut gaps: Vec<f64> = refs
        .windows(2)
        .map(|w| (w[1].z - w[0].z).abs())
        .filter(|g| *g > 1e-6)
        .collect();
    let slice_mm = if !gaps.is_empty() {
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        gaps[gaps.len() / 2]
    } else {
        slice_hdr.unwrap_or(1.0).abs().max(1e-6)
    };

    let mut w = 0usize;
    let mut h = 0usize;
    let mut vox: Vec<f32> = Vec::new();
    let mut used = 0usize;
    let mut skipped_mismatch = 0usize;

    for r in &refs {
        let vf = match imaging::decode_values(&r.path, r.frame) {
            Ok(v) => v,
            Err(_) => {
                skipped_mismatch += 1;
                continue;
            }
        };
        let (vw, vh) = (vf.width as usize, vf.height as usize);
        if used == 0 {
            w = vw;
            h = vh;
            let total = w
                .checked_mul(h)
                .and_then(|p| p.checked_mul(refs.len()))
                .ok_or_else(|| Error::Reconstruct("volume dimensions overflow".into()))?;
            if total > MAX_VOXELS {
                return Err(Error::Reconstruct(format!(
                    "volume of ~{total} voxels exceeds the {MAX_VOXELS}-voxel limit; narrow the slice range with from/to"
                )));
            }
            vox.reserve(total);
        } else if vw != w || vh != h {
            // A slice with different in-plane dimensions can't join the grid.
            skipped_mismatch += 1;
            continue;
        }
        // Rescale to real-world units (HU for CT) so projections are meaningful.
        vox.extend(vf.stored.iter().map(|&s| (vf.rescaled(s)) as f32));
        used += 1;
    }

    if used == 0 {
        return Err(Error::Reconstruct(
            "no slices could be decoded into a volume".into(),
        ));
    }
    if used < 2 {
        return Err(Error::Reconstruct(
            "need at least 2 parallel slices to reconstruct (this looks like a single image)".into(),
        ));
    }
    if skipped_mismatch > 0 {
        tracing::info!(skipped_mismatch, used, "volume build skipped mismatched slices");
    }

    Ok(Volume {
        w,
        h,
        d: used,
        vox,
        col_mm,
        row_mm,
        slice_mm,
    })
}

/// Extract a single reformatted plane at 1-based `index` (clamped). Returns
/// `(out_w, out_h, px_w_mm, px_h_mm, values)`.
fn extract_slice(vol: &Volume, plane: Plane, index: usize) -> (usize, usize, f64, f64, Vec<f32>) {
    match plane {
        Plane::Axial => {
            let z = (index - 1).min(vol.d - 1);
            let mut out = Vec::with_capacity(vol.w * vol.h);
            for y in 0..vol.h {
                for x in 0..vol.w {
                    out.push(vol.at(x, y, z));
                }
            }
            (vol.w, vol.h, vol.col_mm, vol.row_mm, out)
        }
        Plane::Coronal => {
            let y = (index - 1).min(vol.h - 1);
            // Output axes (x, z); top row = first slice.
            let mut out = Vec::with_capacity(vol.w * vol.d);
            for z in 0..vol.d {
                for x in 0..vol.w {
                    out.push(vol.at(x, y, z));
                }
            }
            (vol.w, vol.d, vol.col_mm, vol.slice_mm, out)
        }
        Plane::Sagittal => {
            let x = (index - 1).min(vol.w - 1);
            // Output axes (y, z).
            let mut out = Vec::with_capacity(vol.h * vol.d);
            for z in 0..vol.d {
                for y in 0..vol.h {
                    out.push(vol.at(x, y, z));
                }
            }
            (vol.h, vol.d, vol.row_mm, vol.slice_mm, out)
        }
    }
}

/// Maximum-intensity projection along the plane's through-axis over a slab of
/// `slab` positions centred on 1-based `index`. Returns the same tuple shape as
/// [`extract_slice`], plus the actual `(slab_used)` via the projected count.
fn extract_mip(
    vol: &Volume,
    plane: Plane,
    index: usize,
    slab: usize,
) -> (usize, usize, f64, f64, Vec<f32>, usize) {
    let axis_len = match plane {
        Plane::Axial => vol.d,
        Plane::Coronal => vol.h,
        Plane::Sagittal => vol.w,
    };
    let slab = slab.clamp(1, axis_len);
    let center0 = (index - 1).min(axis_len - 1);
    let half = slab / 2;
    let a = center0.saturating_sub(half);
    let b = (a + slab - 1).min(axis_len - 1);
    let used = b - a + 1;

    let (out_w, out_h, px_w, px_h, mut out) = match plane {
        Plane::Axial => (vol.w, vol.h, vol.col_mm, vol.row_mm, vec![f32::NEG_INFINITY; vol.w * vol.h]),
        Plane::Coronal => (vol.w, vol.d, vol.col_mm, vol.slice_mm, vec![f32::NEG_INFINITY; vol.w * vol.d]),
        Plane::Sagittal => (vol.h, vol.d, vol.row_mm, vol.slice_mm, vec![f32::NEG_INFINITY; vol.h * vol.d]),
    };

    match plane {
        Plane::Axial => {
            for z in a..=b {
                for y in 0..vol.h {
                    for x in 0..vol.w {
                        let o = y * vol.w + x;
                        out[o] = out[o].max(vol.at(x, y, z));
                    }
                }
            }
        }
        Plane::Coronal => {
            for y in a..=b {
                for z in 0..vol.d {
                    for x in 0..vol.w {
                        let o = z * vol.w + x;
                        out[o] = out[o].max(vol.at(x, y, z));
                    }
                }
            }
        }
        Plane::Sagittal => {
            for x in a..=b {
                for z in 0..vol.d {
                    for y in 0..vol.h {
                        let o = z * vol.h + y;
                        out[o] = out[o].max(vol.at(x, y, z));
                    }
                }
            }
        }
    }
    (out_w, out_h, px_w, px_h, out, used)
}

/// Reconstruct a plane (or MIP) from a series, returning the reformatted plane's
/// rescaled values (pre-window). `index`/`slab` are 1-based and optional (index
/// defaults to the middle of the through-axis; slab defaults to the whole axis
/// for MIP). The caller windows/exports the returned `values`.
#[allow(clippy::too_many_arguments)]
pub fn reconstruct(
    images: &[ImageRef],
    plane: Plane,
    projection: Projection,
    index: Option<usize>,
    slab: Option<usize>,
    from: Option<usize>,
    to: Option<usize>,
) -> Result<Reconstruction> {
    let refs = slice_refs(images, from, to)?;
    let vol = build_volume(refs)?;

    let axis_len = match plane {
        Plane::Axial => vol.d,
        Plane::Coronal => vol.h,
        Plane::Sagittal => vol.w,
    };
    let center = index.unwrap_or(axis_len.div_ceil(2)).clamp(1, axis_len);

    let (out_w, out_h, px_w_mm, px_h_mm, values, slab_used) = match projection {
        Projection::Slice => {
            let (w, h, pw, ph, v) = extract_slice(&vol, plane, center);
            (w, h, pw, ph, v, 1usize)
        }
        Projection::Mip => {
            let slab = slab.unwrap_or(axis_len);
            let (w, h, pw, ph, v, used) = extract_mip(&vol, plane, center, slab);
            (w, h, pw, ph, v, used)
        }
    };

    Ok(Reconstruction {
        width: out_w as u32,
        height: out_h as u32,
        values,
        px_w_mm,
        px_h_mm,
        slices_used: vol.d,
        axis_len,
        index: center,
        slab: slab_used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_parsing() {
        assert_eq!(Plane::parse("AXIAL"), Some(Plane::Axial));
        assert_eq!(Plane::parse("coronal"), Some(Plane::Coronal));
        assert_eq!(Plane::parse("Sagittal"), Some(Plane::Sagittal));
        assert_eq!(Plane::parse("oblique"), None);
    }

    /// Build a synthetic 4×3×5 volume and check plane extraction dimensions and
    /// a known MIP value, with no DICOM I/O.
    fn synthetic_volume() -> Volume {
        let (w, h, d) = (4usize, 3usize, 5usize);
        let mut vox = vec![0f32; w * h * d];
        // Encode each voxel as z*100 + y*10 + x so values are identifiable.
        for z in 0..d {
            for y in 0..h {
                for x in 0..w {
                    vox[z * w * h + y * w + x] = (z * 100 + y * 10 + x) as f32;
                }
            }
        }
        Volume { w, h, d, vox, col_mm: 1.0, row_mm: 1.0, slice_mm: 2.0 }
    }

    #[test]
    fn axial_coronal_sagittal_dims() {
        let v = synthetic_volume();
        let (aw, ah, ..) = extract_slice(&v, Plane::Axial, 1);
        assert_eq!((aw, ah), (4, 3));
        let (cw, ch, _pw, ph, _) = extract_slice(&v, Plane::Coronal, 1);
        assert_eq!((cw, ch), (4, 5)); // (x, z)
        assert_eq!(ph, 2.0); // height is slice spacing
        let (sw, sh, ..) = extract_slice(&v, Plane::Sagittal, 1);
        assert_eq!((sw, sh), (3, 5)); // (y, z)
    }

    /// Manual reconstruction check against a real multiframe file (e.g.
    /// pydicom-data `emri_small.dcm`, a 10-frame MR). Writes axial/coronal/
    /// sagittal + a coronal MIP preview to /tmp. Set DICOM_MCP_RECON_FILE to run.
    #[test]
    fn recon_real_multiframe() {
        let Ok(p) = std::env::var("DICOM_MCP_RECON_FILE") else { return };
        let images = vec![ImageRef {
            index: 1,
            path: PathBuf::from(&p),
            sop_uid: String::new(),
            instance_number: Some(1),
        }];
        for (plane, proj, tag) in [
            (Plane::Axial, Projection::Slice, "axial"),
            (Plane::Coronal, Projection::Slice, "coronal"),
            (Plane::Sagittal, Projection::Slice, "sagittal"),
            (Plane::Coronal, Projection::Mip, "coronal_mip"),
        ] {
            let r = reconstruct(&images, plane, proj, None, None, None, None).expect("reconstruct");
            eprintln!(
                "{tag}: grid {}x{} px_mm {:.2}x{:.2} axis_len={} slices_used={} slab={}",
                r.width, r.height, r.px_w_mm, r.px_h_mm, r.axis_len, r.slices_used, r.slab
            );
            assert!(r.width > 0 && r.height > 0);
            assert_eq!(r.values.len(), (r.width * r.height) as usize);
            let values64: Vec<f64> = r.values.iter().map(|&v| v as f64).collect();
            let gray = imaging::window_rescaled_to_gray16(&values64, None, None);
            let img = imaging::DecodedImage {
                width: r.width,
                height: r.height,
                pixels: imaging::Pixels::Gray16(gray),
                applied_offset: 0,
            };
            let png = imaging::encode_preview_png_8bit_resized(&img, 256, 256).unwrap();
            let _ = std::fs::write(format!("/tmp/recon_{tag}.png"), &png);

            // Lossless 16-bit export paths: raw (HU + offset) and windowed.
            let (raw_gray, offset) = imaging::rescaled_to_gray16_with_offset(&values64);
            let raw_img = imaging::DecodedImage {
                width: r.width,
                height: r.height,
                pixels: imaging::Pixels::Gray16(raw_gray),
                applied_offset: offset,
            };
            let lossless = imaging::encode_png(&raw_img, png::Compression::Fast).unwrap();
            assert_eq!(&lossless[0..8], b"\x89PNG\r\n\x1a\n", "PNG magic");
            assert_eq!(lossless[24], 16, "lossless export must be 16-bit");
            let _ = std::fs::write(format!("/tmp/recon_{tag}_raw16.png"), &lossless);
        }
    }

    /// Manual reconstruction check against the largest multi-file series under a
    /// real folder (exercises z-sorting across separate files). Set
    /// DICOM_MCP_SCAN_DIR to run.
    #[test]
    fn recon_real_multifile() {
        let Ok(dir) = std::env::var("DICOM_MCP_SCAN_DIR") else { return };
        let report = crate::scan::scan(std::path::Path::new(&dir)).expect("scan");
        // Pick the series with the most images across all studies.
        let Some(series) = report
            .studies
            .iter()
            .flat_map(|s| s.series.iter())
            .max_by_key(|s| s.images.len())
        else {
            return;
        };
        eprintln!(
            "largest series: {} {} images",
            series.modality.label(),
            series.images.len()
        );
        if series.images.len() < 2 {
            eprintln!("no multi-slice series available; skipping");
            return;
        }

        // Full series may exceed the voxel cap — verify the guard fires with
        // actionable guidance.
        if let Err(e) = reconstruct(&series.images, Plane::Sagittal, Projection::Slice, None, None, None, None) {
            eprintln!("full-series guard: {e}");
        }

        // Bounded reconstruction (first 200 slices) → a real sagittal reformat.
        let to = series.images.len().min(200);
        let r = reconstruct(
            &series.images,
            Plane::Sagittal,
            Projection::Slice,
            None,
            None,
            Some(1),
            Some(to),
        )
        .expect("bounded reconstruct");
        eprintln!(
            "sagittal[1..={to}]: grid {}x{} px_mm {:.2}x{:.2} slices_used={}",
            r.width, r.height, r.px_w_mm, r.px_h_mm, r.slices_used
        );
        assert!(r.width > 0 && r.height > 0);
        assert_eq!(r.slices_used, to);
        // Bone-window the sagittal CT and write a preview for visual inspection.
        let values64: Vec<f64> = r.values.iter().map(|&v| v as f64).collect();
        let gray = imaging::window_rescaled_to_gray16(&values64, Some(400.0), Some(1800.0));
        let img = imaging::DecodedImage {
            width: r.width,
            height: r.height,
            pixels: imaging::Pixels::Gray16(gray),
            applied_offset: 0,
        };
        // Aspect-correct: square physical pixels, longest side 384.
        let (pw, ph) = (r.width as f64 * r.px_w_mm, r.height as f64 * r.px_h_mm);
        let s = 384.0 / pw.max(ph).max(1.0);
        let png = imaging::encode_preview_png_8bit_resized(
            &img,
            (pw * s).round().max(1.0) as u32,
            (ph * s).round().max(1.0) as u32,
        )
        .unwrap();
        let _ = std::fs::write("/tmp/recon_ct_sagittal.png", &png);
    }

    #[test]
    fn mip_takes_max_along_axis() {
        let v = synthetic_volume();
        // Full-slab axial MIP: max over z is the top slice (z=4 → 400+...).
        let (w, h, _pw, _ph, out, used) = extract_mip(&v, Plane::Axial, 3, 5);
        assert_eq!((w, h), (4, 3));
        assert_eq!(used, 5);
        // voxel (x=3,y=2) max over z = 4*100 + 2*10 + 3 = 423.
        assert_eq!(out[2 * 4 + 3], 423.0);
    }
}
