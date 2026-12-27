//! modern-tara: finds old constructs on the changed lines of a repository.
//!
//!   modern-tara scan --repo <dir> [--range a..b | --staged] [--files f...] [--all-lines]
//!   modern-tara hook   (a Claude Code `PostToolUse` hook, see `hook.rs`)
//!
//! Detects each stack the change touches and its version pins, runs that
//! stack's modernizer rules on a temp copy (never in the repository), keeps
//! findings on changed lines and prints JSON or GitHub annotations (stdout)
//! plus a summary (stderr).
//! Findings that need a newer toolchain or pin are `needs-newer`, with the
//! upgrade that unlocks them.

mod baseline;
mod change;
mod cli;
mod copy;
mod git;
mod hook;
mod init;
mod mcp;
mod patch;
mod pins;
mod proc;
mod report;
mod sarif;
mod stacks;
mod toolset;
mod waiver;

use change::{Change, LineBreaks, Lines, Source};
use git::{Git, PathState};
use report::{Finding, StackReport};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    // Before any child starts: a cancelled or killed run takes its tools with it.
    proc::contain_children();
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let code = match cli::parse(&args) {
        Ok(cli::Command::Version) => stdout_code(&versions()),
        // Always 0: a hook that exits 2 blocks Claude Code. `hook::run` also catches its own panics.
        Ok(cli::Command::Hook(extra)) => hook::run(&extra),
        Ok(cli::Command::Mcp) => mcp::run(),
        Ok(cli::Command::Init { repo, force }) => match init::run(&repo, force) {
            Ok(code) => code,
            Err(e) => {
                note(&format!("modern-tara: {e}\n"));
                2
            }
        },
        Ok(cli::Command::Scan(opts)) => match scan(&opts) {
            Ok(code) => code,
            Err(e) => {
                note(&format!("modern-tara: {e}\n"));
                2
            }
        },
        // Help and version requests (exit 0) go to stdout, usage errors (exit 2) to stderr.
        Err(e) if e.use_stderr() => {
            note(&e.render().to_string());
            e.exit_code()
        }
        Err(e) => match stdout_code(&e.render().to_string()) {
            0 => e.exit_code(),
            failed => failed,
        },
    };
    // Every guard (temp folders) has dropped by now.
    std::process::exit(code);
}

/// Writes `text` to stdout. A reader that closed the pipe is no error (there
/// is nobody to tell); any other failed write is.
fn write_stdout(text: &str) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(format!("cannot write to stdout: {e}")),
        _ => Ok(()),
    }
}

/// [`write_stdout`] as an exit code: 0, or 2 with the failure on stderr.
fn stdout_code(text: &str) -> i32 {
    write_stdout(text).map_or_else(
        |e| {
            note(&format!("modern-tara: {e}\n"));
            2
        },
        |()| 0,
    )
}

/// `text` on stderr, best effort: a closed stderr must not panic the run, and
/// there is no other place to report it.
fn note(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes()).and_then(|()| err.flush());
}

