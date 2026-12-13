//! The composite action's steps, run the way a GitHub runner runs them: the
//! `run:` block of a step is cut out of `action.yml` by plain text parsing,
//! saved as a script and started with `pwsh -command ". '<script>'"`, with the
//! step's `env:` names set by hand. A step that reads another step's output
//! (`${{ steps.<id>.outputs.<name> }}`) gets what that step wrote to its
//! `GITHUB_OUTPUT` file. Repositories are built at test time; a shallow clone
//! stands in for `actions/checkout` with its default depth. The download step
//! runs only as far as its version check (a dead proxy keeps it off the
//! network), or on a local archive. A machine without `pwsh` or `git` skips
//! every test.

use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

const ZEROS: &str = "0000000000000000000000000000000000000000";
const CHECK: &str = "Runner check";
const CHOOSE: &str = "Choose the range";
const DOWNLOAD: &str = "Download and verify modern-tara";
const SCAN: &str = "Scan";
/// A Python file with one high-confidence modern finding (ruff UP018, whose fix is safe).
const RED: &str = "import os.path\n\nprint(str(\"a\"))\n";

fn available() -> bool {
    let ok = |program: &str, args: &[&str]| Command::new(program).args(args).output().is_ok_and(|o| o.status.success());
    let have = ok("pwsh", &["-NoProfile", "-NonInteractive", "-Command", "exit 0"]) && ok("git", &["--version"]);
    if !have {
        eprintln!("skipped: pwsh and git are both needed");
    }
    have
}

fn action_text() -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("action.yml")).unwrap()
}

/// The lines of `action.yml` between the step called `name` and the next one.
fn find_step(name: &str) -> Option<Vec<String>> {
    let text = action_text();
    let header = format!("    - name: {name}");
    let mut lines = text.lines().skip_while(|l| l.trim_end() != header);
    lines.next()?;
    Some(lines.take_while(|l| !l.starts_with("    - ")).map(str::to_string).collect())
}

fn step_lines(name: &str) -> Vec<String> {
    let lines = find_step(name).unwrap_or_default();
    assert!(!lines.is_empty(), "no step called {name} in action.yml");
    lines
}

fn has_step(name: &str) -> bool {
    find_step(name).is_some()
}

fn step_id(name: &str) -> Option<String> {
    step_lines(name).iter().find_map(|l| l.strip_prefix("      id: ").map(|id| id.trim().to_string()))
}

/// The step's `run: |` block with its indentation removed.
fn run_block(name: &str) -> String {
    let lines = step_lines(name);
    let at = lines.iter().position(|l| l.trim_end() == "      run: |").unwrap_or_else(|| panic!("step {name} has no `run: |` block"));
    let mut out = String::new();
    for line in &lines[at + 1..] {
        if line.trim().is_empty() {
            out.push('\n');
        } else if let Some(body) = line.strip_prefix("        ") {
            out.push_str(body);
            out.push('\n');
        } else {
            break;
        }
    }
    out
}

/// The names and values under the step's `env:`.
fn env_entries(name: &str) -> Vec<(String, String)> {
    let lines = step_lines(name);
    let Some(at) = lines.iter().position(|l| l.trim_end() == "      env:") else {
        return Vec::new();
    };
    lines[at + 1..]
        .iter()
        .take_while(|l| l.starts_with("        "))
        .filter_map(|l| l.trim().split_once(':').map(|(k, v)| (k.to_string(), v.trim().to_string())))
        .collect()
}

fn env_names(name: &str) -> Vec<String> {
    env_entries(name).into_iter().map(|(k, _)| k).collect()
}

/// `steps.<id>.outputs.<name>` of an env value `${{ steps.<id>.outputs.<name> }}`, as `<id>.<name>`.
fn step_output_ref(value: &str) -> Option<String> {
    let inner = value.strip_prefix("${{")?.strip_suffix("}}")?.trim();
    let (id, name) = inner.strip_prefix("steps.")?.split_once(".outputs.")?;
    Some(format!("{id}.{name}"))
}

struct Work(PathBuf);

impl Work {
    fn new() -> Work {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mt-act-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("runner")).unwrap();
        Work(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_cmd(dir: &Path, args: &[&str]) -> std::process::Output {
    let hooks = dir.join(".no-hooks");
    Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_cmd(dir, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn url(dir: &Path) -> String {
    let p = dir.display().to_string().replace('\\', "/");
    if p.starts_with('/') { format!("file://{p}") } else { format!("file:///{p}") }
}

fn init(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    // GitHub serves a commit by its id even after a force push left it unreachable.
    git(dir, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
}

/// A commit that appends a line to `notes.md`; its id.
fn commit(dir: &Path, line: &str) -> String {
    let file = dir.join("notes.md");
    let mut text = fs::read_to_string(&file).unwrap_or_default();
    text.push_str(line);
    text.push('\n');
    fs::write(&file, text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", line]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A commit that writes `path` with `text`; its id.
fn commit_file(dir: &Path, path: &str, text: &str) -> String {
    let file = dir.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", path]);
    git(dir, &["rev-parse", "HEAD"])
}

/// What `actions/checkout` leaves: a clone with `depth` 1.
fn shallow_clone(work: &Work, origin: &Path, extra: &[&str]) -> PathBuf {
    let dest = work.path("clone");
    let mut args = vec!["clone", "-q", "--depth", "1"];
    args.extend_from_slice(extra);
    let src = url(origin);
    args.push(&src);
    args.push("clone");
    git(&work.0, &args);
    assert_eq!(git(&dest, &["rev-parse", "--is-shallow-repository"]), "true");
    dest
}

/// `main`: A - B; `feature`: A - C. Returns (A, B, C), `main` checked out.
fn forked(origin: &Path) -> (String, String, String) {
    init(origin);
    let a = commit(origin, "a");
    git(origin, &["checkout", "-q", "-b", "feature"]);
    let c = commit(origin, "c");
    git(origin, &["checkout", "-q", "main"]);
    let b = commit(origin, "b");
    (a, b, c)
}

/// `main`: A - B - E; `branch`: B - C (adds the red `app.py`) - D (notes only).
/// Returns (B, C, D, E), `main` checked out.
fn branched(origin: &Path, branch: &str) -> (String, String, String, String) {
    init(origin);
    commit(origin, "a");
    let b = commit(origin, "b");
    git(origin, &["checkout", "-q", "-b", branch]);
    let c = commit_file(origin, "app.py", RED);
    let d = commit(origin, "d");
    git(origin, &["checkout", "-q", "main"]);
    let e = commit(origin, "e");
    (b, c, d, e)
}

struct Run {
    code: i32,
    out: String,
    report: Option<Value>,
    /// Every output the steps wrote, as `<step id>.<name>`.
    outputs: HashMap<String, String>,
}

/// The values every step gets unless a test gives its own.
fn default_vars(work: &Work, repo: &Path) -> Vec<(String, String)> {
    let runner = work.path("runner");
    let sha = git_cmd(repo, &["rev-parse", "HEAD"]);
    let mut head = String::from_utf8_lossy(&sha.stdout).trim().to_string();
    if head.is_empty() {
        head = "1111111111111111111111111111111111111111".into();
    }
    let bin = env!("CARGO_BIN_EXE_modern-tara");
    let vars = [
        ("GITHUB_EVENT_NAME", "push".to_string()),
        ("GITHUB_SHA", head),
        ("GITHUB_REF", "refs/heads/main".into()),
        ("GITHUB_ACTION_PATH", env!("CARGO_MANIFEST_DIR").into()),
        // As `uses: ./` would have it: the action's checkout is the workspace.
        ("GITHUB_WORKSPACE", env!("CARGO_MANIFEST_DIR").into()),
        ("RUNNER_OS", if cfg!(windows) { "Windows" } else { "Linux" }.into()),
        ("RUNNER_ARCH", "X64".into()),
        ("RUNNER_TEMP", runner.display().to_string()),
        ("GITHUB_STEP_SUMMARY", runner.join("job-summary.md").display().to_string()),
        ("GITHUB_OUTPUT", runner.join("output.txt").display().to_string()),
        ("MT_EXE", bin.into()),
        ("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR").into()),
        ("MODERN_TARA_CACHE", work.path("cache").display().to_string()),
        ("MT_RANGE", String::new()),
        ("MT_ARGS", "--stacks python".into()),
        ("MT_WAIVERS", String::new()),
        ("MT_ALLOW_SKIPPED", String::new()),
        ("MT_ANNOTATIONS", "true".into()),
        ("MT_SARIF", String::new()),
        ("MT_BASELINE", String::new()),
        ("MT_ALLOW_PRT", "false".into()),
        ("MT_TEST_EVENT", String::new()),
        ("MT_PR_BASE", String::new()),
        ("MT_PR_HEAD", String::new()),
        ("MT_MG_BASE", String::new()),
        ("MT_MG_HEAD", String::new()),
        ("MT_BEFORE", String::new()),
        ("MT_DEFAULT_BRANCH", "main".into()),
        ("MT_VERSION", String::new()),
        ("MT_ARCHIVE", String::new()),
        ("MT_ACTION_REF", String::new()),
        ("MT_ACTION_REPO", String::new()),
        ("GH_TOKEN", String::new()),
        ("HTTP_PROXY", "http://127.0.0.1:9".into()),
        ("HTTPS_PROXY", "http://127.0.0.1:9".into()),
    ];
    vars.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Runs the `run:` blocks of `steps` in order in `repo`, under the form GitHub
/// uses, and stops at the first one that fails.
fn run_steps(work: &Work, steps: &[&str], repo: &Path, env: &[(&str, &str)]) -> Run {
    run_steps_with(work, steps, repo, env, "")
}

/// [`run_steps`] with `preamble` (PowerShell) run first in each step: stand-in
/// functions there win over cmdlets and programs of the same name. A `PATH`
/// in `env` replaces the test's own (the modern-tara build folder still comes first).
fn run_steps_with(work: &Work, steps: &[&str], repo: &Path, env: &[(&str, &str)], preamble: &str) -> Run {
    let runner = work.path("runner");
    let report = runner.join("modern-tara.json");
    let _ = fs::remove_file(&report);
    let output = runner.join("output.txt");
    let mut vars = default_vars(work, repo);
    for (k, v) in env {
        vars.retain(|(name, _)| name != k);
        vars.push(((*k).to_string(), (*v).to_string()));
    }
    let bin = env!("CARGO_BIN_EXE_modern-tara");
    let mut outputs: HashMap<String, String> = HashMap::new();
    let mut text = String::new();
    let mut code = 0;
    for step in steps {
        let script = work.path("step.ps1");
        fs::write(&script, format!("{preamble}{}", run_block(step))).unwrap();
        let _ = fs::remove_file(&output);
        let mut step_vars = vars.clone();
        for (name, value) in env_entries(step) {
            if let Some(key) = step_output_ref(&value) {
                // What the test gives wins, then what an earlier step wrote, then the default.
                let given = env.iter().any(|(k, _)| *k == name);
                let have = step_vars.iter().any(|(k, _)| *k == name);
                if let Some(written) = outputs.get(&key).filter(|_| !given) {
                    step_vars.retain(|(k, _)| *k != name);
                    step_vars.push((name, written.clone()));
                } else if !have {
                    step_vars.push((name, String::new()));
                }
            } else {
                // A new input in the step must get a value here, or the test would run it empty.
                assert!(step_vars.iter().any(|(k, _)| *k == name) || name == "GH_TOKEN", "step {step} reads {name}: give it a value in tests/action.rs");
            }
        }
        let mut cmd = Command::new("pwsh");
        cmd.args(["-NoProfile", "-NonInteractive", "-command"]).arg(format!(". '{}'", script.display())).current_dir(repo);
        // The job's own tokens never reach a test step unless the test sets them.
        for name in ["GITHUB_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL"] {
            cmd.env_remove(name);
        }
        for (k, v) in &step_vars {
            cmd.env(k, v);
        }
        let given = env.iter().find(|(k, _)| *k == "PATH").map(|(_, v)| std::ffi::OsString::from(v));
        cmd.env("PATH", prepend_to(Path::new(bin).parent().unwrap(), given.or_else(|| std::env::var_os("PATH"))));
        let out = cmd.output().expect("pwsh");
        text.push_str(&String::from_utf8_lossy(&out.stdout));
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        if let (Some(id), Ok(written)) = (step_id(step), fs::read_to_string(&output)) {
            for line in written.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    outputs.insert(format!("{id}.{k}"), v.to_string());
                }
            }
        }
        code = out.status.code().unwrap_or(-1);
        if code != 0 {
            break;
        }
    }
    let report = fs::read(&report).ok().and_then(|b| serde_json::from_slice(&b).ok());
    Run { code, out: flatten(&text), report, outputs }
}

fn run_step(work: &Work, step: &str, repo: &Path, env: &[(&str, &str)]) -> Run {
    run_steps(work, &[step], repo, env)
}

/// The range step (when the action has one) and the scan, as a job runs them.
fn scan(work: &Work, repo: &Path, env: &[(&str, &str)]) -> Run {
    let steps: Vec<&str> = [CHOOSE, SCAN].into_iter().filter(|s| has_step(s)).collect();
    run_steps(work, &steps, repo, env)
}

/// pwsh prints a thrown message as a block that it word-wraps to the console
/// width, each line after a `     | ` marker, with colour codes around. This
/// drops the codes, the source excerpt and the `~~~` marker and joins the
/// rest with single spaces, so an assertion does not depend on the width.
fn flatten(text: &str) -> String {
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                for e in chars.by_ref() {
                    if e.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            '\u{7}' | '\r' => {}
            _ => plain.push(c),
        }
    }
    let mut words: Vec<&str> = Vec::new();
    for line in plain.lines() {
        let body = match line.split_once('|') {
            Some((before, after)) if before.trim().is_empty() || before.trim() == "Line" => after,
            Some((before, _)) if before.trim().chars().all(|c| c.is_ascii_digit()) => continue,
            _ => line,
        };
        if body.trim().chars().all(|c| c == '~') {
            continue;
        }
        words.extend(body.split_whitespace());
    }
    words.join(" ")
}

#[test]
fn wrapped_error_text_is_joined_whatever_the_console_width() {
    // Captured from pwsh 7.6 for a `throw`, wrapped at 120 columns, and the
    // same text re-wrapped at 40.
    let wide = "\u{1b}[31;1mException: \u{1b}[0mC:\\t\\step.ps1:1\u{1b}[0m\r\n\u{1b}[36;1mLine |\u{1b}[0m\r\n\u{1b}[36;1m   1 | \u{1b}[0m \u{1b}[36;1mthrow \"modern-tara: version is older\u{1b}[0m \u{7}\u{1b}[0m\r\n\u{1b}[36;1m     | \u{1b}[31;1m ~~~~~~~~~~~~~~~~~~~~~~~~\u{1b}[0m\r\n\u{1b}[36;1m     | \u{1b}[31;1mmodern-tara: version is older than this action, which needs modern-tara 0.5.0 or newer (older releases reject\u{1b}[0m\r\n\u{1b}[36;1m     | \u{1b}[31;1m--range a...b and --allow-skipped); use v0.5.0 or later\u{1b}[0m\r\n";
    let narrow = "Exception: C:\\t\\step.ps1:1\nLine |\n   1 |  throw \"modern-tara: ver\n     |  ~~~~~~~~~~~~~~~~~~~~~~~~\n     | modern-tara: version is older than this\n     | action, which needs modern-tara 0.5.0 or\n     | newer (older releases reject --range\n     | a...b and --allow-skipped); use v0.5.0\n     | or later\n";
    for text in [wide, narrow] {
        let flat = flatten(text);
        assert!(
            flat.contains("which needs modern-tara 0.5.0 or newer (older releases reject --range a...b and --allow-skipped); use v0.5.0 or later"),
            "{flat}"
        );
        assert!(!flat.contains('|'), "{flat}");
    }
}

fn prepend_path(dir: &Path) -> std::ffi::OsString {
    prepend_to(dir, std::env::var_os("PATH"))
}

/// `dir`, then the folders of `path`.
fn prepend_to(dir: &Path, path: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut parts = vec![dir.to_path_buf()];
    parts.extend(std::env::split_paths(&path.unwrap_or_default()));
    std::env::join_paths(parts).unwrap()
}

fn change(run: &Run) -> &Value {
    let report = run.report.as_ref().unwrap_or_else(|| panic!("no JSON report (exit {}):\n{}", run.code, run.out));
    &report["change"]
}

/// Asserts a scan of `from...to` (a merge base) and that it did not pass.
fn assert_merge_base_scan(run: &Run, from: &str, to: &str) {
    let ch = change(run);
    assert_eq!(ch["merge_base"], true, "{}", run.out);
    assert_eq!(ch["from"], from, "{}", run.out);
    assert_eq!(ch["to"], to, "{}", run.out);
    // The red app.py is in the change: findings (1) or no ruff here (2), never 0.
    assert_ne!(run.code, 0, "{}", run.out);
}

/// Asserts a scan of every file of commit `sha` and that it did not pass.
fn assert_whole_commit_scan(run: &Run, sha: &str) {
    let ch = change(run);
    assert_eq!(ch["all_lines"], true, "{}", run.out);
    assert_eq!(ch["to"], sha, "{}", run.out);
    assert_ne!(run.code, 0, "{}", run.out);
}

#[test]
fn steps_are_found() {
    assert!(run_block(SCAN).contains("$host.SetShouldExit($code)"));
    assert!(env_names(SCAN).contains(&"MT_ARGS".to_string()));
    assert!(env_names(CHOOSE).contains(&"MT_RANGE".to_string()));
    assert!(run_block(DOWNLOAD).contains("-lt [version]'0.7.0'"));
    assert_eq!(step_id(CHOOSE).as_deref(), Some("range"));
}

/// A script that does not parse ends its step with exit 1, the code for
/// findings, before its `trap` exists; `"$name: x"` is such a script.
#[test]
fn every_run_block_parses() {
    if !available() {
        return;
    }
    let work = Work::new();
    let names: Vec<String> = action_text().lines().filter_map(|l| l.strip_prefix("    - name: ").map(str::to_string)).collect();
    let mut checked = 0;
    for name in names.iter().filter(|n| step_lines(n).iter().any(|l| l.trim_end() == "      run: |")) {
        let script = work.path("parse.ps1");
        fs::write(&script, run_block(name)).unwrap();
        let check = "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile($env:SCRIPT, [ref]$null, [ref]$errors); $errors | ForEach-Object { \"line $($_.Extent.StartLineNumber): $($_.Message)\" }";
        let out = Command::new("pwsh").args(["-NoProfile", "-NonInteractive", "-Command", check]).env("SCRIPT", &script).output().expect("pwsh");
        let errors = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && errors.trim().is_empty(), "step {name} does not parse: {errors}");
        checked += 1;
    }
    assert!(checked >= 5, "only {checked} run blocks found");
}

#[test]
fn pull_request_on_a_depth_one_clone_reaches_the_merge_base() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (a, b, c) = forked(&origin);
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    let run = scan(&work, &clone, &[("GITHUB_EVENT_NAME", "pull_request"), ("MT_PR_BASE", &b), ("MT_PR_HEAD", &c)]);
    assert_eq!(run.code, 0, "{}", run.out);
    let ch = change(&run);
    assert_eq!(ch["merge_base"], true, "{}", run.out);
    assert_eq!(ch["from"], a.as_str());
    assert_eq!(ch["to"], c.as_str());
}

#[test]
fn push_creating_the_default_branch_scans_every_file_of_the_commit() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit_file(&origin, "app.py", RED);
    commit(&origin, "b");
    let c = commit(&origin, "c");
    let clone = shallow_clone(&work, &origin, &[]);
    // Before 0.7.0 this was c~1..c: notes.md only, and the red app.py passed.
    let run = scan(&work, &clone, &[("MT_BEFORE", ZEROS)]);
    assert_whole_commit_scan(&run, &c);
}

#[test]
fn push_scans_from_before() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    commit(&origin, "b");
    let c = commit(&origin, "c");
    let clone = shallow_clone(&work, &origin, &[]);
    let run = scan(&work, &clone, &[("MT_BEFORE", &a)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["merge_base"], false);
    assert_eq!(change(&run)["from"], a.as_str());
    assert_eq!(change(&run)["to"], c.as_str());
}

#[test]
fn force_push_to_the_default_branch_scans_from_the_merge_base() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit_file(&origin, "app.py", RED);
    // A reword: the same tree under a new id, pushed with --force.
    git(&origin, &["commit", "-q", "--amend", "--no-verify", "-m", "reworded"]);
    let reworded = git(&origin, &["rev-parse", "HEAD"]);
    let clone = shallow_clone(&work, &origin, &[]);
    // b..reworded is an empty diff: the red app.py would pass unseen.
    let run = scan(&work, &clone, &[("MT_BEFORE", &b)]);
    assert_merge_base_scan(&run, &a, &reworded);
}

