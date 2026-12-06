//! `modern-tara hook`: a Claude Code `PostToolUse` hook. It reads the hook's
//! JSON from stdin and, for an `Edit`, `Write` or `MultiEdit` of a js, css
//! or python file in a git work tree, scans that file's changed
//! lines against HEAD (an untracked file whole) with the repository's
//! waivers, the way `scan` with no range does, but with git's status and
//! diff asked about that one path (the repository's file listing is still
//! read, for the stacks' config files) and TypeScript linted without type
//! information. High-confidence
//! `modern` findings come out as one JSON object on stdout whose
//! `additionalContext` names them.
//!
//! It always exits 0 (exit 2 would block Claude Code) and never writes to
//! stderr. Whatever goes wrong (unreadable input, a git or `modern-tara.toml`
//! error, a stack that fails, the time budget running out, a panic) ends in
//! no output and a line in the hook log.

use crate::change;
use crate::cli;
use crate::copy;
use crate::git::{Git, PathState};
use crate::report::{Confidence, Finding, Kind, Status};
use crate::stacks;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The tools whose `tool_input.file_path` names the file they changed.
const EDIT_TOOLS: [&str; 3] = ["Edit", "Write", "MultiEdit"];

/// The stacks worth running on every edit: none builds the project (Rust, Go,
/// C#), and each can find a high-confidence `modern` construct (`PowerShell`
/// cannot: its WMI rule is `low`, its syntax check `baseline`).
const FAST: [&str; 3] = ["js", "css", "python"];

/// The whole run's budget in seconds, unless `MODERN_TARA_HOOK_TIMEOUT` says otherwise.
const DEFAULT_BUDGET_SECS: u64 = 45;
const BUDGET_ENV: &str = "MODERN_TARA_HOOK_TIMEOUT";
const LOG_ENV: &str = "MODERN_TARA_HOOK_LOG";

/// How much longer than what is left of the budget a stack tool may run: the
/// budget always runs out first, so its log line names the cause (a tool's
/// own timeout would say "raise --timeout", which the hook has not).
const TOOL_GRACE: Duration = Duration::from_secs(2);

/// A run slower than this is logged with its time and its stacks' times.
const SLOW_RUN: Duration = Duration::from_secs(5);

/// A log past this size is moved to `<log>.1`, replacing the one before.
const LOG_LIMIT: u64 = 1 << 20;

/// Longest message in one log line, in characters.
const LOG_LINE_CHARS: usize = 4000;

/// Debug builds only, for the tests: `main` or `worker` makes that thread
/// panic, to show where a panic ends up.
const PANIC_ENV: &str = "MODERN_TARA_HOOK_PANIC";

/// Findings listed one per line; the rest are counted.
const LISTED: usize = 10;

/// Longest finding message in the context, in characters.
const MESSAGE_CHARS: usize = 400;

/// Longest stdin read: a Write of a large file carries its text in the payload.
const STDIN_LIMIT: u64 = 64 << 20;

/// The edited file once the payload named it, for every log line after that.
static FILE: OnceLock<String> = OnceLock::new();

/// Runs the hook; the exit code is always 0.
pub fn run(extra: &[String]) -> i32 {
    let started = Instant::now();
    // Every panic, on any thread, goes to the log instead of stderr.
    std::panic::set_hook(Box::new(|info| log(&format!("panic: {info}"))));
    let _ = std::panic::catch_unwind(|| guarded(extra, started));
    0
}

/// The scan runs on its own thread; this one waits for it at most the
/// budget, then gives up (the tools end with the process, see
/// [`crate::proc::stop_children`]). A run stopped that way leaves its temp
/// folder behind, and a later run's sweep removes it.
fn guarded(extra: &[String], started: Instant) {
    test_panic("main");
    if !extra.is_empty() {
        log(&format!("arguments after `hook` are ignored: {}", extra.join(" ")));
    }
    let (budget, note) = budget(std::env::var_os(BUDGET_ENV).as_deref());
    if let Some(note) = note {
        log(&note);
    }
    let deadline = started.checked_add(budget);
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::Builder::new().name("modern-tara-hook".into()).spawn(move || {
        test_panic("worker");
        let _ = tx.send(work(deadline, started));
    });
    if let Err(e) = worker {
        log(&format!("cannot start the scan thread: {e}"));
        return;
    }
    match rx.recv_timeout(budget) {
        Ok(Some(text)) => emit(&text),
        // Nothing to say, or the scan thread panicked (the panic hook logged it).
        Ok(None) | Err(RecvTimeoutError::Disconnected) => {}
        Err(RecvTimeoutError::Timeout) => {
            log(&format!("stopped: the scan took longer than the {}s budget ({BUDGET_ENV})", budget.as_secs()));
            crate::proc::stop_children();
        }
    }
}

