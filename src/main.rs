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
mod report;
mod scan;
mod study;
mod tools;
mod version;
mod volume;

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
    // Default to info, but silence the C OpenJPEG decoder's per-frame chatter
    // ("Main header has been correctly decoded.") which otherwise floods logs
    // on every JPEG 2000 frame.
    let filter =
        || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,jpeg2k=warn"));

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