#[test]
fn force_push_whose_old_commit_is_gone_scans_every_file() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit_file(&origin, "app.py", RED);
    let b = commit(&origin, "b");
    let clone = shallow_clone(&work, &origin, &[]);
    let run = scan(&work, &clone, &[("MT_BEFORE", "3333333333333333333333333333333333333333")]);
    assert_whole_commit_scan(&run, &b);
}

#[test]
fn force_push_onto_an_unrelated_history_scans_every_file() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let b = commit(&origin, "b");
    git(&origin, &["checkout", "-q", "--orphan", "other"]);
    git(&origin, &["rm", "-q", "-r", "--cached", "."]);
    fs::remove_file(origin.join("notes.md")).unwrap();
    let x = commit_file(&origin, "app.py", RED);
    git(&origin, &["branch", "-q", "-M", "other", "main"]);
    let clone = shallow_clone(&work, &origin, &[]);
    let run = scan(&work, &clone, &[("MT_BEFORE", &b)]);
    assert_whole_commit_scan(&run, &x);
}

#[test]
fn new_branch_is_scanned_against_the_default_branch() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (b, _, d, _) = branched(&origin, "feature");
    // A single-branch depth-1 clone: origin/main is not there at all.
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    // Before 0.7.0 this was d~1..d: notes.md only, and the red app.py of c passed.
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/heads/feature"), ("MT_BEFORE", ZEROS)]);
    assert_merge_base_scan(&run, &b, &d);
}

#[test]
fn push_to_a_branch_is_scanned_against_the_default_branch_not_before() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (b, c, d, _) = branched(&origin, "feature");
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    // A red push (c) and then an unrelated one (d): c..d alone would be green.
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/heads/feature"), ("MT_BEFORE", &c)]);
    assert_merge_base_scan(&run, &b, &d);
    // The default branch name from origin when the event has none.
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/heads/feature"), ("MT_BEFORE", &c), ("MT_DEFAULT_BRANCH", "")]);
    assert_merge_base_scan(&run, &b, &d);
    // A tag is not the default branch either.
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/tags/v9.9.9"), ("MT_BEFORE", ZEROS)]);
    assert_merge_base_scan(&run, &b, &d);
}

#[test]
fn branch_with_no_history_in_common_with_the_default_branch_scans_every_file() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    git(&origin, &["checkout", "-q", "--orphan", "pages"]);
    git(&origin, &["rm", "-q", "-r", "--cached", "."]);
    fs::remove_file(origin.join("notes.md")).unwrap();
    let x = commit_file(&origin, "app.py", RED);
    git(&origin, &["checkout", "-q", "main"]);
    let clone = shallow_clone(&work, &origin, &["--branch", "pages"]);
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/heads/pages"), ("MT_BEFORE", ZEROS)]);
    assert_whole_commit_scan(&run, &x);
}

#[test]
fn merge_group_is_scanned_against_its_base() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let queue = "gh-readonly-queue/main/pr-7-0123456789abcdef";
    let (b, _, d, _) = branched(&origin, queue);
    let clone = shallow_clone(&work, &origin, &["--branch", queue]);
    let run =
        scan(&work, &clone, &[("GITHUB_EVENT_NAME", "merge_group"), ("GITHUB_REF", &format!("refs/heads/{queue}")), ("MT_MG_BASE", &b), ("MT_MG_HEAD", &d)]);
    assert_merge_base_scan(&run, &b, &d);
}

#[test]
fn workflow_dispatch_scans_a_branch_against_the_default_branch_and_the_default_branch_whole() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (b, _, d, _) = branched(&origin, "feature");
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    let run = scan(&work, &clone, &[("GITHUB_EVENT_NAME", "workflow_dispatch"), ("GITHUB_REF", "refs/heads/feature")]);
    assert_merge_base_scan(&run, &b, &d);
    // On the default branch there is no change to compare with: every file of the commit.
    let tip = commit_file(&origin, "app.py", RED);
    let work = Work::new();
    let clone = shallow_clone(&work, &origin, &[]);
    let run = scan(&work, &clone, &[("GITHUB_EVENT_NAME", "workflow_dispatch"), ("GITHUB_REF", "refs/heads/main")]);
    assert_whole_commit_scan(&run, &tip);
}

#[test]
fn test_event_input_replaces_the_workflow_event() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (b, _, d, _) = branched(&origin, "feature");
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    let event = work.path("event.json");
    let json = serde_json::json!({"event_name": "push", "sha": d, "ref": "refs/heads/feature", "before": ZEROS, "default_branch": "main"});
    fs::write(&event, json.to_string()).unwrap();
    // The workflow's own event says pull request, with commits that do not exist.
    let run = scan(
        &work,
        &clone,
        &[
            ("MT_TEST_EVENT", &event.display().to_string()),
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_SHA", ZEROS),
            ("MT_PR_BASE", "4444444444444444444444444444444444444444"),
            ("MT_PR_HEAD", "5555555555555555555555555555555555555555"),
        ],
    );
    assert_merge_base_scan(&run, &b, &d);
}

#[test]
fn push_of_a_root_commit_scans_every_line() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let clone = shallow_clone(&work, &origin, &[]);
    let run = scan(&work, &clone, &[("MT_BEFORE", ZEROS)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["all_lines"], true, "{}", run.out);
}

#[test]
fn explicit_three_dot_range_on_a_shallow_clone_finds_the_merge_base() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (a, _, c) = forked(&origin);
    let clone = shallow_clone(&work, &origin, &["--no-single-branch", "--branch", "feature"]);
    let run = scan(&work, &clone, &[("MT_RANGE", "origin/main...HEAD")]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["merge_base"], true);
    assert_eq!(change(&run)["from"], a.as_str());
    assert_eq!(change(&run)["to"], c.as_str());
}

#[test]
fn explicit_two_dot_range_is_used_as_given() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit(&origin, "b");
    let clone = work.path("clone");
    git(&work.0, &["clone", "-q", &url(&origin), "clone"]);
    let run = scan(&work, &clone, &[("MT_RANGE", &format!("{a}..{b}"))]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["merge_base"], false);
}

#[test]
fn range_input_that_looks_like_an_option_is_refused() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let run = scan(&work, &origin, &[("MT_RANGE", "--output=x..HEAD")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("range must be"), "{}", run.out);
    assert!(!origin.join("x..HEAD").exists());
}

#[test]
fn failed_history_fetch_names_the_fix() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    commit(&origin, "b");
    let clone = shallow_clone(&work, &origin, &[]);
    git(&clone, &["remote", "set-url", "origin", &url(&work.path("gone"))]);
    for env in [vec![], vec![("MT_RANGE", "HEAD~1...HEAD")]] {
        let run = scan(&work, &clone, &env);
        // Not a finding: the change could not be read, so exit 2.
        assert_eq!(run.code, 2, "{}", run.out);
        assert!(run.out.contains("could not fetch the full history from origin"), "{}", run.out);
        assert!(run.out.contains("fetch-depth: 0"), "{}", run.out);
    }
}

#[test]
fn history_that_stays_shallow_is_exit_2() {
    if !available() {
        return;
    }
    let work = Work::new();
    let full = work.path("full");
    let (_, b, c) = forked(&full);
    // origin is itself a depth-1 clone: `git fetch --unshallow` from it exits 0 and leaves the clone shallow.
    git(&work.0, &["clone", "-q", "--depth", "1", "--no-single-branch", &url(&full), "origin"]);
    let clone = shallow_clone(&work, &work.path("origin"), &["--no-single-branch"]);
    for env in [
        vec![("MT_BEFORE", ZEROS)],
        vec![("GITHUB_EVENT_NAME", "pull_request"), ("MT_PR_BASE", &b), ("MT_PR_HEAD", &c)],
        vec![("MT_RANGE", "origin/main...origin/feature")],
    ] {
        let run = scan(&work, &clone, &env);
        assert_eq!(run.code, 2, "{env:?}: {}", run.out);
        assert!(run.out.contains("still shallow"), "{env:?}: {}", run.out);
        assert!(run.report.is_none(), "{env:?}: {}", run.out);
    }
}

#[test]
fn failed_pull_request_fetch_names_the_fix() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (_, b, c) = forked(&origin);
    let clone = work.path("clone");
    // The pull request head is not in the clone, and origin cannot be reached.
    git(&work.0, &["clone", "-q", "--single-branch", "--branch", "main", &url(&origin), "clone"]);
    git(&clone, &["remote", "set-url", "origin", &url(&work.path("gone"))]);
    let run = scan(&work, &clone, &[("GITHUB_EVENT_NAME", "pull_request"), ("MT_PR_BASE", &b), ("MT_PR_HEAD", &c)]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("could not fetch the pull request commits"), "{}", run.out);
    assert!(run.out.contains("fetch-depth: 0"), "{}", run.out);
}

#[test]
fn pull_request_commits_already_in_a_full_clone_need_no_fetch() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (a, b, c) = forked(&origin);
    let clone = work.path("clone");
    // fetch-depth: 0 with persist-credentials: false on a private repository: origin answers nothing.
    git(&work.0, &["clone", "-q", "--no-single-branch", &url(&origin), "clone"]);
    git(&clone, &["remote", "set-url", "origin", &url(&work.path("gone"))]);
    let run = scan(&work, &clone, &[("GITHUB_EVENT_NAME", "pull_request_target"), ("MT_PR_BASE", &b), ("MT_PR_HEAD", &c)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["from"], a.as_str());
    assert_eq!(change(&run)["to"], c.as_str());
}

#[test]
fn failed_default_branch_fetch_is_exit_2() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    branched(&origin, "feature");
    let clone = work.path("clone");
    git(&work.0, &["clone", "-q", "--single-branch", "--branch", "feature", &url(&origin), "clone"]);
    git(&clone, &["remote", "set-url", "origin", &url(&work.path("gone"))]);
    let run = scan(&work, &clone, &[("GITHUB_REF", "refs/heads/feature"), ("MT_BEFORE", ZEROS)]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("default branch"), "{}", run.out);
    assert!(run.report.is_none(), "{}", run.out);
}

#[test]
fn pull_request_target_is_refused_without_the_opt_in() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let config = isolated_git_config(&work);
    let env = |event: &'static str, allow: &'static str| {
        [("GITHUB_EVENT_NAME", event), ("MT_ALLOW_PRT", allow), ("GIT_CONFIG_GLOBAL", config.as_str()), ("GIT_CONFIG_NOSYSTEM", "1")]
    };
    let run = run_step(&work, CHECK, &repo, &env("pull_request_target", "false"));
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("pull_request_target"), "{}", run.out);
    assert!(run.out.contains("allow-pull-request-target"), "{}", run.out);
    // Every other event, and an empty input, run as before.
    for (event, allow) in [("pull_request", "false"), ("push", ""), ("pull_request", "true")] {
        let run = run_step(&work, CHECK, &repo, &env(event, allow));
        assert_eq!(run.code, 0, "{event} {allow}: {}", run.out);
    }
    let run = run_step(&work, CHECK, &repo, &env("push", "yes"));
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("allow-pull-request-target must be true or false"), "{}", run.out);
}

/// An empty file for `GIT_CONFIG_GLOBAL`, so the machine's git config stays out.
fn isolated_git_config(work: &Work) -> String {
    let empty = work.path("empty.gitconfig");
    fs::write(&empty, "").unwrap();
    empty.display().to_string()
}

