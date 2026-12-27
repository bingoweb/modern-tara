//! `modern-tara hook`: a Claude Code `PostToolUse` hook. It reads the hook's
//! JSON from stdin and, for an `Edit`, `Write` or `MultiEdit` of a js, css,
//! python, Rust, Go, C# or cargo file in a git work tree, scans that file's changed
//! lines against HEAD (an untracked file whole) with the repository's
//! waivers, the way `scan` with no range does, but with git's status and
//! diff asked about that one path, config files looked for in the folders
//! on its way (the js and css stacks still list the repository, for theirs)
//! and TypeScript linted without type information. High-confidence
//! `modern` findings come out as one JSON object on stdout whose
//! `additionalContext` names them. A stack the budget stopped in a
//! repository is left out there for [`COOLDOWN`].
//!
//! It always exits 0 (exit 2 would block Claude Code) and never writes to
//! stderr. Whatever goes wrong (unreadable input, a git or `modern-tara.toml`
//! error, a stack that fails, the time budget running out, a panic) ends in
//! no output and a line in the hook log; once the scan is done and only its
//! patch is missing, the findings are still printed.

use crate::change;
use crate::cli;
use crate::copy;
use crate::git::{self, Git, PathState, PathStatus, Top};
use crate::report::{Confidence, Finding, Kind, StackReport, Status};
use crate::stacks;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The tools whose `tool_input.file_path` names the file they changed.
const EDIT_TOOLS: [&str; 3] = ["Edit", "Write", "MultiEdit"];

/// Rust, Go and C# run only their catalogue, without building the project.
/// PowerShell has no high-confidence `modern` construct to report.
const FAST: [&str; 7] = ["js", "css", "python", "rust", "go", "csharp", "cargo"];

/// The whole run's budget in seconds, unless `MODERN_TARA_HOOK_TIMEOUT` says otherwise.
pub(crate) const DEFAULT_BUDGET_SECS: u64 = 15;
const BUDGET_ENV: &str = "MODERN_TARA_HOOK_TIMEOUT";
const LOG_ENV: &str = "MODERN_TARA_HOOK_LOG";
/// Seconds after which a run is logged as slow ([`DEFAULT_SLOW_SECS`]).
const SLOW_ENV: &str = "MODERN_TARA_HOOK_SLOW";

/// After the budget stopped a stack in a repository, edits there leave that
/// stack out this long (the first one it leaves out logs it).
pub(crate) const COOLDOWN: Duration = Duration::from_secs(600);

/// The folder under the cache base ([`stacks::cache_base`]) that holds one
/// file per stack the budget stopped, per repository.
const COOLDOWN_DIR: &str = "hook-cooldown";

/// The scan thread's name.
const WORKER: &str = "modern-tara-hook";

