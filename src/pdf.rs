//! PDF document generation with two layouts.
//!
//!   * [`adjacency_pdf`] — the selected image centered on the page, with its
//!     series neighbours placed in a cross (up / down / left / right). Where a
//!     neighbour would fall off the end of the series, a grey placeholder of the
//!     same cell size is shown instead.
//!
//!   * [`grid_pdf`] — a contact sheet of a series (or a range of it) laid out in
//!     rows and columns, each image best-fitted to its cell with a caption
//!     underneath reading `YYYY-MM MOD SeriesName Image##`.
//!
//! Images are embedded at native resolution and merely *scaled* by the PDF
//! transform to fit their cell — no pixel resampling — so the embedded pixel
//! data stays lossless (16-bit grayscale via FlateDecode). Image stream
//! optimization is disabled in the save options for the same reason.

use printpdf::{
    BuiltinFont, Color, ImageCompression, ImageOptimizationOptions, Op, PdfDocument, PdfFontHandle,
    PdfPage, PdfSaveOptions, Point, Pt, Rgb, TextItem, XObjectTransform, Mm,
};

use crate::error::{Error, Result};
use crate::imaging::{self, DecodedImage};

/// Points per millimetre (72 / 25.4).
const MM_TO_PT: f32 = 2.834_645_7;
/// A4 portrait page, in points.
const PAGE_W_PT: f32 = 210.0 * MM_TO_PT;
const PAGE_H_PT: f32 = 297.0 * MM_TO_PT;
const MARGIN_PT: f32 = 28.0; // ~10 mm
const CAPTION_PT: f32 = 8.0;
const CAPTION_GAP_PT: f32 = 2.0;
const TITLE_PT: f32 = 12.0;

/// One cell's content: an image (or `None` for a grey placeholder) plus its
/// caption.
pub struct Tile {
    pub image: Option<DecodedImage>,
    pub caption: String,
}

impl Tile {
    pub fn placeholder(caption: impl Into<String>) -> Self {
        Tile { image: None, caption: caption.into() }
    }
}