const TOKEN: &str = "eC1hY2Nlc3MtdG9rZW46c2VjcmV0";

/// A git config file `[http] extraheader` (any URL or none) in which holds the token.
fn credential_config(path: &Path, url: Option<&str>) {
    let section = url.map_or_else(|| "[http]".to_string(), |u| format!("[http \"{u}\"]"));
    fs::write(path, format!("{section}\n\textraheader = AUTHORIZATION: basic {TOKEN}\n")).unwrap();
}

fn slashed(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// An existing `path` as the action names it: .NET's `GetFullPath` writes an
/// 8.3 name in its long form (GitHub's Windows runners set TEMP to `RUNNER~1`).
fn named(path: &Path) -> String {
    if !cfg!(windows) {
        return path.display().to_string();
    }
    let real = fs::canonicalize(path).unwrap().display().to_string();
    real.strip_prefix(r"\\?\").map_or_else(|| real.clone(), str::to_string)
}

/// A repository with one commit at `name` in `work`.
fn checkout(work: &Work, name: &str) -> PathBuf {
    let repo = work.path(name);
    init(&repo);
    commit(&repo, "a");
    repo
}

/// The runner check of an opted-in `pull_request_target` job in `repo`, the
/// machine's git config (`config`) kept out, `extra` added (a name in `extra` wins).
fn opted_in_check(work: &Work, config: &str, repo: &Path, extra: &[(&str, &str)]) -> Run {
    let mut env = vec![("GITHUB_EVENT_NAME", "pull_request_target"), ("MT_ALLOW_PRT", "true"), ("GIT_CONFIG_GLOBAL", config), ("GIT_CONFIG_NOSYSTEM", "1")];
    env.extend_from_slice(extra);
    run_step(work, CHECK, repo, &env)
}

/// [`opted_in_check`] that must stop (exit 2) and name `names`, never the token.
fn refused(work: &Work, config: &str, repo: &Path, extra: &[(&str, &str)], names: &str) -> Run {
    let run = opted_in_check(work, config, repo, extra);
    assert_eq!(run.code, 2, "{names}: {}", run.out);
    assert!(run.out.contains(names), "{names} is named: {}", run.out);
    assert!(!run.out.contains(TOKEN), "the credential must not be printed: {}", run.out);
    run
}

#[test]
fn pull_request_target_opt_in_refuses_a_credential_the_build_could_read() {
    if !available() {
        return;
    }
    let work = Work::new();
    let config = isolated_git_config(&work);

    let clean = checkout(&work, "clean");
    let run = opted_in_check(&work, &config, &clean, &[]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("allow-pull-request-target"), "{}", run.out);

    // actions/checkout before v6: the token in .git/config.
    let old = checkout(&work, "old");
    git(&old, &["config", "http.https://github.com/.extraheader", &format!("AUTHORIZATION: basic {TOKEN}")]);
    let run = refused(&work, &config, &old, &[], "config");
    assert!(run.out.contains("persist-credentials: false"), "{}", run.out);

    // actions/checkout v6 and later: a separate file, included for this repository only.
    let new = checkout(&work, "new");
    let creds = work.path("git-credentials.config");
    credential_config(&creds, Some("https://github.com/"));
    git(&new, &["config", &format!("includeIf.gitdir:{}.path", slashed(&new.join(".git"))), &slashed(&creds)]);
    refused(&work, &config, &new, &[], "git-credentials.config");

    // The build reads an included file whether or not git's condition holds
    // here: an 8.3 path (`RUNNER~1`) against git's long one, a container's path.
    let elsewhere = checkout(&work, "elsewhere");
    git(&elsewhere, &["config", ELSEWHERE, &slashed(&creds)]);
    refused(&work, &config, &elsewhere, &[], "git-credentials.config");

    // A relative include is read from the folder of the config that names it.
    let relative = checkout(&work, "relative");
    fs::copy(&creds, relative.join(".git").join("creds.config")).unwrap();
    git(&relative, &["config", ELSEWHERE, "creds.config"]);
    refused(&work, &config, &relative, &[], "creds.config");

    // An include whose file is gone, or that holds no credential, is no credential.
    let gone = checkout(&work, "gone");
    let plain = work.path("plain.config");
    fs::write(&plain, "[core]\n\tautocrlf = false\n").unwrap();
    git(&gone, &["config", ELSEWHERE, &slashed(&work.path("missing.config"))]);
    git(&gone, &["config", "--add", ELSEWHERE, &slashed(&plain)]);
    let run = opted_in_check(&work, &config, &gone, &[]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("::debug::") && run.out.contains("missing.config"), "a skipped include is logged: {}", run.out);

    // A token in the environment reaches the build as well.
    for name in ["GITHUB_TOKEN", "GH_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"] {
        refused(&work, &config, &clean, &[(name, "x")], name);
    }
}

/// An include condition that never holds here.
const ELSEWHERE: &str = "includeIf.gitdir:/no/such/checkout/.git.path";

/// Every place a token could sit is read, whatever git's include conditions
/// say here, and the refusal names the file, never what it holds.
#[test]
fn pull_request_target_opt_in_reads_every_file_a_token_could_be_in() {
    if !available() {
        return;
    }
    let work = Work::new();
    let config = isolated_git_config(&work);

    // A plain `[http] extraheader`, for every URL; the message names the file
    // once, in full (`.git`, the separator, `config`), however git named it.
    let plain = checkout(&work, "plain");
    git(&plain, &["config", "http.extraheader", &format!("AUTHORIZATION: basic {TOKEN}")]);
    let full = named(&plain.join(".git").join("config"));
    refused(&work, &config, &plain, &[], &format!("an http extraheader in {full} (for actions/checkout"));

    // `~` in an include is the step's HOME.
    let home = work.path("home");
    fs::create_dir_all(&home).unwrap();
    credential_config(&home.join("home-creds.config"), Some("https://github.com/"));
    let tilde = checkout(&work, "tilde");
    git(&tilde, &["config", ELSEWHERE, "~/home-creds.config"]);
    let home_text = home.display().to_string();
    refused(&work, &config, &tilde, &[("HOME", home_text.as_str())], "home-creds.config");

    // An include inside an included file.
    let inner = work.path("inner.config");
    credential_config(&inner, Some("https://github.com/"));
    let outer = work.path("outer.config");
    fs::write(&outer, format!("[include]\n\tpath = {}\n", slashed(&inner))).unwrap();
    let nested = checkout(&work, "nested");
    git(&nested, &["config", ELSEWHERE, &slashed(&outer)]);
    refused(&work, &config, &nested, &[], "inner.config");

    // A missing file first does not stop the search.
    let second = work.path("second.config");
    credential_config(&second, None);
    let after = checkout(&work, "after");
    git(&after, &["config", ELSEWHERE, &slashed(&work.path("missing.config"))]);
    git(&after, &["config", "--add", ELSEWHERE, &slashed(&second)]);
    refused(&work, &config, &after, &[], "second.config");

    // A malformed include is no proof of "no credential".
    let broken = work.path("broken.config");
    fs::write(&broken, "garbage[[\n").unwrap();
    let unread = checkout(&work, "unread");
    git(&unread, &["config", ELSEWHERE, &slashed(&broken)]);
    let run = opted_in_check(&work, &config, &unread, &[]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("did not run") && run.out.contains("git config --list --show-origin --name-only"), "{}", run.out);
    assert!(!run.out.contains("config  --"), "{}", run.out);

    // git config from the environment reaches every git the build runs.
    let clean = checkout(&work, "clean");
    let value = format!("AUTHORIZATION: basic {TOKEN}");
    refused(
        &work,
        &config,
        &clean,
        &[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader"), ("GIT_CONFIG_VALUE_0", value.as_str())],
        "GIT_CONFIG_",
    );
    let run = opted_in_check(&work, &config, &clean, &[]);
    assert_eq!(run.code, 0, "{}", run.out);

    // A job-level GIT_CONFIG would make git read that one file only, hiding
    // the global config's extraheader.
    let global = work.path("global-creds.gitconfig");
    credential_config(&global, None);
    let global_text = global.display().to_string();
    let only = work.path("only.gitconfig");
    fs::write(&only, "").unwrap();
    let only_text = only.display().to_string();
    refused(&work, &config, &clean, &[("GIT_CONFIG_GLOBAL", global_text.as_str()), ("GIT_CONFIG", only_text.as_str())], "global-creds.gitconfig");

    // A checkout git refuses to open (owned by another user) may still hold
    // a token in its .git/config: the check stops, it never passes.
    let foreign = checkout(&work, "foreign");
    git(&foreign, &["config", "http.extraheader", &format!("AUTHORIZATION: basic {TOKEN}")]);
    let run = opted_in_check(&work, &config, &foreign, &[("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("rev-parse") && run.out.contains("did not run"), "{}", run.out);
    assert!(!run.out.contains(TOKEN), "the credential must not be printed: {}", run.out);

    // Another checkout of the job made with v6 and later keeps its token in
    // RUNNER_TEMP, under the name actions/checkout gives it.
    credential_config(&work.path("runner").join("git-credentials-0d1e.config"), None);
    refused(&work, &config, &clean, &[], "git-credentials-0d1e.config");
}

/// The scanned checkout may be a worktree: git finds its config through the
/// `.git` file and commondir. A `.git` file git cannot follow stops the check.
#[test]
fn pull_request_target_opt_in_reads_a_worktree_checkout() {
    if !available() {
        return;
    }
    let work = Work::new();
    let config = isolated_git_config(&work);
    let shared = checkout(&work, "shared");
    let wt = work.path("wt");
    git(&shared, &["worktree", "add", "-q", &slashed(&wt), "-b", "wt"]);
    // The direct one: git's own view from the worktree finds it.
    git(&shared, &["config", "http.extraheader", &format!("AUTHORIZATION: basic {TOKEN}")]);
    refused(&work, &config, &wt, &[], &named(&shared.join(".git").join("config")));
    // Behind an include whose condition never holds, only reading the common
    // folder's config (not the worktree's own folder) finds it.
    git(&shared, &["config", "--unset-all", "http.extraheader"]);
    let creds = work.path("shared-creds.config");
    credential_config(&creds, None);
    git(&shared, &["config", ELSEWHERE, &slashed(&creds)]);
    refused(&work, &config, &wt, &[], "shared-creds.config");

    let pointer = work.path("pointer");
    fs::create_dir_all(&pointer).unwrap();
    fs::write(pointer.join(".git"), "not a pointer\n").unwrap();
    let run = opted_in_check(&work, &config, &pointer, &[]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("modern-tara:") && run.out.contains("did not run") && run.out.contains("--name-only"), "{}", run.out);
}

#[test]
fn version_older_than_the_action_is_refused() {
    if !available() {
        return;
    }
    for old in ["v0.6.0", "v0.5.0", "v0.4.9", "v0.0.1"] {
        let work = Work::new();
        let repo = work.path("repo");
        init(&repo);
        commit(&repo, "a");
        let run = run_step(&work, DOWNLOAD, &repo, &[("MT_VERSION", old)]);
        assert_ne!(run.code, 0, "{old}: {}", run.out);
        assert!(run.out.contains("needs modern-tara 0.7.0 or newer"), "{old}: {}", run.out);
        // The reason: older releases do not fail a change that touches a stack `--stacks` leaves out.
        assert!(run.out.contains("--stacks"), "{old}: {}", run.out);
        assert!(run.out.contains("use v0.7.0 or later"), "{old}: {}", run.out);
    }
}

#[test]
fn version_from_the_action_ref_is_checked_too() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ACTION_REF", "v0.3.2")]);
    assert_ne!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("needs modern-tara 0.7.0 or newer"), "{}", run.out);
}

#[test]
fn version_from_0_7_0_passes_the_check() {
    if !available() {
        return;
    }
    // v0.10.0 is newer than v0.7.0 as a number; the step then fails on the
    // dead proxy, not on the version.
    for ok in ["v0.7.0", "v0.7.1", "v0.10.0", "v1.0.0"] {
        let work = Work::new();
        let repo = work.path("repo");
        init(&repo);
        commit(&repo, "a");
        let run = run_step(&work, DOWNLOAD, &repo, &[("MT_VERSION", ok)]);
        assert_ne!(run.code, 0, "{ok}: the download cannot work here: {}", run.out);
        assert!(!run.out.contains("0.7.0 or newer"), "{ok}: {}", run.out);
    }
}

#[test]
fn action_pinned_to_a_commit_runs_the_release_named_in_its_cargo_toml() {
    if !available() {
        return;
    }
    let sha = "0f2053b40af9ea00c022ef3c16c70b517d5ad81c";
    for (version, refused) in [("0.7.0", false), ("0.6.0", true), ("0.4.0", true)] {
        let work = Work::new();
        let repo = work.path("repo");
        init(&repo);
        commit(&repo, "a");
        // The runner unpacks the action at `_actions/<owner>/<repo>/<sha>`.
        let action = work.path(sha);
        fs::create_dir_all(&action).unwrap();
        fs::write(
            action.join("Cargo.toml"),
            format!("[package]\nname = \"modern-tara\"\nversion = \"{version}\"\n\n[dependencies]\nx = {{ version = \"9.9.9\" }}\n"),
        )
        .unwrap();
        let path = action.display().to_string();
        for env in [vec![("MT_ACTION_REF", sha), ("GITHUB_ACTION_PATH", path.as_str())], vec![("GITHUB_ACTION_PATH", path.as_str())]] {
            let run = run_step(&work, DOWNLOAD, &repo, &env);
            assert_eq!(run.code, 2, "{version}: {}", run.out);
            assert!(!run.out.contains("set the version input"), "{version}: {}", run.out);
            if refused {
                assert!(run.out.contains("needs modern-tara 0.7.0 or newer"), "{version}: {}", run.out);
            } else {
                assert!(run.out.contains(&format!("release v{version}")), "{version}: {}", run.out);
                assert!(run.out.contains(sha), "{version}: {}", run.out);
            }
        }
    }
}

#[test]
fn attestation_is_bound_to_the_release_workflow_its_tag_and_hosted_runners() {
    let block = run_block(DOWNLOAD);
    for needle in [
        "'--signer-workflow', 'bingoweb/modern-tara/.github/workflows/release.yml'",
        "'--source-ref', \"refs/tags/$version\"",
        "'--source-digest', $digest",
        "'--deny-self-hosted-runners'",
    ] {
        assert!(block.contains(needle), "the download step lacks {needle}");
    }
}

/// A modern-tara release zip for this runner, built from a stand-in
/// executable, and its `SHA256SUMS` next to it; the zip's path.
fn local_archive(work: &Work, sums_ok: bool) -> PathBuf {
    let (target, exe) = if cfg!(windows) { ("x86_64-pc-windows-msvc", "modern-tara.exe") } else { ("x86_64-unknown-linux-gnu", "modern-tara") };
    let stage = work.path("stage");
    fs::create_dir_all(stage.join("scripts")).unwrap();
    fs::write(stage.join(exe), "stand-in").unwrap();
    fs::write(stage.join("sgconfig.yml"), "ruleDirs: [rules]\n").unwrap();
    let dist = work.path("dist");
    fs::create_dir_all(&dist).unwrap();
    let zip = dist.join(format!("modern-tara-{target}.zip"));
    let script = "$ErrorActionPreference = 'Stop'; Compress-Archive -Path (Join-Path $env:STAGE '*') -DestinationPath $env:ZIP; (Get-FileHash -LiteralPath $env:ZIP -Algorithm SHA256).Hash.ToLowerInvariant()";
    let out = Command::new("pwsh").args(["-NoProfile", "-NonInteractive", "-Command", script]).env("STAGE", &stage).env("ZIP", &zip).output().expect("pwsh");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !sums_ok {
        hash = hash.replace(|c: char| c != '0', "0");
    }
    fs::write(dist.join("SHA256SUMS"), format!("{hash}  modern-tara-{target}.zip\n")).unwrap();
    zip
}

#[test]
fn archive_input_runs_a_local_zip_checked_against_its_sha256sums() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let zip_text = zip.display().to_string();
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ARCHIVE", &zip_text)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("provenance is not checked"), "{}", run.out);
    let exe = PathBuf::from(run.outputs.get("download.exe").unwrap_or_else(|| panic!("no exe output: {}", run.out)));
    assert_eq!(fs::read_to_string(&exe).unwrap(), "stand-in");
    let home = PathBuf::from(&run.outputs["download.home"]);
    assert!(home.join("sgconfig.yml").is_file(), "{}", home.display());

    // Not with a version as well: which one would run?
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ARCHIVE", &zip_text), ("MT_VERSION", "v0.7.0")]);
    assert_eq!(run.code, 2, "{}", run.out);

    let work = Work::new();
    let zip = local_archive(&work, false);
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ARCHIVE", &zip.display().to_string())]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("SHA256SUMS says"), "{}", run.out);
}

/// What a stand-in `modern-tara` runs last: writes `{}` to the file named after
/// `--json` (the report the action waits for) when `code` is 0 or 1, as the real
/// scan does, and ends with `code`.
fn stub_tail(code: i32) -> String {
    let report = (0..=1).contains(&code);
    match (cfg!(windows), report) {
        (true, true) => format!(":next\r\n@if \"%~1\"==\"\" exit /b {code}\r\n@if \"%~1\"==\"--json\" echo {{}}> \"%~2\"\r\n@shift\r\n@goto next\r\n"),
        (true, false) => format!("@exit /b {code}\r\n"),
        (false, true) => format!("while [ $# -gt 0 ]; do if [ \"$1\" = --json ]; then echo '{{}}' > \"$2\"; fi; shift; done\nexit {code}\n"),
        (false, false) => format!("exit {code}\n"),
    }
}

/// A stand-in for `modern-tara` that prints `text` to stderr, writes its report and ends with `code`.
fn stub_saying(work: &Work, code: i32, text: &str) -> PathBuf {
    if cfg!(windows) {
        let path = work.path(format!("stub{code}.cmd").as_str());
        fs::write(&path, format!("@echo {text} 1>&2\r\n{}", stub_tail(code))).unwrap();
        path
    } else {
        let path = work.path(format!("stub{code}.sh").as_str());
        fs::write(&path, format!("#!/bin/sh\necho '{text}' >&2\n{}", stub_tail(code))).unwrap();
        let chmod = Command::new("chmod").arg("0755").arg(&path).status().expect("chmod");
        assert!(chmod.success());
        path
    }
}

fn stub(work: &Work, code: i32) -> PathBuf {
    stub_saying(work, code, "modern-tara: stub summary")
}

#[test]
fn exit_code_of_the_scan_reaches_the_job() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    for code in [0, 1, 2, 3] {
        let exe = stub(&work, code);
        let run = scan(&work, &origin, &[("MT_EXE", &exe.display().to_string())]);
        assert_eq!(run.code, code, "{}", run.out);
        assert!(run.out.contains("stub summary"), "{}", run.out);
        let summary = fs::read_to_string(work.path("runner").join("job-summary.md")).unwrap();
        assert!(summary.contains("stub summary"), "{summary}");
    }
}

#[test]
fn job_summary_fence_is_longer_than_any_backtick_run_in_the_text() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let exe = stub_saying(&work, 0, "modern-tara: python unscanned: a```b.py");
    let summary = work.path("runner").join("job-summary.md");
    let run = scan(&work, &origin, &[("MT_EXE", &exe.display().to_string())]);
    assert_eq!(run.code, 0, "{}", run.out);
    let text = fs::read_to_string(&summary).unwrap().replace("\r\n", "\n");
    assert!(text.starts_with("````text\n"), "{text}");
    assert!(text.trim_end().ends_with("\n````"), "{text}");
    assert!(text.contains("a```b.py"), "{text}");
}

#[test]
fn job_summary_includes_top_upgrades_from_json_when_stderr_is_quiet() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let upgrades: Vec<_> = (1..=7)
        .map(|n| {
            serde_json::json!({
                "stack": "python", "pin": "pin````name", "from": ["old", "older"], "to": format!("3.{n}"),
                "findings": 1, "unlocks": n, "files": 1, "rules": ["A"],
            })
        })
        .collect();
    let fixture = serde_json::json!({"findings": [], "waived": [], "upgrades": upgrades});
    fs::write(origin.join("fixture.json"), fixture.to_string()).unwrap();
    let stub = r"function Invoke-Plan {
      if ($args -contains '--help') { '  --format json|github'; $global:LASTEXITCODE = 0; return }
      $at = [Array]::IndexOf($args, '--json')
      Copy-Item -LiteralPath 'fixture.json' -Destination $args[$at + 1]
      $global:LASTEXITCODE = 0
    }
