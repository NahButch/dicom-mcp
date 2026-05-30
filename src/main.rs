//! dicom-mcp — an MCP server that lets a person read THEIR OWN DICOM imaging.
//!
//! Speaks JSON-RPC over stdio (stdout is reserved for the protocol; all logging
//! goes to stderr and to a rolling file under the platform data directory).
//! Loads CT / MR / X-ray studies via DICOMDIR index files, strictly read-only,
//! and exposes tools to list studies, inspect anonymized image metadata, view
//! and export lossless images, and build PDFs to share with a clinician.

mod b64;
mod dcm;
mod error;
mod error_log;
mod imaging;
mod meta;
mod paths;
mod pdf;
mod registry;
mod scan;
mod study;
mod tools;
mod version;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::registry::StudyRegistry;
use crate::tools::DicomServer;
use crate::version::FULL_VERSION;

const BANNER_RULE: &str = "--------------------------------------------------";

#[derive(Parser)]
#[command(name = "dicom-mcp", version = FULL_VERSION, about = "MCP server for reading your own DICOM imaging (CT/MR/XR), read-only")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the MCP server, speaking JSON-RPC over stdio.
    Serve {
        /// Validate startup (load state) and exit without serving.
        #[arg(long)]
        check: bool,

        /// Disable disk-backed state persistence. Each start is blank.
        #[arg(long)]
        ephemeral: bool,

        /// Path to the state file. Defaults to the OS-standard data location.
        #[arg(long)]
        state_file: Option<PathBuf>,

        /// Restrict scan_folder paths to directories under one of these roots.
        /// Repeatable. Default: no restriction.
        #[arg(long = "allowed-root")]
        allowed_roots: Vec<PathBuf>,
    },
    /// Print build/version info (also available as the `build_info` tool).
    Version,

    /// Scan a folder for DICOMDIRs and print the studies found. A utility/debug
    /// command that exercises the same code path as the `scan_folder` tool,
    /// without starting the MCP server. Strictly read-only.
    Scan {
        /// Folder to scan (the directory containing a DICOMDIR, or a disc).
        path: PathBuf,
        /// Also probe the first image of each series and print its anonymized
        /// technical metadata (validates the pixel/metadata path).
        #[arg(long)]
        probe: bool,
    },

    /// Scan a folder, then export image 1 of the first series of the first
    /// study as lossless PNGs and build both PDF layouts, writing to a chosen
    /// directory. Utility/debug command to validate the export + PDF paths on
    /// real data. Read-only with respect to the source imaging.
    Selftest {
        /// Folder to scan.
        path: PathBuf,
        /// Directory to write the PNG/PDF outputs into.
        #[arg(long, default_value = "selftest-out")]
        out: PathBuf,
    },

    /// Walk a folder and attempt anonymized metadata extraction (and a pixel
    /// decode) on EVERY file, regardless of name/extension — no DICOMDIR
    /// required. Reports per-file ok/skip and timings. Useful for testing
    /// extraction on a folder of loose / random images. Read-only.
    ExtractDir {
        /// Folder to walk.
        path: PathBuf,
        /// Also try a full pixel decode (not just header metadata).
        #[arg(long)]
        decode: bool,
    },
}

fn main() -> ExitCode {
    // Keep the non-blocking file-logger guard alive for the whole process.
    let _guard = init_tracing();

    tracing::info!("dicom-mcp v{FULL_VERSION} starting");

    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            let mut source = std::error::Error::source(&*e);
            while let Some(s) = source {
                tracing::error!("caused by: {s}");
                source = s.source();
            }
            ExitCode::from(1)
        }
    }
}

/// Set up tracing: a rolling daily file in the platform log directory (the
/// "platform-neutral system folder") plus a stderr mirror. stdout is never
/// touched — it carries the MCP protocol.
fn init_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(filter());

    // Best-effort file logging; if the log dir can't be created we still run
    // with stderr only.
    let (file_layer, guard) = match paths::log_dir() {
        Some(dir) if std::fs::create_dir_all(&dir).is_ok() => {
            let appender = tracing_appender::rolling::daily(&dir, "dicom-mcp.log");
            let (nb, guard) = tracing_appender::non_blocking(appender);
            let layer = tracing_subscriber::fmt::layer()
                .with_writer(nb)
                .with_ansi(false)
                .with_filter(filter());
            (Some(layer), Some(guard))
        }
        _ => (None, None),
    };

    tracing_subscriber::registry()
        .with(stderr_layer)
        .with(file_layer)
        .init();

    if let Some(dir) = paths::log_dir() {
        tracing::info!(log_dir = %dir.display(), "file logging enabled");
    }
    guard
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Command::Version => {
            println!("{}", serde_json::to_string_pretty(&version::build_info())?);
            Ok(())
        }
        Command::Scan { path, probe } => run_scan(&path, probe),
        Command::Selftest { path, out } => run_selftest(&path, &out),
        Command::ExtractDir { path, decode } => run_extract_dir(&path, decode),
        Command::Serve {
            check,
            ephemeral,
            state_file,
            allowed_roots,
        } => {
            let state_path = if ephemeral {
                None
            } else {
                state_file.or_else(paths::state_path)
            };
            if let Some(ref p) = state_path {
                tracing::info!(state = %p.display(), "using state file");
            } else {
                tracing::info!("ephemeral mode: no state file");
            }

            let registry = Arc::new(StudyRegistry::new(state_path));
            registry.load_from_disk()?;
            tracing::info!(studies = registry.len(), "state loaded");

            if !allowed_roots.is_empty() {
                tracing::info!(roots = ?allowed_roots, "restricting scan_folder to listed roots");
            }

            emit_startup_header(&registry);

            if check {
                tracing::info!(studies = registry.len(), "--check requested; exiting before serve");
                return Ok(());
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(serve_stdio(registry, allowed_roots))?;
            Ok(())
        }
    }
}