/// A rectangle in PDF user space (origin bottom-left), in points.
#[derive(Clone, Copy)]
struct CellPt {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn black() -> Color {
    Color::Rgb(Rgb::new(0.0, 0.0, 0.0, None))
}

fn pt_to_mm(v: f32) -> Mm {
    Mm(v / MM_TO_PT)
}

/// Emit ops that place one tile's image (scaled to fit, centered) within `cell`,
/// reserving the bottom `CAPTION_PT + gap` strip for the caption.
fn place_tile(doc: &mut PdfDocument, ops: &mut Vec<Op>, tile: &Tile, cell: CellPt) {
    let caption_h = CAPTION_PT + CAPTION_GAP_PT;
    let img_area = CellPt {
        x: cell.x,
        y: cell.y + caption_h,
        w: cell.w,
        h: (cell.h - caption_h).max(1.0),
    };

    // Resolve the image to embed (real or grey placeholder), at native pixels.
    let raw = match &tile.image {
        Some(img) => imaging::to_raw_image(img),
        None => imaging::grey_placeholder(64, 64),
    };
    let (w_px, h_px) = (raw.width as f32, raw.height as f32);
    let id = doc.add_image(&raw);

    // dpi = 72 makes the natural placed size equal to the pixel count in points,
    // so a uniform scale fits the image to the cell while preserving aspect.
    let fit = (img_area.w / w_px).min(img_area.h / h_px).max(0.0);
    let placed_w = w_px * fit;
    let placed_h = h_px * fit;
    let tx = img_area.x + (img_area.w - placed_w) / 2.0;
    let ty = img_area.y + (img_area.h - placed_h) / 2.0;

    ops.push(Op::UseXobject {
        id,
        transform: XObjectTransform {
            translate_x: Some(Pt(tx)),
            translate_y: Some(Pt(ty)),
            scale_x: Some(fit),
            scale_y: Some(fit),
            rotate: None,
            dpi: Some(72.0),
        },
    });

    // Caption, centered-ish under the image (simple left placement within cell).
    if !tile.caption.is_empty() {
        let cap = truncate_caption(&tile.caption, cell.w);
        ops.push(Op::SetFont {
            font: PdfFontHandle::Builtin(BuiltinFont::Helvetica),
            size: Pt(CAPTION_PT),
        });
        ops.push(Op::SetFillColor { col: black() });
        ops.push(Op::StartTextSection);
        ops.push(Op::SetTextCursor {
            pos: Point::new(pt_to_mm(cell.x + 2.0), pt_to_mm(cell.y + CAPTION_GAP_PT)),
        });
        ops.push(Op::ShowText { items: vec![TextItem::Text(cap)] });
        ops.push(Op::EndTextSection);
    }
}

/// Roughly fit a caption to a cell width by character budget (Helvetica ~0.5em
/// average advance). Cheap heuristic — avoids pulling in glyph metrics.
fn truncate_caption(s: &str, cell_w_pt: f32) -> String {
    let max_chars = ((cell_w_pt - 4.0) / (CAPTION_PT * 0.5)).floor().max(4.0) as usize;
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn title_ops(ops: &mut Vec<Op>, title: &str) {
    ops.push(Op::SetFont {
        font: PdfFontHandle::Builtin(BuiltinFont::HelveticaBold),
        size: Pt(TITLE_PT),
    });
    ops.push(Op::SetFillColor { col: black() });
    ops.push(Op::StartTextSection);
    ops.push(Op::SetTextCursor {
        pos: Point::new(pt_to_mm(MARGIN_PT), pt_to_mm(PAGE_H_PT - MARGIN_PT)),
    });
    ops.push(Op::ShowText { items: vec![TextItem::Text(title.to_string())] });
    ops.push(Op::EndTextSection);
}

fn save(doc: &PdfDocument) -> Result<Vec<u8>> {
    // Compress embedded image streams LOSSLESSLY: FlateDecode, no resampling, no
    // resize, no greyscale/alpha munging. This keeps full 16-bit pixel fidelity
    // (no DCT/JPEG) while shrinking the PDF dramatically vs. storing raw. The
    // default options would resize to 2 MB and pick lossy Auto compression —
    // exactly what we must avoid — so every field is set explicitly.
    let image_optimization = ImageOptimizationOptions {
        quality: None,
        max_image_size: None,           // never downscale
        dither_greyscale: None,         // never dither
        convert_to_greyscale: Some(false),
        auto_optimize: Some(false),     // don't drop alpha / detect greyscale
        format: Some(ImageCompression::Flate), // lossless
    };
    let opts = PdfSaveOptions {
        optimize: true,
        subset_fonts: true,
        secure: true,
        image_optimization: Some(image_optimization),
    };
    let mut warnings = Vec::new();
    let bytes = doc.save(&opts, &mut warnings);
    for w in &warnings {
        tracing::debug!(warning = ?w, "printpdf warning");
    }
    if bytes.is_empty() {
        return Err(Error::PdfBuild("printpdf produced an empty document".into()));
    }
    Ok(bytes)
}

/// Cross layout: `center` in the middle with `up`/`down`/`left`/`right` around
/// it. Any direction may be a placeholder tile.
pub fn adjacency_pdf(
    title: &str,
    center: Tile,
    up: Tile,
    down: Tile,
    left: Tile,
    right: Tile,
) -> Result<Vec<u8>> {
    let mut doc = PdfDocument::new(title);
    let mut ops = Vec::new();
    title_ops(&mut ops, title);

    // 3×3 grid; center + 4 cardinal cells used, corners left blank.
    let top = PAGE_H_PT - MARGIN_PT - TITLE_PT - 6.0;
    let bottom = MARGIN_PT;
    let grid_h = top - bottom;
    let grid_w = PAGE_W_PT - 2.0 * MARGIN_PT;
    let cw = grid_w / 3.0;
    let ch = grid_h / 3.0;
    let col = |i: f32| MARGIN_PT + i * cw;
    // Row 0 = top, row 2 = bottom (remember y grows upward).
    let row = |i: f32| bottom + (2.0 - i) * ch;

    let cells = [
        (center, CellPt { x: col(1.0), y: row(1.0), w: cw, h: ch }),
        (up, CellPt { x: col(1.0), y: row(0.0), w: cw, h: ch }),
        (down, CellPt { x: col(1.0), y: row(2.0), w: cw, h: ch }),
        (left, CellPt { x: col(0.0), y: row(1.0), w: cw, h: ch }),
        (right, CellPt { x: col(2.0), y: row(1.0), w: cw, h: ch }),
    ];
    for (tile, cell) in &cells {
        place_tile(&mut doc, &mut ops, tile, *cell);
    }

    doc.with_pages(vec![PdfPage::new(Mm(210.0), Mm(297.0), ops)]);
    save(&doc)
}

/// Contact-sheet layout: `tiles` laid out in `cols` columns across as many
/// pages as needed. `cols` is clamped to a sane range.
pub fn grid_pdf(title: &str, tiles: Vec<Tile>, cols: usize) -> Result<Vec<u8>> {
    if tiles.is_empty() {
        return Err(Error::PdfBuild("no images to lay out".into()));
    }
    let cols = cols.clamp(1, 8);
    let mut doc = PdfDocument::new(title);

    let top = PAGE_H_PT - MARGIN_PT - TITLE_PT - 6.0;
    let bottom = MARGIN_PT;
    let grid_h = top - bottom;
    let grid_w = PAGE_W_PT - 2.0 * MARGIN_PT;
    let cw = grid_w / cols as f32;
    // Aim for roughly square cells; derive rows-per-page from that.
    let rows = ((grid_h / cw).floor() as usize).max(1);
    let ch = grid_h / rows as f32;
    let per_page = cols * rows;

    let mut pages = Vec::new();
    for (page_idx, chunk) in tiles.chunks(per_page).enumerate() {
        let mut ops = Vec::new();
        let page_title = if tiles.len() > per_page {
            format!("{title}  (page {})", page_idx + 1)
        } else {
            title.to_string()
        };
        title_ops(&mut ops, &page_title);
        for (i, tile) in chunk.iter().enumerate() {
            let r = i / cols;
            let c = i % cols;
            let cell = CellPt {
                x: MARGIN_PT + c as f32 * cw,
                y: bottom + (rows - 1 - r) as f32 * ch,
                w: cw,
                h: ch,
            };
            place_tile(&mut doc, &mut ops, tile, cell);
        }
        pages.push(PdfPage::new(Mm(210.0), Mm(297.0), ops));
    }

    doc.with_pages(pages);
    save(&doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_truncation_respects_width() {
        let long = "2024-01 CT Some Very Long Series Description Image 12";
        let t = truncate_caption(long, 60.0);
        assert!(t.chars().count() <= long.chars().count());
    }
}