";
    for enabled in ["true", "false"] {
        let path = work.path("runner/job-summary.md");
        let _ = fs::remove_file(&path);
        let run = run_steps_with(
            &work,
            &[SCAN],
            &origin,
            &[("MT_EXE", "Invoke-Plan"), ("MT_SCOPE", "HEAD..HEAD"), ("MT_ARGS", "-q"), ("MT_ANNOTATIONS", enabled)],
            stub,
        );
        assert_eq!(run.code, 0, "{}", run.out);
        assert_eq!(run.report, Some(fixture.clone()));
        let text = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
        assert!(text.starts_with("`````text\n") && text.trim_end().ends_with("\n`````"), "{text}");
        let lines: Vec<_> = text.lines().skip_while(|l| *l != "upgrades:").skip(1).take(5).collect();
        assert_eq!(lines.len(), 5, "{text}");
        for (line, n) in lines.iter().zip((3..=7).rev()) {
            assert_eq!(*line, format!("  python pin````name: old, older -> 3.{n} (unlocks {n} findings)"));
        }
        assert!(!text.contains(" -> 3.2 ") && !text.contains(" -> 3.1 "), "{text}");
    }
}

/// Older releases still get annotations from JSON; the display limit never
/// truncates the commands, the JSON or the summary (including waivers).
#[test]
fn annotations_from_older_releases_and_summary_limits() {
    assert!(available(), "these action tests need pwsh and git");
    let action = action_text();
    let mut input = action.lines().skip_while(|l| *l != "  annotations:").skip(1).take_while(|l| l.starts_with("    "));
    assert!(input.any(|l| l.trim() == "default: \"true\""));
    for (errors, warnings, enabled) in [(10, 10, true), (11, 10, true), (10, 11, true), (11, 11, false)] {
        let work = Work::new();
        let origin = work.path("origin");
        init(&origin);
        commit(&origin, "a");
        let mut findings = Vec::new();
        for i in 0..errors + warnings {
            let (kind, confidence) = if i < errors {
                ("modern", "high")
            } else {
                [("modern", "low"), ("needs-newer", "high"), ("baseline", "high"), ("needs-newer", "low"), ("baseline", "low")][(i - errors) % 5]
            };
            findings.push(serde_json::json!({
                "file": "src/a:%0A,b\r\n.py", "line": i + 1, "column": 9,
                "rule": "rule:%,\r\nname", "message": format!("finding {i}: 100%,\r\n::error::injected ```"),
                "kind": kind, "confidence": confidence,
            }));
        }
        let mut waived = findings[0].clone();
        waived["message"] = "waived only".into();
        waived["waiver"] = serde_json::json!({"reason": "keep ``` this"});
        let fixture = serde_json::json!({"findings": findings, "waived": [waived]});
        fs::write(origin.join("fixture.json"), fixture.to_string()).unwrap();
        let legacy = r"function Invoke-Legacy {
          if ($args -contains '--help') { 'legacy scan help'; $global:LASTEXITCODE = 0; return }
          if ($args -contains '--format') { throw 'legacy binary has no --format' }
          $at = [Array]::IndexOf($args, '--json')
          Copy-Item -LiteralPath 'fixture.json' -Destination $args[$at + 1]
          Write-Error -Message 'legacy summary' -ErrorAction Continue
          $global:LASTEXITCODE = 1
        }
";
        let run = run_steps_with(
            &work,
            &[SCAN],
            &origin,
            &[("MT_EXE", "Invoke-Legacy"), ("MT_SCOPE", "HEAD..HEAD"), ("MT_ANNOTATIONS", if enabled { "true" } else { "false" })],
            legacy,
        );
        assert_eq!(run.code, 1, "{}", run.out);
        assert_eq!(run.report, Some(fixture));
        assert_eq!(run.out.matches("::error file=").count(), if enabled { errors } else { 0 }, "{}", run.out);
        assert_eq!(run.out.matches("::warning file=").count(), if enabled { warnings } else { 0 }, "{}", run.out);
        assert!(!run.out.contains("waived only"), "{}", run.out);
        if enabled {
            assert!(
                run.out.contains(
                    "file=src/a%3A%250A%2Cb%0D%0A.py,line=1,col=9,title=modern-tara%3A rule%3A%25%2C%0D%0Aname::finding 0: 100%25,%0D%0A::error::injected ```"
                ),
                "{}",
                run.out
            );
        }
        let text = fs::read_to_string(work.path("runner/job-summary.md")).unwrap().replace("\r\n", "\n");
        assert!(text.starts_with("````text\n") && text.contains("legacy summary"), "{text}");
        assert!(text.contains(&format!("finding {}:", errors + warnings - 1)), "{text}");
        assert!(text.contains("[waived]") && text.contains("waived only") && text.contains("keep ``` this"), "{text}");
        assert_eq!(text.contains("at most 10 error and 10 warning"), enabled && (errors > 10 || warnings > 10), "{text}");
    }
}

#[test]
fn rust_annotations_can_be_disabled_without_changing_the_gate_or_report() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    commit_file(&origin, "app.py", RED);
    for enabled in ["true", "false"] {
        let run = scan(&work, &origin, &[("MT_BEFORE", &a), ("MT_ANNOTATIONS", enabled)]);
        assert_eq!(run.code, 1, "{}", run.out);
        let doc = run.report.unwrap();
        assert_eq!(doc["stacks"][0]["status"], "ok", "the python tools are needed: {doc}");
        let high = doc["findings"].as_array().unwrap().iter().filter(|f| f["kind"] == "modern" && f["confidence"] == "high").count();
        assert!(high > 0, "{doc}");
        assert_eq!(run.out.matches("::error file=app.py,").count(), if enabled == "true" { high } else { 0 }, "{}", run.out);
        let summary = fs::read_to_string(work.path("runner/job-summary.md")).unwrap();
        assert!(summary.contains("app.py:3:") && summary.contains("UP018"), "{summary}");
    }
}

#[test]
fn sarif_input_writes_a_file_alongside_annotations_and_json() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let base = commit(&origin, "a");
    commit_file(&origin, "app.py", RED);
    let path = origin.join("report with spaces.sarif");
    for enabled in ["true", "false"] {
        let run = scan(&work, &origin, &[("MT_BEFORE", &base), ("MT_ANNOTATIONS", enabled), ("MT_SARIF", path.to_str().unwrap())]);
        assert_eq!(run.code, 1, "{}", run.out);
        let json = run.report.unwrap();
        let sarif: Value = serde_json::from_slice(&fs::read(&path).expect("SARIF input must create the file")).unwrap();
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(sarif["runs"][0]["results"].as_array().unwrap().len(), json["findings"].as_array().unwrap().len());
        assert_eq!(run.out.contains("::error file=app.py,"), enabled == "true", "{}", run.out);
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn sarif_input_requires_a_release_that_supports_it() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let legacy = "function Invoke-Old { '  --format json|github'; $global:LASTEXITCODE = 0 }\n";
    fs::write(origin.join("report.sarif"), "stale report").unwrap();
    let run = run_steps_with(
        &work,
        &[SCAN],
        &origin,
        &[("MT_EXE", "Invoke-Old"), ("MT_SCOPE", "HEAD..HEAD"), ("MT_ANNOTATIONS", "false"), ("MT_SARIF", "report.sarif")],
        legacy,
    );
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("does not support --sarif"), "{}", run.out);
    assert!(run.report.is_none());
    assert!(!origin.join("report.sarif").exists(), "an unsupported scan must not leave an old upload");
}

#[test]
fn baseline_input_compares_without_updating_and_installs_for_the_whole_repository() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit_file(&origin, "app.py", RED);
    let path = origin.join("debt with spaces.json");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["scan", "--repo"]).arg(&origin).arg("--baseline-write").arg(&path).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let bytes = fs::read(&path).unwrap();
    let base = commit(&origin, "baseline");
    commit_file(&origin, "README.md", "a change outside Python\n");
    let run = scan(&work, &origin, &[("MT_BEFORE", &base), ("MT_BASELINE", path.to_str().unwrap())]);
    assert_eq!(run.code, 0, "{}", run.out);
    let doc = run.report.unwrap();
    assert_eq!(doc["baseline"]["total_now"], doc["baseline"]["total_before"]);
    assert_eq!(doc["baseline"]["regressions"], serde_json::json!([]));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(run.outputs.get("range.parts").map(String::as_str), Some("ast-grep,clang-tidy,ruff,PSScriptAnalyzer,npm"), "{:?}", run.outputs);
    assert_eq!(run.outputs.get("range.node").map(String::as_str), Some("true"));
    let run = run_step(&work, SCAN, &origin, &[("MT_SCOPE", "HEAD..HEAD"), ("MT_BASELINE", path.to_str().unwrap()), ("MT_SARIF", path.to_str().unwrap())]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert_eq!(fs::read(path).unwrap(), bytes, "a colliding output must never remove the inventory");
}

#[test]
fn baseline_input_requires_cli_support_even_without_annotations() {
    assert!(available(), "these action tests need pwsh and git");
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    let run = run_steps_with(
        &work,
        &[SCAN],
        &origin,
        &[("MT_EXE", "Invoke-Old"), ("MT_SCOPE", "HEAD..HEAD"), ("MT_ANNOTATIONS", "false"), ("MT_BASELINE", "debt.json")],
        "function Invoke-Old { '  --format json|github'; $global:LASTEXITCODE = 0 }\n",
    );
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("does not support --baseline"), "{}", run.out);
    assert!(run.report.is_none());
}

#[test]
fn a_failed_scan_is_exit_2() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    commit(&origin, "b");
    let run = scan(&work, &origin, &[("MT_RANGE", "no-such-commit..HEAD")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("not a commit in this clone: no-such-commit (shallow clone? use fetch-depth: 0)"), "{}", run.out);
}

#[test]
fn a_job_without_a_checkout_fails_instead_of_scanning_nothing() {
    if !available() {
        return;
    }
    let work = Work::new();
    // No repository at all: the folder is empty and git fails everywhere.
    let empty = work.path("empty");
    fs::create_dir_all(&empty).unwrap();
    let run = scan(&work, &empty, &[("MT_BEFORE", ZEROS)]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("run actions/checkout before this action"), "{}", run.out);
    assert!(run.report.is_none(), "{}", run.out);
    // A repository that does not hold GITHUB_SHA (another repository was checked out, or `path:` was set).
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    for before in [ZEROS, ""] {
        let run = scan(&work, &origin, &[("GITHUB_SHA", "2222222222222222222222222222222222222222"), ("MT_BEFORE", before)]);
        assert_eq!(run.code, 2, "{}", run.out);
        assert!(run.out.contains("run actions/checkout before this action"), "{}", run.out);
    }
}

#[test]
fn install_parts_follow_the_changed_files() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let base = commit(&origin, "a");
    let cases: [(&str, &str, &str, &str); 6] = [
        ("docs/readme.md", "", "ast-grep", "false"),
        ("src/app.py", "", "ast-grep,ruff", "false"),
        ("tools/x.psm1", "", "ast-grep,PSScriptAnalyzer", "false"),
        ("web/App.vue", "", "ast-grep,npm", "true"),
        ("lib/a.ts", "", "ast-grep,npm", "true"),
        // --files can name what the range does not show; every part then.
        ("docs/other.md", "--files src/app.py", "ast-grep,clang-tidy,ruff,PSScriptAnalyzer,npm", "true"),
    ];
    for (file, args, parts, node) in cases {
        git(&origin, &["reset", "-q", "--hard", &base]);
        commit_file(&origin, file, "x\n");
        let run = run_steps(&work, &[CHOOSE], &origin, &[("MT_BEFORE", &base), ("MT_ARGS", args)]);
        assert_eq!(run.code, 0, "{file}: {}", run.out);
        assert_eq!(run.outputs.get("range.parts").map(String::as_str), Some(parts), "{file}: {:?}", run.outputs);
        assert_eq!(run.outputs.get("range.node").map(String::as_str), Some(node), "{file}: {:?}", run.outputs);
    }
    // A push creating the branch (all-zero before): every file of the commit
    // is listed from the commit itself, so the parts follow a file its last change left alone.
    git(&origin, &["reset", "-q", "--hard", &base]);
    commit_file(&origin, "tools/x.ps1", "x\n");
    commit(&origin, "notes only");
    let run = run_steps(&work, &[CHOOSE], &origin, &[("MT_BEFORE", ZEROS), ("MT_ARGS", "")]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(run.outputs.get("range.all-lines").map(String::as_str), Some("true"), "{:?}", run.outputs);
    assert_eq!(run.outputs.get("range.parts").map(String::as_str), Some("ast-grep,PSScriptAnalyzer"), "{:?}", run.outputs);
}