/// The repository top level and the stacks of the scan under way, for the
/// cooldown the budget starts.
static RUNNING: Mutex<Option<(PathBuf, Vec<&'static str>)>> = Mutex::new(None);

/// When the run started and when its budget ends.
static SPAN: OnceLock<(Instant, Option<Instant>)> = OnceLock::new();

/// What the hook says once the scan is through and only the suggested patch,
/// checked with a second scan, is missing: the budget, an error or a panic
/// may take the patch away then, not the findings.
static FOUND: Mutex<Option<String>> = Mutex::new(None);

/// How much longer than what is left of the budget a stack tool may run: the
/// budget always runs out first, so its log line names the cause (a tool's
/// own timeout would say "raise --timeout", which the hook has not).
const TOOL_GRACE: Duration = Duration::from_secs(2);

/// A run slower than this many seconds is logged with its time and its
/// phases' times, unless `MODERN_TARA_HOOK_SLOW` says otherwise.
pub(crate) const DEFAULT_SLOW_SECS: u64 = 5;

/// A log past this size is moved to `<log>.1`, replacing the one before.
const LOG_LIMIT: u64 = 1 << 20;

/// Longest message in one log line, in characters.
const LOG_LINE_CHARS: usize = 4000;

/// Debug builds only, for the tests: `main` or `worker` makes that thread
/// panic, to show where a panic ends up; `patch` the patch's part of the scan.
const PANIC_ENV: &str = "MODERN_TARA_HOOK_PANIC";

/// Debug builds only, for the tests: `patch` makes that part of the scan wait
/// until the budget ends it.
const STALL_ENV: &str = "MODERN_TARA_HOOK_STALL";

/// Findings listed one per line; the rest are counted.
const LISTED: usize = 10;

/// Longest finding message in the context, in characters.
const MESSAGE_CHARS: usize = 400;

/// Total unified-diff lines allowed in additionalContext, including headers.
pub(crate) const PATCH_LINES: usize = 40;
/// Also cap a single long line, in UTF-8 bytes.
pub(crate) const PATCH_BYTES: usize = 16 * 1024;

/// Longest stdin read: a Write of a large file carries its text in the payload.
const STDIN_LIMIT: u64 = 64 << 20;

/// The edited file once the payload named it, for every log line after that.
static FILE: OnceLock<String> = OnceLock::new();

/// Set before the budget stops the tools: the scan thread's failures after
/// that (a killed `git diff`, say) are the stop itself, already logged once.
static STOPPED: AtomicBool = AtomicBool::new(false);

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
    let _ = SPAN.set((started, deadline));
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::Builder::new().name(WORKER.into()).spawn(move || {
        test_panic("worker");
        let _ = tx.send(work(deadline, started));
    });
    if let Err(e) = worker {
        log(&format!("cannot start the scan thread: {e}"));
        return;
    }
    let found = || FOUND.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let text = match rx.recv_timeout(budget) {
        Ok(Some(text)) => Some(text),
        // Nothing to say, or an error or a panic (both logged) after the findings, if any.
        Ok(None) | Err(RecvTimeoutError::Disconnected) => found(),
        Err(RecvTimeoutError::Timeout) => {
            STOPPED.store(true, Ordering::SeqCst);
            crate::proc::stop_children();
            let text = found();
            if let Some(text) = text {
                log(&format!(
                    "stopped: the suggested patch took longer than the {}s budget ({BUDGET_ENV}); the findings are printed without it",
                    budget.as_secs()
                ));
                emit(&text);
                return;
            }
            let cooled = cool_down();
            let also = if cooled.is_empty() {
                String::new()
            } else {
                format!("; {} left out in this repository for {} minutes", cooled.join(", "), COOLDOWN.as_secs() / 60)
            };
            log(&format!("stopped: the scan took longer than the {}s budget ({BUDGET_ENV}){also}", budget.as_secs()));
            None
        }
    };
    if let Some(text) = text {
        emit(&text);
    }
}

/// Called by the scan between its findings and their patch: keeps what there
/// is to say in [`FOUND`]. False when the patch is not worth starting: its
/// check is a second scan, and less is left of the budget than the first took.
pub(crate) fn found(file: &str, findings: &[Finding], reports: &[StackReport]) -> bool {
    if reports.iter().all(|r| r.status != Status::Error) {
        let findings: Vec<&Finding> = findings.iter().filter(|f| f.file == file).collect();
        *FOUND.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = context(file, &findings);
    }
    test_panic("patch");
    if cfg!(debug_assertions) && std::env::var_os(STALL_ENV).is_some_and(|v| v == "patch") {
        std::thread::sleep(Duration::from_secs(600));
    }
    let Some((started, Some(deadline))) = SPAN.get() else { return true };
    room_for_a_second_scan(*started, *deadline, Instant::now())
}

/// Whether as much is left at `now` as the scan took since `started`.
fn room_for_a_second_scan(started: Instant, deadline: Instant, now: Instant) -> bool {
    now.saturating_duration_since(started) <= deadline.saturating_duration_since(now)
}

