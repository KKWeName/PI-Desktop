//! Optional system `rg` backend for the Grep tool.
//!
//! Codex prefers `rg` when the machine has it. PI-Desktop keeps Grep as the
//! model-facing contract (budgets, newest-first, scoped ignore) and uses a
//! direct `rg` exec as the fast path when a binary is on the user PATH.
//! Spawn failures and `rg` exit 2 fall back to the in-process searcher so a
//! missing or broken install never changes the tool's public shape.

use super::hashline::ToolError;
use super::search_budget::{stopped, SearchBudget};
use super::{clip_chars, display_tool_path, grep_output, BUDGET_SEARCH, MAX_LINE_CHARS};
use crate::workspace::ToolRoot;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Cap on `rg --json` stdout so a pathological tree cannot fill host memory
/// before we apply the Grep result budget.
const RG_STDOUT_CAP: usize = 8 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(20);

pub(super) struct SystemGrep<'a> {
    pub budget: &'a SearchBudget,
    pub pattern: &'a str,
    pub search_dir: &'a Path,
    pub workspace_root: &'a Path,
    /// Root whose `.pi-desktopignore` applies (workspace root, or the search
    /// root for scratch/external searches).
    pub ignore_root: &'a Path,
    pub root_kind: ToolRoot,
    pub scoped: bool,
    pub include: Option<&'a str>,
    pub mode: &'a str,
    pub case_insensitive: bool,
    pub head_limit: usize,
}

#[cfg(test)]
thread_local! {
    static TEST_RG: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub struct TestRgGuard;

#[cfg(test)]
pub fn current_test_rg() -> Option<PathBuf> {
    TEST_RG.with(|rg| rg.borrow().clone())
}

#[cfg(test)]
pub fn install_test_rg(path: PathBuf) -> TestRgGuard {
    TEST_RG.with(|rg| *rg.borrow_mut() = Some(path));
    TestRgGuard
}

#[cfg(test)]
impl Drop for TestRgGuard {
    fn drop(&mut self) {
        TEST_RG.with(|rg| *rg.borrow_mut() = None);
    }
}

/// Only an unavailable or broken backend returns Ok(None). A deliberate stop
/// must never start another scan under the same lease.
pub(super) fn try_system_rg(req: SystemGrep<'_>) -> Result<Option<Value>, ToolError> {
    req.budget.check()?;
    let Some(rg) = resolve_rg() else {
        return Ok(None);
    };
    grep_with_rg(&rg, req)
}

fn resolve_rg() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_RG.with(|rg| rg.borrow().clone())
    }
    #[cfg(not(test))]
    {
        if std::env::var_os("PI_DESKTOP_DISABLE_RG").is_some() {
            return None;
        }
        if let Some(overridden) = std::env::var_os("PI_DESKTOP_RG") {
            let path = PathBuf::from(overridden);
            return path.is_file().then_some(path);
        }
        crate::tools::shell::find_user_program("rg")
    }
}