#[test]
fn the_action_adds_nothing_to_the_job_path() {
    assert!(!action_text().contains("GITHUB_PATH"), "a GITHUB_PATH entry stays for every later step of the job");
    // setup-node does add Node 26 for good, so only when the change has files the npm set lints.
    let node = step_lines("Node 26 for the npm set");
    assert!(node.iter().any(|l| l.trim() == "if: steps.range.outputs.node == 'true'"), "{node:?}");
    assert!(node.iter().any(|l| l.contains("uses: actions/setup-node@")), "{node:?}");
}

/// A stand-in `npm` first on PATH that prints its arguments.
fn fake_npm(work: &Work) -> PathBuf {
    let dir = work.path("fake-bin");
    fs::create_dir_all(&dir).unwrap();
    if cfg!(windows) {
        fs::write(dir.join("npm.cmd"), "@echo fake npm %*\r\n@exit /b 0\r\n").unwrap();
    } else {
        let path = dir.join("npm");
        fs::write(&path, "#!/bin/sh\necho \"fake npm $*\"\n").unwrap();
        assert!(Command::new("chmod").arg("0755").arg(&path).status().expect("chmod").success());
    }
    dir
}

/// A tool home with the install scripts, `tools.toml` and a `js/` whose lock
/// holds `a` 1.0.0 and the optional `b`; `node_modules` holds `a` at `installed`.
fn tool_home(work: &Work, installed: Option<&str>) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"));
    let home = work.path("home");
    fs::create_dir_all(home.join("scripts")).unwrap();
    fs::create_dir_all(home.join("js")).unwrap();
    for f in ["install-tools.ps1", "install-tools.sh"] {
        fs::copy(src.join("scripts").join(f), home.join("scripts").join(f)).unwrap();
    }
    fs::copy(src.join("tools.toml"), home.join("tools.toml")).unwrap();
    fs::write(home.join("js").join("package.json"), r#"{"name":"t","private":true,"devDependencies":{"a":"1.0.0"}}"#).unwrap();
    let lock = r#"{"name":"t","lockfileVersion":3,"packages":{"":{"devDependencies":{"a":"1.0.0"}},"node_modules/a":{"version":"1.0.0","dev":true},"node_modules/b":{"version":"2.0.0","dev":true,"optional":true}}}"#;
    fs::write(home.join("js").join("package-lock.json"), lock).unwrap();
    if let Some(v) = installed {
        let nm = home.join("js").join("node_modules");
        fs::create_dir_all(&nm).unwrap();
        fs::write(
            nm.join(".package-lock.json"),
            format!(r#"{{"name":"t","lockfileVersion":3,"packages":{{"node_modules/a":{{"version":"{v}","dev":true}}}}}}"#),
        )
        .unwrap();
    }
    home
}

#[test]
fn install_tools_ps1_runs_npm_ci_only_when_node_modules_differs_from_the_lock() {
    if !available() {
        return;
    }
    for (installed, runs) in [(Some("1.0.0"), false), (Some("0.9.0"), true), (None, true)] {
        let work = Work::new();
        let home = tool_home(&work, installed);
        let bin = fake_npm(&work);
        let script = home.join("scripts").join("install-tools.ps1");
        let out = Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(&script)
            .args(["-Only", "npm"])
            .env("PATH", prepend_path(&bin))
            .env("NODE_ENV", "production")
            .output()
            .expect("pwsh");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{installed:?}: {text}");
        if runs {
            // NODE_ENV=production would leave out the devDependencies without --include=dev.
            assert!(text.contains("fake npm ci --ignore-scripts --include=dev"), "{installed:?}: {text}");
        } else {
            assert!(text.contains("npm set: already installed") && !text.contains("fake npm"), "{installed:?}: {text}");
        }
    }
}

#[test]
fn install_tools_sh_runs_only_the_parts_asked_for() {
    // Not on Windows, where `bash` may be WSL's; the script reads the npm locks with node.
    let runs = |program: &str| Command::new(program).arg("--version").output().is_ok_and(|o| o.status.success());
    if cfg!(windows) || !available() || !runs("bash") || !runs("node") {
        return;
    }
    for (installed, runs) in [(Some("1.0.0"), false), (Some("0.9.0"), true)] {
        let work = Work::new();
        let home = tool_home(&work, installed);
        let bin = fake_npm(&work);
        let out = Command::new("bash")
            .arg(home.join("scripts").join("install-tools.sh"))
            .args(["--only", "npm"])
            .env("PATH", prepend_path(&bin))
            .output()
            .expect("bash");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{installed:?}: {text}");
        assert!(!text.contains("ruff") && !text.contains("ast-grep") && !text.contains("PSScriptAnalyzer"), "{installed:?}: {text}");
        if runs {
            assert!(text.contains("fake npm ci --ignore-scripts --include=dev"), "{installed:?}: {text}");
        } else {
            assert!(text.contains("npm set: already installed"), "{installed:?}: {text}");
        }
    }
    let work = Work::new();
    let home = tool_home(&work, None);
    let out = Command::new("bash").arg(home.join("scripts").join("install-tools.sh")).args(["--only", "ruff,nope"]).output().expect("bash");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown part: nope"), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A stand-in with --format support that writes its arguments, space-separated,
/// to `args.txt` next to it.
fn echo_stub(work: &Work) -> PathBuf {
    if cfg!(windows) {
        let path = work.path("echo.cmd");
        fs::write(&path, format!("@echo %* > \"%~dp0args.txt\"\r\n@if \"%~2\"==\"--help\" echo   --format\r\n{}", stub_tail(0))).unwrap();
        path
    } else {
        let path = work.path("echo.sh");
        fs::write(
            &path,
            format!("#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args.txt\"\nif [ \"$2\" = --help ]; then echo '  --format'; fi\n{}", stub_tail(0)),
        )
        .unwrap();
        assert!(Command::new("chmod").arg("0755").arg(&path).status().expect("chmod").success());
        path
    }
}

#[test]
fn inputs_reach_the_command_line_and_the_report_output_is_set() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit(&origin, "b");
    fs::write(origin.join("waivers.toml"), "").unwrap();
    let exe = echo_stub(&work);
    let exe = exe.display().to_string();
    let args = |run: &Run| -> Vec<String> {
        assert_eq!(run.code, 0, "{}", run.out);
        fs::read_to_string(work.path("args.txt")).unwrap().split_whitespace().map(str::to_string).collect()
    };
    let has = |args: &[String], pair: &[&str]| args.windows(pair.len()).any(|w| w.iter().map(String::as_str).eq(pair.iter().copied()));

    let run = scan(
        &work,
        &origin,
        &[("MT_EXE", &exe), ("MT_BEFORE", &a), ("MT_ARGS", "--stacks rust,python  --quiet"), ("MT_WAIVERS", "waivers.toml"), ("MT_ALLOW_SKIPPED", "js,rust")],
    );
    let got = args(&run);
    let report = work.path("runner").join("modern-tara.json").display().to_string();
    // `.` is scan's own default, so a user's `--repo <dir>` in `args` cannot be a repeated option.
    assert_eq!(got[0], "scan", "{got:?}");
    assert!(!got.iter().any(|a| a == "--repo"), "{got:?}");
    assert!(has(&got, &["--range", &format!("{a}..{b}")]), "{got:?}");
    assert!(has(&got, &["--stacks", "rust,python", "--quiet"]), "{got:?}");
    assert!(has(&got, &["--waivers", "waivers.toml"]), "{got:?}");
    assert!(has(&got, &["--allow-skipped", "js,rust"]), "{got:?}");
    assert!(has(&got, &["--json", &report]), "{got:?}");
    assert!(has(&got, &["--format", "github"]), "a capable binary renders annotations in Rust: {got:?}");
    assert!(got.iter().any(|a| a == "--gate"), "{got:?}");
    let output = fs::read_to_string(work.path("runner").join("output.txt")).unwrap();
    assert!(output.lines().any(|l| l == format!("report={report}")), "{output}");

    // Every file of the commit: its own range, with --all-lines.
    let run = scan(&work, &origin, &[("MT_EXE", &exe), ("MT_BEFORE", ZEROS), ("MT_ARGS", "")]);
    let got = args(&run);
    assert!(has(&got, &["--range", &format!("{b}..{b}"), "--all-lines"]), "{got:?}");
    // Empty inputs add nothing.
    assert!(!got.iter().any(|a| a == "--waivers" || a == "--allow-skipped"), "{got:?}");

    // A waivers file that is not there stops the step.
    let run = scan(&work, &origin, &[("MT_EXE", &exe), ("MT_BEFORE", ZEROS), ("MT_WAIVERS", "missing.toml")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("waivers file 'missing.toml' not found"), "{}", run.out);
}

/// A user's `--repo <dir>` in `args` reaches `scan` once, not next to an
/// option of the action's own.
#[test]
fn a_repo_option_in_args_is_passed_once() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    commit(&origin, "b");
    let exe = echo_stub(&work);
    let run = scan(&work, &origin, &[("MT_EXE", &exe.display().to_string()), ("MT_BEFORE", &a), ("MT_ARGS", "--repo sub")]);
    assert_eq!(run.code, 0, "{}", run.out);
    let got: Vec<String> = fs::read_to_string(work.path("args.txt")).unwrap().split_whitespace().map(str::to_string).collect();
    assert_eq!(got.iter().filter(|a| *a == "--repo").count(), 1, "{got:?}");
    assert!(got.windows(2).any(|w| w == ["--repo", "sub"]), "{got:?}");
}

/// `--range` and `--json` are the action's own: in `args` they would repeat the
/// option scan already gets (exit 2 from clap), so the range step says so first.
#[test]
fn range_and_json_in_args_are_refused_before_anything_runs() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    for args in [
        "--range a..b",
        "--stacks rust --range=a..b",
        "--json out.json",
        "--json=out.json",
        "--format github",
        "--format=github",
        "--sarif report.sarif",
        "--sarif=report.sarif",
        "--baseline debt.json",
        "--baseline=debt.json",
        "--baseline-write debt.json",
    ] {
        let run = run_step(&work, CHOOSE, &origin, &[("MT_ARGS", args)]);
        assert_eq!(run.code, 2, "{args}: {}", run.out);
        assert!(run.out.contains("use the inputs"), "{args}: {}", run.out);
        assert!(run.out.contains("--range, --json, --gate"), "{args}: {}", run.out);
    }
    // Similar names are other options.
    let run = run_step(&work, CHOOSE, &origin, &[("MT_ARGS", "--range-x --jsonx")]);
    assert_eq!(run.code, 0, "{}", run.out);
}

/// `-h` and `--help` make scan print its usage and exit 0, `-V` and `--version`
/// are no scan option: none of them may pass for a scan, so the range step refuses them.
#[test]
fn help_and_version_in_args_are_refused_before_anything_runs() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit(&origin, "a");
    for args in ["-h", "--help", "--stacks python --help", "-V", "--version", "--quiet -h"] {
        let run = run_step(&work, CHOOSE, &origin, &[("MT_ARGS", args)]);
        assert_eq!(run.code, 2, "{args}: {}", run.out);
        assert!(run.out.contains("-h, --help, -V and --version"), "{args}: {}", run.out);
    }
    // Similar names are other options.
    let run = run_step(&work, CHOOSE, &origin, &[("MT_ARGS", "--helpx --version-x")]);
    assert_eq!(run.code, 0, "{}", run.out);
}

/// A scan that exits 0 or 1 without writing its report did not scan (a `-qh`
/// the range step does not see prints the usage and exits 0): the job must not go green.
#[test]
fn a_scan_that_wrote_no_report_is_exit_2() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit(&origin, "b");
    let range = format!("{a}..{b}");
    let run = run_step(&work, SCAN, &origin, &[("MT_SCOPE", &range), ("MT_ARGS", "--help")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("wrote no report"), "{}", run.out);
    // The same scan without the usage request writes it.
    let run = run_step(&work, SCAN, &origin, &[("MT_SCOPE", &range)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.report.is_some(), "{}", run.out);
    // A stand-in that exits 0 or 1 and writes nothing.
    for code in [0, 1] {
        let exe = silent_stub(&work, code);
        let run = run_step(&work, SCAN, &origin, &[("MT_SCOPE", &range), ("MT_EXE", &exe.display().to_string())]);
        assert_eq!(run.code, 2, "{code}: {}", run.out);
        assert!(run.out.contains("wrote no report"), "{code}: {}", run.out);
    }
}

/// A stand-in `modern-tara` that writes nothing and ends with `code`.
fn silent_stub(work: &Work, code: i32) -> PathBuf {
    let name = format!("silent{code}");
    if cfg!(windows) {
        let p = work.path(&format!("{name}.cmd"));
        fs::write(&p, format!("@exit /b {code}\r\n")).unwrap();
        p
    } else {
        let p = work.path(&format!("{name}.sh"));
        fs::write(&p, format!("#!/bin/sh\nexit {}\n", code.rem_euclid(256))).unwrap();
        assert!(Command::new("chmod").arg("0755").arg(&p).status().expect("chmod").success());
        p
    }
}

/// Only 0 and 1 are the scan's "I scanned" codes, so only they need a report: any
/// other code (2, 3, a crash, which is negative on Windows) reaches the job as it is.
#[test]
fn a_scan_that_failed_keeps_its_own_exit_code_without_a_report() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit(&origin, "b");
    let range = format!("{a}..{b}");
    let crash = if cfg!(windows) { -1 } else { 255 };
    for code in [2, 3, crash] {
        let exe = silent_stub(&work, code);
        let run = run_step(&work, SCAN, &origin, &[("MT_SCOPE", &range), ("MT_EXE", &exe.display().to_string())]);
        assert_eq!(run.code, code, "{code}: {}", run.out);
        assert!(!run.out.contains("wrote no report"), "{code}: {}", run.out);
    }
}

/// A report an earlier run of the step left on the runner is no report of this scan.
#[test]
fn a_stale_report_does_not_stand_in_for_a_scan_that_wrote_none() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let b = commit(&origin, "b");
    let range = format!("{a}..{b}");
    let exe = silent_stub(&work, 0);
    // What the step before it (a first attempt) left behind, written before the scan starts.
    let stale = "Set-Content -LiteralPath (Join-Path $env:RUNNER_TEMP 'modern-tara.json') -Value '{}'\n";
    let run = run_steps_with(&work, &[SCAN], &origin, &[("MT_SCOPE", &range), ("MT_EXE", &exe.display().to_string())], stale);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("wrote no report"), "{}", run.out);
}

const INSTALL: &str = "Install the pinned tools";

/// Each stack's extensions, read from the source of `stacks::extensions`
/// (`"python" => &["py", "pyi", "pyw"],` lines), never copied by hand.
fn stack_extensions() -> Vec<(String, Vec<String>)> {
    let source = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("stacks").join("mod.rs")).unwrap();
    let body = source.split_once("pub fn extensions(").expect("no `pub fn extensions` in src/stacks/mod.rs").1;
    let body = &body[..body.find("_ => &[]").expect("no `_ => &[]` arm in extensions")];
    let quoted = |text: &str| -> Vec<String> { text.split('"').skip(1).step_by(2).map(str::to_string).collect() };
    let mut out = Vec::new();
    for line in body.lines().map(str::trim).filter(|l| !l.starts_with("//")) {
        let Some((stack, list)) = line.split_once("=> &[") else { continue };
        let names = quoted(stack);
        assert_eq!(names.len(), 1, "cannot read the stack of `{line}`");
        out.push((names[0].clone(), quoted(list)));
    }
    assert!(out.len() >= 7 && out.iter().all(|(_, e)| !e.is_empty()), "{out:?}");
    out
}

