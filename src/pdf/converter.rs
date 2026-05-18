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
        // Emit per-page separators so we can rewrite them to ZMCP_PAGE
        // sentinels for citation tracking. Older marker builds expose
        // this as `--paginate_output`; if the binary does not recognise
        // it, conversion fails and the user can switch CONVERTER to
        // pymupdf4llm.
        .arg("--paginate_output")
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
    if let Err(e) = normalize_marker_page_breaks(&final_path) {
        warn!(path=?final_path, error=%e, "could not rewrite marker page breaks; page citations may be absent");
    }
    Ok(ConvertOutcome { md_path: final_path })
}

/// Rewrite marker's `{N}-----...` page-break lines into the universal
/// `<!--ZMCP_PAGE:N-->` sentinel format the splitter understands.
/// In-place; tolerates files that contain no such markers.
fn normalize_marker_page_breaks(md_path: &Path) -> std::io::Result<()> {
    let raw = std::fs::read_to_string(md_path)?;
    let mut out = String::with_capacity(raw.len());
    let mut touched = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(page) = parse_marker_page_break(trimmed) {
            out.push_str(&format!("<!--ZMCP_PAGE:{page}-->"));
            out.push('\n');
            touched = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if touched {
        std::fs::write(md_path, out)?;
    }
    Ok(())
}

/// Recognise marker `--paginate_output` separators of the form
/// `{N}---...---` (any run of dashes). Returns the 1-based page number.
fn parse_marker_page_break(line: &str) -> Option<u32> {
    let rest = line.strip_prefix('{')?;
    let (num, tail) = rest.split_once('}')?;
    let page: u32 = num.parse().ok()?;
    let dashes = tail.trim_start();
    if !dashes.is_empty() && dashes.chars().all(|c| c == '-') {
        Some(page)
    } else {
        None
    }
}

fn run_pymupdf4llm(pdf: &Path, md_path: &Path) -> Result<ConvertOutcome> {
    debug!(?pdf, ?md_path, "invoking pymupdf4llm");
    // page_chunks=True returns List[Dict[text, metadata]] where
    // metadata.page is the 0-based PDF page index. We rejoin chunks
    // separated by a `<!--ZMCP_PAGE:N-->` HTML-comment sentinel that
    // the splitter / section reader use for citation page tracking.
    // 1-based page numbers match Zotero's reader UI.
    let script = format!(
        r#"import pymupdf4llm, pathlib
chunks = pymupdf4llm.to_markdown(r'{pdf}', page_chunks=True)
parts = []
for c in chunks:
    page = (c.get('metadata') or {{}}).get('page')
    if page is None:
        page = 0
    parts.append(f"<!--ZMCP_PAGE:{{int(page)+1}}-->\n\n{{c.get('text','')}}")
pathlib.Path(r'{md}').write_text("\n\n".join(parts))
"#,
        pdf = pdf.display(),
        md = md_path.display(),
    );
    // `ZOTERO_PYTHON` overrides the python binary used to run the
    // pymupdf4llm conversion. PEP 668 prevents `pip install` against
    // Homebrew-managed pythons, so users typically point this at a
    // dedicated venv (e.g. ~/.local/share/zotero-mcp/venv/bin/python).
    let bin = std::env::var("ZOTERO_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let mut cmd = Command::new(&bin);
    cmd.arg("-c")
        .arg(&script)
        .env("OMP_NUM_THREADS", "2")
        .env("MKL_NUM_THREADS", "2")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_with_timeout(cmd, &bin)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_page_break_parses() {
        assert_eq!(parse_marker_page_break("{1}------------"), Some(1));
        assert_eq!(parse_marker_page_break("{42}--"), Some(42));
        assert_eq!(parse_marker_page_break("{42} -----"), Some(42));
    }

    #[test]
    fn non_page_break_lines_ignored() {
        assert_eq!(parse_marker_page_break("regular text"), None);
        assert_eq!(parse_marker_page_break("{1} not dashes"), None);
        assert_eq!(parse_marker_page_break("{}-----"), None);
        assert_eq!(parse_marker_page_break("{abc}-----"), None);
        assert_eq!(parse_marker_page_break("{1}"), None);
    }

    #[test]
    fn normalize_marker_rewrites_page_breaks() {
        let mut p = std::env::temp_dir();
        p.push(format!("zmcp-marker-norm-{}.md", std::process::id()));
        std::fs::write(
            &p,
            "head\n{1}------------\nbody1\n{2}------------\nbody2\n",
        )
        .unwrap();
        normalize_marker_page_breaks(&p).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).ok();
        assert!(out.contains("<!--ZMCP_PAGE:1-->"));
        assert!(out.contains("<!--ZMCP_PAGE:2-->"));
        assert!(!out.contains("{1}------------"));
    }
}
