//! MCP tool surface for dicom-mcp.
//!
//! All tools are read-only with respect to the user's imaging: nothing in here
//! ever writes to, moves, or deletes a source DICOM file. Exports (PNG/PDF) are
//! written only to the server's own platform output directory (or an explicit
//! path the caller supplies). Returned metadata is the allow-listed,
//! non-identifying set defined in [`crate::meta`]; patient identifiers and UIDs
//! are never surfaced.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, Content, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo,
    },
    schemars, tool, tool_handler, tool_router,
};
use serde::{Deserialize, Serialize};

use crate::error::{Category, Error};
use crate::imaging::{self, RenderMode, WindowSpec};
use crate::registry::StudyRegistry;
use crate::study::{Series, Study};

#[derive(Clone)]
pub struct DicomServer {
    registry: Arc<StudyRegistry>,
    allowed_roots: Arc<Vec<PathBuf>>,
    #[allow(dead_code)]
    tool_router: ToolRouter<DicomServer>,
}

// ---- response shapes -------------------------------------------------------

#[derive(Serialize)]
struct StudySummary {
    study_id: String,
    study_name: String,
    date: Option<String>,
    modalities: Vec<&'static str>,
    series_count: usize,
    image_count: usize,
    /// Number of attached reports (SR / encapsulated PDF) — get them with get_report.
    report_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    disc: Option<String>,
}

impl From<&Study> for StudySummary {
    fn from(s: &Study) -> Self {
        StudySummary {
            study_id: s.id.clone(),
            study_name: if s.description.is_empty() {
                "(no study description)".into()
            } else {
                s.description.clone()
            },
            date: s.date.clone(),
            modalities: s.modalities(),
            series_count: s.series_count(),
            image_count: s.image_count(),
            report_count: s.reports.len(),
            disc: s.disc_label.clone(),
        }
    }
}

#[derive(Serialize)]
struct ReportSummary {
    report_id: String,
    kind: &'static str,
    title: String,
    date: Option<String>,
}

impl From<&crate::study::ReportRef> for ReportSummary {
    fn from(r: &crate::study::ReportRef) -> Self {
        ReportSummary {
            report_id: r.id.clone(),
            kind: r.kind.label(),
            title: r.title.clone(),
            date: r.date.clone(),
        }
    }
}

#[derive(Serialize)]
struct SeriesSummary {
    series_id: String,
    modality: &'static str,
    modality_code: String,
    series_number: Option<i64>,
    series_name: String,
    image_count: usize,
}

impl From<&Series> for SeriesSummary {
    fn from(s: &Series) -> Self {
        SeriesSummary {
            series_id: s.id.clone(),
            modality: s.modality.label(),
            modality_code: s.modality_code.clone(),
            series_number: s.number,
            series_name: if s.description.is_empty() {
                "(no series description)".into()
            } else {
                s.description.clone()
            },
            image_count: s.image_count(),
        }
    }
}

#[tool_router]
impl DicomServer {
    pub fn new(registry: Arc<StudyRegistry>, allowed_roots: Vec<PathBuf>) -> Self {
        Self {
            registry,
            allowed_roots: Arc::new(allowed_roots),
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "Scan a folder (and ALL its subfolders) for DICOMDIR index files and load every CT, MR, and X-ray (CR/DX/XA/RF) study found, including from a disc copied to disk. Pass the absolute folder path the user gave you. Returns one entry per study with study_id, study_name, date, modalities, series_count, and image_count. Studies persist across restarts. Access is strictly read-only. Other modalities (US, PET, etc.) are intentionally excluded.",
        annotations(title = "Scan folder for studies", read_only_hint = true, open_world_hint = false)
    )]
    async fn scan_folder(
        &self,
        Parameters(args): Parameters<ScanFolderParams>,
    ) -> Result<CallToolResult, McpError> {
        let path = PathBuf::from(&args.path);
        if let Err(e) = self.check_path_allowed(&path) {
            return Ok(domain_error_to_result(e));
        }
        match crate::scan::scan(&path) {
            Ok(report) => {
                let studies = report.studies;
                let added = match self.registry.upsert_many(studies.clone()) {
                    Ok(n) => n,
                    Err(e) => return Ok(domain_error_to_result(e)),
                };
                let summaries: Vec<StudySummary> = studies.iter().map(StudySummary::from).collect();
                tool_ok(&serde_json::json!({
                    "scanned_folders": report.scanned_dirs,
                    "dicomdirs_found": report.dicomdirs.len(),
                    "studies_loaded": summaries.len(),
                    "newly_added": added,
                    "studies": summaries,
                }))
            }
            Err(e) => Ok(domain_error_to_result(e)),
        }
    }