/// The install part a stack's files need besides ast-grep, and whether Node comes with it.
fn install_part(stack: &str) -> Option<&'static str> {
    match stack {
        "python" => Some("ruff"),
        "js" | "css" => Some("npm"),
        "powershell" => Some("PSScriptAnalyzer"),
        "cpp" => Some("clang-tidy"),
        "csharp" | "rust" | "go" => None,
        other => panic!("tests/action.rs: name the install part of the new stack {other}"),
    }
}

/// `.pyw` used to install no ruff and `.psd1`/`.sass` tools nothing scans:
/// the action's extension list was copied by hand. Every stack extension
/// must bring its part, and every extension the action names must be a stack's.
#[test]
fn every_stack_extension_installs_its_tools_and_nothing_else_is_named() {
    let stacks = stack_extensions();
    let all: Vec<&String> = stacks.iter().flat_map(|(_, e)| e).collect();
    let choose = run_block(CHOOSE);
    let named: Vec<String> = choose
        .lines()
        .filter(|l| l.contains("& $touches"))
        .flat_map(|l| l.split('\'').skip(1).step_by(2).filter(|t| t.starts_with('.')).map(|t| t[1..].to_string()).collect::<Vec<_>>())
        .collect();
    assert!(!named.is_empty(), "no `& $touches` lists in the range step");
    for ext in &named {
        assert!(all.contains(&ext), ".{ext} installs a tool, but no stack scans it");
    }
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let mut parent = commit(&origin, "a");
    for (stack, exts) in &stacks {
        let part = install_part(stack);
        for ext in exts {
            let sha = commit_file(&origin, &format!("src/{stack}/file.{ext}"), "x\n");
            let run = run_steps(&work, &[CHOOSE], &origin, &[("MT_BEFORE", &parent), ("GITHUB_SHA", &sha), ("MT_ARGS", "")]);
            parent = sha;
            assert_eq!(run.code, 0, ".{ext}: {}", run.out);
            let want = part.map_or_else(|| "ast-grep".to_string(), |p| format!("ast-grep,{p}"));
            assert_eq!(run.outputs.get("range.parts"), Some(&want), ".{ext} ({stack}): {:?}", run.outputs);
            let node = if part == Some("npm") { "true" } else { "false" };
            assert_eq!(run.outputs.get("range.node").map(String::as_str), Some(node), ".{ext} ({stack}): {:?}", run.outputs);
        }
    }
}

/// `$HOME/.local/bin` (where the install step puts ruff and ast-grep) comes
/// first on the scan step's PATH: a ruff earlier on the runner's PATH used to
/// be the one modern-tara ran instead of the pinned one.
#[test]
fn the_scan_runs_the_pinned_tools_before_any_other_on_path() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    commit_file(&origin, "app.py", RED);
    // A stand-in ruff earlier on PATH: any program will do, here modern-tara itself.
    let fake = work.path("fake-ruff");
    fs::create_dir_all(&fake).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_modern-tara"), fake.join(format!("ruff{}", std::env::consts::EXE_SUFFIX))).unwrap();
    let path = std::env::join_paths(std::iter::once(fake.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
    let path = path.to_string_lossy().into_owned();
    let home = Command::new("pwsh").args(["-NoProfile", "-NonInteractive", "-Command", "Join-Path $HOME '.local' 'bin'"]).output().expect("pwsh");
    let local_bin = PathBuf::from(String::from_utf8_lossy(&home.stdout).trim());

    // The PATH the scan gets, as a stand-in modern-tara writes it.
    let stub = if cfg!(windows) {
        let p = work.path("path-stub.cmd");
        fs::write(&p, format!("@echo %PATH%> \"%~dp0path.txt\"\r\n{}", stub_tail(0))).unwrap();
        p
    } else {
        let p = work.path("path-stub.sh");
        fs::write(&p, format!("#!/bin/sh\nprintf '%s' \"$PATH\" > \"$(dirname \"$0\")/path.txt\"\n{}", stub_tail(0))).unwrap();
        assert!(Command::new("chmod").arg("0755").arg(&p).status().expect("chmod").success());
        p
    };
    let run = scan(&work, &origin, &[("MT_EXE", &stub.display().to_string()), ("MT_BEFORE", ZEROS), ("PATH", &path)]);
    assert_eq!(run.code, 0, "{}", run.out);
    let seen: Vec<PathBuf> = std::env::split_paths(fs::read_to_string(work.path("path.txt")).unwrap().trim()).collect();
    assert_eq!(seen.first(), Some(&local_bin), "{seen:?}");
    assert!(seen.iter().skip(1).any(|d| *d == fake), "the runner's PATH follows: {seen:?}");
    assert!(!action_text().contains("GITHUB_PATH"), "only the scan step's own PATH");

    // The real scan, where the pinned ruff is installed (CI, a machine that ran install-tools).
    if local_bin.join(format!("ruff{}", std::env::consts::EXE_SUFFIX)).is_file() {
        let run = scan(&work, &origin, &[("MT_BEFORE", ZEROS), ("PATH", &path)]);
        let report = run.report.as_ref().unwrap_or_else(|| panic!("no report: {}", run.out));
        let python = report["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == "python").unwrap_or_else(|| panic!("{report}"));
        assert!(!python["tool"].as_str().unwrap_or_default().contains("modern-tara"), "the fake ruff ran: {python}");
        assert_eq!(run.code, 1, "{}", run.out);
    }
}

/// A tool home whose install scripts only say how they were called and end
/// with `MT_STUB_CODE`.
fn stub_install_home(work: &Work) -> PathBuf {
    let home = work.path("stub-home");
    fs::create_dir_all(home.join("scripts")).unwrap();
    fs::write(
        home.join("scripts").join("install-tools.ps1"),
        "param([string[]]$Only)\n\"stub install-tools.ps1 -Only $($Only -join ',')\"\nexit [int]$env:MT_STUB_CODE\n",
    )
    .unwrap();
    fs::write(home.join("scripts").join("install-tools.sh"), "echo \"stub install-tools.sh $*\"\nexit \"${MT_STUB_CODE:-0}\"\n").unwrap();
    home
}

/// The install step passes the parts the range step chose, and a script that
/// fails ends the step with exit 2, never 1 (a script's `exit 1` under `&`
/// is no exception, so the step used to end with 1, the code for findings).
#[test]
fn install_step_passes_the_parts_and_a_failed_install_is_exit_2() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let home = stub_install_home(&work);
    let home = home.display().to_string();
    let said = if cfg!(windows) { "stub install-tools.ps1 -Only ast-grep,ruff" } else { "stub install-tools.sh --only ast-grep,ruff" };
    let run = run_step(&work, INSTALL, &repo, &[("MT_HOME", &home), ("MT_PARTS", "ast-grep,ruff"), ("MT_STUB_CODE", "0")]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains(said), "{}", run.out);
    let run = run_step(&work, INSTALL, &repo, &[("MT_HOME", &home), ("MT_PARTS", "ast-grep,ruff"), ("MT_STUB_CODE", "1")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("exited 1"), "{}", run.out);
    let run = run_step(&work, INSTALL, &repo, &[("MT_HOME", &home), ("MT_PARTS", ""), ("MT_STUB_CODE", "0")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("the range step chose no tools"), "{}", run.out);
}

/// A caller that runs install-tools.ps1 with `&` reads `$LASTEXITCODE` (the
/// action does): a code a native call left behind (a tool's failed
/// `--version` probe, here 7) must not turn a good install into a failure.
#[test]
fn install_tools_ps1_ends_with_exit_0_when_it_succeeds() {
    if !available() {
        return;
    }
    let work = Work::new();
    let home = tool_home(&work, Some("1.0.0"));
    let script = home.join("scripts").join("install-tools.ps1");
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", "$global:LASTEXITCODE = 7; & $env:SCRIPT -Only npm; exit $LASTEXITCODE"])
        .env("SCRIPT", &script)
        .output()
        .expect("pwsh");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("npm set: already installed"), "{text}");
    assert_eq!(out.status.code(), Some(0), "{text}");
}

#[test]
fn ids_in_the_event_that_are_not_commit_ids_are_refused() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    init(&origin);
    let a = commit(&origin, "a");
    let event = work.path("event.json");
    for bad in [
        serde_json::json!({"event_name": "push", "sha": "HEAD", "ref": "refs/heads/main", "before": a, "default_branch": "main"}),
        serde_json::json!({"event_name": "push", "sha": a, "ref": "refs/heads/main", "before": "--output=x", "default_branch": "main"}),
        serde_json::json!({"event_name": "pull_request", "sha": a, "ref": "refs/pull/1/merge", "base": "main", "head": a}),
        serde_json::json!({"event_name": "merge_group", "sha": a, "ref": "refs/heads/q", "base": a, "head": format!("{a}0")}),
    ] {
        fs::write(&event, bad.to_string()).unwrap();
        let run = run_steps(&work, &[CHOOSE], &origin, &[("MT_TEST_EVENT", &event.display().to_string())]);
        assert_eq!(run.code, 2, "{bad}: {}", run.out);
        assert!(run.out.contains("is not a commit id"), "{bad}: {}", run.out);
    }
}

/// The test event's `base` and `head` count only for a pull request or merge
/// group event; a push keeps its own `before`.
#[test]
fn test_event_pull_request_is_scanned_from_its_merge_base() {
    if !available() {
        return;
    }
    let work = Work::new();
    let origin = work.path("origin");
    let (a, b, c) = forked(&origin);
    let clone = shallow_clone(&work, &origin, &["--branch", "feature"]);
    let event = work.path("event.json");
    let pr = serde_json::json!({"event_name": "pull_request", "sha": c, "ref": "refs/pull/7/merge", "base": b, "head": c});
    fs::write(&event, pr.to_string()).unwrap();
    // The workflow's own event (a push) is replaced.
    let run = scan(&work, &clone, &[("MT_TEST_EVENT", &event.display().to_string()), ("MT_BEFORE", ZEROS)]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(change(&run)["merge_base"], true, "{}", run.out);
    assert_eq!(change(&run)["from"], a.as_str(), "{}", run.out);
    assert_eq!(change(&run)["to"], c.as_str(), "{}", run.out);
    assert!(run.out.contains("what the pull request adds to its base"), "{}", run.out);

    let push =
        serde_json::json!({"event_name": "push", "sha": c, "ref": "refs/heads/feature", "before": ZEROS, "default_branch": "main", "base": c, "head": c});
    fs::write(&event, push.to_string()).unwrap();
    let run = run_steps(&work, &[CHOOSE], &clone, &[("MT_TEST_EVENT", &event.display().to_string())]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert_eq!(run.outputs.get("range.range"), Some(&format!("{b}...{c}")), "a push is scanned against the default branch: {}", run.out);
}

#[test]
fn unsupported_runners_are_refused() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    for (os, arch) in [("Linux", "ARM64"), ("macOS", "X86"), ("Windows", "ARM64"), ("FreeBSD", "X64")] {
        let run = run_step(&work, CHECK, &repo, &[("RUNNER_OS", os), ("RUNNER_ARCH", arch)]);
        assert_eq!(run.code, 2, "{os} {arch}: {}", run.out);
        assert!(run.out.contains(&format!("releases exist for Windows/Linux X64 and macOS ARM64/X64 runners only; this runner is {os} {arch}")), "{}", run.out);
        let download = run_step(&work, DOWNLOAD, &repo, &[("RUNNER_OS", os), ("RUNNER_ARCH", arch)]);
        assert_eq!(download.code, 2, "{}", download.out);
        assert!(download.out.contains(&format!("unsupported runner {os} {arch}")), "{}", download.out);
    }
}

/// Exercise the actual step, stopping at the archive request before unpacking
/// a foreign executable. The checksum request must still come first.
#[test]
fn supported_runners_download_the_matching_release_zip() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let preamble = "function gh {}\nfunction Invoke-WebRequest { param($Uri, $OutFile, $MaximumRetryCount, $ConnectionTimeoutSeconds, $OperationTimeoutSeconds) if ($Uri.EndsWith('/SHA256SUMS')) { Write-Output 'checksum requested'; return }; throw \"selected $Uri\" }\n";
    for (os, arch, target) in [
        ("Windows", "X64", "x86_64-pc-windows-msvc"),
        ("Linux", "X64", "x86_64-unknown-linux-gnu"),
        ("macOS", "ARM64", "aarch64-apple-darwin"),
        ("macOS", "X64", "x86_64-apple-darwin"),
    ] {
        let env = [("RUNNER_OS", os), ("RUNNER_ARCH", arch), ("MT_VERSION", "v0.9.1")];
        let check = run_step(&work, CHECK, &repo, &env);
        assert_eq!(check.code, 0, "{os} {arch}: {}", check.out);
        let run = run_steps_with(&work, &[DOWNLOAD], &repo, &env, preamble);
        assert_eq!(run.code, 2, "{}", run.out);
        assert!(run.out.contains("checksum requested"), "{}", run.out);
        assert!(
            run.out.contains(&format!("selected https://github.com/bingoweb/modern-tara/releases/download/v0.9.1/modern-tara-{target}.zip")),
            "{}",
            run.out
        );
    }
}

/// A release cannot publish until all matrix archives are present, and every
/// archive must pass through the shared build provenance step.
#[test]
fn release_assets_cover_every_build_target() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();
    let workflow: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).unwrap();
    let jobs = &workflow["jobs"];
    let targets = jobs["build"]["strategy"]["matrix"]["include"].as_sequence().unwrap();
    let expected = jobs["attest"]["env"]["EXPECTED_ASSETS"].as_str().unwrap();
    let assets: std::collections::BTreeSet<_> = expected.split_whitespace().map(str::to_string).collect();
    let mut built = std::collections::BTreeSet::from(["SHA256SUMS".to_string()]);
    for entry in targets {
        let target = entry["target"].as_str().unwrap();
        built.insert(format!("modern-tara-{target}.zip"));
    }
    assert_eq!(assets, built);
    for (target, os) in [("aarch64-apple-darwin", "macos-15"), ("x86_64-apple-darwin", "macos-15-intel")] {
        assert!(targets.iter().any(|entry| entry["target"].as_str() == Some(target) && entry["os"].as_str() == Some(os)));
    }
    assert!(jobs["attest"]["steps"].as_sequence().unwrap().iter().any(|step| step["with"]["subject-path"].as_str() == Some("dist/modern-tara-*.zip")));
}

/// Exercise Darwin's asset names and both checksum commands without network
/// access. Fixtures are harmless stand-ins, not foreign executables.
#[test]
fn install_tools_sh_checks_darwin_archives_with_either_checksum_command() {
    if cfg!(windows) {
        return; // As with the other shell test, Windows may resolve bash to WSL.
    }
    let work = Work::new();
    let home = tool_home(&work, None);
    let script = r#"
set -euo pipefail
cd "$MT_TEST_HOME"
mkdir fixtures
printf 'stand-in' > fixtures/ruff
printf 'stand-in' > fixtures/ast-grep
for arch in aarch64 x86_64; do
  tar -czf "fixtures/ruff-$arch-apple-darwin.tar.gz" -C fixtures ruff
  (cd fixtures && zip -q "app-$arch-apple-darwin.zip" ast-grep)
done
# Replace the production hashes with hashes of the stand-ins.
sed '/^\[sha256\]/,$d' tools.toml > fixture.toml
echo '[sha256]' >> fixture.toml
for archive in fixtures/*.tar.gz fixtures/*.zip; do
  if command -v sha256sum >/dev/null; then hash=$(sha256sum "$archive"); else hash=$(shasum -a 256 "$archive"); fi
  printf '"%s" = "%s"\n' "${archive##*/}" "${hash%% *}" >> fixture.toml