/// Utility command: scan a folder and print the studies (and optionally probe
/// the first image of each series). Read-only.
fn run_scan(path: &std::path::Path, probe: bool) -> Result<(), Box<dyn std::error::Error>> {
    let report = scan::scan(path)?;
    println!(
        "Scanned {} folder(s); found {} DICOMDIR file(s); {} CT/MR/XR study(ies):\n",
        report.scanned_dirs,
        report.dicomdirs.len(),
        report.studies.len()
    );
    for study in &report.studies {
        let name = if study.description.is_empty() { "(no description)" } else { &study.description };
        println!(
            "[{}] {}  {}  — {:?}  ({} series, {} images)",
            study.id,
            study.date.as_deref().unwrap_or("????-??-??"),
            name,
            study.modalities(),
            study.series_count(),
            study.image_count()
        );
        if let Some(d) = &study.disc_label {
            println!("    disc/folder: {d}");
        }
        for series in &study.series {
            let sname = if series.description.is_empty() { "(no description)" } else { &series.description };
            println!(
                "    - [{}] {} #{:<4} {:<32} {} image(s)",
                series.id,
                series.modality.label(),
                series.number.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                sname,
                series.image_count()
            );
            if probe {
                if let Some(img) = series.images.first() {
                    match meta::extract(&img.path) {
                        Ok(m) => println!(
                            "        probe img1: {}  [TS {}]",
                            m.summary.as_deref().unwrap_or("(no summary)"),
                            m.transfer_syntax.as_deref().unwrap_or("?")
                        ),
                        Err(e) => println!("        probe img1 FAILED: {e}"),
                    }
                }
            }
        }
        println!();
    }
    Ok(())
}

/// Utility command: exercise the export + PDF paths on real data.
fn run_selftest(path: &std::path::Path, out: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use crate::imaging::{self, RenderMode};

    let report = scan::scan(path)?;
    let study = report.studies.first().ok_or("no studies found")?;
    let series = study.series.first().ok_or("study has no series")?;
    std::fs::create_dir_all(out)?;
    println!(
        "Selftest on study [{}] series [{}] {} ({} images)\n",
        study.id, series.id, series.description, series.image_count()
    );

    let img_path = &series.images[0].path;

    // 1. Lossless raw PNG.
    let raw = imaging::decode(img_path, RenderMode::RawLossless)?;
    let raw_png = imaging::encode_png(&raw)?;
    let raw_out = out.join("image1_raw.png");
    std::fs::write(&raw_out, &raw_png)?;
    println!(
        "  raw lossless PNG : {} bytes  {}x{}  offset={}  -> {}",
        raw_png.len(), raw.width, raw.height, raw.applied_offset, raw_out.display()
    );

    // 2. Windowed PNG.
    let win = imaging::decode(img_path, RenderMode::Windowed)?;
    let win_png = imaging::encode_png(&win)?;
    let win_out = out.join("image1_windowed.png");
    std::fs::write(&win_out, &win_png)?;
    println!("  windowed PNG     : {} bytes -> {}", win_png.len(), win_out.display());

    // 3. 8-bit preview.
    let prev = imaging::encode_preview_png_8bit(&win, 512)?;
    let prev_out = out.join("image1_preview.png");
    std::fs::write(&prev_out, &prev)?;
    println!("  8-bit preview    : {} bytes -> {}", prev.len(), prev_out.display());

    // 4. Grid PDF (first up to 9 images).
    let to = series.image_count().min(9);
    let mut tiles = Vec::new();
    for i in 1..=to {
        let img = imaging::decode(&series.images[i - 1].path, RenderMode::Windowed)?;
        tiles.push(pdf::Tile { image: Some(img), caption: format!("img{i:02}") });
    }
    let grid = pdf::grid_pdf("Selftest grid", tiles, 3)?;
    let grid_out = out.join("grid.pdf");
    std::fs::write(&grid_out, &grid)?;
    println!("  grid PDF         : {} bytes -> {}", grid.len(), grid_out.display());

    // 5. Adjacency PDF centered on a middle slice.
    let center = (series.image_count() / 2).max(1);
    let tile = |idx: i64| -> pdf::Tile {
        let count = series.image_count() as i64;
        if idx >= 1 && idx <= count {
            match imaging::decode(&series.images[idx as usize - 1].path, RenderMode::Windowed) {
                Ok(img) => pdf::Tile { image: Some(img), caption: format!("img{idx:02}") },
                Err(_) => pdf::Tile::placeholder("(unreadable)"),
            }
        } else {
            pdf::Tile::placeholder("(end)")
        }
    };
    let c = center as i64;
    let adj = pdf::adjacency_pdf("Selftest adjacency", tile(c), tile(c - 2), tile(c + 2), tile(c - 1), tile(c + 1))?;
    let adj_out = out.join("adjacency.pdf");
    std::fs::write(&adj_out, &adj)?;
    println!("  adjacency PDF    : {} bytes -> {}", adj.len(), adj_out.display());

    println!("\nAll export paths succeeded.");
    Ok(())
}