/// The text to print, or `None`; every failure is logged here.
fn work(deadline: Option<Instant>, started: Instant) -> Option<String> {
    let outcome = read_stdin().and_then(|raw| edited_file(&raw, &std::env::current_dir().unwrap_or_default())).and_then(|file| match file {
        Some(file) => {
            let _ = FILE.set(file.to_string_lossy().into_owned());
            locate(&file)?.map_or(Ok(None), |edited| scan(&edited, deadline, started))
        }
        None => Ok(None),
    });
    outcome.unwrap_or_else(|e| {
        log(&e);
        None
    })
}

/// Debug builds only: a panic on purpose when [`PANIC_ENV`] names `thread`.
fn test_panic(thread: &str) {
    let asked = cfg!(debug_assertions) && std::env::var_os(PANIC_ENV).is_some_and(|v| v == thread);
    assert!(!asked, "{PANIC_ENV}={thread}");
}

fn read_stdin() -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    std::io::stdin().lock().take(STDIN_LIMIT).read_to_end(&mut raw).map_err(|e| format!("cannot read stdin: {e}"))?;
    Ok(raw)
}

/// The file the payload's edit tool changed, absolute (a relative
/// `file_path` is taken from the payload's `cwd`, else from `here`). `None`
/// for another tool or a notebook; an error for input that is not a
/// `PostToolUse` payload or an edit without a path.
fn edited_file(raw: &[u8], here: &Path) -> Result<Option<PathBuf>, String> {
    let payload: Value = serde_json::from_slice(raw).map_err(|e| format!("stdin is not the hook's JSON: {e}"))?;
    let Some(payload) = payload.as_object() else { return Err("stdin is not a JSON object".into()) };
    if let Some(event) = payload.get("hook_event_name").and_then(Value::as_str)
        && event != "PostToolUse"
    {
        return Err(format!("called for {event}: modern-tara hook is a PostToolUse hook"));
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or_default();
    if !EDIT_TOOLS.contains(&tool) {
        return Ok(None);
    }
    let input = payload.get("tool_input");
    if input.and_then(|i| i.get("notebook_path")).is_some() {
        return Ok(None);
    }
    let Some(path) = input.and_then(|i| i.get("file_path")).and_then(Value::as_str).filter(|p| !p.trim().is_empty()) else {
        return Err(format!("{tool} without tool_input.file_path"));
    };
    let path = PathBuf::from(path);
    if path.is_absolute() {
        return Ok(Some(path));
    }
    let base = payload.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).map_or_else(|| here.to_path_buf(), PathBuf::from);
    Ok(Some(base.join(path)))
}

/// The edited file in its repository.
#[derive(Debug)]
struct Edited {
    /// The top level of its work tree, as git prints it.
    top: PathBuf,
    /// Its path there as git names it, with `/`.
    rel: String,
    stacks: Vec<&'static str>,
    state: PathState,
}

/// Where `file` sits in git, or `None` when the hook leaves it alone: a
/// stack that is not fast (or none), no such file, a link on the way that
/// leads out of the work tree, outside a git work tree, ignored by git, as
/// HEAD has it (no changed line, so no scan to start), or untracked where no
/// scan lists it ([`left_alone`]).
fn locate(file: &Path) -> Result<Option<Edited>, String> {
    let name = file.file_name().map_or_default(|n| n.to_string_lossy().into_owned());
    let stacks = stacks::stacks_of(&name);
    if stacks.is_empty() || stacks.iter().any(|s| !FAST.contains(s)) || !file.is_file() {
        return Ok(None);
    }
    let Some(dir) = file.parent() else { return Ok(None) };
    // Both in their long, real-case form, links resolved.
    let long_file = copy::real_path(file).to_string_lossy().into_owned();
    if leads_out(file, &long_file) {
        return Ok(None);
    }
    let exe = crate::git_exe().ok_or("git not found")?;
    let Some(top) = Git::toplevel(&exe, &copy::real_path(dir), false)? else { return Ok(None) };
    let Some(rel) = change::strip_dir(&long_file, &copy::real_path(&top).to_string_lossy()).filter(|r| !r.is_empty()) else { return Ok(None) };
    let state = Git { exe, repo: top.clone(), safe: false }.path_state(&rel)?;
    if left_alone(&top, &state) {
        return Ok(None);
    }
    let (PathState::Untracked(rel) | PathState::Changed { name: rel, .. }) = &state else { return Ok(None) };
    Ok(Some(Edited { top, rel: rel.clone(), stacks, state }))
}