done
mv fixture.toml tools.toml
uname() { if [ "$1" = -s ]; then echo Darwin; else echo "$MT_TEST_ARCH"; fi; }
curl() {
  local dest='' url=''
  while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ]; then dest="$2"; shift 2; else url="$1"; shift; fi
  done
  cp "$MT_TEST_HOME/fixtures/${url##*/}" "$dest"
}
command() {
  if [ "$1" = -v ] && [ "$2" = sha256sum ] && [ "$MT_TEST_HASH" = shasum ]; then return 1; fi
  builtin command "$@"
}
export -f uname curl command
for MT_TEST_ARCH in arm64 x86_64; do
  for MT_TEST_HASH in sha256sum shasum; do
    export MT_TEST_ARCH MT_TEST_HASH
    export MODERN_TARA_BIN="$MT_TEST_HOME/bin-$MT_TEST_ARCH-$MT_TEST_HASH"
    bash scripts/install-tools.sh --only ruff,ast-grep
    cmp fixtures/ruff "$MODERN_TARA_BIN/ruff"
    cmp fixtures/ast-grep "$MODERN_TARA_BIN/ast-grep"
  done
done
# A corrupted download must fail before any executable is copied.
printf corrupt >> fixtures/ruff-aarch64-apple-darwin.tar.gz
export MT_TEST_ARCH=arm64 MODERN_TARA_BIN="$MT_TEST_HOME/bad-bin"
if bash scripts/install-tools.sh --only ruff > refused.txt 2>&1; then exit 1; fi
grep -q 'SHA-256 is .*tools.toml expects' refused.txt
test ! -e "$MODERN_TARA_BIN/ruff"
"#;
    let out = Command::new("bash").args(["-c", script]).env("MT_TEST_HOME", &home).output().expect("bash");
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

/// `@main` (any ref that is no release tag and no commit) needs the version
/// input; a version that is no release tag is refused before any download.
#[test]
fn a_ref_or_version_that_is_no_release_tag_is_refused() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ACTION_REF", "main")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("set the version input to a release tag (v...); got 'main'"), "{}", run.out);
    for bad in ["v1", "v1.2", "V1.2.3", "v1.2.3/../../x", "v1.2.3-", "v1.2.3 x", "v1.2.3\n", "v1.2.3-rc/1", "v١.٢.٣"] {
        let run = run_step(&work, DOWNLOAD, &repo, &[("MT_VERSION", bad)]);
        assert_eq!(run.code, 2, "{bad:?}: {}", run.out);
        assert!(run.out.contains("set the version input to a release tag"), "{bad:?}: {}", run.out);
    }
    // A pre-release tag passes the check (and then fails on the dead proxy).
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_VERSION", "v1.2.3-rc.1")]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(!run.out.contains("set the version input"), "{}", run.out);
}

/// Stand-ins for the download and for `gh`: `Invoke-WebRequest` copies the
/// named file from `MT_FAKE_RELEASE`; `gh` answers `--help` with a help
/// text that lists the flags in `MT_FAKE_GH_FLAGS` (space-separated; unset:
/// every flag the action passes, in gh's own layout) and exit code
/// `MT_FAKE_GH_HELP`, and records any other call in `gh.txt` there and ends
/// with `MT_FAKE_GH_CODE`.
const FAKE_RELEASE: &str = r#"function Invoke-WebRequest([string]$Uri, [string]$OutFile, [int]$MaximumRetryCount, [int]$ConnectionTimeoutSeconds, [int]$OperationTimeoutSeconds) {
  Add-Content -LiteralPath (Join-Path $env:MT_FAKE_RELEASE 'urls.txt') -Value $Uri
  Add-Content -LiteralPath (Join-Path $env:MT_FAKE_RELEASE 'timeouts.txt') -Value "retry $MaximumRetryCount connect $ConnectionTimeoutSeconds operation $OperationTimeoutSeconds"
  Copy-Item -LiteralPath (Join-Path $env:MT_FAKE_RELEASE ($Uri -split '/')[-1]) -Destination $OutFile
}
function gh {
  if ($args -contains '--help') {
    'Verify the integrity and provenance of an artifact using its associated cryptographically signed attestations.'
    'FLAGS'
    if ($null -eq $env:MT_FAKE_GH_FLAGS) {
      '      --deny-self-hosted-runners[=true|false]   Fail verification for attestations generated on self-hosted runners'
      '  -R, --repo string                             Repository name in the format <owner>/<repo>'
      '      --signer-workflow string                  Enforce that the workflow that signed the attestation matches the provided value'
      '      --source-digest string                    Enforce that the digest associated with the source repository matches the provided value'
      '      --source-ref string                       Enforce that the git ref associated with the source repository matches the provided value'
    } else {
      foreach ($flag in $env:MT_FAKE_GH_FLAGS -split ' ') { "      $flag string   help" }
    }
    $global:LASTEXITCODE = [int]$env:MT_FAKE_GH_HELP
    return
  }
  Add-Content -LiteralPath (Join-Path $env:MT_FAKE_RELEASE 'gh.txt') -Value ($args -join ' ')
  $global:LASTEXITCODE = [int]$env:MT_FAKE_GH_CODE
}
"#;

/// `--source-digest` is passed only when the action is used at a commit; a
/// failed attestation check is exit 2.
#[test]
fn source_digest_only_for_an_action_used_at_a_commit() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let release = zip.parent().unwrap().display().to_string();
    let sha = "0f2053b40af9ea00c022ef3c16c70b517d5ad81c";
    let action = work.path(sha);
    fs::create_dir_all(&action).unwrap();
    fs::write(action.join("Cargo.toml"), "[package]\nname = \"modern-tara\"\nversion = \"0.7.0\"\n").unwrap();
    let action = action.display().to_string();
    let gh_log = zip.parent().unwrap().join("gh.txt");
    let fake = [("MT_FAKE_RELEASE", release.as_str()), ("MT_FAKE_GH_HELP", "0"), ("MT_FAKE_GH_CODE", "0")];

    let at_commit = [&fake[..], &[("MT_ACTION_REF", sha), ("GITHUB_ACTION_PATH", action.as_str())]].concat();
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &at_commit, FAKE_RELEASE);
    assert_eq!(run.code, 0, "{}", run.out);
    let call = fs::read_to_string(&gh_log).unwrap();
    assert!(call.contains(&format!("--source-digest {sha}")) && call.contains("--source-ref refs/tags/v0.7.0"), "{call}");
    assert!(run.outputs.contains_key("download.exe"), "{:?}", run.outputs);

    fs::remove_file(&gh_log).unwrap();
    let at_tag = [&fake[..], &[("MT_VERSION", "v0.7.0")]].concat();
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &at_tag, FAKE_RELEASE);
    assert_eq!(run.code, 0, "{}", run.out);
    let call = fs::read_to_string(&gh_log).unwrap();
    assert!(!call.contains("--source-digest") && call.contains("--source-ref refs/tags/v0.7.0"), "{call}");

    let refused = [&at_tag[..], &[("MT_FAKE_GH_CODE", "1")]].concat();
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &refused, FAKE_RELEASE);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("has no valid build attestation"), "{}", run.out);
}

/// Both downloads give up after 30 seconds without a connection and 10
/// minutes in all, so a stalled release server cannot hold the job.
#[test]
fn release_downloads_have_timeouts() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let dir = zip.parent().unwrap();
    let release = dir.display().to_string();
    let env = [("MT_VERSION", "v0.7.0"), ("MT_FAKE_RELEASE", release.as_str()), ("MT_FAKE_GH_HELP", "0"), ("MT_FAKE_GH_CODE", "0")];
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &env, FAKE_RELEASE);
    assert_eq!(run.code, 0, "{}", run.out);
    let seen = fs::read_to_string(dir.join("timeouts.txt")).unwrap();
    let lines: Vec<&str> = seen.lines().collect();
    assert_eq!(lines, ["retry 3 connect 30 operation 600"; 2], "{seen}");
}

/// The install scripts bound their downloads the same way.
#[test]
fn install_scripts_have_download_timeouts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
    let ps1 = fs::read_to_string(root.join("install-tools.ps1")).unwrap();
    assert!(ps1.contains("-ConnectionTimeoutSeconds 30 -OperationTimeoutSeconds 600"), "install-tools.ps1");
    let sh = fs::read_to_string(root.join("install-tools.sh")).unwrap();
    assert!(sh.contains("--connect-timeout 30 --max-time 600"), "install-tools.sh");
}

/// `scripts/package.ps1` is the one place that lays out the release zip
/// (release.yml ships it, ci.yml tests it): the executable, js/ without
/// `node_modules`, rules/, ps/, the two install scripts and three files, all at the top.
#[test]
fn package_script_lays_out_the_release_zip() {
    if !available() {
        return;
    }
    let work = Work::new();
    let exe = work.path("modern-tara-stand-in");
    fs::write(&exe, "stand-in").unwrap();
    let zip = work.path("out").join("modern-tara.zip");
    let stage = work.path("stage");
    // A leftover from an earlier run must not end up in the zip.
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("stale.txt"), "old").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join("package.ps1");
    let list = "$ErrorActionPreference = 'Stop'; & $env:SCRIPT -Binary $env:BIN -Zip $env:ZIP -Stage $env:STAGE | Out-Null; \
                Add-Type -AssemblyName System.IO.Compression.FileSystem; \
                $z = [IO.Compression.ZipFile]::OpenRead($env:ZIP); try { $z.Entries | ForEach-Object { $_.FullName } } finally { $z.Dispose() }";
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command", list])
        .env("SCRIPT", &script)
        .env("BIN", &exe)
        .env("ZIP", &zip)
        .env("STAGE", &stage)
        .output()
        .expect("pwsh");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
    let names: Vec<String> = text.lines().map(|l| l.trim().replace('\\', "/")).collect();
    for want in [
        "modern-tara-stand-in",
        "sgconfig.yml",
        "tools.toml",
        "LICENSE",
        "js/package.json",
        "js/modern-tara.mjs",
        "rules/",
        "ps/",
        "scripts/install-tools.sh",
        "scripts/install-tools.ps1",
    ] {
        let found = if want.ends_with('/') { names.iter().any(|n| n.starts_with(want)) } else { names.iter().any(|n| n == want) };
        assert!(found, "{want} is not in the zip: {names:?}");
    }
    assert!(!names.iter().any(|n| n.contains("node_modules") || n.contains("stale.txt")), "{names:?}");
    // The maintainers' own scripts (release retention, this packaging) are not for users.
    assert!(!names.iter().any(|n| n.ends_with("retain.ps1") || n.ends_with("package.ps1")), "{names:?}");
}

/// A failed download names the release and the URL, and for an action used at
/// a commit, that the commit must be the commit of a release tag.
#[test]
fn a_failed_download_says_what_it_tried_to_fetch() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let offline = format!("{FAKE_RELEASE}function Invoke-WebRequest {{ throw 'offline' }}\n");
    let env = [("MT_FAKE_GH_HELP", "0"), ("MT_FAKE_GH_CODE", "0")];
    let at_tag = [&env[..], &[("MT_VERSION", "v0.7.0")]].concat();
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &at_tag, &offline);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(
        run.out.contains("could not download release v0.7.0 from https://github.com/bingoweb/modern-tara/releases/download/v0.7.0: offline"),
        "{}",
        run.out
    );
    assert!(!run.out.contains("must be the commit of a release tag"), "{}", run.out);

    let sha = "0f2053b40af9ea00c022ef3c16c70b517d5ad81c";
    let action = work.path(sha);
    fs::create_dir_all(&action).unwrap();
    fs::write(action.join("Cargo.toml"), "[package]\nname = \"modern-tara\"\nversion = \"0.7.0\"\n").unwrap();
    let action = action.display().to_string();
    let at_commit = [&env[..], &[("MT_ACTION_REF", sha), ("GITHUB_ACTION_PATH", action.as_str())]].concat();
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &at_commit, &offline);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains(&format!("(this action is used at commit {sha}: it must be the commit of a release tag): offline")), "{}", run.out);
}

/// A SHA256SUMS that lists other files only is a refusal, not a pass.
#[test]
fn a_sha256sums_without_a_line_for_the_zip_is_refused() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let name = zip.file_name().unwrap().to_string_lossy().into_owned();
    fs::write(zip.with_file_name("SHA256SUMS"), format!("{}  other-{name}\n", "0".repeat(64))).unwrap();
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ARCHIVE", &zip.display().to_string())]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains(&format!("modern-tara: SHA256SUMS has no line for {name}")), "{}", run.out);
}

/// Without `gh` the step says so before any download. Whether a gh can check
/// the release is up to `gh attestation verify` alone: a help text that does
/// not list a flag the action passes (gh hides deprecated flags there, and may
/// colour it) never stops the step; it only explains a refusal.
#[test]
fn a_missing_gh_is_named_before_any_download_and_an_old_one_by_its_refusal() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let release = zip.parent().unwrap().display().to_string();
    let urls = zip.parent().unwrap().join("urls.txt");
    let gh_log = zip.parent().unwrap().join("gh.txt");
    let all_but = |left_out: &str| {
        ["--repo", "--signer-workflow", "--source-ref", "--source-digest", "--deny-self-hosted-runners"]
            .into_iter()
            .filter(|f| *f != left_out)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let no_deny = all_but("--deny-self-hosted-runners");
    let no_digest = all_but("--source-digest");
    let coloured = all_but("").split(' ').map(|f| format!("\u{1b}[0;1;39m{f}\u{1b}[0m")).collect::<Vec<_>>().join(" ");
    let at_tag = [("MT_VERSION", "v0.7.0"), ("MT_FAKE_RELEASE", release.as_str()), ("MT_FAKE_GH_HELP", "0"), ("MT_FAKE_GH_CODE", "0")];
    let run_with = |extra: &[(&str, &str)]| {
        let _ = fs::remove_file(&urls);
        let _ = fs::remove_file(&gh_log);
        run_steps_with(&work, &[DOWNLOAD], &repo, &[&at_tag[..], extra].concat(), FAKE_RELEASE)
    };

    // A help that lacks a flag, or a help call that fails, while the check passes: the release runs.
    for extra in [vec![("MT_FAKE_GH_FLAGS", no_deny.as_str())], vec![("MT_FAKE_GH_HELP", "1")]] {
        let run = run_with(&extra);
        assert_eq!(run.code, 0, "{extra:?}: {}", run.out);
        assert!(fs::read_to_string(&gh_log).is_ok_and(|call| call.starts_with("attestation verify ")), "{extra:?}: gh checked the release");
        assert!(!run.out.contains("may be too old"), "{extra:?}: {}", run.out);
    }

    // A refusal names the flags its help lacks, without the colour codes.
    let refused = |flags: &str| run_with(&[("MT_FAKE_GH_CODE", "1"), ("MT_FAKE_GH_FLAGS", flags)]);
    let run = refused(&no_deny);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("has no valid build attestation"), "{}", run.out);
    assert!(run.out.contains("; gh may be too old: its help lacks --deny-self-hosted-runners"), "{}", run.out);
    assert!(!run.out.contains("lacks --repo"), "{}", run.out);
    for flags in [coloured.as_str(), no_digest.as_str()] {
        // At a tag `--source-digest` is not passed, so a help without it explains nothing.
        let run = refused(flags);
        assert_eq!(run.code, 2, "{flags:?}: {}", run.out);
        assert!(run.out.contains("has no valid build attestation"), "{flags:?}: {}", run.out);
        assert!(!run.out.contains("may be too old"), "{flags:?}: {}", run.out);
    }
    let sha = "0f2053b40af9ea00c022ef3c16c70b517d5ad81c";
    let action = work.path(sha);
    fs::create_dir_all(&action).unwrap();
    fs::write(action.join("Cargo.toml"), "[package]\nname = \"modern-tara\"\nversion = \"0.7.0\"\n").unwrap();
    let action = action.display().to_string();
    let at_commit = [
        ("MT_ACTION_REF", sha),
        ("GITHUB_ACTION_PATH", action.as_str()),
        ("MT_FAKE_RELEASE", release.as_str()),
        ("MT_FAKE_GH_HELP", "0"),
        ("MT_FAKE_GH_CODE", "1"),
        ("MT_FAKE_GH_FLAGS", no_digest.as_str()),
    ];
    let run = run_steps_with(&work, &[DOWNLOAD], &repo, &at_commit, FAKE_RELEASE);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("; gh may be too old: its help lacks --source-digest"), "{}", run.out);

    // No gh at all: PATH without the folders that hold it, where pwsh stays
    // reachable. Where gh shares pwsh's folder (`/usr/bin` on Ubuntu), a
    // folder with only a link to pwsh stands in for it.
    let gh = format!("gh{}", std::env::consts::EXE_SUFFIX);
    let pwsh = format!("pwsh{}", std::env::consts::EXE_SUFFIX);
    let on_path: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    let mut dirs: Vec<PathBuf> = on_path.iter().filter(|d| !d.join(&gh).is_file()).cloned().collect();
    if !dirs.iter().any(|d| d.join(&pwsh).is_file()) {
        let real = on_path.iter().map(|d| d.join(&pwsh)).find(|p| p.is_file()).expect("pwsh is on PATH");
        let only = work.path("pwsh-only");
        fs::create_dir_all(&only).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, only.join(&pwsh)).unwrap();
        #[cfg(windows)]
        if let Err(e) = std::os::windows::fs::symlink_file(&real, only.join(&pwsh)) {
            eprintln!("skipped the no-gh case: gh shares a folder with pwsh here and no link to {} could be made: {e}", real.display());
            return;
        }
        dirs.insert(0, only);
    }
    let path = std::env::join_paths(dirs).unwrap().to_string_lossy().into_owned();
    let run = run_step(&work, DOWNLOAD, &repo, &[("MT_VERSION", "v0.7.0"), ("PATH", &path)]);
    assert_eq!(run.code, 2, "{}", run.out);
    assert!(run.out.contains("the GitHub CLI (gh) is not on this runner's PATH"), "{}", run.out);
}