    #[tool(
        description = "List the imaging studies currently loaded on this server (from previous scan_folder calls). Returns study_id, study_name, date, modalities, series_count, image_count per study, newest first. Empty if nothing has been scanned yet.",
        annotations(title = "List studies", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_studies(&self) -> Result<CallToolResult, McpError> {
        let studies = self.registry.list();
        let summaries: Vec<StudySummary> = studies.iter().map(StudySummary::from).collect();
        tool_ok(&serde_json::json!({ "count": summaries.len(), "studies": summaries }))
    }

    #[tool(
        description = "Get the series breakdown of one loaded study. Pass the study_id from scan_folder/list_studies. Returns the study summary plus each series with series_id, modality, series_number, series_name, and image_count.",
        annotations(title = "Get study detail", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_study(
        &self,
        Parameters(args): Parameters<GetStudyParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(study) = self.registry.get(&args.study_id) else {
            return Ok(domain_error_to_result(Error::StudyNotFound(args.study_id)));
        };
        let series: Vec<SeriesSummary> = study.series.iter().map(SeriesSummary::from).collect();
        let reports: Vec<ReportSummary> = study.reports.iter().map(ReportSummary::from).collect();
        tool_ok(&serde_json::json!({
            "study": StudySummary::from(&study),
            "series": series,
            "reports": reports,
        }))
    }

    #[tool(
        description = "Retrieve a report attached to a study. Pass study_id and the report_id from get_study. A DICOM Structured Report (SR) is rendered to readable text and returned inline — this is typically the radiologist's findings/impression, the most useful thing to bring to a doctor. An encapsulated PDF report is written to the server output folder (or output_path) and its path returned. NOTE: a report is the user's own document and may contain their name — it is returned as-is, not anonymized.",
        annotations(title = "Get report", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_report(
        &self,
        Parameters(args): Parameters<GetReportParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(study) = self.registry.get(&args.study_id) else {
            return Ok(domain_error_to_result(Error::StudyNotFound(args.study_id)));
        };
        let Some(report) = study.find_report(&args.report_id) else {
            return Ok(domain_error_to_result(Error::SeriesNotFound {
                study: args.study_id,
                series: args.report_id,
            }));
        };
        match crate::report::load(&report.path) {
            Ok(crate::report::LoadedReport::Text(text)) => tool_ok(&serde_json::json!({
                "report_id": report.id,
                "kind": report.kind.label(),
                "title": report.title,
                "date": report.date,
                "format": "text",
                "text": text,
            })),
            Ok(crate::report::LoadedReport::Document { bytes, mime }) => {
                let ext = if mime.contains("pdf") { "pdf" } else { "bin" };
                let default_name = format!("{}_{}.{ext}", args.study_id, report.id);
                let out = match self.resolve_output(args.output_path.as_deref(), &default_name) {
                    Ok(p) => p,
                    Err(e) => return Ok(domain_error_to_result(e)),
                };
                if let Err(e) = write_output(&out, &bytes) {
                    return Ok(domain_error_to_result(e));
                }
                tool_ok(&serde_json::json!({
                    "report_id": report.id,
                    "kind": report.kind.label(),
                    "title": report.title,
                    "date": report.date,
                    "format": "document",
                    "mime": mime,
                    "output_path": out.display().to_string(),
                    "bytes": bytes.len(),
                }))
            }
            Err(e) => Ok(domain_error_to_result(e)),
        }
    }

    #[tool(
        description = "Get anonymized technical metadata for one image: its position in the series (image N of M), series/modality/seriesName, original dimensions + stored size + pixel type, slice geometry (thickness, location, pixel spacing), acquisition date-time, scanner make/model, and intensity-mapping parameters (rescale slope/intercept, window center/width). Image index is 1-based. NO patient-identifying data is returned. Use view_image if you also want to see the picture.",
        annotations(title = "Get image info", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_image_info(
        &self,
        Parameters(args): Parameters<ImageRefParams>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.resolve(&args.study_id, &args.series_id, args.image) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        match crate::meta::extract(&resolved.path) {
            Ok(meta) => tool_ok(&serde_json::json!({
                "position": resolved.position_json(),
                "metadata": meta,
            })),
            Err(e) => Ok(domain_error_to_result(e)),
        }
    }

    #[tool(
        description = "Render one image as an inline 8-bit PNG preview so it can be looked at and discussed, alongside its anonymized metadata. The preview is window-leveled for visibility and downscaled (default longest side 1024 px) — it is NOT a faithful export; use export_image_png for that. Image index is 1-based. For a multiframe image, pass `frame` (1-based; see number_of_frames in get_image_info). For CT, set `window` to a preset (brain, subdural, stroke, bone, lung, soft-tissue, abdomen, mediastinum, liver, angio), \"default\", or \"auto\", or pass window_center + window_width for a custom window.",
        annotations(title = "View image", read_only_hint = true, open_world_hint = false)
    )]
    async fn view_image(
        &self,
        Parameters(args): Parameters<ViewImageParams>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.resolve(&args.study_id, &args.series_id, args.image) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let max_dim = args.max_dim.unwrap_or(1024).clamp(64, 4096);
        let frame0 = args.frame.unwrap_or(1).saturating_sub(1);
        let window = parse_window(args.window.as_deref(), args.window_center, args.window_width);
        let decoded = match imaging::decode(&resolved.path, RenderMode::Windowed, frame0, &window) {
            Ok(d) => d,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let png = match imaging::encode_preview_png_8bit(&decoded, max_dim) {
            Ok(b) => b,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let meta = crate::meta::extract(&resolved.path).ok();
        let text = serde_json::to_string(&serde_json::json!({
            "position": resolved.position_json(),
            "metadata": meta,
            "preview": {
                "format": "png", "bit_depth": 8, "windowed": true,
                "max_dim": max_dim, "frame": frame0 + 1, "window": format!("{window:?}"),
            },
        }))
        .unwrap_or_default();
        Ok(CallToolResult::success(vec![
            Content::text(text),
            Content::image(crate::b64::encode(&png), "image/png".to_string()),
        ]))
    }

    #[tool(
        description = "Export one image as a lossless PNG, preserving bit depth and intensities. By default (windowed=false) the RAW stored pixel values are written at native bit depth with no rescale/window — the faithful copy that hypo/hyper-intensity analysis needs (16-bit grayscale; signed pixels are shifted by a recorded offset). Set windowed=true to instead write a display window-leveled 16-bit image, optionally choosing a CT preset via `window` (brain/subdural/stroke/bone/lung/soft-tissue/abdomen/mediastinum/liver/angio, or default/auto) or window_center+window_width (window args are ignored when windowed=false). Maximum PNG compression is used. For a multiframe image pass `frame` (1-based). The file is written to the server's output folder (or output_path) and the path returned; the image is NOT sent inline. Image index is 1-based.",
        annotations(title = "Export lossless PNG", read_only_hint = true, open_world_hint = false)
    )]
    async fn export_image_png(
        &self,
        Parameters(args): Parameters<ExportImageParams>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.resolve(&args.study_id, &args.series_id, args.image) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let windowed = args.windowed.unwrap_or(false);
        let mode = if windowed { RenderMode::Windowed } else { RenderMode::RawLossless };
        let frame0 = args.frame.unwrap_or(1).saturating_sub(1);
        let window = parse_window(args.window.as_deref(), args.window_center, args.window_width);
        let decoded = match imaging::decode(&resolved.path, mode, frame0, &window) {
            Ok(d) => d,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let png = match imaging::encode_png(&decoded) {
            Ok(b) => b,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let kind = if windowed { "windowed" } else { "raw" };
        let default_name = format!(
            "{}_{}_img{}_f{}_{kind}.png",
            args.study_id,
            args.series_id,
            args.image,
            frame0 + 1
        );
        let out = match self.resolve_output(args.output_path.as_deref(), &default_name) {
            Ok(p) => p,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        if let Err(e) = write_output(&out, &png) {
            return Ok(domain_error_to_result(e));
        }
        tool_ok(&serde_json::json!({
            "output_path": out.display().to_string(),
            "bytes": png.len(),
            "format": "png",
            "lossless": true,
            "windowed": windowed,
            "frame": frame0 + 1,
            "window": if windowed { Some(format!("{window:?}")) } else { None },
            "bit_depth": match decoded.pixels { imaging::Pixels::Gray16(_) => 16, imaging::Pixels::Rgb8(_) => 8 },
            "applied_offset": decoded.applied_offset,
            "width": decoded.width,
            "height": decoded.height,
        }))
    }

    #[tool(
        description = "Generate a PDF to share with a doctor/specialist, embedding lossless images. Two layouts:\n- \"adjacency\": the selected image (the `image` index) centered, with its series neighbours in a cross — left = previous slice, right = next slice, top = two-back, bottom = two-forward. Any neighbour past the end of the series is shown as a grey placeholder.\n- \"grid\": a contact sheet of the series, or the inclusive 1-based range from..to, laid out in `cols` columns (default 4) with a caption 'YYYY-MM MOD SeriesName Image##' under each.\nImages are window-leveled for viewing but embedded losslessly at native resolution. The PDF is written to the server output folder (or output_path) and the path returned.",
        annotations(title = "Generate PDF", read_only_hint = true, open_world_hint = false)
    )]
    async fn generate_pdf(
        &self,
        Parameters(args): Parameters<GeneratePdfParams>,
    ) -> Result<CallToolResult, McpError> {
        match self.build_pdf(&args) {
            Ok((bytes, default_name, summary)) => {
                let out = match self.resolve_output(args.output_path.as_deref(), &default_name) {
                    Ok(p) => p,
                    Err(e) => return Ok(domain_error_to_result(e)),
                };
                if let Err(e) = write_output(&out, &bytes) {
                    return Ok(domain_error_to_result(e));
                }
                let mut payload = summary;
                payload["output_path"] = serde_json::Value::String(out.display().to_string());
                payload["bytes"] = serde_json::Value::from(bytes.len());
                tool_ok(&payload)
            }
            Err(e) => Ok(domain_error_to_result(e)),
        }
    }

    #[tool(
        description = "Drop every loaded study from the server and clear the persistent state. Does NOT touch the user's DICOM files. Destructive to the loaded set only; requires confirm=true.",
        annotations(title = "Clear loaded studies", read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn clear_studies(
        &self,
        Parameters(args): Parameters<ClearStudiesParams>,
    ) -> Result<CallToolResult, McpError> {
        if !args.confirm {
            return Ok(domain_error_to_result(Error::Internal(
                "clear_studies requires confirm=true".into(),
            )));
        }
        match self.registry.clear() {
            Ok(removed) => tool_ok(&serde_json::json!({ "cleared": removed.len() })),
            Err(e) => Ok(domain_error_to_result(e)),
        }
    }

    #[tool(
        description = "Return this binary's build/version info: dicom-mcp version, git build number + commit, the UTC date-time it was compiled, target triple, and rustc version. Use when the user asks what version they're running or when it was built.",
        annotations(title = "Build info", read_only_hint = true, open_world_hint = false)
    )]
    async fn build_info(&self) -> Result<CallToolResult, McpError> {
        tool_ok(&crate::version::build_info())
    }
}

// ---- internal helpers (non-tool) ------------------------------------------

/// A resolved image reference plus the context needed to caption/position it.
struct Resolved {
    path: PathBuf,
    study: Study,
    series_id: String,
    image_index: usize,
    image_count: usize,
}

impl Resolved {
    fn position_json(&self) -> serde_json::Value {
        let series = self.study.find_series(&self.series_id);
        serde_json::json!({
            "study_id": self.study.id,
            "study_name": self.study.description,
            "series_id": self.series_id,
            "series_name": series.map(|s| s.description.clone()).unwrap_or_default(),
            "series_number": series.and_then(|s| s.number),
            "modality": series.map(|s| s.modality.label()),
            "image": self.image_index,
            "image_count": self.image_count,
            "label": format!("image {}/{}", self.image_index, self.image_count),
        })
    }
}

impl DicomServer {
    fn resolve(&self, study_id: &str, series_id: &str, image: usize) -> Result<Resolved, Error> {
        let study = self
            .registry
            .get(study_id)
            .ok_or_else(|| Error::StudyNotFound(study_id.to_string()))?;
        let series = study
            .find_series(series_id)
            .ok_or_else(|| Error::SeriesNotFound {
                study: study_id.to_string(),
                series: series_id.to_string(),
            })?;
        let count = series.image_count();
        let img = series.image_at(image).ok_or_else(|| Error::ImageOutOfRange {
            series: series_id.to_string(),
            index: image,
            count,
        })?;
        Ok(Resolved {
            path: img.path.clone(),
            series_id: series_id.to_string(),
            image_index: image,
            image_count: count,
            study,
        })
    }

    /// Decode a neighbour for the adjacency layout, or `None` if out of range.
    fn build_pdf(
        &self,
        args: &GeneratePdfParams,
    ) -> Result<(Vec<u8>, String, serde_json::Value), Error> {
        let study = self
            .registry
            .get(&args.study_id)
            .ok_or_else(|| Error::StudyNotFound(args.study_id.clone()))?;
        let series = study
            .find_series(&args.series_id)
            .ok_or_else(|| Error::SeriesNotFound {
                study: args.study_id.clone(),
                series: args.series_id.clone(),
            })?;
        let count = series.image_count();
        let ym = study.date.as_deref().map(year_month).unwrap_or_default();
        let modality = series.modality.label();
        let sname = if series.description.is_empty() { "series" } else { &series.description };
        let window = parse_window(args.window.as_deref(), args.window_center, args.window_width);

        // Decode one (1-based image, 0-based frame) into a captioned tile.
        let decode_tile = |img_idx: usize, frame0: u32, caption: String| -> crate::pdf::Tile {
            match imaging::decode(
                &series.images[img_idx - 1].path,
                RenderMode::Windowed,
                frame0,
                &window,
            ) {
                Ok(img) => crate::pdf::Tile { image: Some(img), caption },
                Err(_) => crate::pdf::Tile::placeholder(format!("{caption} (unreadable)")),
            }
        };

        match args.layout.to_ascii_lowercase().as_str() {
            "adjacency" => {
                let center_idx = args.image.ok_or(Error::InvalidImageRange { from: 0, to: 0 })?;
                if series.image_at(center_idx).is_none() {
                    return Err(Error::ImageOutOfRange {
                        series: args.series_id.clone(),
                        index: center_idx,
                        count,
                    });
                }
                let nframes = imaging::frame_count(&series.images[center_idx - 1].path);
                let center_frame = args.frame.unwrap_or(1);

                // Navigate by FRAME within a multiframe image, otherwise by
                // IMAGE across the series. `step` walks whichever axis applies.
                let multiframe = nframes > 1;
                let (axis_len, anchor) = if multiframe {
                    (nframes as usize, center_frame as usize)
                } else {
                    (count, center_idx)
                };
                if anchor < 1 || anchor > axis_len {
                    return if multiframe {
                        Err(Error::FrameOutOfRange { frame: anchor as u32, count: nframes })
                    } else {
                        Err(Error::ImageOutOfRange {
                            series: args.series_id.clone(),
                            index: anchor,
                            count,
                        })
                    };
                }
                let unit = if multiframe { "Frame" } else { "Image" };
                let tile = |offset: i64| -> crate::pdf::Tile {
                    let pos = anchor as i64 + offset;
                    if pos < 1 || pos as usize > axis_len {
                        return crate::pdf::Tile::placeholder("(end)");
                    }
                    let pos = pos as usize;
                    let caption = format!("{ym} {modality} {sname} {unit}{pos:02}");
                    if multiframe {
                        decode_tile(center_idx, (pos - 1) as u32, caption)
                    } else {
                        decode_tile(pos, 0, caption)
                    }
                };
                let title = format!("{ym} {modality} {sname} — {} {anchor}/{axis_len}", unit.to_lowercase());
                let bytes =
                    crate::pdf::adjacency_pdf(&title, tile(0), tile(-2), tile(2), tile(-1), tile(1))?;
                let name = format!(
                    "{}_{}_adjacency_img{center_idx}_f{center_frame}.pdf",
                    args.study_id, args.series_id
                );
                let summary = serde_json::json!({
                    "layout": "adjacency", "center_image": center_idx, "center_frame": center_frame,
                    "navigated_by": if multiframe { "frame" } else { "image" },
                    "image_count": count, "frame_count": nframes, "format": "pdf",
                });
                Ok((bytes, name, summary))
            }
            "grid" => {
                let cols = args.cols.unwrap_or(4);
                // If an image is named and it's multiframe, the grid is a
                // contact sheet of its FRAMES; otherwise of the series' images.
                let multiframe_img = args
                    .image
                    .filter(|&i| series.image_at(i).is_some())
                    .filter(|&i| imaging::frame_count(&series.images[i - 1].path) > 1);

                let (tiles, from, to, axis_total, title, name, by) =
                    if let Some(img_idx) = multiframe_img {
                        let nframes = imaging::frame_count(&series.images[img_idx - 1].path) as usize;
                        let from = args.from.unwrap_or(1).max(1);
                        let to = args.to.unwrap_or(nframes).min(nframes);
                        if from > to || from > nframes {
                            return Err(Error::InvalidImageRange { from, to });
                        }
                        let tiles: Vec<crate::pdf::Tile> = (from..=to)
                            .map(|f| {
                                decode_tile(
                                    img_idx,
                                    (f - 1) as u32,
                                    format!("{ym} {modality} {sname} Frame{f:02}"),
                                )
                            })
                            .collect();
                        let title = format!("{ym} {modality} {sname} — frames {from}-{to} of {nframes}");
                        let name = format!(
                            "{}_{}_grid_img{img_idx}_f{from}-{to}.pdf",
                            args.study_id, args.series_id
                        );
                        (tiles, from, to, nframes, title, name, "frame")
                    } else {
                        let from = args.from.unwrap_or(1).max(1);
                        let to = args.to.unwrap_or(count).min(count);
                        if from > to || from > count {
                            return Err(Error::InvalidImageRange { from, to });
                        }
                        let tiles: Vec<crate::pdf::Tile> = (from..=to)
                            .map(|i| {
                                decode_tile(i, 0, format!("{ym} {modality} {sname} Image{i:02}"))
                            })
                            .collect();
                        let title = format!("{ym} {modality} {sname} — images {from}-{to} of {count}");
                        let name =
                            format!("{}_{}_grid_{from}-{to}.pdf", args.study_id, args.series_id);
                        (tiles, from, to, count, title, name, "image")
                    };

                let bytes = crate::pdf::grid_pdf(&title, tiles, cols)?;
                let summary = serde_json::json!({
                    "layout": "grid", "by": by, "from": from, "to": to, "total": axis_total,
                    "cols": cols.clamp(1, 8), "format": "pdf",
                });
                Ok((bytes, name, summary))
            }
            other => Err(Error::InvalidLayout(other.to_string())),
        }
    }

    /// Enforce --allowed-root restriction (if any) on a scan path.
    fn check_path_allowed(&self, path: &Path) -> Result<(), Error> {
        if self.allowed_roots.is_empty() {
            return Ok(());
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let ok = self.allowed_roots.iter().any(|root| {
            let r = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            canonical.starts_with(&r)
        });
        if ok {
            Ok(())
        } else {
            Err(Error::PathNotAllowed {
                path: path.to_path_buf(),
                allowed: self.allowed_roots.as_ref().clone(),
            })
        }
    }

    /// Resolve where an export should be written: explicit path, else the
    /// platform output dir + a non-identifying default filename.
    fn resolve_output(&self, explicit: Option<&str>, default_name: &str) -> Result<PathBuf, Error> {
        if let Some(p) = explicit {
            return Ok(PathBuf::from(p));
        }
        let dir = crate::paths::output_dir().ok_or_else(|| {
            Error::Internal("no platform output directory available".into())
        })?;
        Ok(dir.join(default_name))
    }
}

fn year_month(date: &str) -> String {
    // date is normalized YYYY-MM-DD
    date.get(0..7).unwrap_or(date).to_string()
}

/// Build a [`WindowSpec`] from tool args. An explicit center+width wins; else a
/// named preset / "default" / "auto"; else the file's own window. An unknown
/// preset name is passed through and rejected at decode time with a clear hint.
fn parse_window(window: Option<&str>, wc: Option<f64>, ww: Option<f64>) -> WindowSpec {
    if let (Some(center), Some(width)) = (wc, ww) {
        return WindowSpec::Custom { center, width };
    }
    match window.map(|s| s.trim().to_ascii_lowercase()) {
        None => WindowSpec::Default,
        Some(s) if s.is_empty() || s == "default" => WindowSpec::Default,
        Some(s) if s == "auto" => WindowSpec::Auto,
        Some(s) => WindowSpec::Preset(s),
    }
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::OutputWrite {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    std::fs::write(path, bytes).map_err(|e| Error::OutputWrite {
        path: path.to_path_buf(),
        source: e,
    })
}

// ---- tool parameter structs -----------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScanFolderParams {
    /// Absolute path to the folder the user pasted (the folder that contains a
    /// DICOMDIR, or a disc copied to disk). Subfolders are scanned too.
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetStudyParams {
    /// study_id from scan_folder / list_studies.
    pub study_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ImageRefParams {
    pub study_id: String,
    pub series_id: String,
    /// 1-based image index within the series.
    pub image: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ViewImageParams {
    pub study_id: String,
    pub series_id: String,
    /// 1-based image index within the series.
    pub image: usize,
    /// 1-based frame for a multiframe image (default 1). See number_of_frames.
    pub frame: Option<u32>,
    /// CT window preset name (brain/subdural/stroke/bone/lung/soft-tissue/
    /// abdomen/mediastinum/liver/angio), "default", or "auto".
    pub window: Option<String>,
    /// Custom window center (with window_width); overrides `window`.
    pub window_center: Option<f64>,
    /// Custom window width (with window_center).
    pub window_width: Option<f64>,
    /// Longest side of the preview in pixels (default 1024, clamped 64–4096).
    pub max_dim: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExportImageParams {
    pub study_id: String,
    pub series_id: String,
    /// 1-based image index within the series.
    pub image: usize,
    /// false (default) = raw lossless stored values; true = window-leveled 16-bit.
    pub windowed: Option<bool>,
    /// 1-based frame for a multiframe image (default 1).
    pub frame: Option<u32>,
    /// Window preset / "default" / "auto" (only used when windowed=true).
    pub window: Option<String>,
    /// Custom window center (with window_width); only used when windowed=true.
    pub window_center: Option<f64>,
    /// Custom window width (with window_center).
    pub window_width: Option<f64>,
    /// Optional explicit output file path; defaults to the server output folder.
    pub output_path: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GeneratePdfParams {
    pub study_id: String,
    pub series_id: String,
    /// "adjacency" or "grid".
    pub layout: String,
    /// Center image (1-based) for "adjacency". Also selects the image whose
    /// FRAMES a "grid" lays out when that image is multiframe.
    pub image: Option<usize>,
    /// 1-based center frame for "adjacency" on a multiframe image (default 1).
    pub frame: Option<u32>,
    /// Inclusive 1-based range start for "grid" (default 1). Indexes frames
    /// when `image` is a multiframe image, otherwise series images.
    pub from: Option<usize>,
    /// Inclusive 1-based range end for "grid" (default last).
    pub to: Option<usize>,
    /// Columns for the "grid" layout (default 4, clamped 1–8).
    pub cols: Option<usize>,
    /// Window preset / "default" / "auto" applied to all images.
    pub window: Option<String>,
    /// Custom window center (with window_width); overrides `window`.
    pub window_center: Option<f64>,
    /// Custom window width (with window_center).
    pub window_width: Option<f64>,
    /// Optional explicit output file path; defaults to the server output folder.
    pub output_path: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetReportParams {
    pub study_id: String,
    /// report_id from get_study.
    pub report_id: String,
    /// Optional output path for encapsulated-PDF reports; defaults to the
    /// server output folder. Ignored for text (SR) reports.
    pub output_path: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClearStudiesParams {
    /// Must be true; the tool refuses otherwise.
    pub confirm: bool,
}

// ---- result helpers --------------------------------------------------------

fn tool_ok<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let payload =
        serde_json::to_string(value).map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![Content::text(payload)]))
}

/// Convert a domain error into a tool result with `isError: true`, logging it
/// and (for unexpected errors) appending a scrubbed record + offering a report
/// URL. Errors flow through the tool-result channel, never the JSON-RPC error
/// channel, so the model always sees the category + hint.
fn domain_error_to_result(e: Error) -> CallToolResult {
    let category = e.category();
    let kind = e.kind();
    let message = e.to_string();
    let hint = e.hint();

    match category {
        Category::Unexpected => {
            tracing::warn!(error_kind = kind, error_category = category.as_str(), error_message = %message, "tool returned an unexpected error");
            crate::error_log::append_record(&e);
        }
        _ => tracing::info!(error_kind = kind, error_category = category.as_str(), error_message = %message, "tool returned an error"),
    }

    let mut payload = serde_json::json!({
        "kind": kind,
        "category": category.as_str(),
        "message": message,
    });
    if let Some(h) = hint {
        payload["hint"] = serde_json::Value::String(h.to_string());
    }
    if matches!(category, Category::Unexpected) {
        payload["report_url"] = serde_json::Value::String(build_report_url(kind, category.as_str()));
        if let Some(p) = crate::error_log::default_path() {
            payload["error_log_path"] = serde_json::Value::String(p.display().to_string());
        }
    }
    CallToolResult::structured_error(payload)
}

fn build_report_url(kind: &str, category: &str) -> String {
    const REPO: &str = env!("CARGO_PKG_REPOSITORY");
    let version = crate::version::FULL_VERSION;
    let title = format!("Error: {kind} in dicom-mcp v{version}");
    let body = format!(
        "**dicom-mcp version:** {version}\n**Error kind:** {kind}\n**Category:** {category}\n\nPlease describe what you were trying to do. The local error.log (path in `error_log_path`) contains only version + error-kind metadata — no file paths or image data."
    );
    format!(
        "{REPO}/issues/new?title={}&body={}",
        percent_encode(&title),
        percent_encode(&body)
    )
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[tool_handler]
impl ServerHandler for DicomServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_protocol_version(ProtocolVersion::V_2024_11_05)
            .with_instructions(
                "dicom-mcp lets a person read THEIR OWN medical imaging. To start, ask the user for the folder where their imaging lives (often a disc copied to a folder, containing a DICOMDIR) and call scan_folder with that absolute path. It loads CT, MR, and X-ray (CR/DX/XA/RF) studies only, strictly read-only, and replies with the studies found.\n\nThen: list_studies to see what's loaded; get_study for a study's series AND its attached reports; get_image_info for one image's anonymized technical metadata; view_image to actually see a window-leveled preview and discuss it; export_image_png for a lossless full-bit-depth copy; generate_pdf (adjacency or grid layout) to make a document to share with a doctor.\n\nREPORTS: many studies include the radiologist's report as a Structured Report or encapsulated PDF (see report_count / the reports list in get_study). get_report returns SR findings as text inline, or writes an encapsulated PDF to the output folder. The report is the user's OWN document and may contain their name — it is returned as-is (not anonymized), unlike image metadata. It is often the single most useful thing to review and bring to their doctor.\n\nPRIVACY: never returns patient identifiers or UIDs — only technical/anonymized metadata. All exports go to the server's own output folder, never back into the user's imaging.\n\nNOT MEDICAL ADVICE: you can describe what's visible and help the user prepare questions, but you are not a radiologist; always direct diagnostic interpretation to their doctor/specialist.\n\nWhen a tool errors, the result carries `category` (user_input / user_data / unexpected) and often a `hint` — use them to coach the user or, for `unexpected`, optionally offer the `report_url`.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_month_extracts_prefix() {
        assert_eq!(year_month("2024-01-15"), "2024-01");
        assert_eq!(year_month(""), "");
    }

    #[test]
    fn percent_encode_handles_unsafe() {
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("Error: X"), "Error%3A%20X");
    }

    #[test]
    fn parse_window_precedence() {
        // Custom center+width wins over everything.
        assert_eq!(
            parse_window(Some("bone"), Some(40.0), Some(80.0)),
            WindowSpec::Custom { center: 40.0, width: 80.0 }
        );
        assert_eq!(parse_window(None, None, None), WindowSpec::Default);
        assert_eq!(parse_window(Some("default"), None, None), WindowSpec::Default);
        assert_eq!(parse_window(Some("AUTO"), None, None), WindowSpec::Auto);
        assert_eq!(parse_window(Some("Bone"), None, None), WindowSpec::Preset("bone".into()));
        // A lone center without width is not enough for a custom window.
        assert_eq!(parse_window(None, Some(40.0), None), WindowSpec::Default);
    }
}