fn grep_with_rg(rg: &Path, req: SystemGrep<'_>) -> Result<Option<Value>, ToolError> {
    let mut args: Vec<String> = vec!["--json".into(), "--no-config".into(), "--hidden".into()];
    // Per-file cap: content never needs more than headLimit hits from one file.
    // count mode needs the real per-file total, so it is left unbounded.
    if req.mode == "filesWithMatches" {
        args.push("--max-count".into());
        args.push("1".into());
    } else if req.mode == "content" {
        // One extra match lets the host set `truncated` the same way the
        // in-process path peeks past headLimit.
        args.push("--max-count".into());
        args.push(req.head_limit.saturating_add(1).to_string());
    }
    if req.case_insensitive {
        args.push("-i".into());
    }
    if req.scoped {
        args.push("--no-ignore-parent".into());
    }
    args.extend(super::ignore_rules::rg_args(req.ignore_root, req.scoped));
    if let Some(include) = req.include {
        args.push("--glob".into());
        args.push(include.to_string());
    }
    args.push("-e".into());
    args.push(req.pattern.to_string());
    args.push("--".into());
    args.push(req.search_dir.to_string_lossy().into_owned());

    let mut command = Command::new(rg);
    command
        .args(&args)
        // `--ignore-file` patterns are matched relative to the working
        // directory, so anchor it at the ignore root.
        .current_dir(req.ignore_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Some(output) = capture(&mut command, req.budget)? else {
        return Ok(None);
    };
    let mut parsed = BTreeMap::new();
    for line in output.split(|byte| *byte == b'\n') {
        req.budget.check()?;
        let Ok(raw) = std::str::from_utf8(line) else {
            return Ok(None);
        };
        consume_rg_line(raw, req.search_dir, &mut parsed);
    }
    build_result(req, parsed).map(Some)
}

/// The owner is inside the reader scope so even an early return or unwind
/// closes the writer before the scope joins a blocked pipe read.
struct RunningRg(Option<Child>);

impl Drop for RunningRg {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // A wrapper may have passed stdout to its own child.
            #[cfg(unix)]
            let _ = super::process_group::signal(child.id(), libc::SIGKILL);
            #[cfg(windows)]
            let _ = super::terminate_windows_process_tree(child.id());
            let _ = child.kill();
            if let Err(error) = child.wait() {
                tracing::warn!(%error, "failed to reap rg");
            }
        }
    }
}

fn read_output(stdout: impl Read) -> io::Result<Vec<u8>> {
    // Bound the read itself, not just complete JSON lines. A single match
    // (or a broken executable with no newlines) can exceed the entire cap.
    let mut bytes = Vec::new();
    stdout
        .take(RG_STDOUT_CAP as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn capture(command: &mut Command, budget: &SearchBudget) -> Result<Option<Vec<u8>>, ToolError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    std::thread::scope(|scope| {
        budget.check()?;
        let Ok(child) = command.spawn() else {
            return Ok(None);
        };
        let mut running = RunningRg(Some(child));
        let child = running.0.as_mut().unwrap();
        let Some(stdout) = child.stdout.take() else {
            return Err(stopped("Could not capture rg output"));
        };
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("rg-stdout".into())
            .spawn_scoped(scope, move || {
                let _ = tx.send(read_output(stdout));
            })
            .map_err(|_| stopped("Could not start the rg output reader"))?;
        let bytes = loop {
            budget.check()?;
            match rx.recv_timeout(POLL) {
                Ok(Ok(bytes)) => break bytes,
                Err(RecvTimeoutError::Timeout) => continue,
                _ => return Err(stopped("Could not read rg output")),
            }
        };
        if bytes.len() > RG_STDOUT_CAP {
            return Err(stopped("Search exceeded the 8 MiB rg output limit"));
        }
        // EOF is not exit. Keep checking the same deadline if a process
        // closes stdout and keeps running. try_wait reaps on success.
        loop {
            budget.check()?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    running.0 = None;
                    return Ok(matches!(status.code(), Some(0 | 1)).then_some(bytes));
                }
                Ok(None) => std::thread::sleep(POLL),
                Err(_) => return Err(stopped("Could not wait for rg")),
            }
        }
    })
}

struct FileHits {
    mtime: SystemTime,
    lines: Vec<(usize, String, bool)>,
}

// Skip rg's potentially huge submatch arrays rather than allocating a JSON
// object tree for every occurrence on a single line.
#[derive(serde::Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    data: MatchData,
}

#[derive(serde::Deserialize)]
struct MatchData {
    path: TextField,
    line_number: Option<u64>,
    lines: Option<TextField>,
}

#[derive(serde::Deserialize)]
struct TextField {
    text: Option<String>,
}