/// The `archive` input skips the provenance check, so only a checkout of
/// the action in the workspace (`uses: ./...`) may use it.
#[test]
fn archive_input_only_for_an_action_in_the_workspace() {
    if !available() {
        return;
    }
    let work = Work::new();
    let repo = work.path("repo");
    init(&repo);
    commit(&repo, "a");
    let zip = local_archive(&work, true);
    let zip = zip.display().to_string();
    let here = env!("CARGO_MANIFEST_DIR");
    let parent = Path::new(here).parent().unwrap().display().to_string();
    // A sibling whose name the workspace's name begins: `.../mt-f3` is not under `.../mt-f`.
    let prefix = &here[..here.len() - 1];
    let outside = work.path("workspace").display().to_string();
    for (workspace, ok) in [(here, true), (parent.as_str(), true), (prefix, false), (outside.as_str(), false), ("", false)] {
        let run = run_step(&work, DOWNLOAD, &repo, &[("MT_ARCHIVE", &zip), ("GITHUB_WORKSPACE", workspace)]);
        if ok {
            assert_eq!(run.code, 0, "{workspace}: {}", run.out);
        } else {
            assert_eq!(run.code, 2, "{workspace}: {}", run.out);
            assert!(run.out.contains("outside the workspace"), "{workspace}: {}", run.out);
        }
    }
}

/// Runs `scripts/retain.ps1 -DryRun` over `json` and gives the exit code and the
/// tags it would delete (stdout, one per line).
fn retain(json: &str, extra: &[&str]) -> (i32, Vec<String>, String) {
    let work = Work::new();
    let file = work.path("releases.json");
    fs::write(&file, json).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join("retain.ps1");
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(&script)
        .arg("-ReleasesJson")
        .arg(&file)
        .arg("-DryRun")
        .args(extra)
        .output()
        .expect("pwsh");
    let lines = String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    (out.status.code().unwrap_or(-1), lines, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// `[(tag, isPrerelease, isDraft)]` as the JSON `gh release list` prints.
fn releases(items: &[(&str, bool, bool)]) -> String {
    let rows: Vec<String> = items.iter().map(|(t, p, d)| format!(r#"{{"tagName":"{t}","isPrerelease":{p},"isDraft":{d}}}"#)).collect();
    format!("[{}]", rows.join(","))
}

fn stable(tags: &[&'static str]) -> Vec<(&'static str, bool, bool)> {
    tags.iter().map(|t| (*t, false, false)).collect()
}

#[test]
fn retain_orders_versions_by_number_not_text() {
    if !available() {
        return;
    }
    let json = releases(&stable(&["v0.9.0", "v0.10.0", "v0.2.0", "v0.3.0", "v0.4.0", "v0.5.0"]));
    let (code, tags, err) = retain(&json, &["-Keep", "5"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(tags, ["v0.2.0"], "v0.10.0 is newer than v0.9.0");
}

#[test]
fn retain_with_exactly_keep_stable_releases_deletes_nothing() {
    if !available() {
        return;
    }
    let json = releases(&stable(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.0"]));
    let (code, tags, err) = retain(&json, &[]);
    assert_eq!(code, 0, "{err}");
    assert!(tags.is_empty(), "{tags:?}");
}

#[test]
fn retain_with_fewer_than_keep_stable_releases_keeps_prereleases_too() {
    if !available() {
        return;
    }
    let mut items = stable(&["v1.0.0", "v1.1.0"]);
    items.push(("v0.5.0-rc.1", true, false));
    let (code, tags, err) = retain(&releases(&items), &[]);
    assert_eq!(code, 0, "{err}");
    assert!(tags.is_empty(), "{tags:?}");
}

#[test]
fn retain_with_eight_stable_releases_deletes_the_three_oldest() {
    if !available() {
        return;
    }
    let json = releases(&stable(&["v1.5.0", "v1.0.0", "v1.7.0", "v1.2.0", "v1.1.0", "v1.6.0", "v1.4.0", "v1.3.0"]));
    let (code, mut tags, err) = retain(&json, &[]);
    assert_eq!(code, 0, "{err}");
    tags.sort();
    assert_eq!(tags, ["v1.0.0", "v1.1.0", "v1.2.0"]);
}

#[test]
fn retain_deletes_an_old_prerelease_and_keeps_a_newer_one() {
    if !available() {
        return;
    }
    let mut items = stable(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.0"]);
    items.push(("v1.3.0-rc.1", true, false));
    items.push(("v1.4.0-rc.2", true, false));
    items.push(("v1.5.0-rc.1", true, false));
    items.push(("v2.0.0-beta.1", true, false));
    let (code, mut tags, err) = retain(&releases(&items), &[]);
    assert_eq!(code, 0, "{err}");
    tags.sort();
    assert_eq!(tags, ["v1.3.0-rc.1", "v1.4.0-rc.2"]);
}

#[test]
fn retain_never_touches_drafts_or_other_tags() {
    if !available() {
        return;
    }
    let mut items = stable(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.0", "v1.5.0"]);
    items.push(("v0.1.0", false, true));
    items.push(("v0.1.0-rc.1", true, true));
    items.push(("nightly", false, false));
    items.push(("v1.0", false, false));
    items.push(("release-1.0.0", true, false));
    let (code, tags, err) = retain(&releases(&items), &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(tags, ["v1.0.0"]);
}

#[test]
fn retain_refuses_malformed_json_and_a_bad_keep() {
    if !available() {
        return;
    }
    for json in ["not json", "{\"tagName\":\"v1.0.0\"}", "[{\"tagName\":\"v1.0.0\"}]", ""] {
        let (code, tags, _) = retain(json, &[]);
        assert_eq!(code, 2, "{json:?}");
        assert!(tags.is_empty(), "{tags:?}");
    }
    for keep in ["0", "-3"] {
        let (code, tags, _) = retain(&releases(&stable(&["v1.0.0"])), &["-Keep", keep]);
        assert_eq!(code, 2, "Keep {keep}");
        assert!(tags.is_empty(), "{tags:?}");
    }
}

/// A stand-in `gh` first on PATH: it appends its arguments to the file named by
/// `MT_GH_LOG` and fails with exit 3 when its third argument is `MT_GH_FAIL`
/// (`gh release delete <tag> ...`).
fn fake_gh(work: &Work) -> PathBuf {
    let dir = work.path("fake-gh");
    fs::create_dir_all(&dir).unwrap();
    if cfg!(windows) {
        fs::write(dir.join("gh.cmd"), "@echo %*>>\"%MT_GH_LOG%\"\r\n@if \"%~3\"==\"%MT_GH_FAIL%\" exit /b 3\r\n@exit /b 0\r\n").unwrap();
    } else {
        let path = dir.join("gh");
        fs::write(&path, "#!/bin/sh\necho \"$*\" >> \"$MT_GH_LOG\"\n[ -n \"$MT_GH_FAIL\" ] && [ \"$3\" = \"$MT_GH_FAIL\" ] && exit 3\nexit 0\n").unwrap();
        assert!(Command::new("chmod").arg("0755").arg(&path).status().expect("chmod").success());
    }
    dir
}

/// Runs `scripts/retain.ps1` without `-DryRun` against the fake `gh`: the exit
/// code, the tags it wrote, its stderr and each `gh` call.
fn retain_live(json: &str, extra: &[&str], fail_tag: &str) -> (i32, Vec<String>, String, Vec<String>) {
    let work = Work::new();
    let file = work.path("releases.json");
    fs::write(&file, json).unwrap();
    let log = work.path("gh-calls.txt");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join("retain.ps1");
    let out = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(&script)
        .arg("-ReleasesJson")
        .arg(&file)
        .args(extra)
        .env("PATH", prepend_path(&fake_gh(&work)))
        .env("MT_GH_LOG", &log)
        .env("MT_GH_FAIL", fail_tag)
        .output()
        .expect("pwsh");
    let lines = |text: &str| -> Vec<String> { text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect() };
    let calls = fs::read_to_string(&log).map_or_default(|t| lines(&t));
    (out.status.code().unwrap_or(-1), lines(&String::from_utf8_lossy(&out.stdout)), String::from_utf8_lossy(&out.stderr).into_owned(), calls)
}

fn eight_stable() -> String {
    releases(&stable(&["v1.5.0", "v1.0.0", "v1.7.0", "v1.2.0", "v1.1.0", "v1.6.0", "v1.4.0", "v1.3.0"]))
}

#[test]
fn retain_deletes_each_tag_with_gh_release_delete() {
    if !available() {
        return;
    }
    let (code, _, err, mut calls) = retain_live(&eight_stable(), &[], "");
    assert_eq!(code, 0, "{err}");
    calls.sort();
    assert_eq!(calls, ["release delete v1.0.0 --cleanup-tag --yes", "release delete v1.1.0 --cleanup-tag --yes", "release delete v1.2.0 --cleanup-tag --yes"]);
}

#[test]
fn retain_stops_at_the_first_failed_delete() {
    if !available() {
        return;
    }
    // The newest of the doomed go first: v1.2.0, v1.1.0, v1.0.0. gh fails on v1.1.0.
    let (code, tags, _, calls) = retain_live(&eight_stable(), &[], "v1.1.0");
    assert_ne!(code, 0);
    assert_eq!(tags, ["v1.2.0", "v1.1.0"]);
    assert_eq!(calls, ["release delete v1.2.0 --cleanup-tag --yes", "release delete v1.1.0 --cleanup-tag --yes"]);
}

#[test]
fn retain_never_deletes_the_current_tag() {
    if !available() {
        return;
    }
    let (code, tags, err, calls) = retain_live(&eight_stable(), &["-Current", "v1.1.0"], "");
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("v1.1.0 is the release being made"), "{err}");
    assert_eq!(tags, ["v1.2.0", "v1.0.0"]);
    assert!(!calls.iter().any(|c| c.contains("v1.1.0")), "{calls:?}");
    assert_eq!(calls.len(), 2, "{calls:?}");
    // The dry run agrees.
    let (code, tags, _) = retain(&eight_stable(), &["-Current", "v1.1.0"]);
    assert_eq!(code, 0);
    assert_eq!(tags, ["v1.2.0", "v1.0.0"]);
}

#[test]
fn retain_orders_prereleases_as_semantic_versions() {
    if !available() {
        return;
    }
    let mut items = stable(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.10.0"]);
    for tag in ["v1.10.0-rc.10", "v1.10.0-rc.2", "v1.10.0-alpha", "v1.10.1-rc.2", "v1.10.1-rc.10", "v1.9.9-rc.1"] {
        items.push((tag, true, false));
    }
    let (code, mut tags, err) = retain(&releases(&items), &[]);
    assert_eq!(code, 0, "{err}");
    tags.sort();
    // Below v1.10.0, the newest stable: its own pre-releases and those of older versions.
    // The pre-releases of v1.10.1 are newer and stay.
    assert_eq!(tags, ["v1.10.0-alpha", "v1.10.0-rc.10", "v1.10.0-rc.2", "v1.9.9-rc.1"]);
}

#[test]
fn retain_leaves_tags_that_are_not_plain_ascii_versions_alone() {
    if !available() {
        return;
    }
    let mut items = stable(&["v1.0.0", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.0", "v1.5.0"]);
    for tag in ["V0.0.1", "V1.2.3", "v01.2.3", "v0.0.2+build", "v\u{ff11}.0.0", "v1.0.0-"] {
        items.push((tag, false, false));
    }
    items.push(("V0.0.3-rc.1", true, false));
    let (code, tags, err) = retain(&releases(&items), &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(tags, ["v1.0.0"]);
}

/// The LLVM shell installer checks real archive bytes, retains resource
/// headers, and uses PATH on Darwin without inventing a release asset.
#[test]
fn install_tools_sh_llvm_keeps_resources_and_rejects_a_bad_hash() {
    let bash = if cfg!(windows) {
        let p = PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:/Program Files".into())).join("Git/bin/bash.exe");
        if !p.is_file() {
            eprintln!("skipped: Git bash is needed for the LLVM fixture");
            return;
        }
        p
    } else {
        PathBuf::from("bash")
    };
    let work = Work::new();
    let home = tool_home(&work, None);
    let script = r#"
set -euo pipefail
cd "$MT_TEST_HOME"
mkdir -p fixtures/LLVM/bin fixtures/LLVM/lib/clang/23/include
printf '#!/usr/bin/env bash\necho "LLVM version 23.1.7"\n' > fixtures/LLVM/bin/clang-tidy
chmod 0755 fixtures/LLVM/bin/clang-tidy
echo header > fixtures/LLVM/lib/clang/23/include/stddef.h
asset=LLVM-23.1.7-Linux-X64.tar.xz
tar -cJf "fixtures/$asset" -C fixtures LLVM
hash=$(sha256sum "fixtures/$asset" | cut -d ' ' -f 1)
sed "s/^\(\"$asset\" = \)\"[a-f0-9]*\"/\1\"$hash\"/" tools.toml > fixture.toml
mv fixture.toml tools.toml
uname() { if [ "$1" = -s ]; then echo "$MT_TEST_OS"; else echo x86_64; fi; }
curl() {
  local dest='' url=''
  while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ]; then dest="$2"; shift 2; else url="$1"; shift; fi
  done
  cp "$MT_TEST_HOME/fixtures/$(basename "$url")" "$dest"
}
export -f uname curl
export MT_TEST_OS=Linux MODERN_TARA_BIN="$MT_TEST_HOME/bin"
bash scripts/install-tools.sh --only clang-tidy
test -f "$MODERN_TARA_BIN/llvm-23.1.7/lib/clang/23/include/stddef.h"
"$MODERN_TARA_BIN/clang-tidy" --version | grep -q '23.1.7'
bash scripts/install-tools.sh --only clang-tidy | grep -q 'already installed'
printf corrupt >> "fixtures/$asset"
export MODERN_TARA_BIN="$MT_TEST_HOME/bad-bin"
if bash scripts/install-tools.sh --only clang-tidy > refused.txt 2>&1; then exit 1; fi
grep -q 'SHA-256 is .*tools.toml expects' refused.txt
test ! -e "$MODERN_TARA_BIN/llvm-23.1.7"
export MT_TEST_OS=Darwin
bash scripts/install-tools.sh --only clang-tidy | grep -Eq 'PATH-only|using PATH'
"#;
    let out = Command::new(bash).args(["-c", script]).env("MT_TEST_HOME", home.to_string_lossy().replace('\\', "/")).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}