/// The modern-tara folder holding `js/`, `rules/`, `ps/`, `sgconfig.yml` and
/// `tools.toml`: `MODERN_TARA_HOME`, else the nearest ancestor of the
/// executable that has them (the release folder, or the repository for
/// `target/<profile>/modern-tara`), else the executable's own folder.
fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("MODERN_TARA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    let exe = std::env::current_exe().ok();
    if let Some(exe) = &exe {
        for dir in exe.ancestors().skip(1).take(5) {
            if dir.join("sgconfig.yml").is_file() && dir.join("js").is_dir() {
                return dir.to_path_buf();
            }
        }
    }
    exe.and_then(|e| e.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn git_exe() -> Option<PathBuf> {
    proc::which("git", &stacks::fallbacks("git"))
}

fn scan(o: &cli::Opts) -> Result<i32, String> {
    let started = Instant::now();
    let scanned = run_scan(o)?;
    let extras = scanned.extras();
    let mut doc = report::document(VERSION, &scanned.repo, &scanned.describe, &scanned.reports, &scanned.findings, &extras);
    if let Some(debt) = &scanned.baseline {
        doc["baseline"] = debt.json.clone();
    }
    if let (Some(path), Some(snapshot)) = (&o.baseline_write, &scanned.snapshot) {
        let text = serde_json::to_string_pretty(snapshot).map_err(|e| e.to_string())?;
        std::fs::write(path, format!("{text}\n")).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if let (Some(path), Some(patch)) = (&o.patch_out, &scanned.patch) {
        doc["patch"] = patch.summary(path);
        if path == Path::new("-") {
            write_stdout(&patch.diff)?;
        } else {
            std::fs::write(path, &patch.diff).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    if let Some(path) = &o.json_out {
        std::fs::write(path, format!("{text}\n")).map_err(|e| format!("{}: {e}", path.display()))?;
    } else if o.format == cli::Format::Json {
        write_stdout(&format!("{text}\n"))?;
    }
    if o.format == cli::Format::Github {
        write_stdout(&report::github_annotations(&scanned.findings))?;
    }
    if let Some(doc) = &scanned.sarif {
        let text = format!("{}\n", serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?);
        if let Some(path) = &o.sarif_out {
            std::fs::write(path, &text).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        if o.format == cli::Format::Sarif {
            write_stdout(&text)?;
        }
    }
    let total_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let code = scanned.baseline.as_ref().map_or_else(
        || report::exit_code(&scanned.findings, &scanned.reports, &scanned.left_out, o.gate),
        |debt| {
            if debt.fails(o.gate) { 1 } else { report::exit_code(&[], &scanned.reports, &scanned.left_out, o.gate) }
        },
    );
    if !o.quiet {
        note(&report::summary(&scanned.reports, &scanned.findings, &extras, total_ms, o.gate.then_some(code)));
        if let Some(debt) = &scanned.baseline {
            note(&debt.summary());
        }
    }
    // After the report is out: at most once a day, cache folders of gone or long unused repositories go.
    stacks::prune_cache_daily();
    Ok(code)
}

/// One scan's outcome before anything is printed: the per-stack reports, the
/// findings on changed lines that no waiver covers, and what the report adds
/// next to them.
struct Scanned {
    baseline: Option<baseline::Comparison>,
    snapshot: Option<serde_json::Value>,
    sarif: Option<serde_json::Value>,
    patch: Option<patch::Patch>,
    /// The top level (or folder), with `/`.
    repo: String,
    /// The report's `change` object.
    describe: serde_json::Value,
    reports: Vec<StackReport>,
    findings: Vec<Finding>,
    waived: Vec<serde_json::Value>,
    waivers: serde_json::Value,
    warnings: Vec<String>,
    no_stack: report::NoStack,
    excluded: report::NoStack,
    left_out: report::NoStack,
}

impl Scanned {
    fn extras(&self) -> report::Extras<'_> {
        report::Extras {
            waived: &self.waived,
            waivers: &self.waivers,
            warnings: &self.warnings,
            no_stack: &self.no_stack,
            excluded: &self.excluded,
            left_out: &self.left_out,
        }
    }
}

/// The scan `o` asks for: `scan` prints it, `hook` reads its findings.
fn run_scan(o: &cli::Opts) -> Result<Scanned, String> {
    // The long, real-case form, as git prints the top level: `--repo` under an
    // 8.3 TEMP (`RUNNER~1`) or in another case must still give the subfolder.
    let dir = copy::real_path(&std::path::absolute(&o.repo).map_err(|e| format!("{}: {e}", o.repo.display()))?);
    if !dir.is_dir() {
        return Err(format!("{}: not a folder", dir.display()));
    }
    let mut change = build_change(o, &dir)?;
    validate_outputs(o, &change)?;
    let inventory = o.baseline.as_ref().map(|path| baseline::read(path)).transpose()?;
    let renames = inventory.as_ref().map(|old| baseline::renames(&change, old)).transpose()?.unwrap_or_default();
    let config = load_config(o, &change)?;
    let mut waivers = config.waivers;
    let temp = copy::TempRoot::create()?;
    // Before any stack copies a file: what the copy cannot hold is never
    // written. `hook` scans one file on disk under git's own name for it,
    // which no other file of the repository can share on a file system that
    // folds case, so only its name is checked (no listing).
    change.unholdable = change.unholdable(o.hook.is_none() && temp.folds_case())?;
    let change = change;
    let ctx = stacks::Ctx {
        change: &change,
        temp: &temp,
        home: home(),
        tools: stacks::Tools::find(),
        timeout: o.timeout,
        classic_scripts: &config.classic_scripts,
        type_info: o.hook.is_none(),
        patch: o.patch_out.is_some() || o.hook.is_some(),
        catalog_only: o.catalog_only,
    };

    let selected: Vec<&'static str> = stacks::ALL.iter().copied().filter(|s| o.stacks.as_ref().is_none_or(|l| stacks::named(l, s))).collect();
    let excluded = excluded(&change, &selected);
    // Under --gate a touched stack left out stops the gate, unless --allow-skipped names it.
    let left_out: report::NoStack = excluded.iter().filter(|(s, _)| !stacks::named(&o.allow_skipped, s)).map(|(s, n)| (s.clone(), *n)).collect();
    let work: Vec<(&'static str, Vec<String>)> = selected.into_iter().map(|s| (s, change.files_of(s))).filter(|(_, f)| !f.is_empty()).collect();

    let mut reports: Vec<StackReport> = std::thread::scope(|scope| {
        let handles: Vec<_> = work
            .iter()
            .map(|(stack, files)| {
                let ctx = &ctx;
                (*stack, files, scope.spawn(proc::controlled(move || run_stack(ctx, stack, files))))
            })
            .collect();
        handles
            .into_iter()
            .map(|(stack, files, h)| {
                h.join().unwrap_or_else(|_| {
                    let mut r = StackReport::new(stack, files.clone());
                    r.fail("internal error (panic) in this stack");
                    r
                })
            })
            .collect()
    });

    let touched: Vec<String> = work.iter().flat_map(|(_, files)| files.iter().cloned()).collect();
    let not_copied = not_copied(&change, &mut reports, &touched, &o.allow_skipped)?;
    let no_stack = no_stack(&change);

    let mut all: Vec<Finding> = reports.iter_mut().flat_map(|r| r.findings.drain(..)).collect();
    to_git_lines(&change, &mut all)?;
    // A file that was not copied has no findings of its own (a case twin's text may stand in for it).
    let before = all.clone();
    let mut findings: Vec<Finding> =
        all.into_iter().filter(|f| !not_copied.contains_key(&f.file) && change.files.get(&f.file).is_some_and(|l| l.contains(f.line))).collect();
    report::tidy(&mut findings);
    let today = waiver::today_utc();
    let (findings, waived) = waivers.apply(findings, today);
    let mut warnings = unmatched_warnings(&change);
    warnings.extend(reports.iter().flat_map(|r| r.warnings.iter().cloned()));
    warnings.extend(waivers.warnings(today, o.all_lines));

    let worth_a_patch = o.hook.is_none() || hook::found(o.files.first().map_or("", String::as_str), &findings, &reports);
    let patch = if ctx.patch && worth_a_patch { Some(patch::generate(&ctx, &findings, &before, &reports)?) } else { None };
    if let Some(patch) = &patch {
        warnings.extend(patch.warnings());
    }
    // Catalogue-only MCP scans cannot establish that a native compiler
    // diagnostic disappeared. Treat that stack as partial for debt improvements.
    let mut comparison_excluded = excluded.clone();
    if o.catalog_only {
        for (stack, files) in &work {
            if matches!(*stack, "rust" | "go" | "csharp") {
                comparison_excluded.insert((*stack).to_string(), files.len());
            }
        }
    }
    let mut scanned = Scanned {
        baseline: inventory
            .as_ref()
            .zip(o.baseline.as_ref())
            .map(|(old, path)| baseline::compare(path, old, &findings, &renames, &reports, &comparison_excluded)),
        snapshot: if o.baseline_write.is_some() { Some(baseline::snapshot(&change, &findings, &reports, &excluded)?) } else { None },
        patch,
        sarif: None,
        repo: change.root.to_string_lossy().replace('\\', "/"),
        waivers: waivers.to_json(today),
        describe: change.describe.clone(),
        reports,
        findings,
        waived,
        warnings,
        no_stack,
        excluded,
        left_out,
    };
    if o.format == cli::Format::Sarif || o.sarif_out.is_some() {
        scanned.sarif = Some(sarif::document(VERSION, &change, &scanned.reports, &scanned.findings, &scanned.extras()));
    }
    Ok(scanned)
}

/// Explicit outputs may not alias one another; the patch must never replace
/// an existing file in the scanned repository, including through a symlink.
fn validate_outputs(o: &cli::Opts, change: &Change) -> Result<(), String> {
    let absolute = |path: &Path| std::path::absolute(path).map(|p| copy::real_path(&p)).map_err(|e| format!("{}: {e}", path.display()));
    let paths = [&o.json_out, &o.sarif_out, &o.baseline_write, &o.baseline];
    let mut seen = BTreeSet::new();
    for path in paths.into_iter().flatten().chain(o.patch_out.iter().filter(|p| p.as_path() != Path::new("-"))) {
        let resolved = absolute(path)?;
        let parent = resolved.parent().map(copy::real_path);
        let normalized = parent.as_ref().zip(resolved.file_name()).map_or_else(|| resolved.clone(), |(parent, name)| parent.join(name));
        let key = normalized.to_string_lossy().into_owned();
        if !seen.insert(if cfg!(windows) { change::fold_case(&key) } else { key }) {
            return Err("report, patch and baseline must use distinct paths".into());
        }
    }
    if let Some(patch) = &o.patch_out
        && patch != Path::new("-")
    {
        let destination = absolute(patch)?;
        let root = copy::real_path(&change.root);
        if destination.starts_with(root) && destination.exists() {
            return Err(format!("{}: patch output would overwrite an existing repository file; choose a separate output path", patch.display()));
        }
    }
    Ok(())
}

/// Touched files no stack could copy are unscanned everywhere: a name or a
/// letter case the copy cannot hold, a write that failed (`not copied: <error>`),
/// unreadable or too large. Marks them on each report, with whether
/// `--allow-skipped` names its stack; returns the files not copied.
fn not_copied(change: &Change, reports: &mut [StackReport], touched: &[String], allow_skipped: &[String]) -> Result<BTreeMap<String, String>, String> {
    let unreadable = change.unreadable(touched)?;
    let mut not_copied = change.copy_failures();
    for why in not_copied.values_mut() {
        *why = format!("not copied: {why}");
    }
    not_copied.extend(change.unholdable.iter().map(|(f, why)| (f.clone(), why.clone())));
    for r in reports {
        r.allowed = stacks::named(allow_skipped, r.stack);
        for f in r.files.clone() {
            if let Some(why) = not_copied.get(&f) {
                r.unscanned(f, why.clone());
            } else if unreadable.contains(&f) {
                r.unscanned(f, format!("unreadable or over {} MiB: not copied", change::MAX_FILE_BYTES >> 20));
            }
        }
    }
    Ok(not_copied)
}

/// Changed files whose extension no stack takes, per extension.
fn no_stack(change: &Change) -> report::NoStack {
    let mut by = report::NoStack::new();
    for f in change.files.keys().filter(|f| stacks::stacks_of(f).is_empty()) {
        let ext = change::extension(f);
        *by.entry(if ext.is_empty() { "(none)".into() } else { ext }).or_default() += 1;
    }
    by
}

/// Changed files of the stacks `--stacks` left out, per stack: a component
/// file counts once for each of its stacks left out.
fn excluded(change: &Change, selected: &[&str]) -> report::NoStack {
    let mut by = report::NoStack::new();
    for stack in change.files.keys().flat_map(|f| stacks::stacks_of(f)).filter(|s| !selected.contains(s)) {
        *by.entry(stack.to_string()).or_default() += 1;
    }
    by
}

/// Every finding's line as git counts it (`\n` alone): ruff and the
/// PowerShell tokenizer also break at a lone CR, `ESLint` and Roslyn at U+2028
/// and more (see [`stacks::line_breaks`]), so on such a file a tool's line
/// is not the changed line git names. The scanned text tells.
fn to_git_lines(change: &Change, findings: &mut [Finding]) -> Result<(), String> {
    let breaks = |f: &Finding| stacks::line_breaks(f.stack, f.source, &f.rule);
    let files: Vec<String> = findings.iter().filter(|f| breaks(f) != LineBreaks::Lf).map(|f| f.file.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    if files.is_empty() {
        return Ok(());
    }
    let contents = change.read(&files)?;
    let mut starts: HashMap<(String, LineBreaks), Option<Vec<u32>>> = HashMap::new();
    for f in findings {
        let kind = breaks(f);
        if kind == LineBreaks::Lf {
            continue;
        }
        let Some(bytes) = contents.get(&f.file) else { continue };
        if let Some(map) = starts.entry((f.file.clone(), kind)).or_insert_with(|| change::git_line_starts(&change::decode_text(bytes), kind)) {
            f.line = change::to_git_line(map, f.line);
        }
    }
    Ok(())
}

/// Folders `--all-lines` alone leaves out of a plain folder (besides
/// `change::SKIP_DIRS`); `bin` right under `src` is a Rust source folder.
const ALL_LINES_SKIP: [&str; 9] = [".git", "node_modules", "target", "bin", "obj", ".venv", "__pycache__", "dist", "build"];

fn all_lines_skipped(path: &str) -> bool {
    let dirs: Vec<&str> = path.split('/').collect();
    let dirs = &dirs[..dirs.len().saturating_sub(1)];
    dirs.iter()
        .enumerate()
        .any(|(i, d)| ALL_LINES_SKIP.iter().any(|s| d.eq_ignore_ascii_case(s)) && !(d.eq_ignore_ascii_case("bin") && i > 0 && dirs[i - 1] == "src"))
}

fn run_stack(ctx: &stacks::Ctx, stack: &'static str, files: &[String]) -> StackReport {
    let t = Instant::now();
    let mut r = match stack {
        // on_disk identifies hook scans and survives suggested-patch rechecks.
        "rust" | "go" | "csharp" if ctx.change.on_disk || ctx.catalog_only => {
            let mut report = stacks::astgrep::hook_run(ctx, stack, files);
            if ctx.catalog_only {
                report.note("catalogue only; build tools require explicit stacks in MCP");
                report.warn(format!("{stack}: catalogue only; native build tools skipped by MCP defaults"));
            }
            report
        }
        "csharp" => stacks::csharp::run(ctx, files),
        "rust" => stacks::rust::run(ctx, files),
        "python" => stacks::python::run(ctx, files),
        "js" => stacks::js::run_js(ctx, files),
        "css" => stacks::js::run_css(ctx, files),
        "powershell" => stacks::powershell::run(ctx, files),
        "go" => stacks::go::run(ctx, files),
        "cpp" => stacks::cpp::run(ctx, files),
        "cargo" => stacks::cargo::run(ctx, files),
        _ => {
            let mut r = StackReport::new(stack, files.to_vec());
            r.fail(format!("internal error: no stack named {stack}"));
            r
        }
    };
    // A finding is looked up by git's name of the file, which a tool may spell in another letter case.
    let fixed = r.fixes.iter_mut().flat_map(|fix| std::iter::once(&mut fix.finding.file).chain(fix.edits.iter_mut().map(|e| &mut e.file)));
    for file in r.findings.iter_mut().map(|f| &mut f.file).chain(fixed) {
        *file = ctx.change.listed_name(std::mem::take(file));
    }
    r.duration_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
    r
}

/// Turns the options into the files and lines to scan, and their source.
fn build_change(o: &cli::Opts, dir: &Path) -> Result<Change, String> {
    let git = git_exe();
    let top = match (&git, &o.hook) {
        // `hook` asked git for the top level a moment ago: `--repo` is it.
        (Some(_), Some(_)) => Some(dir.to_path_buf()),
        (Some(exe), None) => Git::toplevel(exe, dir, o.git_safe)?,
        (None, _) => None,
    };
    let Some(top) = top else {
        if o.baseline.is_some() || o.baseline_write.is_some() {
            return Err("baseline needs a git repository".into());
        }
        if !o.all_lines {
            return Err(format!("{} is not a git repository: use --files <f>... --all-lines (or --all-lines alone)", dir.display()));
        }
        if o.range.is_some() || o.staged {
            return Err("--range and --staged need a git repository".into());
        }
        let mut change = Change::new(dir.to_path_buf(), Source::Dir, BTreeMap::new(), json!({}));
        let (files, unmatched) = if o.files.is_empty() {
            (change.listing()?.iter().filter(|p| !all_lines_skipped(p)).cloned().collect(), Vec::new())
        } else {
            select(&change, &o.files, "", dir)?
        };
        let count = files.len();
        change.files = files.into_iter().map(|f| (f, Lines::All)).collect();
        change.describe = with_unmatched(json!({"mode": "files", "git": false, "all_lines": true, "files": count}), &unmatched);
        return Ok(change);
    };
    let exe = git.ok_or("git not found")?;
    // The oldest git guards `--end-of-options`, which only a range or the
    // index reaches; `hook` reads the work tree.
    if o.hook.is_none() {
        git::check_version(&exe)?;
    }
    let g = Git { exe, repo: top.clone(), safe: o.git_safe };
    // `hook` read HEAD's state from its `git status` a moment ago.
    let has_head = || o.hook.as_ref().map_or_else(|| g.has_head(), |h| h.has_head);
    // `--files` paths are relative to --repo, which may be below the top level.
    let debt = o.baseline.is_some() || o.baseline_write.is_some();
    let prefix = if debt { String::new() } else { change::strip_dir(&dir.to_string_lossy(), &top.to_string_lossy()).unwrap_or_default() };

    let (source, base, target, mode) = if let Some((a, b)) = &o.range {
        let to = g.resolve(b)?;
        let from = g.resolve(a)?;
        // Both names resolved above (neither starts with `-`); merge-base gets
        // them as typed so its error message names them.
        let from = if o.merge_base { g.merge_base(a, b)? } else { from };
        (Source::Rev(g.clone(), to.clone()), from, Some(to), "range")
    } else if o.staged {
        let from = if has_head() { "HEAD".to_string() } else { g.empty_tree()? };
        (Source::Index(g.clone()), from, Some(String::new()), "staged")
    } else {
        let from = if has_head() { "HEAD".to_string() } else { g.empty_tree()? };
        (Source::WorkTree(g.clone()), from, None, "worktree")
    };
    let mut change = Change::new(top.clone(), source, BTreeMap::new(), json!({}));
    change.on_disk = o.hook.is_some();
    let (wanted, mut unmatched): (Option<Vec<String>>, Vec<String>) = if o.hook.is_some() {
        // git's own name for the file, from its `git status`: nothing to resolve.
        (Some(o.files.clone()), Vec::new())
    } else if o.files.is_empty() {
        (None, Vec::new())
    } else {
        let (files, unmatched) = select(&change, &o.files, &prefix, dir)?;
        (Some(files), unmatched)
    };
    let files: BTreeMap<String, Lines> = if o.all_lines {
        let list = match &wanted {
            Some(w) => w.clone(),
            // Tracked files are sources even under bin/ or target/; the work
            // tree adds untracked files that are not ignored (nor build output).
            None if debt => match &change.source {
                Source::Rev(g, rev) => g.ls_tree(rev)?,
                Source::Index(g) => g.ls_index()?,
                Source::WorkTree(g) => g.ls_index()?.into_iter().filter(|f| change.root.join(f).is_file()).collect(),
                Source::Dir => unreachable!("baseline requires git"),
            },
            None => change.listing()?.to_vec(),
        };
        let (kept, named) = without_links(&change, list, wanted.is_some())?;
        unmatched.extend(named);
        kept.into_iter().map(|f| (f, Lines::All)).collect()
    } else {
        let mut map = changed_lines(o, &g, (&base, target.as_deref()), mode == "worktree")?;
        if let Some(w) = &wanted {
            map.retain(|f, _| w.contains(f));
        }
        map
    };
    // `--repo <subdir>` without `--files`: only that subdir.
    let mut files = files;
    if wanted.is_none() && !prefix.is_empty() {
        files.retain(|f, _| change::strip_dir(f, &prefix).is_some_and(|rest| !rest.is_empty()));
    }
    let changed_lines: u64 = files.values().filter_map(Lines::count).sum();
    change.describe = with_unmatched(
        json!({
            "mode": mode,
            "from": if mode == "range" || !o.all_lines { Some(base) } else { None },
            "to": match mode { "range" => target, "staged" => Some("index".into()), _ => Some("worktree".into()) },
            "all_lines": o.all_lines,
            "files": files.len(),
            "changed_lines": if o.all_lines { None } else { Some(changed_lines) },
            "git_safe": o.git_safe,
            "merge_base": o.merge_base,
        }),
        &unmatched,
    );
    change.files = files;
    Ok(change)
}

/// `list` without the symlinks git tracks (their content is a path, no code).
/// One the user `named` is still read through the link in the work tree; where
/// the scan has only git's blob it is returned apart, to be warned about, and
/// is an error when nothing else is left.
fn without_links(change: &Change, list: Vec<String>, named: bool) -> Result<(Vec<String>, Vec<String>), String> {
    let links = change.symlinks()?;
    let on_disk = |f: &str| {
        named && matches!(change.source, Source::WorkTree(_)) && std::fs::symlink_metadata(change.root.join(f)).is_ok_and(|m| m.file_type().is_symlink())
    };
    let (dropped, kept): (Vec<String>, Vec<String>) = list.into_iter().partition(|f| links.contains(f) && !on_disk(f));
    if named && kept.is_empty() && !dropped.is_empty() {
        return Err(format!("--files: only symlinks ({}); name the files they point to", dropped.join(", ")));
    }
    Ok((kept, if named { dropped.into_iter().map(|f| format!("{f} (a symlink)")).collect() } else { Vec::new() }))
}

/// The changed lines from `base` to `target` (`None`: the work tree, which
/// adds its untracked files whole). `hook` knows its file's state: an
/// untracked file needs no diff, a file changed in place a diff of its path
/// alone; a file new in the index may be a rename's new side, which only the
/// whole diff pairs with its old one.
fn changed_lines(o: &cli::Opts, g: &Git, (base, target): (&str, Option<&str>), worktree: bool) -> Result<BTreeMap<String, Lines>, String> {
    let hook = o.hook.as_ref().map(|h| &h.state);
    let diff = match hook {
        Some(PathState::Untracked(_)) => git::Diff::default(),
        Some(PathState::Changed { name, added: false }) => g.diff(base, target, Some(name))?,
        _ => g.diff(base, target, None)?,
    };
    let mut map: BTreeMap<String, Lines> = diff.lines.into_iter().map(|(f, r)| (f, Lines::Ranges(r))).collect();
    // No line to name, so the whole file: a stack's file git compared as
    // binary (UTF-16, NUL bytes, `-diff`), and a file that moved into a stack.
    for f in diff.binary.into_iter().filter(|f| !stacks::stacks_of(f).is_empty()) {
        map.insert(f, Lines::All);
    }
    let mut moved = diff.renames;
    moved.retain(|(old, new)| {
        // `a.js` to `a.vue` moves into css too.
        let from = stacks::stacks_of(old);
        stacks::stacks_of(new).iter().any(|to| !from.contains(to))
    });
    if !moved.is_empty() {
        let links = g.symlinks(target.filter(|t| !t.is_empty()))?;
        map.extend(moved.into_iter().filter(|(_, new)| !links.contains(new)).map(|(_, new)| (new, Lines::All)));
    }
    if worktree {
        let untracked = match hook {
            Some(PathState::Untracked(name)) => vec![name.clone()],
            Some(_) => Vec::new(),
            None => g.ls_untracked()?,
        };
        // The same filters as the listing: no dependency folder, no untracked build output.
        for u in untracked.into_iter().filter(|u| !change::in_skip_dir(u) && !change::is_build_output(&g.repo, u)) {
            map.entry(u).or_insert(Lines::All);
        }
    }
    Ok(map)
}

/// `describe` plus `"unmatched": [..]` (only when some `--files` glob matched nothing).
fn with_unmatched(mut describe: serde_json::Value, unmatched: &[String]) -> serde_json::Value {
    if !unmatched.is_empty()
        && let Some(map) = describe.as_object_mut()
    {
        map.insert("unmatched".into(), json!(unmatched));
    }
    describe
}

/// `modern-tara.toml` as the scanned source holds it: `None` when it is not
/// there, an error when it is listed but cannot be read (never a silent "no
/// file").
fn read_repo_file(change: &Change) -> Result<Option<String>, String> {
    if !change.exists(waiver::FILE) {
        return Ok(None);
    }
    let cannot = |why: String| format!("{}: cannot read: {why}", waiver::FILE);
    let mut found = change.read(&[waiver::FILE.to_string()]).map_err(cannot)?;
    let bytes = found.remove(waiver::FILE).ok_or_else(|| cannot(format!("unreadable or over {} bytes", change::MAX_FILE_BYTES)))?;
    String::from_utf8(bytes).map(Some).map_err(|_| cannot("not UTF-8".into()))
}

/// The repository file's two parts. `[js]` always comes from the scanned
/// source's `modern-tara.toml`. The waivers: `--no-waivers` none (the file's
/// `[[waiver]]` list is not even read), `--waivers FILE` that file from disk
/// (the repository's own list is ignored), else the repository file's.
fn load_config(o: &cli::Opts, change: &Change) -> Result<waiver::RepoFile, String> {
    let own_waivers = if let Some(path) = &o.waivers {
        let name = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|e| format!("--waivers {name}: {e}"))?;
        Some(waiver::Set::load(&name, &text)?)
    } else {
        None
    };
    let mut config = match read_repo_file(change)? {
        Some(text) => waiver::RepoFile::load(&text, !o.no_waivers && own_waivers.is_none())?,
        None => waiver::RepoFile::default(),
    };
    if let Some(set) = own_waivers {
        config.waivers = set;
    }
    Ok(config)
}

/// The warning for each `--files` glob that matched nothing.
fn unmatched_warnings(change: &Change) -> Vec<String> {
    let list = change.describe.get("unmatched").and_then(serde_json::Value::as_array);
    list.into_iter().flatten().filter_map(serde_json::Value::as_str).map(|p| format!("--files {p} matches nothing")).collect()
}

/// `--files` patterns resolved against the source's listing, relative to the
/// `--repo` folder (`prefix` below the top level). Per pattern: first the
/// literal path (so `app/[id]/page.tsx` and a `--repo` folder named `[id]`
/// are never read as globs), the exact name before one in another letter
/// case (that one only where globs ignore case, on Windows), else, when the
/// pattern itself has glob characters, the glob over the listed files under
/// `prefix`, else an error. A pattern ending in `/` is an error with a hint.
/// Returns the files and the globs (as given) that matched nothing: those are
/// warnings, an error only when no pattern matched anything.
fn select(change: &Change, patterns: &[String], prefix: &str, dir: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let listing = change.listing()?;
    let dir_text = dir.to_string_lossy();
    let mut out = Vec::new();
    let mut unmatched = Vec::new();
    let literal = |n: &str| -> Option<String> {
        if let Ok(i) = listing.binary_search_by(|l| l.as_str().cmp(n)) {
            return Some(listing[i].clone());
        }
        if change::GLOB_IGNORES_CASE
            && let Some(l) = listing.iter().find(|l| l.eq_ignore_ascii_case(n))
        {
            return Some(l.clone());
        }
        (matches!(change.source, Source::WorkTree(_) | Source::Dir) && change.root.join(n).is_file()).then(|| n.to_string())
    };
    for raw in patterns {
        let mut p = raw.replace('\\', "/");
        if Path::new(raw).is_absolute() {
            let real = copy::real_path(Path::new(raw)).to_string_lossy().replace('\\', "/");
            p = change::strip_dir(&real, &dir_text)
                .or_else(|| change::strip_dir(&p, &dir_text))
                .ok_or_else(|| format!("--files {raw}: outside {}", dir.display()))?;
        }
        let p = p.trim_start_matches("./");
        if p.ends_with('/') {
            // Refused with its hint (`src/` names a folder, never a file).
            change::Glob::new(p).map_err(|e| format!("--files {raw}: {e}"))?;
        }
        let full = if prefix.is_empty() { p.to_string() } else { format!("{prefix}/{p}") };
        let normalized = change::normalize(&full);
        if let Some(found) = normalized.as_deref().and_then(literal) {
            out.push(found);
        } else if change::is_glob(p) {
            let glob = change::Glob::new(p).map_err(|e| format!("--files {raw}: {e}"))?;
            let before = out.len();
            for entry in listing {
                let inside = if prefix.is_empty() { Some(entry.clone()) } else { change::strip_dir(entry, prefix) };
                if inside.is_some_and(|rest| glob.matches(&rest)) {
                    out.push(entry.clone());
                }
            }
            if out.len() == before {
                unmatched.push(raw.clone());
            }
        } else if normalized.is_none() {
            return Err(format!("--files {raw}: outside the repository"));
        } else {
            return Err(format!("--files {raw}: no such file"));
        }
    }
    if !patterns.is_empty() && unmatched.len() == patterns.len() {
        return Err(format!("--files matched nothing: {}", unmatched.join(", ")));
    }
    out.sort();
    out.dedup();
    Ok((out, unmatched))
}

/// `--version`: this tool and every underlying tool, found or not, then a
/// warning line for each tool whose version differs from `tools.toml`.
fn versions() -> String {
    let tools = stacks::Tools::find();
    let home = home();
    let temp = std::env::temp_dir();
    let run = |exe: &Option<PathBuf>, args: &[&str]| -> String {
        exe.as_ref().map_or_else(
            || "not found".to_string(),
            |e| {
                proc::Cmd::new(e)
                    .args(args)
                    .cwd(&temp)
                    .env("DOTNET_NOLOGO", "1")
                    // `go version` must not download the toolchain a GOTOOLCHAIN value names.
                    .env("GOTOOLCHAIN", "local")
                    .run()
                    .ok()
                    .filter(proc::Output::ok)
                    .map_or_else(|| "failed".to_string(), |o| o.stdout_text().lines().next().unwrap_or("").trim().to_string())
            },
        )
    };
    let pkg = |name: &str| -> String {
        let path = home.join("js").join("node_modules").join(name).join("package.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("version").and_then(|x| x.as_str()).map(String::from))
            .unwrap_or_else(|| "not installed".into())
    };
    let pssa_query = "(Get-Module -ListAvailable PSScriptAnalyzer | Sort-Object Version -Descending | Select-Object -First 1).Version.ToString()";
    let lines: Vec<(&str, String)> = std::thread::scope(|s| {
        let jobs: Vec<(&str, std::thread::ScopedJoinHandle<String>)> = vec![
            ("git", s.spawn(|| run(&git_exe(), &["--version"]))),
            ("rustc", s.spawn(|| run(&tools.rustc, &["--version"]))),
            ("clippy", s.spawn(|| run(&tools.cargo, &["clippy", "--version"]))),
            ("dotnet sdk", s.spawn(|| run(&tools.dotnet, &["--version"]))),
            ("dotnet format", s.spawn(|| run(&tools.dotnet, &["format", "--version"]))),
            ("ruff", s.spawn(|| run(&tools.ruff, &["--version"]))),
            ("node", s.spawn(|| run(&tools.node, &["--version"]))),
            ("pwsh", s.spawn(|| run(&tools.pwsh, &["--version"]))),
            ("PSScriptAnalyzer", s.spawn(|| run(&tools.pwsh, &["-NoProfile", "-NonInteractive", "-Command", pssa_query]))),
            ("ast-grep", s.spawn(|| run(&tools.ast_grep, &["--version"]))),
            ("go", s.spawn(|| run(&tools.go, &["version"]))),
            ("clang-tidy", s.spawn(|| stacks::cpp::version(tools.clang_tidy.as_deref()))),
        ];
        jobs.into_iter().map(|(n, h)| (n, h.join().unwrap_or_else(|_| "failed".into()))).collect()
    });
    let mut out = format!("modern-tara {VERSION}\n");
    for (name, v) in &lines {
        let _ = writeln!(out, "  {name:<28} {v}");
    }
    for name in [
        "eslint",
        "eslint-plugin-unicorn",
        "typescript-eslint",
        "typescript",
        "eslint-plugin-es-x",
        "@eslint/css",
        "stylelint",
        "stylelint-plugin-use-baseline",
    ] {
        let _ = writeln!(out, "  {name:<28} {}", pkg(name));
    }
    let _ = writeln!(out, "  {:<28} {}", "home", home.display());
    match toolset::load(&home) {
        Ok(set) => {
            for (name, pinned) in &set.tools {
                let installed = lines.iter().find(|(n, _)| n == name).map_or("not checked", |(_, v)| v.as_str());
                if let Some(w) = toolset::check(name, pinned, installed) {
                    let _ = writeln!(out, "{w}");
                }
            }
            for (name, pinned) in &set.npm {
                if let Some(w) = toolset::check(name, pinned, &pkg(name)) {
                    let _ = writeln!(out, "{w}");
                }
            }
        }
        Err(e) => {
            let _ = writeln!(out, "warning: {e}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain folder with these files, scanned as `Source::Dir`.
    fn folder(name: &str, files: &[&str]) -> (PathBuf, Change) {
        let root = std::env::temp_dir().join(format!("mt-select-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in files {
            let path = root.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let change = Change::new(root.clone(), Source::Dir, BTreeMap::new(), json!({}));
        (root, change)
    }

    fn pats(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn select_collects_unmatched_globs_and_goes_on() {
        let (root, change) = folder("some", &["a.py", "b.py", "sub/c.py"]);
        let (files, unmatched) = select(&change, &pats(&["[a-b].py", "*.rs", "{sub,lib}/*.py", "nope/**"]), "", &root).unwrap();
        assert_eq!(files, vec!["a.py", "b.py", "sub/c.py"]);
        assert_eq!(unmatched, vec!["*.rs", "nope/**"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_errors_only_when_every_pattern_matches_nothing() {
        let (root, change) = folder("none", &["a.py"]);
        let err = select(&change, &pats(&["*.rs", "x/[0-9].py"]), "", &root).unwrap_err();
        assert_eq!(err, "--files matched nothing: *.rs, x/[0-9].py");
        // A plain path that is missing stays an error of its own, even next to a match.
        let err = select(&change, &pats(&["*.py", "missing.py"]), "", &root).unwrap_err();
        assert_eq!(err, "--files missing.py: no such file");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_takes_an_existing_literal_path_before_any_glob() {
        // `[id]` as a class would match the folder `d`: the literal file wins.
        let (root, change) = folder("literal", &["app/[id]/page.css", "app/d/page.css", "app/i/other.tsx"]);
        let (files, unmatched) = select(&change, &pats(&["app/[id]/page.css"]), "", &root).unwrap();
        assert_eq!(files, vec!["app/[id]/page.css"]);
        assert_eq!(unmatched, Vec::<String>::new());
        // No such literal path: the class is a class.
        let (files, _) = select(&change, &pats(&["app/[id]/*.tsx"]), "", &root).unwrap();
        assert_eq!(files, vec!["app/i/other.tsx"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_does_not_read_the_repo_prefix_as_a_glob() {
        let (root, change) = folder("prefix", &["app/[id]/page.css", "app/d/page.css", "app/{x,y}/a.css", "app/x/b.css", "app/y/c.css"]);
        // `--repo app/[id] --files page.css`: only the file inside --repo.
        let (files, _) = select(&change, &pats(&["page.css"]), "app/[id]", &root).unwrap();
        assert_eq!(files, vec!["app/[id]/page.css"]);
        // `--repo "app/{x,y}" --files "*.css"`: the glob runs below the folder, not on `prefix/*.css`.
        let (files, unmatched) = select(&change, &pats(&["*.css"]), "app/{x,y}", &root).unwrap();
        assert_eq!(files, vec!["app/{x,y}/a.css"]);
        assert_eq!(unmatched, Vec::<String>::new());
        let (files, _) = select(&change, &pats(&["**/*.css"]), "app/[id]", &root).unwrap();
        assert_eq!(files, vec!["app/[id]/page.css"]);
        // A folder with no match for the glob: unmatched, and an error when alone.
        let err = select(&change, &pats(&["*.tsx"]), "app/[id]", &root).unwrap_err();
        assert_eq!(err, "--files matched nothing: *.tsx");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_globs_below_a_plain_prefix() {
        let (root, change) = folder("below", &["sub/a.py", "sub/deep/b.py", "SUB2/c.py", "top.py"]);
        let (files, _) = select(&change, &pats(&["*.py"]), "sub", &root).unwrap();
        assert_eq!(files, vec!["sub/a.py"]);
        let (files, _) = select(&change, &pats(&["**/*.py"]), "SUB", &root).unwrap();
        assert_eq!(files, vec!["sub/a.py", "sub/deep/b.py"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_repository_file_must_be_readable() {
        let o = cli::Opts::default();
        let (root, change) = folder("waivers", &["a.py"]);
        assert!(load_config(&o, &change).unwrap().waivers.file.is_none(), "no file: no waivers");
        let write = |bytes: &[u8]| std::fs::write(root.join(waiver::FILE), bytes).unwrap();
        // The listing is read once, so each case gets a fresh Change.
        let fresh = || Change::new(root.clone(), Source::Dir, BTreeMap::new(), json!({}));
        write(b"[[waiver]]\nrule = \"R\"\npaths = [\"*.py\"]\nreason = \"r\"\n");
        let set = load_config(&o, &fresh()).unwrap().waivers;
        assert_eq!((set.file.as_deref(), set.entries.len()), (Some("modern-tara.toml"), 1));
        write(&[0xff, 0xfe, b'x']);
        let err = load_config(&o, &fresh()).map(|_| ()).unwrap_err();
        assert!(err.starts_with("modern-tara.toml: cannot read: ") && err.contains("UTF-8"), "{err}");
        write(&vec![b'#'; change::MAX_FILE_BYTES + 1]);
        let err = load_config(&o, &fresh()).map(|_| ()).unwrap_err();
        assert!(err.starts_with("modern-tara.toml: cannot read: "), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn classic_scripts_survive_no_waivers_and_waivers_file() {
        let (root, _) = folder("classic", &["a.py"]);
        let fresh = || Change::new(root.clone(), Source::Dir, BTreeMap::new(), json!({}));
        // The repository's waiver entry is broken: only `[js]` may be read when the list is off or replaced.
        let repo = "[js]\nclassic-scripts = [\"public/**/*.js\"]\n\n[[waiver]]\nrule = \"R\"\nbogus = 1\n";
        std::fs::write(root.join(waiver::FILE), repo).unwrap();
        let off = cli::Opts { no_waivers: true, ..cli::Opts::default() };
        let config = load_config(&off, &fresh()).unwrap();
        assert!(config.waivers.file.is_none() && config.waivers.entries.is_empty());
        assert!(config.classic_scripts.iter().any(|g| g.matches("public/a/app.js")), "--no-waivers keeps classic-scripts");
        let err = load_config(&cli::Opts::default(), &fresh()).map(|_| ()).unwrap_err();
        assert!(err.contains("waiver 1: unknown key `bogus`"), "{err}");

        let other = root.join("other.toml");
        std::fs::write(&other, "[[waiver]]\nrule = \"R2\"\npaths = [\"*.py\"]\nreason = \"r\"\n").unwrap();
        let with_file = cli::Opts { waivers: Some(other.clone()), ..cli::Opts::default() };
        let config = load_config(&with_file, &fresh()).unwrap();
        assert_eq!(config.waivers.entries.len(), 1);
        assert_eq!(config.waivers.entries[0].rule, "R2", "the repository's own list is ignored");
        assert_eq!(config.waivers.file, Some(other.display().to_string()));
        assert!(config.classic_scripts.iter().any(|g| g.matches("public/app.js")), "--waivers keeps the repository's [js]");

        std::fs::write(&other, "[js]\nclassic-scripts = [\"x/*.js\"]\n").unwrap();
        let err = load_config(&with_file, &fresh()).map(|_| ()).unwrap_err();
        assert_eq!(err, format!("{}: [js] belongs in the repository's modern-tara.toml", other.display()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_names_a_pattern_over_the_brace_cap() {
        let (root, change) = folder("cap", &["a.py"]);
        let over = "{a,b}".repeat(9);
        let err = select(&change, &pats(&["a.py", &over]), "", &root).unwrap_err();
        assert!(err.starts_with(&format!("--files {over}: ")) && err.contains("256"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `--files mod.py` used to scan `Mod.py`: the first case-insensitive
    /// match came before the exact name.
    #[test]
    fn select_takes_the_exact_name_before_another_case() {
        let root = PathBuf::from("/modern-tara-nowhere");
        let listing = pats(&["Mod.py", "Only.py", "mod.py"]);
        let change = Change::with_listing(root.clone(), Source::Dir, BTreeMap::new(), listing);
        assert_eq!(select(&change, &pats(&["mod.py"]), "", &root).unwrap().0, vec!["mod.py"]);
        assert_eq!(select(&change, &pats(&["Mod.py"]), "", &root).unwrap().0, vec!["Mod.py"]);
        // Another case only where paths ignore it.
        let other = select(&change, &pats(&["only.py"]), "", &root);
        if cfg!(windows) {
            assert_eq!(other.unwrap().0, vec!["Only.py"]);
        } else {
            assert_eq!(other.unwrap_err(), "--files only.py: no such file");
        }
    }

    #[test]
    fn select_refuses_a_trailing_slash_with_a_hint() {
        let (root, change) = folder("slash", &["src/a.py"]);
        for p in ["src/", "src\\", "s*/"] {
            let err = select(&change, &pats(&[p]), "", &root).unwrap_err();
            assert!(err.starts_with(&format!("--files {p}: ")) && err.contains("write `s"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An unknown stack name used to give an `ok` report with no findings.
    #[test]
    fn an_unknown_stack_is_an_error_not_an_empty_pass() {
        let change = Change::new(PathBuf::new(), Source::Dir, BTreeMap::new(), json!({}));
        let temp = copy::TempRoot::create().unwrap();
        let ctx = stacks::Ctx {
            change: &change,
            temp: &temp,
            home: PathBuf::new(),
            tools: stacks::Tools::default(),
            timeout: None,
            classic_scripts: &[],
            type_info: true,
            patch: false,
            catalog_only: false,
        };
        let r = run_stack(&ctx, "cobol", &pats(&["a.cbl"]));
        assert_eq!(r.status, report::Status::Error);
        assert_eq!(r.messages, vec!["internal error: no stack named cobol"]);
    }

    fn finding(stack: &'static str, source: &'static str, rule: &str, file: &str, line: u32) -> Finding {
        Finding {
            stack,
            file: file.into(),
            line,
            column: 1,
            rule: rule.into(),
            message: String::new(),
            kind: report::Kind::Modern,
            confidence: report::Confidence::High,
            source,
            upgrade: None,
        }
    }

    /// The scanned text turns each tool's line into git's; ast-grep (tree-sitter)
    /// already counts `\n` like git.
    #[test]
    fn findings_get_git_line_numbers() {
        let (root, change) = folder("lines", &[]);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.js"), "// note\u{2028}more\nconst a = 1;\nvar b = a;\n").unwrap();
        std::fs::write(root.join("app.py"), "import os\n# a\rb = 1\ny = os.path.join('a', 'b')\n").unwrap();
        std::fs::write(root.join("plain.py"), "x = 1\n").unwrap();
        let mut all = vec![
            finding("js", "tool", "no-var", "app.js", 4),
            finding("js", "ast-grep", "javascript-http-client-package", "app.js", 3),
            finding("python", "tool", "PTH118", "app.py", 4),
            finding("python", "tool", "UP006", "plain.py", 1),
            finding("python", "tool", "UP006", "gone.py", 7),
        ];
        to_git_lines(&change, &mut all).unwrap();
        let lines: Vec<u32> = all.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![3, 3, 3, 1, 7]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A changed file whose copy failed to write is unscanned for every stack
    /// that takes it (`not copied: <error>`), so `--gate` cannot pass on it;
    /// `--allow-skipped` marks only its own stacks.
    #[test]
    fn a_failed_copy_is_unscanned_not_copied() {
        let (root, _) = folder("not-copied", &["ok.py", "blocked/inner.py", "big.py"]);
        let files: BTreeMap<String, Lines> = pats(&["ok.py", "blocked/inner.py"]).into_iter().map(|f| (f, Lines::All)).collect();
        let change = Change::new(root.clone(), Source::Dir, files, json!({}));
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        // A file where the copy needs a folder: `blocked/inner.py` cannot be written.
        std::fs::write(dest.join("blocked"), "a file").unwrap();
        assert_eq!(change.materialize(&dest, &pats(&["ok.py", "blocked/inner.py"])).unwrap(), 1);
        std::fs::remove_file(root.join("big.py")).unwrap();
        let mut reports = vec![StackReport::new("python", pats(&["ok.py", "blocked/inner.py", "big.py"])), StackReport::new("rust", Vec::new())];
        let touched = pats(&["ok.py", "blocked/inner.py", "big.py"]);
        let not_copied = not_copied(&change, &mut reports, &touched, &pats(&["rust"])).unwrap();
        assert_eq!(not_copied.keys().collect::<Vec<_>>(), vec!["blocked/inner.py"]);
        let python = &reports[0];
        assert!(python.unscanned["blocked/inner.py"].starts_with("not copied: "), "{:?}", python.unscanned);
        assert!(python.unscanned["big.py"].starts_with("unreadable or over "), "{:?}", python.unscanned);
        assert!(!python.unscanned.contains_key("ok.py"));
        assert!(!python.allowed && reports[1].allowed);
        assert_eq!(report::exit_code(&[], &reports, &report::NoStack::new(), true), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unmatched_lands_in_describe_and_warnings() {
        let described = with_unmatched(json!({"mode": "files"}), &pats(&["*.rs"]));
        assert_eq!(described["unmatched"], json!(["*.rs"]));
        assert!(with_unmatched(json!({"mode": "files"}), &[]).get("unmatched").is_none());
        let change = Change::new(PathBuf::new(), Source::Dir, BTreeMap::new(), described);
        assert_eq!(unmatched_warnings(&change), vec!["--files *.rs matches nothing"]);
    }
}