/// Utility command: attempt extraction on every file under a folder. Tests
/// extraction robustness on loose / random images (DICOM and non-DICOM alike).
fn run_extract_dir(path: &std::path::Path, decode: bool) -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;

    // Collect every file, recursively.
    let mut files = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(p),
                Ok(ft) if ft.is_file() => files.push(p),
                _ => {}
            }
        }
    }
    files.sort();
    println!("Found {} file(s) under {}\n", files.len(), path.display());

    let (mut ok, mut skipped) = (0usize, 0usize);
    let overall = Instant::now();
    for f in &files {
        let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("?");
        let t = Instant::now();
        match meta::extract(f) {
            Ok(m) => {
                let ms = t.elapsed().as_millis();
                let mut line = format!(
                    "  OK   {name:<24} {:>5}ms  {}",
                    ms,
                    m.summary.as_deref().unwrap_or("(no summary)")
                );
                if decode {
                    let dt = Instant::now();
                    match imaging::decode(f, imaging::RenderMode::RawLossless) {
                        Ok(img) => {
                            let enc = Instant::now();
                            let png = imaging::encode_png(&img).map(|b| b.len()).unwrap_or(0);
                            line.push_str(&format!(
                                "  [decode {}ms, png {} bytes in {}ms]",
                                dt.elapsed().as_millis(),
                                png,
                                enc.elapsed().as_millis()
                            ));
                        }
                        Err(e) => line.push_str(&format!("  [decode FAILED: {e}]")),
                    }
                }
                println!("{line}");
                ok += 1;
            }
            Err(e) => {
                println!("  SKIP {name:<24}        {} ({})", e.kind(), e.category().as_str());
                skipped += 1;
            }
        }
    }
    println!(
        "\n{ok} extracted, {skipped} skipped, in {} ms total",
        overall.elapsed().as_millis()
    );
    Ok(())
}

fn emit_startup_header(registry: &StudyRegistry) {
    const RULE: &str = "────────────────────────────────────────────────────────────";
    let studies = registry.list();
    let mut h = String::from("\n");
    h.push_str(RULE);
    h.push('\n');
    h.push_str("  ┌─────────┐\n");
    h.push_str("  │  ▣  ▦   │   dicom-mcp\n");
    h.push_str(&format!("  │  ▣  ▦   │   v{FULL_VERSION}\n"));
    h.push_str("  │  ▣  ▦   │   read your own imaging · CT/MR/XR · read-only · stdio\n");
    h.push_str("  └─────────┘\n");
    if studies.is_empty() {
        h.push_str("  Loaded studies — none yet (use scan_folder with your imaging folder)\n");
    } else {
        h.push_str(&format!("  Loaded studies — {}\n", studies.len()));
        for s in &studies {
            let name = if s.description.is_empty() { "(no description)" } else { &s.description };
            h.push_str(&format!(
                "    • [{}]  {}  {}  — {} series, {} images\n",
                s.id,
                s.date.as_deref().unwrap_or("????-??-??"),
                name,
                s.series_count(),
                s.image_count()
            ));
        }
    }
    h.push_str(RULE);
    tracing::info!("{h}");
}

async fn serve_stdio(
    registry: Arc<StudyRegistry>,
    allowed_roots: Vec<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let server = DicomServer::new(registry, allowed_roots);
    tracing::info!("{BANNER_RULE}");
    tracing::info!("dicom-mcp READY — serving MCP over stdio  version={FULL_VERSION}");
    tracing::info!("{BANNER_RULE}");
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    tracing::info!("{BANNER_RULE}");
    tracing::info!("dicom-mcp STOPPED");
    tracing::info!("{BANNER_RULE}");
    Ok(())
}