/// Whether a link on the way leads `file` (its real path `real`) out of the
/// work tree its path is written in: the nearest folder above it, by name,
/// that holds `.git`. Its git state would be another tree's.
fn leads_out(file: &Path, real: &str) -> bool {
    let written = by_name(file);
    written
        .ancestors()
        .skip(1)
        .find(|d| d.join(".git").exists())
        .is_some_and(|tree| change::strip_dir(real, &copy::real_path(tree).to_string_lossy()).is_none())
}

/// `path` with `.` and `..` resolved by name, the way it was written.
fn by_name(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Whether git's word on the file leaves it alone: ignored, as HEAD has it,
/// or untracked in a folder no scan lists (a dependency folder such as
/// `node_modules`, or build output: `target` next to a `Cargo.toml`, `bin`
/// or `obj` next to a .NET project). A tracked file is a source wherever it
/// is, as in `scan`.
fn left_alone(top: &Path, state: &PathState) -> bool {
    match state {
        PathState::Unchanged | PathState::Ignored => true,
        PathState::Untracked(rel) => change::in_skip_dir(rel) || change::is_build_output(top, rel),
        PathState::Changed { .. } => false,
    }
}

/// `scan` with no range on this one file and its stacks, each tool limited
/// to what is left of the budget (and [`TOOL_GRACE`]). A stack error is an
/// error (no output); a stack that was skipped or left the file unscanned is
/// logged, and so is a run slower than [`SLOW_RUN`].
fn scan(edited: &Edited, deadline: Option<Instant>, started: Instant) -> Result<Option<String>, String> {
    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()).max(Duration::from_secs(1)).saturating_add(TOOL_GRACE));
    let opts = cli::Opts {
        repo: edited.top.clone(),
        files: vec![edited.rel.clone()],
        stacks: Some(edited.stacks.iter().map(ToString::to_string).collect()),
        timeout: left,
        quiet: true,
        hook: Some(edited.state.clone()),
        ..cli::Opts::default()
    };
    let scanned = crate::run_scan(&opts);
    let took = started.elapsed();
    if took > SLOW_RUN {
        let times = match &scanned {
            Ok(s) => s.reports.iter().map(|r| format!("{} {:.1}s", r.stack, Duration::from_millis(r.duration_ms).as_secs_f64())).collect::<Vec<_>>().join(", "),
            Err(_) => edited.stacks.join(", "),
        };
        log(&format!("slow: the run took {:.1}s ({times})", took.as_secs_f64()));
    }
    let scanned = scanned?;
    for r in &scanned.reports {
        match r.status {
            Status::Error => return Err(format!("{} failed: {}", r.stack, r.messages.join(" "))),
            Status::Skipped => log(&format!("{} skipped: {}", r.stack, r.messages.join(" "))),
            Status::Ok => {
                for (file, why) in &r.unscanned {
                    log(&format!("{} left {file} unscanned: {why}", r.stack));
                }
            }
        }
    }
    let findings: Vec<&Finding> = scanned.findings.iter().filter(|f| f.file == edited.rel).collect();
    Ok(context(&edited.rel, &findings))
}