fn consume_rg_line(line: &str, search_dir: &Path, parsed: &mut BTreeMap<PathBuf, FileHits>) {
    let Ok(Event { kind, data }) = serde_json::from_str(line) else {
        return;
    };
    if kind != "match" {
        return;
    }
    let path_text = data.path.text.unwrap_or_default();
    if path_text.is_empty() {
        return;
    }
    let mut path = PathBuf::from(path_text);
    if path.is_relative() {
        path = search_dir.join(path);
    }
    // Belt and braces for the security denylist: `.env.*` cannot be expressed
    // as an rg exclude glob without flipping the run into whitelist mode.
    if super::ignore_rules::is_sensitive_path(&path) {
        return;
    }
    let line_no = data.line_number.unwrap_or(0) as usize;
    let text = data
        .lines
        .and_then(|lines| lines.text)
        .unwrap_or_default()
        .trim_end_matches('\n')
        .trim_end_matches('\r')
        .to_string();
    let (text, clipped) = clip_chars(text, MAX_LINE_CHARS);
    let mtime = std::fs::metadata(&path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .unwrap_or(UNIX_EPOCH);
    let entry = parsed.entry(path).or_insert_with(|| FileHits {
        mtime,
        lines: Vec::new(),
    });
    entry.lines.push((line_no, text, clipped));
}

fn build_result(
    req: SystemGrep<'_>,
    parsed: BTreeMap<PathBuf, FileHits>,
) -> Result<Value, ToolError> {
    req.budget.check()?;
    let mut files: Vec<(PathBuf, FileHits)> = parsed.into_iter().collect();
    files.sort_by(|a, b| b.1.mtime.cmp(&a.1.mtime).then_with(|| a.0.cmp(&b.0)));

    let mut hits: Vec<Value> = Vec::new();
    let mut counts: Vec<Value> = Vec::new();
    let mut matched_files: Vec<String> = Vec::new();
    let mut total_matches = 0_usize;
    let mut clipped_lines = 0_usize;
    let mut bytes = 0_usize;
    let mut truncated = false;

    'files: for (path, file) in files {
        req.budget.check()?;
        let shown = display_tool_path(req.root_kind, req.workspace_root, &path);
        let file_matches = file.lines.len();
        if file_matches == 0 {
            continue;
        }
        match req.mode {
            "content" => {
                for (line_no, text, clipped) in file.lines {
                    req.budget.check()?;
                    if clipped {
                        clipped_lines += 1;
                    }
                    bytes += shown.len() + text.len() + 48;
                    if hits.len() >= req.head_limit || bytes > BUDGET_SEARCH.max_bytes {
                        truncated = true;
                        break 'files;
                    }
                    hits.push(json!({
                        "path": shown,
                        "line": line_no,
                        "text": text,
                    }));
                    total_matches += 1;
                }
                matched_files.push(shown);
            }
            "filesWithMatches" => {
                total_matches += file_matches;
                matched_files.push(shown);
                if matched_files.len() >= req.head_limit {
                    truncated = true;
                    break;
                }
            }
            _ => {
                total_matches += file_matches;
                matched_files.push(shown.clone());
                counts.push(json!({ "path": shown, "count": file_matches }));
                if matched_files.len() >= req.head_limit {
                    truncated = true;
                    break;
                }
            }
        }
    }

    req.budget.check()?;
    Ok(grep_output(
        req.mode,
        hits,
        counts,
        matched_files,
        total_matches,
        clipped_lines,
        truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_match_line_is_clipped_and_crlf_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let long = format!("needle{}\r\n", "!".repeat(MAX_LINE_CHARS + 8));
        let event = json!({
            "type": "match",
            "data": {
                "path": { "text": file.to_string_lossy() },
                "line_number": 3,
                "lines": { "text": long },
            }
        });
        let mut parsed = BTreeMap::new();
        consume_rg_line(&event.to_string(), dir.path(), &mut parsed);
        let hits = parsed.get(&file).expect("file recorded");
        assert_eq!(hits.lines.len(), 1);
        assert_eq!(hits.lines[0].0, 3);
        assert_eq!(hits.lines[0].1.chars().count(), MAX_LINE_CHARS);
        assert!(hits.lines[0].2);
        assert!(!hits.lines[0].1.contains('\r'));
    }
}