/// The text to print, or `None`; every failure is logged here.
fn work(deadline: Option<Instant>, started: Instant) -> Option<String> {
    let outcome = read_stdin().and_then(|raw| edited_file(&raw, &std::env::current_dir().unwrap_or_default())).and_then(|file| match file {
        Some(file) => {
            let _ = FILE.set(file.to_string_lossy().into_owned());
            let located = locate(&file)?;
            let locate_took = started.elapsed();
            located.map_or(Ok(None), |edited| scan(&edited, deadline, started, locate_took))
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
    status: PathStatus,
}

/// Where `file` sits in git, or `None` when the hook leaves it alone: a
/// stack that is not fast (or none), no such file, a link on the way that
/// leads out of the work tree, outside a git work tree, ignored by git, as
/// HEAD has it (no changed line, so no scan to start), or untracked where no
/// scan lists it ([`left_alone`]). A `git rev-parse --show-toplevel` that
/// fails for another reason than "no work tree" is logged; one that refuses
/// another user's repository is an error that says how to trust it.
fn locate(file: &Path) -> Result<Option<Edited>, String> {
    // The whole path: `.cargo/config.toml` is known by its folder.
    let stacks = stacks::stacks_of(&file.to_string_lossy().replace('\\', "/"));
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
    let real_dir = copy::real_path(dir);
    let top = match Git::find_toplevel(&exe, &real_dir, false)? {
        Top::Found(top) => top,
        Top::Outside => return Ok(None),
        Top::NotOwned => return Err(not_owned(&real_dir)),
        Top::Failed(why) => {
            log(&format!("git rev-parse --show-toplevel failed in {}: {why}", real_dir.display()));
            return Ok(None);
        }
    };
    let Some(rel) = change::strip_dir(&long_file, &copy::real_path(&top).to_string_lossy()).filter(|r| !r.is_empty()) else { return Ok(None) };
    // A stack the budget stopped here lately is left out before git is asked
    // anything more: a slow git (a clean filter) stops the run as well.
    let stacks = not_cooling(&top, &stacks);
    if stacks.is_empty() {
        return Ok(None);
    }
    *RUNNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((top.clone(), stacks.clone()));
    let status = Git { exe, repo: top.clone(), safe: false }.path_status(&rel)?;
    if left_alone(&top, &status.state) {
        return Ok(None);
    }
    let (PathState::Untracked(rel) | PathState::Changed { name: rel, .. }) = &status.state else { return Ok(None) };
    Ok(Some(Edited { top, rel: rel.clone(), stacks, status }))
}

/// The hook takes no `--git-safe`: the message says how to trust the
/// repository in git's own configuration instead.
fn not_owned(dir: &Path) -> String {
    let trusted = git::trusted_top(dir).to_string_lossy().replace('\\', "/");
    format!("{}: git refuses this repository (owned by another user); to trust it run: git config --global --add safe.directory \"{trusted}\"", dir.display())
}

/// Whether a link on the way leads `file` (its real path `real`) out of the
/// work tree its path is written in: the nearest folder above it, by name,
/// that holds `.git`. Its git state would be another tree's.
fn leads_out(file: &Path, real: &str) -> bool {
    let written = by_name(file);
    written
        .ancestors()
        .skip(1)
        // A `.git` that cannot be looked at is taken as there, never as absent.
        .find(|d| fs::exists(d.join(".git")).unwrap_or(true))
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

/// `scan` with no range on this one file and its stacks (those not cooling
/// down, [`not_cooling`], in [`locate`]), each tool limited to what is left of the budget
/// (and [`TOOL_GRACE`]). A stack error is an error (no output); a stack that
/// was skipped or left the file unscanned is logged, and so is a run slower
/// than [`slow_after`], with its phases: each stack, finding the file in git
/// (`locate`), and the rest of the scan (`other`: git diff, config, copies).
fn scan(edited: &Edited, deadline: Option<Instant>, started: Instant, locate_took: Duration) -> Result<Option<String>, String> {
    let stacks = &edited.stacks;
    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()).max(Duration::from_secs(1)).saturating_add(TOOL_GRACE));
    let opts = cli::Opts {
        repo: edited.top.clone(),
        files: vec![edited.rel.clone()],
        stacks: Some(stacks.iter().map(ToString::to_string).collect()),
        timeout: left,
        quiet: true,
        hook: Some(edited.status.clone()),
        ..cli::Opts::default()
    };
    let scanned = crate::run_scan(&opts);
    let took = started.elapsed();
    if took > slow_after(std::env::var_os(SLOW_ENV).as_deref()) {
        let secs = |d: Duration| format!("{:.1}s", d.as_secs_f64());
        let times = match &scanned {
            Ok(s) => {
                let longest = s.reports.iter().map(|r| Duration::from_millis(r.duration_ms)).max().unwrap_or_default();
                let mut parts: Vec<String> = s.reports.iter().map(|r| format!("{} {}", r.stack, secs(Duration::from_millis(r.duration_ms)))).collect();
                parts.push(format!("locate {}", secs(locate_took)));
                parts.push(format!("other {}", secs(took.saturating_sub(locate_took).saturating_sub(longest))));
                parts.join(", ")
            }
            Err(_) => format!("{}, locate {}", stacks.join(", "), secs(locate_took)),
        };
        log(&format!("slow: the run took {} ({times})", secs(took)));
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
    let mut text = context(&edited.rel, &findings);
    if let (Some(text), Some(patch)) = (&mut text, &scanned.patch) {
        append_patch(text, &patch.diff);
    }
    Ok(text)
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

/// Keep the diff whole: never emit a truncated, inapplicable patch.
fn append_patch(text: &mut String, diff: &str) {
    if !diff.is_empty() && diff.lines().count() <= PATCH_LINES && diff.len() <= PATCH_BYTES {
        text.push_str("\nSuggested patch (review and apply from the repository root):\n");
        text.push_str(diff);
    }
}

/// The one JSON object Claude Code reads from a `PostToolUse` hook.
fn emit(text: &str) {
    let doc = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}});
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{doc}");
    let _ = out.flush();
}

/// The time after which a run is logged as slow: `MODERN_TARA_HOOK_SLOW`
/// whole seconds (0 logs every run), else [`DEFAULT_SLOW_SECS`].
fn slow_after(value: Option<&std::ffi::OsStr>) -> Duration {
    let secs = value.and_then(|v| v.to_str()).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_SLOW_SECS);
    if secs == 0 { Duration::ZERO } else { Duration::from_secs(secs) }
}

