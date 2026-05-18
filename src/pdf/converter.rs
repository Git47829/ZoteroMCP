//! Shell out to marker / pymupdf4llm for first-time PDF → Markdown conversion.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::config::Converter;
use crate::error::{Result, ZoteroError};

#[derive(Debug, Clone)]
pub struct ConvertOutcome {
    pub md_path: PathBuf,
}

/// Hard wall-clock cap on any converter subprocess. Prevents a runaway
/// marker/pymupdf4llm from holding RAM until OOM-kill.
const CONVERTER_TIMEOUT: Duration = Duration::from_secs(600);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Return cached `.md` path if present; otherwise run the configured
/// converter, write its output beside the PDF and return that path.
pub fn convert(pdf_path: &Path, cache_dir: &Path, converter: Converter) -> Result<ConvertOutcome> {
    let stem = pdf_path
        .file_stem()
        .ok_or_else(|| ZoteroError::Pdf {
            path: pdf_path.display().to_string(),
            reason: "no file stem".into(),
        })?
        .to_string_lossy()
        .into_owned();

    // Output dir mirrors the PDF's parent under cache_dir if the two
    // diverge; otherwise the cache lives alongside the PDF.
    let out_dir = pdf_path
        .parent()
        .filter(|p| p.starts_with(cache_dir) || cache_dir == *p)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| cache_dir.to_path_buf());
    std::fs::create_dir_all(&out_dir).map_err(ZoteroError::Io)?;

    let md_path = out_dir.join(format!("{stem}.md"));
    if md_path
        .metadata()
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
    {
        debug!(path=?md_path, "converter cache hit");
        return Ok(ConvertOutcome { md_path });
    }

    match converter {
        Converter::None => Err(ZoteroError::Converter("no converter configured".into())),
        Converter::Marker => run_marker(pdf_path, &out_dir, &md_path),
        Converter::PyMuPdf4Llm => run_pymupdf4llm(pdf_path, &md_path),
    }
}

fn run_marker(pdf: &Path, out_dir: &Path, expected_md: &Path) -> Result<ConvertOutcome> {
    // `marker_single` is the per-file CLI (pipx-installed alongside the
    // broken `marker` batch script). Override via `MARKER_BIN` env var.
    let bin = std::env::var("MARKER_BIN").unwrap_or_else(|_| "marker_single".to_string());
    debug!(?pdf, ?out_dir, %bin, "invoking marker");
    let mut cmd = Command::new(&bin);
    cmd.arg(pdf)
        .arg("--output_dir")
        .arg(out_dir)
        .arg("--output_format")
        .arg("markdown")
        .arg("--disable_image_extraction")
        .arg("--disable_multiprocessing")
        .arg("--disable_tqdm")
        // Cap PyTorch/OpenMP/MKL fan-out so the python subprocess does
        // not try to use every core + balloon RSS proportionally.
        .env("OMP_NUM_THREADS", "2")
        .env("MKL_NUM_THREADS", "2")
        .env("TOKENIZERS_PARALLELISM", "false")
        .env("PYTORCH_MPS_HIGH_WATERMARK_RATIO", "0.0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_with_timeout(cmd, &bin)?;

    if !output.status.success() {
        return Err(ZoteroError::Converter(format!(
            "{bin} exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    // marker_single writes {out_dir}/{stem}/{stem}.md by default.
    let stem = pdf.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let nested = out_dir.join(&stem).join(format!("{stem}.md"));
    let final_path = if nested.exists() {
        nested
    } else if expected_md.exists() {
        expected_md.to_path_buf()
    } else {
        return Err(ZoteroError::Converter(format!("{bin} produced no .md")));
    };
    Ok(ConvertOutcome { md_path: final_path })
}

fn run_pymupdf4llm(pdf: &Path, md_path: &Path) -> Result<ConvertOutcome> {
    debug!(?pdf, ?md_path, "invoking pymupdf4llm");
    let script = format!(
        "import pymupdf4llm, pathlib; pathlib.Path(r'{}').write_text(pymupdf4llm.to_markdown(r'{}'))",
        md_path.display(),
        pdf.display()
    );
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(&script)
        .env("OMP_NUM_THREADS", "2")
        .env("MKL_NUM_THREADS", "2")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_with_timeout(cmd, "python3")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(stderr=%stderr, "pymupdf4llm failed");
        return Err(ZoteroError::Converter(format!(
            "pymupdf4llm exited {}: {}",
            output.status, stderr.trim()
        )));
    }
    Ok(ConvertOutcome { md_path: md_path.to_path_buf() })
}

struct TimedOutput {
    status: std::process::ExitStatus,
    stderr: Vec<u8>,
}

/// Spawn the command, poll `try_wait` until exit or `CONVERTER_TIMEOUT`,
/// and kill the child on timeout. stderr is captured fully; stdout is
/// drained but discarded.
fn run_with_timeout(mut cmd: Command, bin: &str) -> Result<TimedOutput> {
    let mut child: Child = cmd
        .spawn()
        .map_err(|e| ZoteroError::Converter(format!("{bin} not runnable: {e}")))?;

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if start.elapsed() >= CONVERTER_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ZoteroError::Converter(format!(
                        "{bin} timed out after {}s; process killed",
                        CONVERTER_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                return Err(ZoteroError::Converter(format!("{bin} wait failed: {e}")));
            }
        }
    };

    let mut stderr = Vec::new();
    if let Some(mut s) = child.stderr.take() {
        use std::io::Read;
        let _ = s.read_to_end(&mut stderr);
    }
    // Drain stdout too so the pipe doesn't linger; discarded.
    if let Some(mut s) = child.stdout.take() {
        use std::io::Read;
        let mut sink = Vec::new();
        let _ = s.read_to_end(&mut sink);
    }
    Ok(TimedOutput { status, stderr })
}