/// The `additionalContext` text: the high-confidence `modern` findings, at
/// most [`LISTED`] of them one per line, then one line counting the
/// low-confidence and the `needs-newer` ones, if any. `None` without a
/// high-confidence `modern` finding.
fn context(rel: &str, findings: &[&Finding]) -> Option<String> {
    let high: Vec<&&Finding> = findings.iter().filter(|f| f.stops_gate()).collect();
    if high.is_empty() {
        return None;
    }
    let mut text = format!("modern-tara: {} high-confidence modern finding(s) in {rel} on changed lines — apply the named construct now:", high.len());
    for f in high.iter().take(LISTED) {
        let message = clip(&one_line(&f.message), MESSAGE_CHARS);
        let _ = write!(text, "\n{}:{} {}", f.file, f.line, f.rule);
        if !message.is_empty() {
            let _ = write!(text, ": {message}");
        }
    }
    if high.len() > LISTED {
        let _ = write!(text, "\n… and {} more", high.len() - LISTED);
    }
    let needs_newer = findings.iter().filter(|f| f.kind == Kind::NeedsNewer).count();
    let low = findings.iter().filter(|f| f.confidence == Confidence::Low && f.kind != Kind::NeedsNewer).count();
    let mut also = Vec::new();
    if low > 0 {
        also.push(format!("{low} low-confidence finding(s)"));
    }
    if needs_newer > 0 {
        also.push(format!("{needs_newer} needs-newer finding(s)"));
    }
    if !also.is_empty() {
        let _ = write!(text, "\nAlso on changed lines, not listed: {}.", also.join(", "));
    }
    Some(text)
}

/// The one JSON object Claude Code reads from a `PostToolUse` hook.
fn emit(text: &str) {
    let doc = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}});
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{doc}");
    let _ = out.flush();
}

/// The budget `MODERN_TARA_HOOK_TIMEOUT` sets (whole seconds, at least 1),
/// and a note for the log when its value is not a number of seconds.
fn budget(value: Option<&std::ffi::OsStr>) -> (Duration, Option<String>) {
    let default = Duration::from_secs(DEFAULT_BUDGET_SECS);
    let Some(raw) = value.filter(|v| !v.is_empty()) else { return (default, None) };
    match raw.to_str().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(secs) => (Duration::from_secs(secs.clamp(1, cli::MAX_TIMEOUT_SECS)), None),
        None => (default, Some(format!("{BUDGET_ENV}={} is not a number of seconds: {DEFAULT_BUDGET_SECS}s used", raw.to_string_lossy()))),
    }
}

/// `MODERN_TARA_HOOK_LOG`, else `modern-tara/hook.log` in the OS cache folder.
fn log_path() -> Option<PathBuf> {
    std::env::var_os(LOG_ENV).filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| stacks::os_cache_dir().map(|d| d.join("modern-tara").join("hook.log")))
}

/// Appends one timestamped line to the hook log; a log that cannot be written is let be.
fn log(message: &str) {
    let Some(path) = log_path() else { return };
    let about = FILE.get().map_or_else(String::new, |f| format!("{f}: "));
    let line =
        format!("{} modern-tara {} hook (pid {}): {about}{}\n", timestamp(), crate::VERSION, std::process::id(), clip(&one_line(message), LOG_LINE_CHARS));
    append(&path, &line);
}

/// `line` at the end of the file at `path` (its folder made). A file past
/// [`LOG_LIMIT`] is moved to `<path>.1` first (one that cannot be moved is
/// emptied). One write per line, in append mode, so hooks running side by
/// side do not cut into each other's lines.
fn append(path: &Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        // Another hook may have moved it a moment ago: then it is small again.
        if fs::rename(path, &old).is_err() && fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
            let _ = fs::write(path, b"");
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Now in UTC, `2026-12-06T09:41:07Z`.
fn timestamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = crate::waiver::civil_from_days(i64::try_from(secs / 86_400).unwrap_or_default());
    let t = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", t / 3600, t / 60 % 60, t % 60)
}

