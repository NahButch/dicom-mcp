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
    /// Present and true only when the modality was inferred from the pixel
    /// signature because the file had no Modality / SOP Class UID.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    modality_inferred: bool,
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
            modality_inferred: s.modality_inferred,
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
        description = "Scan a folder (and ALL its subfolders) and load every CT, MR, and X-ray (CR/DX/XA/RF) study found. Prefers a DICOMDIR index (the standard for discs/exports); if none is present it falls back to reading loose DICOM files directly (.dcm or files with the DICM signature, including extensionless ones) — the common case for portal exports, TCIA downloads, and research sets. Pass the absolute folder path the user gave you. Returns one entry per study with study_id, study_name, date, modalities, series_count, and image_count, plus `mode` (\"dicomdir\" or \"loose\"). Studies persist across restarts. Access is strictly read-only. Other modalities (US, PET, etc.) are intentionally excluded.",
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
                let mode = match report.mode {
                    crate::scan::ScanMode::Dicomdir => "dicomdir",
                    crate::scan::ScanMode::Loose => "loose",
                };
                let mut payload = serde_json::json!({
                    "mode": mode,
                    "scanned_folders": report.scanned_dirs,
                    "dicomdirs_found": report.dicomdirs.len(),
                    "studies_loaded": summaries.len(),
                    "newly_added": added,
                    "studies": summaries,
                });
                if report.mode == crate::scan::ScanMode::Loose {
                    payload["dicom_files_indexed"] = serde_json::json!(report.indexed_files);
                    payload["note"] = serde_json::json!(
                        "No DICOMDIR index was present; studies were reconstructed by reading loose DICOM file headers."
                    );
                }
                // Surface what the scan left out so a thin/empty result is
                // explainable (e.g. an all-ultrasound disc, or a partial copy).
                if !report.skipped.is_clean() {
                    let s = &report.skipped;
                    payload["skipped"] = serde_json::json!({
                        "unreadable_dicomdirs": s.unreadable_dicomdirs,
                        "excluded_series_by_modality": s.excluded_series_by_modality,
                        "unresolved_image_records": s.unresolved_image_records,
                        "missing_referenced_files": s.missing_referenced_files,
                        "unreadable_files": s.unreadable_files,
                        "note": "Excluded modalities are by design (dicom-mcp reads CT/MR/XR only). Missing referenced files usually mean only part of a disc/export was copied — copy the whole folder tree and re-scan. In loose mode, unreadable_files counts candidate files that weren't valid DICOM or lacked a Study UID.",
                    });
                }
                tool_ok(&payload)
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
        // Each series carries a lightweight `representative` block (geometry read
        // from its middle image's header — cheap, no pixel decode) so the model
        // can orient without a per-image round-trip.
        let series: Vec<serde_json::Value> = study
            .series
            .iter()
            .map(|s| {
                let mut v = serde_json::to_value(SeriesSummary::from(s)).unwrap_or_default();
                v["representative"] = representative_meta(s);
                v
            })
            .collect();
        let reports: Vec<ReportSummary> = study.reports.iter().map(ReportSummary::from).collect();

        let mut payload = serde_json::json!({
            "study": StudySummary::from(&study),
            "series": series,
            "reports": reports,
        });

        if !args.thumbnails.unwrap_or(false) {
            return tool_ok(&payload);
        }

        // Thumbnails requested: attach one small window-leveled preview per
        // series (its middle image), capped so a huge study can't flood the
        // response. The `thumbnails` array records the emit order so the model
        // can map each inline image back to its series.
        const MAX_THUMBS: usize = 40;
        let thumb_dim = args.thumb_max_dim.unwrap_or(256).clamp(64, 512);
        let mut contents: Vec<Content> = Vec::new();
        let mut manifest: Vec<serde_json::Value> = Vec::new();
        let mut emitted = 0usize;
        for s in &study.series {
            if emitted >= MAX_THUMBS {
                break;
            }
            let count = s.image_count();
            if count == 0 {
                continue;
            }
            let mid = count.div_ceil(2); // 1-based middle image
            let img = &s.images[mid - 1];
            let thumb = imaging::decode(&img.path, RenderMode::Windowed, 0, &WindowSpec::Default)
                .and_then(|d| imaging::encode_preview_png_8bit(&d, thumb_dim));
            match thumb {
                Ok(png) => {
                    manifest.push(serde_json::json!({
                        "series_id": s.id, "image": mid, "format": "png", "max_dim": thumb_dim,
                    }));
                    contents.push(Content::image(crate::b64::encode(&png), "image/png".to_string()));
                    emitted += 1;
                }
                Err(_) => {
                    manifest.push(serde_json::json!({
                        "series_id": s.id, "image": mid, "thumbnail": false,
                        "note": "could not render a preview for this series",
                    }));
                }
            }
        }
        payload["thumbnails"] = serde_json::Value::Array(manifest);
        if study.series.len() > MAX_THUMBS {
            payload["thumbnails_truncated"] = serde_json::json!({
                "shown": emitted, "series_total": study.series.len(), "cap": MAX_THUMBS,
            });
        }

        let text = serde_json::to_string(&payload)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let mut out = vec![Content::text(text)];
        out.extend(contents);
        Ok(CallToolResult::success(out))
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
        description = "Export one image as a lossless PNG, preserving bit depth and intensities. By default (windowed=false) the RAW stored pixel values are written at native bit depth with no rescale/window — the faithful copy that hypo/hyper-intensity analysis needs (16-bit grayscale; signed pixels are shifted by a recorded offset). Set windowed=true to instead write a display window-leveled 16-bit image, optionally choosing a CT preset via `window` (brain/subdural/stroke/bone/lung/soft-tissue/abdomen/mediastinum/liver/angio, or default/auto) or window_center+window_width (window args are ignored when windowed=false). All output is lossless regardless of `compression`; the level only trades encode speed for file size — \"balanced\" (default, fast), \"fast\", or \"high\"/\"best\" (smallest, slowest — noticeably so on large radiographs). For a multiframe image pass `frame` (1-based). The file is written to the server's output folder (or output_path) and the path returned; the image is NOT sent inline. Image index is 1-based.",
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
        let compression = imaging::parse_compression(args.compression.as_deref());
        let png = match imaging::encode_png(&decoded, compression) {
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
            "compression": format!("{compression:?}"),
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
        description = "Return this binary's build/version info: dicom-mcp version, git build number + commit, the UTC date-time it was compiled, target triple, rustc version, and the allowed_roots restriction (empty = no restriction; otherwise scan_folder only accepts paths under those roots). Use when the user asks what version they're running, when it was built, or which folders can be scanned.",
        annotations(title = "Build info", read_only_hint = true, open_world_hint = false)
    )]
    async fn build_info(&self) -> Result<CallToolResult, McpError> {
        let mut info = crate::version::build_info();
        info["allowed_roots"] = serde_json::Value::Array(
            self.allowed_roots
                .iter()
                .map(|p| serde_json::Value::String(p.display().to_string()))
                .collect(),
        );
        tool_ok(&info)
    }

    #[tool(
        description = "Sample the pixel value at a point in one image. Coordinates are 0-based with the origin at the top-left: x is the column (0..columns-1), y is the row (0..rows-1). Returns the raw stored value and the rescaled value (modality rescale slope/intercept applied) — for CT this rescaled value is in Hounsfield Units (HU). Pass `radius` (pixels, default 0) to also get mean/min/max/std over the surrounding square region (useful for an ROI like a lesion or fluid). Image index is 1-based; for a multiframe image pass `frame` (1-based). Grayscale CT/MR/XR only.",
        annotations(title = "Sample pixel value", read_only_hint = true, open_world_hint = false)
    )]
    async fn sample_pixel(
        &self,
        Parameters(args): Parameters<SamplePixelParams>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.resolve(&args.study_id, &args.series_id, args.image) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let frame0 = args.frame.unwrap_or(1).saturating_sub(1);
        let vf = match imaging::decode_values(&resolved.path, frame0) {
            Ok(v) => v,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        if args.x < 0 || args.y < 0 || args.x as u32 >= vf.width || args.y as u32 >= vf.height {
            return Ok(domain_error_to_result(Error::PixelOutOfRange {
                x: args.x,
                y: args.y,
                width: vf.width,
                height: vf.height,
            }));
        }
        let (x, y) = (args.x as u32, args.y as u32);
        let stored = vf.stored_at(x, y).unwrap_or(0.0);

        let modality = resolved.modality_label();
        let units = value_units(modality);

        let mut payload = serde_json::json!({
            "position": resolved.position_json(),
            "modality": modality,
            "point": { "x": x, "y": y },
            "frame": frame0 + 1,
            "rescale": { "slope": vf.slope, "intercept": vf.intercept },
            "units": units,
            "value": { "stored": stored, "rescaled": vf.rescaled(stored) },
        });

        let radius = args.radius.unwrap_or(0).min(128);
        if radius > 0 {
            let (x0, x1) = (x.saturating_sub(radius), (x + radius).min(vf.width - 1));
            let (y0, y1) = (y.saturating_sub(radius), (y + radius).min(vf.height - 1));
            let mut vals: Vec<f64> = Vec::new();
            for ry in y0..=y1 {
                for rx in x0..=x1 {
                    if let Some(s) = vf.stored_at(rx, ry) {
                        vals.push(vf.rescaled(s));
                    }
                }
            }
            let n = vals.len() as f64;
            let mean = vals.iter().sum::<f64>() / n.max(1.0);
            let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n.max(1.0);
            let min = vals.iter().cloned().fold(f64::INFINITY, f64::min);
            let max = vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            payload["region"] = serde_json::json!({
                "radius": radius,
                "box": { "x0": x0, "y0": y0, "x1": x1, "y1": y1 },
                "samples": vals.len(),
                "units": units,
                "rescaled": { "mean": mean, "min": min, "max": max, "std": var.sqrt() },
            });
        }
        tool_ok(&payload)
    }

    #[tool(
        description = "Measure the straight-line distance between two points in one image. Coordinates are 0-based, origin top-left (x = column, y = row). Returns the distance in pixels and, when the image carries PixelSpacing, in millimetres (real-world size). Useful for sizing a structure for a clinician. Image index is 1-based; for a multiframe image pass `frame` (1-based, used only for bounds against the geometry).",
        annotations(title = "Measure distance", read_only_hint = true, open_world_hint = false)
    )]
    async fn measure_distance(
        &self,
        Parameters(args): Parameters<MeasureDistanceParams>,
    ) -> Result<CallToolResult, McpError> {
        let resolved = match self.resolve(&args.study_id, &args.series_id, args.image) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        let meta = match crate::meta::extract(&resolved.path) {
            Ok(m) => m,
            Err(e) => return Ok(domain_error_to_result(e)),
        };
        // Bounds-check against the image geometry when we know it.
        if let (Some(cols), Some(rows)) = (meta.columns, meta.rows) {
            for (x, y) in [(args.x1, args.y1), (args.x2, args.y2)] {
                if x < 0 || y < 0 || x >= cols || y >= rows {
                    return Ok(domain_error_to_result(Error::PixelOutOfRange {
                        x,
                        y,
                        width: cols.max(0) as u32,
                        height: rows.max(0) as u32,
                    }));
                }
            }
        }
        let dx = (args.x2 - args.x1) as f64;
        let dy = (args.y2 - args.y1) as f64;
        let pixel_distance = (dx * dx + dy * dy).sqrt();

        // PixelSpacing is [row_mm, col_mm]: y maps to row spacing, x to column.
        let mm = match meta.pixel_spacing_mm.as_deref() {
            Some([row_mm, col_mm, ..]) => {
                let ex = dx * col_mm;
                let ey = dy * row_mm;
                Some((ex * ex + ey * ey).sqrt())
            }
            _ => None,
        };
        tool_ok(&serde_json::json!({
            "position": resolved.position_json(),
            "modality": resolved.modality_label(),
            "frame": args.frame.unwrap_or(1),
            "from": { "x": args.x1, "y": args.y1 },
            "to": { "x": args.x2, "y": args.y2 },
            "pixel_distance": pixel_distance,
            "pixel_spacing_mm": meta.pixel_spacing_mm,
            "distance_mm": mm,
            "note": if mm.is_none() {
                Some("This image has no PixelSpacing, so only a pixel distance is available (no real-world size).")
            } else {
                None
            },
        }))
    }

    #[tool(
        description = "Reconstruct a cross-sectional series (a CT or MR slice stack, or a single multiframe object) into a different plane, or project it. Returns an inline 8-bit preview, window-leveled and corrected to the right physical proportions.\n- `plane`: \"axial\" (the native acquisition plane), \"coronal\" (front-to-back), or \"sagittal\" (left-to-right).\n- `projection`: \"slice\" (default) = one reformatted plane at `index`; \"mip\" = maximum-intensity projection along the through-axis over `slab` slices centered on `index` (great for vessels/bones).\n- `index` (1-based) selects the position along the through-axis (default = middle); `slab` sets how many slices a MIP projects (default = all).\n- Optionally bound which series slices are loaded with `from`/`to` (1-based) to cap memory on very large series.\n- CT `window` presets / window_center+window_width apply (default = the file's window, else auto). Needs a grayscale stack of ≥2 parallel slices; a single projection X-ray can't be reconstructed.\n- Set `export: true` (or pass `output_path`) to also write a LOSSLESS 16-bit PNG of the reformatted plane to the output folder (native grid, bit-exact, not aspect-corrected — use the returned pixel_spacing_mm to display proportionally). `raw: true` preserves the reconstructed modality values (HU for CT) via an applied offset instead of window-leveling.",
        annotations(title = "Reconstruct series (MPR/MIP)", read_only_hint = true, open_world_hint = false)
    )]
    async fn reconstruct_series(
        &self,
        Parameters(args): Parameters<ReconstructParams>,
    ) -> Result<CallToolResult, McpError> {
        let Some(study) = self.registry.get(&args.study_id) else {
            return Ok(domain_error_to_result(Error::StudyNotFound(args.study_id)));
        };
        let Some(series) = study.find_series(&args.series_id) else {
            return Ok(domain_error_to_result(Error::SeriesNotFound {
                study: args.study_id,
                series: args.series_id,
            }));
        };
        let Some(plane) = crate::volume::Plane::parse(&args.plane) else {
            return Ok(domain_error_to_result(Error::Reconstruct(format!(
                "unknown plane {:?}: use \"axial\", \"coronal\", or \"sagittal\"",
                args.plane
            ))));
        };
        let projection = match args.projection.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
            None => crate::volume::Projection::Slice,
            Some(s) if s.is_empty() || s == "slice" || s == "mpr" => crate::volume::Projection::Slice,
            Some(s) if s == "mip" || s == "max" => crate::volume::Projection::Mip,
            Some(s) => {
                return Ok(domain_error_to_result(Error::Reconstruct(format!(
                    "unknown projection {s:?}: use \"slice\" or \"mip\""
                ))));
            }
        };

        // Resolve the window to explicit center/width (or auto) up front, reading
        // the series' middle image header for the file's own window on "default".
        let (wc, ww) = match self.resolve_recon_window(series, &args) {
            Ok(v) => v,
            Err(e) => return Ok(domain_error_to_result(e)),
        };

        let recon = match crate::volume::reconstruct(
            &series.images,
            plane,
            projection,
            args.index,
            args.slab,
            args.from,
            args.to,
        ) {
            Ok(r) => r,
            Err(e) => return Ok(domain_error_to_result(e)),
        };

        let values64: Vec<f64> = recon.values.iter().map(|&v| v as f64).collect();

        // Inline preview: window for display, then correct the (often
        // anisotropic) physical aspect — scale so the longest *physical* side
        // maps to max_dim, keeping square real pixels.
        let windowed_gray = imaging::window_rescaled_to_gray16(&values64, wc, ww);
        let display = imaging::DecodedImage {
            width: recon.width,
            height: recon.height,
            pixels: imaging::Pixels::Gray16(windowed_gray),
            applied_offset: 0,
        };
        let max_dim = args.max_dim.unwrap_or(1024).clamp(64, 4096) as f64;
        let (pw, ph) = (recon.width as f64 * recon.px_w_mm, recon.height as f64 * recon.px_h_mm);
        let scale = max_dim / pw.max(ph).max(1.0);
        let out_w = (pw * scale).round().max(1.0) as u32;
        let out_h = (ph * scale).round().max(1.0) as u32;
        let png = match imaging::encode_preview_png_8bit_resized(&display, out_w, out_h) {
            Ok(b) => b,
            Err(e) => return Ok(domain_error_to_result(e)),
        };

        let mut payload = serde_json::json!({
            "study_id": study.id,
            "series_id": series.id,
            "series_name": series.description,
            "modality": series.modality.label(),
            "plane": plane.label(),
            "projection": projection.label(),
            "index": recon.index,
            "axis_len": recon.axis_len,
            "slab": recon.slab,
            "slices_used": recon.slices_used,
            "native_grid": { "width": recon.width, "height": recon.height },
            "pixel_spacing_mm": { "width": recon.px_w_mm, "height": recon.px_h_mm },
            "preview": { "format": "png", "bit_depth": 8, "width": out_w, "height": out_h },
        });

        // Optional lossless 16-bit PNG export of the reformatted plane, at the
        // native (un-resampled) grid so it stays bit-exact. `raw=true` preserves
        // the reconstructed modality values (HU for CT) via an applied offset;
        // otherwise the window-leveled image is written.
        let wants_export = args.export.unwrap_or(false) || args.output_path.is_some();
        if wants_export {
            let raw = args.raw.unwrap_or(false);
            let (gray, applied_offset) = if raw {
                imaging::rescaled_to_gray16_with_offset(&values64)
            } else {
                (imaging::window_rescaled_to_gray16(&values64, wc, ww), 0)
            };
            let export_img = imaging::DecodedImage {
                width: recon.width,
                height: recon.height,
                pixels: imaging::Pixels::Gray16(gray),
                applied_offset,
            };
            let compression = imaging::parse_compression(args.compression.as_deref());
            match imaging::encode_png(&export_img, compression) {
                Ok(bytes) => {
                    let kind = if raw { "raw" } else { "windowed" };
                    let default_name = format!(
                        "{}_{}_{}_{}_{}_{kind}.png",
                        study.id,
                        series.id,
                        plane.label(),
                        projection.label(),
                        recon.index
                    );
                    match self.resolve_output(args.output_path.as_deref(), &default_name) {
                        Ok(out) => {
                            if let Err(e) = write_output(&out, &bytes) {
                                return Ok(domain_error_to_result(e));
                            }
                            payload["export"] = serde_json::json!({
                                "output_path": out.display().to_string(),
                                "bytes": bytes.len(),
                                "format": "png",
                                "bit_depth": 16,
                                "lossless": true,
                                "resampled": false,
                                "mode": kind,
                                "applied_offset": applied_offset,
                                "width": recon.width,
                                "height": recon.height,
                                "note": "Native-grid, bit-exact (not aspect-corrected). Use pixel_spacing_mm to display with correct proportions; subtract applied_offset to recover modality values (HU for CT) in raw mode.",
                            });
                        }
                        Err(e) => return Ok(domain_error_to_result(e)),
                    }
                }
                Err(e) => return Ok(domain_error_to_result(e)),
            }
        }

        let text = serde_json::to_string(&payload).unwrap_or_default();
        Ok(CallToolResult::success(vec![
            Content::text(text),
            Content::image(crate::b64::encode(&png), "image/png".to_string()),
        ]))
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
    /// Modality label of the resolved series ("CT"/"MR"/"XR"), or "?" if gone.
    fn modality_label(&self) -> &'static str {
        self.study
            .find_series(&self.series_id)
            .map(|s| s.modality.label())
            .unwrap_or("?")
    }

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

    /// Resolve a reconstruction's window to explicit `(center, width)` (or
    /// `(None, None)` for auto). On "default" we read the series' middle image
    /// header for the file's own WindowCenter/WindowWidth.
    fn resolve_recon_window(
        &self,
        series: &Series,
        args: &ReconstructParams,
    ) -> Result<(Option<f64>, Option<f64>), Error> {
        match parse_window(args.window.as_deref(), args.window_center, args.window_width) {
            WindowSpec::Custom { center, width } => Ok((Some(center), Some(width))),
            WindowSpec::Auto => Ok((None, None)),
            WindowSpec::Preset(name) => match imaging::preset_window(&name) {
                Some((c, w)) => Ok((Some(c), Some(w))),
                None => Err(Error::InvalidWindow(name)),
            },
            WindowSpec::Default => {
                let count = series.image_count();
                if count == 0 {
                    return Ok((None, None));
                }
                let mid = count.div_ceil(2);
                let meta = crate::meta::extract(&series.images[mid - 1].path).ok();
                Ok((
                    meta.as_ref().and_then(|m| m.window_center),
                    meta.as_ref().and_then(|m| m.window_width),
                ))
            }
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

/// A compact, non-identifying overview of a series, taken from its middle
/// image's header (no pixel decode). Lets the model orient on a study in one
/// call. Returns `null` if the series has no images or the header is unreadable.
fn representative_meta(series: &Series) -> serde_json::Value {
    let count = series.image_count();
    if count == 0 {
        return serde_json::Value::Null;
    }
    let mid = count.div_ceil(2); // 1-based middle image
    let img = &series.images[mid - 1];
    match crate::meta::extract(&img.path) {
        Ok(m) => serde_json::json!({
            "image": mid,
            "rows": m.rows,
            "columns": m.columns,
            "number_of_frames": m.number_of_frames,
            "slice_thickness_mm": m.slice_thickness_mm,
            "pixel_spacing_mm": m.pixel_spacing_mm,
            "summary": m.summary,
        }),
        Err(_) => serde_json::Value::Null,
    }
}

/// Real-world units for a rescaled pixel value, given the series modality. CT
/// is calibrated to Hounsfield Units; for MR/XR the rescaled value is generally
/// uncalibrated relative intensity.
fn value_units(modality: &str) -> &'static str {
    match modality {
        "CT" => "HU (Hounsfield Units)",
        _ => "rescaled intensity (uncalibrated)",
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
    /// When true, also attach a small inline window-leveled preview of each
    /// series' middle image (capped at 40 series) so you can see what each
    /// series is without calling view_image repeatedly. Default false.
    pub thumbnails: Option<bool>,
    /// Longest side of each thumbnail in pixels (default 256, clamped 64–512).
    pub thumb_max_dim: Option<u32>,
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
    /// Lossless PNG compression level: "balanced" (default), "fast", or
    /// "high"/"best". All are lossless; higher = smaller file, slower encode.
    pub compression: Option<String>,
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
pub struct SamplePixelParams {
    pub study_id: String,
    pub series_id: String,
    /// 1-based image index within the series.
    pub image: usize,
    /// 0-based column (x), origin top-left: 0..columns-1.
    pub x: i64,
    /// 0-based row (y), origin top-left: 0..rows-1.
    pub y: i64,
    /// Optional square-region radius in pixels for ROI stats (default 0 = the
    /// single point; clamped to 128).
    pub radius: Option<u32>,
    /// 1-based frame for a multiframe image (default 1).
    pub frame: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MeasureDistanceParams {
    pub study_id: String,
    pub series_id: String,
    /// 1-based image index within the series.
    pub image: usize,
    /// First point, 0-based (x = column, y = row), origin top-left.
    pub x1: i64,
    pub y1: i64,
    /// Second point, 0-based (x = column, y = row), origin top-left.
    pub x2: i64,
    pub y2: i64,
    /// 1-based frame for a multiframe image (default 1).
    pub frame: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReconstructParams {
    pub study_id: String,
    pub series_id: String,
    /// "axial", "coronal", or "sagittal".
    pub plane: String,
    /// "slice" (default, one reformatted plane) or "mip" (max-intensity
    /// projection along the through-axis).
    pub projection: Option<String>,
    /// 1-based position along the plane's through-axis (default = middle). For
    /// MIP this is the slab centre.
    pub index: Option<usize>,
    /// MIP only: number of slices to project (default = all).
    pub slab: Option<usize>,
    /// Optional 1-based first series slice to load into the volume (caps memory).
    pub from: Option<usize>,
    /// Optional 1-based last series slice to load into the volume.
    pub to: Option<usize>,
    /// CT window preset / "default" / "auto" (default = auto to the data).
    pub window: Option<String>,
    /// Custom window center (with window_width); overrides `window`.
    pub window_center: Option<f64>,
    /// Custom window width (with window_center).
    pub window_width: Option<f64>,
    /// Longest side of the preview in pixels (default 1024, clamped 64–4096).
    pub max_dim: Option<u32>,
    /// Also write a lossless 16-bit PNG of the reformatted plane (implied when
    /// output_path is set). Native grid, not aspect-corrected.
    pub export: Option<bool>,
    /// For the export: true = raw reconstructed modality values (HU for CT) via
    /// an applied offset; false (default) = window-leveled.
    pub raw: Option<bool>,
    /// Lossless PNG compression for the export: "balanced" (default)/"fast"/"high".
    pub compression: Option<String>,
    /// Optional explicit output path for the export; defaults to the server
    /// output folder. Setting it implies export=true.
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
                "dicom-mcp lets a person read THEIR OWN medical imaging. To start, ask the user for the folder where their imaging lives (often a disc copied to a folder, containing a DICOMDIR) and call scan_folder with that absolute path. It loads CT, MR, and X-ray (CR/DX/XA/RF) studies only, strictly read-only, and replies with the studies found.\n\nThen: list_studies to see what's loaded; get_study for a study's series AND its attached reports (pass thumbnails=true to also get a small preview of each series at once); get_image_info for one image's anonymized technical metadata; view_image to actually see a window-leveled preview and discuss it; export_image_png for a lossless full-bit-depth copy; generate_pdf (adjacency or grid layout) to make a document to share with a doctor. For quantitative questions, sample_pixel reads the value at a point (Hounsfield Units for CT, with optional ROI mean/min/max) and measure_distance gives a size in millimetres between two points. For a CT/MR slice stack, reconstruct_series reformats it into another plane (coronal/sagittal) or a maximum-intensity projection (MIP).\n\nREPORTS: many studies include the radiologist's report as a Structured Report or encapsulated PDF (see report_count / the reports list in get_study). get_report returns SR findings as text inline, or writes an encapsulated PDF to the output folder. The report is the user's OWN document and may contain their name — it is returned as-is (not anonymized), unlike image metadata. It is often the single most useful thing to review and bring to their doctor.\n\nPRIVACY: never returns patient identifiers or UIDs — only technical/anonymized metadata. All exports go to the server's own output folder, never back into the user's imaging.\n\nNOT MEDICAL ADVICE: you can describe what's visible and help the user prepare questions, but you are not a radiologist; always direct diagnostic interpretation to their doctor/specialist.\n\nWhen a tool errors, the result carries `category` (user_input / user_data / unexpected) and often a `hint` — use them to coach the user or, for `unexpected`, optionally offer the `report_url`.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pick up to `k` representative 1-based indices spread across `count`
    /// images (first, last, and evenly spaced interior).
    fn sample_indices(count: usize, k: usize) -> Vec<usize> {
        if count == 0 {
            return vec![];
        }
        if count <= k {
            return (1..=count).collect();
        }
        if k == 1 {
            return vec![count.div_ceil(2)];
        }
        let mut v: Vec<usize> = (0..k).map(|j| 1 + (j * (count - 1)) / (k - 1)).collect();
        v.dedup();
        v
    }

    /// Filesystem-safe, non-identifying-ish slug from a technical description.
    fn slug(s: &str) -> String {
        let t: String = s
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let t = t.trim_matches('_').to_string();
        t.chars().take(40).collect()
    }

    /// Thorough real-data sweep: scan a folder (DICOMDIR or loose), then export
    /// a sampling of images per series (3 windowed 8-bit previews + 1 lossless
    /// 16-bit raw + a sagittal MPR for CT/MR stacks), pull reports, and write a
    /// MANIFEST.txt. Drives the same code paths the MCP tools use.
    ///   DICOM_MCP_SWEEP_DIR=<src> DICOM_MCP_SWEEP_OUT=<out> \
    ///     cargo test sweep_export -- --ignored --nocapture
    #[test]
    #[ignore = "real-data sweep; set DICOM_MCP_SWEEP_DIR and DICOM_MCP_SWEEP_OUT"]
    fn sweep_export() {
        use crate::imaging::{self, DecodedImage, Pixels, RenderMode, WindowSpec};
        use crate::study::Modality;
        use std::collections::BTreeSet;
        use std::fmt::Write as _;

        let Ok(dir) = std::env::var("DICOM_MCP_SWEEP_DIR") else { return };
        let out = std::env::var("DICOM_MCP_SWEEP_OUT").unwrap_or_else(|_| "/tmp/sweep".to_string());
        let outdir = std::path::PathBuf::from(&out);
        std::fs::create_dir_all(&outdir).expect("mkdir out");

        let report = crate::scan::scan(std::path::Path::new(&dir)).expect("scan");
        let mode = match report.mode {
            crate::scan::ScanMode::Dicomdir => "dicomdir",
            crate::scan::ScanMode::Loose => "loose",
        };
        eprintln!(
            "SCAN mode={mode} dicomdirs={} scanned_dirs={} studies={}",
            report.dicomdirs.len(),
            report.scanned_dirs,
            report.studies.len()
        );

        let mut m = String::new();
        let _ = writeln!(m, "dicom-mcp sweep\nsource: {dir}\nmode: {mode}\nstudies: {}\n", report.studies.len());

        let mut written = 0usize;
        let mut failed = 0usize;
        let mut ts_seen: BTreeSet<String> = BTreeSet::new();
        let win = WindowSpec::Default;

        for study in &report.studies {
            let sdate = study.date.as_deref().unwrap_or("nodate");
            let _ = writeln!(
                m,
                "\nSTUDY {} '{}' {} {:?} — {} series, {} images, {} reports",
                study.id, study.description, sdate, study.modalities(),
                study.series_count(), study.image_count(), study.reports.len()
            );
            eprintln!(
                "STUDY {} {:?} {}series {}img {}rep",
                study.id, study.modalities(), study.series_count(), study.image_count(), study.reports.len()
            );

            for series in &study.series {
                let count = series.image_count();
                if count == 0 {
                    continue;
                }
                let modl = series.modality.label();
                let sno = series.number.unwrap_or(0);
                let sname = slug(if series.description.is_empty() { "series" } else { &series.description });
                let mid = count.div_ceil(2);
                let rep = crate::meta::extract(&series.images[mid - 1].path).ok();
                if let Some(ts) = rep.as_ref().and_then(|r| r.transfer_syntax.clone()) {
                    ts_seen.insert(ts);
                }
                let summary = rep.as_ref().and_then(|r| r.summary.clone()).unwrap_or_default();
                let inferred = if series.modality_inferred { " (modality inferred)" } else { "" };
                let _ = writeln!(m, "  SERIES {} {} #{sno} '{}' — {count} images [{summary}]{inferred}",
                    series.id, modl, series.description);

                // 3 windowed 8-bit previews spread across the series.
                for i in sample_indices(count, 3) {
                    let p = &series.images[i - 1].path;
                    let name = format!("{}_{}_se{:02}_{}_img{:03}_view8.png", study.id, modl, sno, sname, i);
                    match imaging::decode(p, RenderMode::Windowed, 0, &win)
                        .and_then(|d| imaging::encode_preview_png_8bit(&d, 1024))
                    {
                        Ok(png) => {
                            std::fs::write(outdir.join(&name), &png).unwrap();
                            written += 1;
                        }
                        Err(e) => {
                            failed += 1;
                            let _ = writeln!(m, "    [FAIL view img {i}] {e}");
                        }
                    }
                }
                // 1 lossless 16-bit raw export (the faithful copy) for the middle image.
                {
                    let p = &series.images[mid - 1].path;
                    let name = format!("{}_{}_se{:02}_{}_img{:03}_raw16.png", study.id, modl, sno, sname, mid);
                    match imaging::decode(p, RenderMode::RawLossless, 0, &win)
                        .and_then(|d| imaging::encode_png(&d, imaging::parse_compression(Some("fast"))))
                    {
                        Ok(png) => {
                            std::fs::write(outdir.join(&name), &png).unwrap();
                            written += 1;
                        }
                        Err(e) => {
                            failed += 1;
                            let _ = writeln!(m, "    [FAIL raw16] {e}");
                        }
                    }
                }
                // Sagittal MPR for a cross-sectional stack.
                if matches!(series.modality, Modality::Ct | Modality::Mr) && count >= 8 {
                    let to = count.min(180);
                    match crate::volume::reconstruct(
                        &series.images,
                        crate::volume::Plane::Sagittal,
                        crate::volume::Projection::Slice,
                        None, None, Some(1), Some(to),
                    ) {
                        Ok(r) => {
                            let v64: Vec<f64> = r.values.iter().map(|&x| x as f64).collect();
                            let gray = imaging::window_rescaled_to_gray16(&v64, None, None);
                            let im = DecodedImage {
                                width: r.width, height: r.height,
                                pixels: Pixels::Gray16(gray), applied_offset: 0,
                            };
                            let (pw, ph) = (r.width as f64 * r.px_w_mm, r.height as f64 * r.px_h_mm);
                            let s = 1024.0 / pw.max(ph).max(1.0);
                            if let Ok(png) = imaging::encode_preview_png_8bit_resized(
                                &im, (pw * s).round().max(1.0) as u32, (ph * s).round().max(1.0) as u32,
                            ) {
                                let name = format!("{}_{}_se{:02}_{}_SAGITTAL_mpr.png", study.id, modl, sno, sname);
                                std::fs::write(outdir.join(&name), &png).unwrap();
                                written += 1;
                                let _ = writeln!(m, "    MPR sagittal {}x{} from {} slices", r.width, r.height, r.slices_used);
                            }
                        }
                        Err(e) => { let _ = writeln!(m, "    [MPR skipped] {e}"); }
                    }
                }
            }

            // Reports (SR text / encapsulated PDF) — the patient's own document.
            for rp in &study.reports {
                match crate::report::load(&rp.path) {
                    Ok(crate::report::LoadedReport::Text(t)) => {
                        let name = format!("{}_{}_report.txt", study.id, slug(&rp.title));
                        let _ = std::fs::write(outdir.join(&name), t.as_bytes());
                        written += 1;
                        let _ = writeln!(m, "  REPORT(text) {} '{}' [{}] -> {name}", rp.id, rp.title, rp.kind.label());
                    }
                    Ok(crate::report::LoadedReport::Document { bytes, mime }) => {
                        let ext = if mime.contains("pdf") { "pdf" } else { "bin" };
                        let name = format!("{}_{}_report.{ext}", study.id, slug(&rp.title));
                        let _ = std::fs::write(outdir.join(&name), &bytes);
                        written += 1;
                        let _ = writeln!(m, "  REPORT(doc) {} '{}' {} bytes {mime} -> {name}", rp.id, rp.title, bytes.len());
                    }
                    Err(e) => { let _ = writeln!(m, "  [REPORT FAIL {}] {e}", rp.id); }
                }
            }
        }

        let _ = writeln!(m, "\nTransfer syntaxes seen: {ts_seen:?}");
        let _ = writeln!(m, "Files written: {written}, decode failures: {failed}");
        std::fs::write(outdir.join("MANIFEST.txt"), m.as_bytes()).unwrap();
        eprintln!("WROTE {written} files ({failed} decode failures) -> {}", outdir.display());
        eprintln!("transfer syntaxes: {ts_seen:?}");
    }

    #[test]
    fn sample_indices_spread() {
        assert_eq!(sample_indices(0, 3), Vec::<usize>::new());
        assert_eq!(sample_indices(2, 3), vec![1, 2]);
        assert_eq!(sample_indices(3, 3), vec![1, 2, 3]);
        assert_eq!(sample_indices(100, 3), vec![1, 50, 100]);
        assert_eq!(sample_indices(10, 1), vec![5]);
    }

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
    fn value_units_by_modality() {
        assert_eq!(value_units("CT"), "HU (Hounsfield Units)");
        assert!(value_units("MR").contains("uncalibrated"));
        assert!(value_units("XR").contains("uncalibrated"));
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