/// Now, in whole seconds since 1970.
fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The file that says the budget stopped `stack` in the repository `top`:
/// `<seconds since 1970>`, the top level and the stack, one per line, then
/// `logged` once an edit it left out logged that.
fn cooldown_file(top: &Path, stack: &str) -> PathBuf {
    stacks::cache_base().join(COOLDOWN_DIR).join(stacks::cache_key(&top.to_string_lossy(), stack))
}

/// After the budget ran out: a cooldown file for each stack of the scan
/// under way ([`RUNNING`]). Returns the stacks it was written for.
fn cool_down() -> Vec<&'static str> {
    let running = RUNNING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let Some((top, stacks)) = running else { return Vec::new() };
    let now = unix_secs();
    stacks.into_iter().filter(|stack| write_whole(&cooldown_file(&top, stack), &format!("{now}\n{}\n{stack}\n", top.display()))).collect()
}

/// `text` as the file at `path` (its folder made), all at once: written to a
/// file of this process next to it, then renamed over it, so a hook that
/// reads it at the same time ([`not_cooling`]) sees the old file or the new
/// one, never half of one. False when it could not be written.
fn write_whole(path: &Path, text: &str) -> bool {
    let Some(dir) = path.parent() else { return false };
    let temp = path.with_added_extension(format!("{}.tmp", std::process::id()));
    let written = fs::create_dir_all(dir).is_ok() && fs::write(&temp, text).is_ok() && fs::rename(&temp, path).is_ok();
    if !written {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// The `stacks` the budget has not stopped in `top` within [`COOLDOWN`].
/// The first edit a cooldown leaves a stack out of logs it; a cooldown that
/// is over (or a file that cannot be read as one) is removed.
fn not_cooling(top: &Path, stacks: &[&'static str]) -> Vec<&'static str> {
    let now = unix_secs();
    stacks
        .iter()
        .copied()
        .filter(|stack| {
            let file = cooldown_file(top, stack);
            let Ok(text) = fs::read_to_string(&file) else { return true };
            let since = text.lines().next().and_then(|l| l.trim().parse::<u64>().ok());
            // A time ahead of the clock by more than the cooldown is no cooldown.
            let Some(since) = since.filter(|t| now.saturating_sub(*t) < COOLDOWN.as_secs() && t.saturating_sub(now) < COOLDOWN.as_secs()) else {
                let _ = fs::remove_file(&file);
                return true;
            };
            if !text.lines().any(|l| l == "logged") {
                let _ = OpenOptions::new().append(true).open(&file).and_then(|mut f| f.write_all(b"logged\n"));
                log(&format!(
                    "{stack} left out until {}: the {BUDGET_ENV} budget stopped it in {} at {}",
                    timestamp(since.saturating_add(COOLDOWN.as_secs())),
                    top.display(),
                    timestamp(since)
                ));
            }
            false
        })
        .collect()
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
    if STOPPED.load(Ordering::SeqCst) && std::thread::current().name() == Some(WORKER) {
        return;
    }
    let Some(path) = log_path() else { return };
    let about = FILE.get().map_or_else(String::new, |f| format!("{f}: "));
    let line = format!(
        "{} modern-tara {} hook (pid {}): {about}{}\n",
        timestamp(unix_secs()),
        crate::VERSION,
        std::process::id(),
        clip(&one_line(message), LOG_LINE_CHARS)
    );
    append(&path, &line);
}

fn over_limit(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT)
}

/// `line` at the end of the file at `path` (its folder made). A file past
/// [`LOG_LIMIT`] is moved to `<path>.1` first ([`rotate`]). One write per
/// line, in append mode, so hooks running side by side do not cut into
/// each other's lines.
fn append(path: &Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if over_limit(path) {
        rotate(path);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Moves the log to `<path>.1` (replacing the one before; a log that cannot
/// be moved is emptied) while holding the lock on `<path>.lock`
/// ([`copy::lock_file`]), so one hook at a time rotates, and only when the
/// log is still past the limit once the lock is held: two hooks that both saw
/// it too big move it once, never the fresh one over the full one. A hook
/// that finds the lock taken leaves the rotation to its holder. The OS frees
/// the lock of a hook that dies, and the file stays: removing it could let
/// a hook that opened it before lock it while another locks a new one.
fn rotate(path: &Path) {
    let Ok(_held) = copy::lock_file(&path.with_added_extension("lock")) else { return };
    if over_limit(path) && fs::rename(path, path.with_added_extension("1")).is_err() && over_limit(path) {
        let _ = fs::write(path, b"");
    }
}

/// `secs` since 1970 in UTC, `2026-12-06T09:41:07Z`.
fn timestamp(secs: u64) -> String {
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

    #[test]
    fn a_patch_starts_only_with_time_for_a_second_scan() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(room_for_a_second_scan(start, after(15), after(7)));
        assert!(!room_for_a_second_scan(start, after(15), after(8)));
        assert!(!room_for_a_second_scan(start, after(15), after(20)));
    }

    #[test]
    fn patch_context_limit_includes_headers_and_never_truncates() {
        let diff = "line\n".repeat(PATCH_LINES);
        let mut text = String::from("findings");
        append_patch(&mut text, &diff);
        assert!(text.ends_with(&diff) && text.contains("Suggested patch"));
        let mut too_large = String::from("findings");
        append_patch(&mut too_large, &(diff + "extra\n"));
        assert_eq!(too_large, "findings");
        append_patch(&mut too_large, &"x".repeat(PATCH_BYTES + 1));
        assert_eq!(too_large, "findings");
        let exact_bytes = "x".repeat(PATCH_BYTES);
        let mut at_limit = String::new();
        append_patch(&mut at_limit, &exact_bytes);
        assert!(at_limit.ends_with(&exact_bytes));
        append_patch(&mut too_large, "");
        assert_eq!(too_large, "findings");
    }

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
        assert_eq!(budget(None), (Duration::from_secs(15), None));
        assert_eq!(budget(os("").as_deref()), (Duration::from_secs(15), None));
        assert_eq!(budget(os(" 90 ").as_deref()), (Duration::from_secs(90), None));
        assert_eq!(budget(os("0").as_deref()).0, Duration::from_secs(1));
        assert_eq!(budget(os("99999999999999999999").as_deref()).0, Duration::from_secs(15), "over u64: not seconds");
        assert_eq!(budget(os("18446744073709551615").as_deref()).0, Duration::from_secs(cli::MAX_TIMEOUT_SECS));
        let (d, note) = budget(os("1m").as_deref());
        assert_eq!((d, note.as_deref()), (Duration::from_secs(15), Some("MODERN_TARA_HOOK_TIMEOUT=1m is not a number of seconds: 15s used")));
    }

    #[test]
    fn the_slow_line_has_its_own_threshold() {
        let os = |v: &str| Some(std::ffi::OsString::from(v));
        assert_eq!(slow_after(None), Duration::from_secs(5));
        assert_eq!(slow_after(os("x").as_deref()), Duration::from_secs(5));
        assert_eq!(slow_after(os(" 600 ").as_deref()), Duration::from_secs(600));
        assert_eq!(slow_after(os("0").as_deref()), Duration::ZERO, "every run");
    }

    /// Hooks that all see the log past its limit move it once: `.1` keeps
    /// the full log, never a nearly empty one moved over it, and no line is lost.
    #[test]
    fn hooks_side_by_side_move_the_log_once() {
        let dir = std::env::temp_dir().join(format!("mt-hook-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hook.log");
        let full = vec![b'x'; usize::try_from(LOG_LIMIT).unwrap() + 1];
        fs::write(&path, &full).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for i in 0..8 {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    append(path, &format!("line {i}\n"));
                });
            }
        });
        let old = fs::read(path.with_added_extension("1")).unwrap();
        let new = fs::read_to_string(&path).unwrap();
        let lock_free = copy::lock_file(&path.with_added_extension("lock")).is_ok();
        let _ = fs::remove_dir_all(&dir);
        assert!(old.starts_with(&full), ".1 is the full log: {} bytes", old.len());
        let lines = String::from_utf8_lossy(&old[full.len()..]).lines().count() + new.lines().count();
        assert_eq!(lines, 8, "{new}");
        assert!(lock_free, "every hook let go of the lock");
    }

    /// A held lock means another hook is moving the log: this one only
    /// appends. Once it is let go (a dead hook's is let go by the OS), the
    /// next line moves the log.
    #[test]
    fn a_held_log_lock_leaves_the_move_to_its_holder() {
        let dir = std::env::temp_dir().join(format!("mt-hook-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hook.log");
        fs::write(&path, vec![b'x'; usize::try_from(LOG_LIMIT).unwrap() + 1]).unwrap();
        let held = copy::lock_file(&path.with_added_extension("lock")).unwrap();
        append(&path, "one\n");
        let kept = (path.with_added_extension("1").exists(), fs::read(&path).unwrap().ends_with(b"one\n"));
        drop(held);
        // A child process another test thread forks in this moment holds a
        // copy of the descriptor, and with it the lock, until it execs (seen
        // once on Linux CI): wait until the OS has let go, as a real hook would.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while copy::lock_file(&path.with_added_extension("lock")).is_err() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        append(&path, "two\n");
        let moved = (fs::read_to_string(&path).unwrap(), path.with_added_extension("1").exists());
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(kept, (false, true));
        assert_eq!(moved, ("two\n".to_string(), true));
    }

    /// A cooldown file is replaced whole: a hook reading it while another
    /// writes it sees the old text or the new one, never part of one, and no
    /// file of the write is left next to it.
    #[test]
    fn a_cooldown_file_is_never_read_half_written() {
        let dir = std::env::temp_dir().join(format!("mt-hook-whole-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("deep").join("0123456789abcdef");
        let texts = ["a\n".repeat(200_000), "b\n".repeat(300_000)];
        assert!(write_whole(&path, &texts[0]), "the folder is made");
        let done = std::sync::atomic::AtomicBool::new(false);
        let (mut reads, mut torn, mut written) = (0, 0, 0);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut ok = 0;
                for i in 0..60 {
                    ok += usize::from(write_whole(&path, &texts[i % 2]));
                }
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                ok
            });
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(text) = fs::read_to_string(&path) {
                    reads += 1;
                    torn += usize::from(!texts.contains(&text));
                }
            }
            written = writer.join().unwrap();
        });
        let left: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        let _ = fs::remove_dir_all(&dir);
        assert!(written > 0 && reads > 0, "{written} writes, {reads} reads");
        assert_eq!(torn, 0, "{torn} of {reads} reads saw part of a file");
        assert_eq!(left, [path.file_name().unwrap()]);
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
        assert_eq!(timestamp(1_796_550_067), "2026-12-06T09:41:07Z");
        let t = timestamp(unix_secs());
        let b = t.as_bytes();
        assert_eq!(t.len(), 20, "{t}");
        assert!(b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'Z', "{t}");
        assert!(t.starts_with("20"), "{t}");
    }
}