/// The text's lines joined by one space.
fn one_line(text: &str) -> String {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// At most `max` characters, `…` marking a cut.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { format!("{}…", text.chars().take(max).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(v: &Value) -> Result<Option<PathBuf>, String> {
        edited_file(v.to_string().as_bytes(), Path::new("/fallback"))
    }

    #[test]
    fn only_edit_tools_with_a_file_path_name_a_file() {
        let abs = if cfg!(windows) { r"C:\r\src\a.ts" } else { "/r/src/a.ts" };
        for tool in EDIT_TOOLS {
            let v = json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_input": {"file_path": abs}, "cwd": "/elsewhere"});
            assert_eq!(payload(&v).unwrap(), Some(PathBuf::from(abs)), "{tool}");
        }
        for tool in ["Bash", "Read", "NotebookEdit", "edit", ""] {
            assert_eq!(payload(&json!({"tool_name": tool, "tool_input": {"file_path": abs}})).unwrap(), None, "{tool}");
        }
        assert_eq!(payload(&json!({"tool_input": {"file_path": abs}})).unwrap(), None, "no tool name");
        assert_eq!(payload(&json!({"tool_name": "Edit", "tool_input": {"notebook_path": abs, "file_path": abs}})).unwrap(), None, "a notebook");
        // A relative path is the payload's cwd's, else the process's.
        let rel = json!({"tool_name": "Write", "tool_input": {"file_path": "src/a.py"}, "cwd": "/repo"});
        assert_eq!(payload(&rel).unwrap(), Some(Path::new("/repo").join("src/a.py")));
        let bare = json!({"tool_name": "Write", "tool_input": {"file_path": "a.py"}});
        assert_eq!(payload(&bare).unwrap(), Some(Path::new("/fallback").join("a.py")));
    }

    #[test]
    fn input_that_is_no_post_tool_use_payload_is_an_error() {
        for raw in [&b""[..], b"not json", b"[1, 2]", b"\"Edit\"", b"{\"tool_name\": \"Edit\""] {
            assert!(edited_file(raw, Path::new("/")).is_err(), "{}", String::from_utf8_lossy(raw));
        }
        let pre = json!({"hook_event_name": "PreToolUse", "tool_name": "Edit", "tool_input": {"file_path": "/a.ts"}});
        assert_eq!(payload(&pre).unwrap_err(), "called for PreToolUse: modern-tara hook is a PostToolUse hook");
        for input in [json!({}), json!({"file_path": ""}), json!({"file_path": 3}), json!("x")] {
            assert_eq!(payload(&json!({"tool_name": "MultiEdit", "tool_input": input})).unwrap_err(), "MultiEdit without tool_input.file_path");
        }
    }

    /// Untracked files are left alone where `scan` never lists them; tracked
    /// ones are sources wherever they are.
    #[test]
    fn untracked_dependency_and_build_output_files_are_left_alone() {
        let top = std::env::temp_dir().join(format!("mt-hook-alone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(top.join("api")).unwrap();
        fs::write(top.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(top.join("api").join("Api.csproj"), "<Project />\n").unwrap();
        let untracked = |rel: &str| left_alone(&top, &PathState::Untracked(rel.into()));
        let alone =
            ["node_modules/x/a.js", "web/Node_Modules/a.ts", ".venv/lib/a.py", "venv/a.py", "a/.git/x.py", "target/a.py", "api/bin/a.js", "api/obj/a.css"];
        let scanned = ["a.py", "src/a.ts", "dist/a.js", "build/a.js", "src/bin/a.py", "bin/a.py", "api/target/a.py", "web/dist/a.css"];
        let seen = (alone.map(untracked), scanned.map(untracked));
        let tracked: Vec<&str> = alone.into_iter().filter(|rel| left_alone(&top, &PathState::Changed { name: (*rel).into(), added: false })).collect();
        let _ = fs::remove_dir_all(&top);
        assert_eq!(seen, ([true; 8], [false; 8]), "{alone:?} {scanned:?}");
        assert_eq!(tracked, Vec::<&str>::new(), "tracked files are scanned");
        assert!(left_alone(Path::new("/r"), &PathState::Ignored) && left_alone(Path::new("/r"), &PathState::Unchanged));
    }

    #[test]
    fn paths_are_read_by_name() {
        let root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
        let p = |s: &str| root.join(s);
        assert_eq!(by_name(&p("r/a/./b/../c.py")), p("r/a/c.py"));
        assert_eq!(by_name(&p("r/../../x.py")), p("x.py"), "never above the root");
    }

    fn finding(line: u32, rule: &str, kind: Kind, confidence: Confidence) -> Finding {
        Finding {
            stack: "python",
            file: "src/app.py".into(),
            line,
            column: 1,
            rule: rule.into(),
            message: format!("use the new form ({rule})"),
            kind,
            confidence,
            source: "tool",
            upgrade: None,
        }
    }

    #[test]
    fn the_context_lists_ten_high_findings_and_counts_the_rest() {
        let mut all: Vec<Finding> = (1..=12).map(|n| finding(n, "PTH118", Kind::Modern, Confidence::High)).collect();
        all.push(finding(20, "python-asyncio-gather", Kind::Modern, Confidence::Low));
        all.push(finding(21, "UP006", Kind::NeedsNewer, Confidence::High));
        all.push(finding(22, "x", Kind::NeedsNewer, Confidence::Low));
        all.push(finding(23, "css-baseline", Kind::Baseline, Confidence::High));
        let refs: Vec<&Finding> = all.iter().collect();
        let text = context("src/app.py", &refs).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "modern-tara: 12 high-confidence modern finding(s) in src/app.py on changed lines — apply the named construct now:");
        assert_eq!(lines[1], "src/app.py:1 PTH118: use the new form (PTH118)");
        assert_eq!(lines[10], "src/app.py:10 PTH118: use the new form (PTH118)");
        assert_eq!(lines[11], "… and 2 more");
        assert_eq!(lines[12], "Also on changed lines, not listed: 1 low-confidence finding(s), 2 needs-newer finding(s).");
        assert_eq!(lines.len(), 13, "{text}");
    }

    #[test]
    fn the_context_needs_a_high_confidence_modern_finding() {
        let low = finding(1, "a", Kind::Modern, Confidence::Low);
        let newer = finding(2, "b", Kind::NeedsNewer, Confidence::High);
        assert_eq!(context("src/app.py", &[&low, &newer]), None);
        assert_eq!(context("src/app.py", &[]), None);
        let mut high = finding(3, "no-var", Kind::Modern, Confidence::High);
        high.message = "Unexpected var,\r\n  use let or const instead.\n".into();
        let text = context("src/app.py", &[&high]).unwrap();
        assert_eq!(text.lines().nth(1), Some("src/app.py:3 no-var: Unexpected var, use let or const instead."));
        assert_eq!(text.lines().count(), 2, "no count line without low or needs-newer findings: {text}");
        high.message = "ä".repeat(MESSAGE_CHARS + 5);
        let text = context("src/app.py", &[&high]).unwrap();
        assert!(text.ends_with(&format!("{}…", "ä".repeat(MESSAGE_CHARS))), "{text}");
        high.message = String::new();
        assert_eq!(context("src/app.py", &[&high]).unwrap().lines().nth(1), Some("src/app.py:3 no-var"));
    }

    #[test]
    fn the_budget_is_whole_seconds_and_a_bad_value_is_noted() {
        let os = |v: &str| Some(std::ffi::OsString::from(v));
        assert_eq!(budget(None), (Duration::from_secs(45), None));
        assert_eq!(budget(os("").as_deref()), (Duration::from_secs(45), None));
        assert_eq!(budget(os(" 90 ").as_deref()), (Duration::from_secs(90), None));
        assert_eq!(budget(os("0").as_deref()).0, Duration::from_secs(1));
        assert_eq!(budget(os("99999999999999999999").as_deref()).0, Duration::from_secs(45), "over u64: not seconds");
        assert_eq!(budget(os("18446744073709551615").as_deref()).0, Duration::from_secs(cli::MAX_TIMEOUT_SECS));
        let (d, note) = budget(os("1m").as_deref());
        assert_eq!((d, note.as_deref()), (Duration::from_secs(45), Some("MODERN_TARA_HOOK_TIMEOUT=1m is not a number of seconds: 45s used")));
    }

    #[test]
    fn the_log_moves_to_dot_one_past_its_limit() {
        let dir = std::env::temp_dir().join(format!("mt-hook-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("deep").join("hook.log");
        let old = dir.join("deep").join("hook.log.1");
        append(&path, "one\n");
        append(&path, "two\n");
        let first = fs::read_to_string(&path).unwrap();
        let big = |b: u8| vec![b; usize::try_from(LOG_LIMIT).unwrap() + 1];
        fs::write(&path, big(b'x')).unwrap();
        append(&path, "three\n");
        let (second, moved) = (fs::read_to_string(&path).unwrap(), fs::read(&old).unwrap());
        fs::write(&path, big(b'y')).unwrap();
        append(&path, "four\n");
        let (third, replaced) = (fs::read_to_string(&path).unwrap(), fs::read(&old).unwrap());
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(first, "one\ntwo\n", "the folder is made, lines are appended");
        assert_eq!((second.as_str(), moved), ("three\n", big(b'x')));
        assert_eq!((third.as_str(), replaced), ("four\n", big(b'y')), "the older .1 is replaced");
    }

    #[test]
    fn timestamps_are_utc_seconds() {
        let t = timestamp();
        let b = t.as_bytes();
        assert_eq!(t.len(), 20, "{t}");
        assert!(b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'Z', "{t}");
        assert!(t.starts_with("20"), "{t}");
    }
}
