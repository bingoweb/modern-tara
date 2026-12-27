//! `modern-tara hook` end to end: Claude Code's `PostToolUse` JSON on stdin,
//! repositories built at test time. Every run must exit 0 with nothing on
//! stderr; stdout is empty or one JSON object. Each run logs to its own file
//! (`MODERN_TARA_HOOK_LOG`), which tells a quiet skip (no line) from a
//! failure (a line). A test whose stack tool is missing returns early with a
//! note, except in CI (env `CI` set), where the tools are installed and a skip
//! fails.

use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// A scratch folder holding `repo/`, the run's log and its cache; removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("mt-hook-{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        Scratch(dir)
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.repo().join(rel)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.0.join("hook.log")).unwrap_or_default()
    }

    /// `modern-tara hook <args>` with `input` on stdin and this checkout as the home.
    fn run(&self, args: &[&str], input: &[u8], envs: &[(&str, &OsStr)]) -> Run {
        let mut cmd = self.command(args, envs);
        let mut child = cmd.spawn().expect("modern-tara");
        // A run that stops reading early closes the pipe: not this test's failure.
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        Run { code: out.status.code(), stdout: String::from_utf8(out.stdout).unwrap(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }
    }

    fn command(&self, args: &[&str], envs: &[(&str, &OsStr)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_modern-tara"));
        cmd.arg("hook")
            .args(args)
            .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
            .env("MODERN_TARA_CACHE", self.0.join("cache"))
            .env("MODERN_TARA_HOOK_LOG", self.0.join("hook.log"))
            .env("MODERN_TARA_HOOK_TIMEOUT", "600")
            // A loaded machine must not add a "slow" line to a log a test
            // expects empty; the test of that line sets its own threshold.
            .env("MODERN_TARA_HOOK_SLOW", "3600")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    }

    /// The hook for `tool` on `rel` in the repository, named by its absolute path.
    fn edit(&self, tool: &str, rel: &str) -> Run {
        self.run(&[], &payload(tool, &self.file(rel).to_string_lossy(), &self.repo()), &[])
    }
}

/// What Claude Code sends after an edit tool ran.
fn payload(tool: &str, file_path: &str, cwd: &Path) -> Vec<u8> {
    json!({
        "session_id": "test",
        "transcript_path": "",
        "cwd": cwd.to_string_lossy(),
        "permission_mode": "default",
        "hook_event_name": "PostToolUse",
        "tool_name": tool,
        "tool_input": {"file_path": file_path, "old_string": "a", "new_string": "b"},
        "tool_response": {"filePath": file_path, "success": true},
    })
    .to_string()
    .into_bytes()
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// Exit 0, nothing on stderr: how every hook run ends.
    fn assert_clean(&self) {
        assert_eq!(self.code, Some(0), "stdout: {}\nstderr: {}", self.stdout, self.stderr);
        assert_eq!(self.stderr, "", "stdout: {}", self.stdout);
    }

    /// A clean run that printed nothing.
    fn assert_silent(&self) {
        self.assert_clean();
        assert_eq!(self.stdout, "");
    }

    /// The `additionalContext` of the one JSON object a clean run printed.
    fn context(&self) -> String {
        self.assert_clean();
        assert!(self.stdout.ends_with('\n') && self.stdout.lines().count() == 1, "one line: {:?}", self.stdout);
        let v: Value = serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.stdout));
        let output = v.as_object().unwrap();
        assert_eq!(output.keys().collect::<Vec<_>>(), ["hookSpecificOutput"], "{v}");
        let specific = output["hookSpecificOutput"].as_object().unwrap();
        assert_eq!(specific.keys().collect::<Vec<_>>(), ["hookEventName", "additionalContext"], "{v}");
        assert_eq!(specific["hookEventName"], "PostToolUse");
        specific["additionalContext"].as_str().unwrap().to_string()
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", dir.join(".no-hooks").display()))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
}

/// `files` as the first commit of a new repository in `dir`.
fn committed(dir: &Path, files: &[(&str, &str)]) {
    write(dir, files);
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", "one"]);
}

/// Whether this run is CI (`CI` set, not `false`/`0`), where every stack tool is installed.
fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
}

/// Ends a test whose tool is missing with a note; in CI that fails it.
fn not_here(what: &str) {
    assert!(!in_ci(), "{what} in CI, where it is installed: the test would check nothing");
    eprintln!("{what}: test skipped");
}

/// `name` on PATH, else where the install scripts or cargo put it.
fn installed(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let home = std::env::home_dir().unwrap_or_default();
    let path: Vec<PathBuf> = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect());
    path.into_iter().chain([home.join(".local").join("bin"), home.join(".cargo").join("bin")]).map(|d| d.join(&file)).find(|p| p.is_file())
}

fn have_python() -> bool {
    let missing: Vec<&str> = ["ruff", "ast-grep"].into_iter().filter(|t| installed(t).is_none()).collect();
    if !missing.is_empty() {
        not_here(&format!("{} not found", missing.join(", ")));
    }
    missing.is_empty()
}

/// `str("x")` is UP018, a high-confidence modern finding on any Python (its fix is safe).
const OLD_PY: &str = "import os\n\nprint(\"a\")\nprint(str(\"x\"))\n";

fn have_ast_grep() -> bool {
    if installed("ast-grep").is_some() {
        return true;
    }
    not_here("ast-grep not found");
    false
}

#[test]
fn rust_catalogue_uses_changed_lines_and_workspace_pins_without_building() {
    if !have_ast_grep() {
        return;
    }
    let s = Scratch::new("rust-catalogue");
    let old = "use std::time::Duration;\nfn old() { Duration::from_secs(2 * 60); }\n";
    committed(
        &s.repo(),
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"pkg\"]\n[workspace.package]\nrust-version = \"1.91\"\nedition = \"2024\"\n"),
            ("pkg/Cargo.toml", "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nrust-version.workspace = true\nedition.workspace = true\n"),
            ("pkg/src/lib.rs", old),
        ],
    );
    write(&s.repo(), &[("pkg/src/lib.rs", &format!("{old}fn new() {{ Duration::from_secs(3 * 60); }}\n"))]);
    let text = s.edit("Edit", "pkg/src/lib.rs").context();
    assert!(text.contains("\npkg/src/lib.rs:3 rust-duration-from-mins-hours:"), "{text}");
    assert!(!text.contains("\npkg/src/lib.rs:2"), "{text}");
    for pin in ["1.80", "unknown"] {
        write(&s.repo(), &[("Cargo.toml", &format!("[workspace]\n[workspace.package]\nrust-version = \"{pin}\"\n"))]);
        s.edit("Edit", "pkg/src/lib.rs").assert_silent();
    }
    assert_eq!(s.log(), "");
}

#[test]
fn go_catalogue_uses_nearest_go_line_and_waivers() {
    if !have_ast_grep() {
        return;
    }
    let s = Scratch::new("go-catalogue");
    let old = "package p\nimport \"sort\"\nfunc old() { sort.Ints(nil) }\n";
    committed(&s.repo(), &[("go.mod", "module p\ngo 1.27\n"), ("pkg/go.mod", "module p/pkg\ngo 1.21\n"), ("pkg/a.go", old)]);
    write(&s.repo(), &[("pkg/a.go", &format!("{old}func added() {{ sort.Ints(nil) }}\n"))]);
    let text = s.edit("MultiEdit", "pkg/a.go").context();
    assert!(text.contains("\npkg/a.go:4 go-sort-basic-slices-sort:"), "{text}");
    assert!(!text.contains("\npkg/a.go:3"), "{text}");
    write(&s.repo(), &[("pkg/go.mod", "module p/pkg\ngo 1.20\n")]);
    s.edit("Edit", "pkg/a.go").assert_silent();
    fs::remove_file(s.file("pkg/go.mod")).unwrap();
    write(&s.repo(), &[("modern-tara.toml", "[[waiver]]\nrule = \"go-sort-basic-slices-sort\"\npaths = [\"pkg/*.go\"]\nreason = \"test\"\n")]);
    s.edit("Edit", "pkg/a.go").assert_silent();
    fs::remove_file(s.file("modern-tara.toml")).unwrap();
    fs::remove_file(s.file("go.mod")).unwrap();
    s.edit("Edit", "pkg/a.go").assert_silent();
    assert_eq!(s.log(), "");
}

#[test]
fn catalogue_stacks_share_the_hook_budget_and_cooldown() {
    for (stack, rel) in [("rust", "a.rs"), ("go", "a.go"), ("csharp", "A.cs")] {
        let s = Scratch::new(&format!("cooldown-{stack}"));
        committed(&s.repo(), &[(rel, "old\n")]);
        write(&s.repo(), &[(".gitattributes", "* filter=slow\n"), (rel, "changed\n")]);
        git(&s.repo(), &["config", "filter.slow.clean", "sleep 6; cat"]);
        s.run(&[], &payload("Edit", &s.file(rel).to_string_lossy(), &s.repo()), &[("MODERN_TARA_HOOK_TIMEOUT", OsStr::new("1"))]).assert_silent();
        assert!(s.log().contains(&format!("; {stack} left out in this repository for 10 minutes")), "{}", s.log());
        fs::remove_file(s.file(".gitattributes")).unwrap();
        git(&s.repo(), &["config", "--unset", "filter.slow.clean"]);
        for _ in 0..2 {
            s.edit("Edit", rel).assert_silent();
        }
        let log = s.log();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(log.contains(&format!("{stack} left out until ")), "{log}");
    }
}

#[test]
fn catalogue_stacks_log_a_missing_ast_grep_without_output() {
    let s = Scratch::new("catalogue-no-tool");
    committed(&s.repo(), &[("a.rs", "fn f() {}\n"), ("a.go", "package p\n"), ("A.cs", "class A {}\n")]);
    write(&s.repo(), &[("a.rs", "fn changed() {}\n"), ("a.go", "package changed\n"), ("A.cs", "class Changed {}\n")]);
    let path = std::env::join_paths(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|d| !["ast-grep", "ast-grep.exe", "ast-grep.cmd", "ast-grep.bat"].iter().any(|name| d.join(name).is_file())),
    )
    .unwrap();
    let isolated = s.0.join("isolated");
    fs::create_dir_all(&isolated).unwrap();
    let envs = [("PATH", path.as_os_str()), ("HOME", isolated.as_os_str()), ("USERPROFILE", isolated.as_os_str()), ("CARGO_HOME", isolated.as_os_str())];
    for (stack, rel) in [("rust", "a.rs"), ("go", "a.go"), ("csharp", "A.cs")] {
        s.run(&[], &payload("Edit", &s.file(rel).to_string_lossy(), &s.repo()), &envs).assert_silent();
        assert!(s.log().contains(&format!("{stack} skipped: ast-grep not found")), "{}", s.log());
    }
    assert_eq!(s.log().lines().count(), 3);
}

#[test]
fn csharp_catalogue_keeps_low_findings_quiet_and_rechecks_native_fixes_without_compilers() {
    if !have_ast_grep() {
        return;
    }
    let s = Scratch::new("csharp-catalogue");
    committed(
        &s.repo(),
        &[
            ("App.csproj", "<Project><PropertyGroup><TargetFramework>net10.0</TargetFramework><LangVersion>14</LangVersion></PropertyGroup></Project>"),
            ("A.cs", "class A {}\n"),
        ],
    );
    write(&s.repo(), &[("A.cs", "class A { object F() => new Random(); }\n")]);
    s.edit("Write", "A.cs").assert_silent();
    assert_eq!(s.log(), "", "the real catalogue has only low-confidence C# rules");

    // A catalogue fixture exercises high confidence and fix: support without
    // changing the real C# rules' confidence. Other language catalogues and
    // sgconfig.yml are deliberately absent.
    let home = s.0.join("home");
    write(
        &home,
        &[(
            "rules/csharp.yml",
            "id: test-csharp-fix\nlanguage: csharp\nseverity: info\nmessage: Use 2\nmetadata:\n  gate: TargetFramework\n  min: net8.0\n  confidence: high\nrule:\n  pattern: '1'\nfix: '2'\n",
        )],
    );

    // Build an executable trap with cargo so Windows .exe lookup cannot
    // bypass a .cmd shim. Any compiler invocation, even --version, leaves a mark.
    let trap = s.0.join("trap");
    write(
        &trap,
        &[
            ("Cargo.toml", "[package]\nname = \"compiler-trap\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n"),
            ("src/main.rs", "fn main() { std::fs::write(std::env::var_os(\"MT_COMPILER_MARK\").unwrap(), b\"called\").unwrap(); std::process::exit(99); }"),
        ],
    );
    let out = Command::new("cargo")
        .args(["build", "--offline", "--manifest-path"])
        .arg(trap.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(trap.join("target"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let bin = s.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["cargo", "rustc", "go", "dotnet"] {
        fs::copy(
            trap.join("target/debug").join(format!("compiler-trap{}", std::env::consts::EXE_SUFFIX)),
            bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
    }
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
    let mark = s.0.join("compiler-called");
    let envs = [("PATH", path.as_os_str()), ("MT_COMPILER_MARK", mark.as_os_str()), ("MODERN_TARA_HOME", home.as_os_str())];
    write(
        &s.repo(),
        &[
            ("A.cs", "class A { int F() => 1; }\n"),
            ("Cargo.toml", "[package]\nname = \"a\"\nrust-version = \"1.91\"\n"),
            ("a.rs", "fn f() { std::time::Duration::from_secs(2 * 60); }\n"),
            ("go.mod", "module p\ngo 1.21\n"),
            ("a.go", "package p\nimport \"sort\"\nfunc f() { sort.Ints(nil) }\n"),
        ],
    );
    for language in ["rust", "go"] {
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("rules/{language}.yml")), home.join(format!("rules/{language}.yml"))).unwrap();
    }
    for rel in ["A.cs", "a.rs", "a.go"] {
        let text = s.run(&[], &payload("Edit", &s.file(rel).to_string_lossy(), &s.repo()), &envs).context();
        if rel == "A.cs" {
            assert!(text.contains("Suggested patch") && text.contains("+class A { int F() => 2; }"), "{text}");
        }
    }
    assert!(!mark.exists(), "a compiler ran");
    assert_eq!(s.log(), "");
    assert_eq!(fs::read_to_string(s.file("A.cs")).unwrap(), "class A { int F() => 1; }\n");
    for framework in ["net7.0", "$(Unknown)", "net10.0;$(Unknown)", "net7.0;net10.0"] {
        write(&s.repo(), &[("App.csproj", &format!("<Project><PropertyGroup><TargetFrameworks>{framework}</TargetFrameworks></PropertyGroup></Project>"))]);
        s.run(&[], &payload("Edit", &s.file("A.cs").to_string_lossy(), &s.repo()), &envs).assert_silent();
    }
    assert!(!mark.exists(), "a compiler ran while resolving pins");
}

#[test]
fn other_tools_notebooks_and_stray_arguments_say_nothing() {
    let s = Scratch::new("other-tools");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[("app.py", &format!("{OLD_PY}print(str(\"q\"))\n"))]);
    let file = s.file("app.py").to_string_lossy().into_owned();
    for tool in ["Bash", "Read", "Grep", "NotebookEdit", "TodoWrite"] {
        s.run(&[], &payload(tool, &file, &s.repo()), &[]).assert_silent();
    }
    let notebook = json!({"hook_event_name": "PostToolUse", "tool_name": "Edit", "tool_input": {"notebook_path": file, "file_path": file}});
    s.run(&[], notebook.to_string().as_bytes(), &[]).assert_silent();
    assert_eq!(s.log(), "", "no tool to scan is no failure");
    s.run(&["--gate", "x"], &payload("Bash", &file, &s.repo()), &[]).assert_silent();
    assert!(s.log().contains("arguments after `hook` are ignored: --gate x"), "{}", s.log());
}

#[test]
fn malformed_input_says_nothing_and_is_logged() {
    let s = Scratch::new("malformed");
    let inputs: [&[u8]; 7] =
        [b"", b"not json", b"[1, 2]", b"{\"tool_name\": \"Edit\"", b"\xff\xfe{}", b"null", b"{\"tool_name\": \"Write\", \"tool_input\": {}}"];
    for input in inputs {
        s.run(&[], input, &[]).assert_silent();
    }
    let pre = json!({"hook_event_name": "PreToolUse", "tool_name": "Edit", "tool_input": {"file_path": "x.py"}});
    s.run(&[], pre.to_string().as_bytes(), &[]).assert_silent();
    let log = s.log();
    assert_eq!(log.lines().count(), inputs.len() + 1, "one line per failure: {log}");
    assert_eq!(log.matches(": stdin is not the hook's JSON: ").count(), 4, "{log}");
    assert_eq!(log.matches(": stdin is not a JSON object").count(), 2, "{log}");
    assert!(log.contains("Write without tool_input.file_path") && log.contains("called for PreToolUse"), "{log}");
    assert!(log.lines().all(|l| l.contains(&format!(" modern-tara {} hook (pid ", env!("CARGO_PKG_VERSION")))), "{log}");
}

/// Outside git there is nothing to compare with: no scan, no output, no failure.
#[test]
fn a_file_outside_git_says_nothing() {
    let s = Scratch::new("outside");
    write(&s.repo(), &[("app.py", OLD_PY)]);
    // The scratch folder may sit inside some repository: git must not look above it.
    let run = s.run(&[], &payload("Write", &s.file("app.py").to_string_lossy(), &s.repo()), &[("GIT_CEILING_DIRECTORIES", s.0.as_os_str())]);
    run.assert_silent();
    assert_eq!(s.log(), "", "a scan would have printed the finding or logged its stack");
}

/// Ignored files, and untracked files in a dependency folder or in build
/// output (`target` next to a `Cargo.toml`, `bin` and `obj` next to a .NET
/// project), are left alone (no scan: nothing logged), as `scan` leaves
/// them. Tracked files there are sources and are scanned, as `scan --gate`
/// scans them; an untracked file anywhere else is scanned whole.
#[test]
fn ignored_files_and_untracked_dependency_or_build_output_say_nothing() {
    let s = Scratch::new("ignored");
    let base = [
        (".gitignore", "gen/\n*.gen.py\n"),
        ("Cargo.toml", "[package]\nname = \"a\"\n"),
        ("App.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\" />\n"),
        ("target/kept.py", "print(1)\n"),
        ("bin/kept.py", "print(1)\n"),
        ("obj/kept.py", "print(1)\n"),
    ];
    committed(&s.repo(), &base);
    let skipped = ["gen/a.py", "b.gen.py", "node_modules/pkg/c.py", "target/e.py", "bin/f.py", "obj/g.py", ".venv/h.py", "web/node_modules/x/i.js"];
    for rel in skipped {
        write(&s.repo(), &[(rel, OLD_PY)]);
        s.edit("Write", rel).assert_silent();
    }
    assert_eq!(s.log(), "", "{}", s.log());
    if !have_python() {
        return;
    }
    for rel in ["target/kept.py", "bin/kept.py", "obj/kept.py", "src/new.py", "src/bin/new.py"] {
        write(&s.repo(), &[(rel, OLD_PY)]);
        let text = s.edit("Write", rel).context();
        assert!(text.contains(&format!("\n{rel}:4 UP018: ")), "{rel}: {text}");
    }
    assert_eq!(s.log(), "", "{}", s.log());
}

/// A panic, on the scan's thread or on the main one, ends as a log line:
/// nothing on stderr, nothing printed, exit 0. Debug builds have the switch
/// (`MODERN_TARA_HOOK_PANIC`) that makes one.
#[test]
fn a_panic_is_logged_and_nothing_else() {
    if !cfg!(debug_assertions) {
        not_here("a release build has no panic switch");
        return;
    }
    let s = Scratch::new("panic");
    for thread in ["main", "worker"] {
        s.run(&[], &payload("Edit", "x.py", &s.repo()), &[("MODERN_TARA_HOOK_PANIC", OsStr::new(thread))]).assert_silent();
    }
    let log = s.log();
    assert_eq!(log.lines().count(), 2, "{log}");
    for thread in ["main", "worker"] {
        assert!(log.lines().any(|l| l.contains(": panic: ") && l.contains(&format!("MODERN_TARA_HOOK_PANIC={thread}"))), "{thread}: {log}");
    }
}

/// `link` as a link to the folder `target`: a junction on Windows (no
/// privilege needed), a symlink elsewhere. `false` when it cannot be made.
fn link_folder(target: &Path, link: &Path) -> bool {
    if cfg!(windows) {
        Command::new("cmd").arg("/C").arg("mklink").arg("/J").arg(link).arg(target).output().is_ok_and(|o| o.status.success())
    } else {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, link).is_ok();
        #[cfg(not(unix))]
        false
    }
}

/// A link in the work tree that leads out of it takes the edit to another
/// tree's file: left alone, though that file is changed in its own
/// repository. The same file edited where it really is gets scanned.
#[test]
fn a_file_a_link_leads_out_of_the_work_tree_says_nothing() {
    let s = Scratch::new("link");
    committed(&s.repo(), &[("keep.py", "print(1)\n")]);
    let other = s.0.join("other");
    fs::create_dir_all(&other).unwrap();
    committed(&other, &[("lib/app.py", "print(1)\n")]);
    write(&other, &[("lib/app.py", OLD_PY)]);
    if !link_folder(&other.join("lib"), &s.file("out")) {
        not_here("no folder link could be made");
        return;
    }
    assert!(s.file("out/app.py").is_file(), "the link leads to the file");
    s.edit("Edit", "out/app.py").assert_silent();
    assert_eq!(s.log(), "", "a scan would have printed the finding or logged its stack");
    if !have_python() {
        return;
    }
    let real = s.run(&[], &payload("Edit", &other.join("lib").join("app.py").to_string_lossy(), &other), &[]);
    assert!(real.context().contains("\nlib/app.py:4 UP018: "), "{}", real.stdout);
}

/// The path as written may differ from the file's in letter case. Where the
/// file system ignores case it is the same file, named as git names it;
/// elsewhere it is no file, and nothing is said.
#[test]
fn a_path_in_another_letter_case_is_the_file_where_case_is_ignored() {
    let s = Scratch::new("case");
    committed(&s.repo(), &[("src/app.py", "print(1)\n")]);
    write(&s.repo(), &[("src/app.py", OLD_PY)]);
    let shouted = s.0.join("REPO").join("SRC").join("APP.PY");
    if !shouted.exists() {
        s.run(&[], &payload("Edit", &shouted.to_string_lossy(), &s.repo()), &[]).assert_silent();
        assert_eq!(s.log(), "");
        return;
    }
    if !have_python() {
        return;
    }
    let run = s.run(&[], &payload("Edit", &shouted.to_string_lossy(), &s.repo()), &[]);
    assert!(run.context().contains("\nsrc/app.py:4 UP018: "), "{}", run.stdout);
    assert_eq!(s.log(), "");
}

/// `App.py` committed, renamed on disk to `app.py` (the letter case alone)
/// and edited: the edit is scanned. On Windows git still tracks it as
/// `App.py`, the name the finding gets; elsewhere `app.py` is a new file,
/// scanned whole.
#[test]
fn a_rename_that_changes_only_the_letter_case_is_scanned() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("case-rename");
    committed(&s.repo(), &[("App.py", "print(1)\n")]);
    fs::rename(s.file("App.py"), s.file("app.py")).unwrap();
    write(&s.repo(), &[("app.py", OLD_PY)]);
    let context = s.edit("Edit", "app.py").context();
    let name = if cfg!(windows) { "App.py" } else { "app.py" };
    assert!(context.contains(&format!(" in {name} on changed lines")) && context.contains(&format!("\n{name}:4 UP018: ")), "{context}");
    assert_eq!(s.log(), "");
}

/// PowerShell has no high-confidence `modern` finding to give; other extensions have no
/// stack. None of them is scanned: a scan would read the broken
/// `modern-tara.toml` and log it.
#[test]
fn powershell_and_other_files_say_nothing() {
    let s = Scratch::new("slow-stacks");
    let base = [
        ("modern-tara.toml", "[[waiver]]\nrule = \"R\"\nbogus = 1\n"),
        ("job.ps1", "Write-Output 'a'\n"),
        ("Tools.psm1", "function Get-A { 'a' }\n"),
        ("Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        ("src/main.rs", "fn main() {}\n"),
        ("go.mod", "module example.com/a\n\ngo 1.26\n"),
        ("main.go", "package main\n\nfunc main() {}\n"),
        ("App.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>\n"),
        ("Program.cs", "class P { static void Main() { } }\n"),
        ("main.cpp", "int *p = 0;\n"),
        ("notes.md", "# a\n"),
        ("page.html", "<p>a</p>\n"),
    ];
    committed(&s.repo(), &base);
    write(
        &s.repo(),
        &[
            ("src/main.rs", "fn main() {\n    let v: Option<u32> = None;\n    if v.map_or(false, |x| x > 1) {}\n}\n"),
            ("main.go", "package main\n\nimport \"io/ioutil\"\n\nfunc main() { _, _ = ioutil.ReadFile(\"x\") }\n"),
            ("Program.cs", "class P { static void Main() { object o = new object(); lock (o) { } } }\n"),
            ("notes.md", "# a\nb\n"),
            ("page.html", "<p>a</p>\n<p>b</p>\n"),
            ("job.ps1", "Write-Output 'a'\n$os = Get-WmiObject Win32_OperatingSystem\n"),
            ("Tools.psm1", "function Get-A { 'a' }\nfunction Get-B { Get-WmiObject Win32_BIOS }\n"),
        ],
    );
    for rel in ["job.ps1", "Tools.psm1", "main.cpp", "notes.md", "page.html"] {
        s.edit("Edit", rel).assert_silent();
    }
    assert_eq!(s.log(), "", "a scan would have logged the broken modern-tara.toml: {}", s.log());
}

/// A stack that ends in `error` prints nothing, even next to findings: ruff
/// reports UP018, then the python stack fails on a home without its
/// catalogue rules (`rules/python.yml`).
#[test]
fn a_stack_that_ends_in_error_says_nothing() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("stack-error");
    committed(&s.repo(), &[("app.py", "print(1)\n")]);
    write(&s.repo(), &[("app.py", OLD_PY)]);
    let empty_home = s.0.join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();
    let run = s.run(&[], &payload("Edit", &s.file("app.py").to_string_lossy(), &s.repo()), &[("MODERN_TARA_HOME", empty_home.as_os_str())]);
    run.assert_silent();
    let log = s.log();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("app.py: python failed: ") && log.contains("rules/python.yml is missing"), "{log}");
}

/// A component file belongs to two stacks; when one of them leaves it
/// unscanned (a `<style lang="stylus">` no installed parser reads), that is
/// logged and the other's findings are still printed.
#[test]
fn a_component_prints_one_stack_findings_when_the_other_leaves_it_unscanned() {
    let s = Scratch::new("vue");
    let package = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    let old = "<template><p>x</p></template>\n<script>\nexport default {};\n</script>\n<style lang=\"stylus\">\np\n  margin-left 1px\n</style>\n";
    committed(&s.repo(), &[("package.json", package), ("src/Old.vue", old)]);
    let new = old.replace("export default {};", "var n = 1;\nexport default { n };");
    write(&s.repo(), &[("src/Old.vue", &new)]);
    let run = s.edit("Edit", "src/Old.vue");
    let log = s.log();
    if log.contains(" skipped: ") {
        run.assert_silent();
        not_here(&format!("the npm set is not installed ({})", log.trim()));
        return;
    }
    assert!(run.context().contains("\nsrc/Old.vue:3 no-var: "), "{}", run.stdout);
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("css left src/Old.vue unscanned: ") && log.contains("stylus"), "{log}");
}

/// The edit's lines against HEAD: the twelve new `str()` calls (ten
/// listed, two counted), the low-confidence `asyncio.gather` counted, the
/// committed `str()` call on line 5 left out. The same with a relative
/// path and `MultiEdit`.
#[test]
fn a_planted_construct_on_a_changed_line_is_reported() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("planted");
    committed(&s.repo(), &[("src/app.py", OLD_PY)]);
    let mut text = String::from("import asyncio\nimport os\n\nprint(\"a\")\nprint(str(\"x\"))\n");
    for i in 0..12 {
        writeln!(text, "print(str(\"{i}\"))").unwrap();
    }
    text.push_str("async def m(a, b):\n    await asyncio.gather(a, b)\n");
    write(&s.repo(), &[("src/app.py", &text)]);
    let run = s.edit("Edit", "src/app.py");
    let context = run.context();
    let listed = context.split("\nSuggested patch").next().unwrap();
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines[0], "modern-tara: 12 high-confidence modern finding(s) in src/app.py on changed lines — apply the named construct now:", "{context}");
    for (i, line) in lines[1..=10].iter().enumerate() {
        assert!(line.starts_with(&format!("src/app.py:{} UP018: ", i + 6)) && line.contains("`str`"), "{context}");
    }
    assert_eq!(&lines[11..], ["… and 2 more", "Also on changed lines, not listed: 1 low-confidence finding(s)."], "{context}");
    assert_eq!(s.log(), "");

    let relative = s.run(&[], &payload("MultiEdit", "src/app.py", &s.repo()), &[]);
    assert_eq!(relative.stdout, run.stdout, "a path relative to the payload's cwd is the same file");
}

/// The same construct on a committed line is not this edit's.
#[test]
fn the_same_construct_on_an_unchanged_line_says_nothing() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("unchanged");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[("app.py", &OLD_PY.replace("print(\"a\")", "print(\"b\")"))]);
    s.edit("Edit", "app.py").assert_silent();
    assert_eq!(s.log(), "");
}

/// A file as HEAD has it starts no scan; a changed one does, and the scan's
/// failure (here the top level's broken `modern-tara.toml`) is a log line,
/// not output.
#[test]
fn an_unchanged_file_starts_no_scan_and_a_broken_waiver_file_is_logged() {
    let s = Scratch::new("broken-waivers");
    committed(&s.repo(), &[("modern-tara.toml", "[[waiver]]\nrule = \"UP018\"\nbogus = 1\n"), ("app.py", OLD_PY)]);
    s.edit("Edit", "app.py").assert_silent();
    assert_eq!(s.log(), "", "a scan would have read the broken file");
    write(&s.repo(), &[("app.py", &format!("{OLD_PY}print(str(\"q\"))\n"))]);
    s.edit("Edit", "app.py").assert_silent();
    let log = s.log();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("app.py: modern-tara.toml") && log.contains("unknown key `bogus`"), "{log}");
}

/// `modern-tara.toml` at the top level waives the rule for the path.
#[test]
fn waivers_are_honoured() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("waived");
    let waiver = "[[waiver]]\nrule = \"UP018\"\npaths = [\"src/*.py\"]\nreason = \"pathlib comes with the next series\"\n";
    committed(&s.repo(), &[("modern-tara.toml", waiver), ("src/app.py", "print(1)\n"), ("other/app.py", "print(1)\n")]);
    write(&s.repo(), &[("src/app.py", OLD_PY), ("other/app.py", OLD_PY)]);
    s.edit("Write", "src/app.py").assert_silent();
    assert!(s.edit("Write", "other/app.py").context().contains("\nother/app.py:4 UP018: "), "the waiver's paths only");
    assert_eq!(s.log(), "");
}

/// A JS construct on a changed line, through the npm set.
#[test]
fn a_js_construct_on_a_changed_line_is_reported() {
    let s = Scratch::new("js");
    let package = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    committed(&s.repo(), &[("package.json", package), ("src/index.js", "export const a = 1;\n")]);
    write(&s.repo(), &[("src/index.js", "export const a = 1;\nvar b = a;\nexport { b };\n")]);
    let run = s.edit("Edit", "src/index.js");
    if s.log().contains("js skipped: ") {
        run.assert_silent();
        not_here(&format!("js stack skipped ({})", s.log().trim()));
        return;
    }
    let context = run.context();
    assert!(context.starts_with("modern-tara: 1 high-confidence modern finding(s) in src/index.js on changed lines"), "{context}");
    assert!(context.contains("\nsrc/index.js:2 no-var: "), "{context}");
    assert_eq!(s.log(), "");
}

/// A `.mjs` file is an ES module whatever `package.json` says: one that does
/// not parse is logged with its own error, not the `CommonJS` parse's
/// "'import' and 'export' may appear only with 'sourceType: module'".
/// The same file fixed is scanned.
#[test]
fn a_mjs_file_that_does_not_parse_is_logged_with_its_module_error() {
    let s = Scratch::new("mjs");
    let package = "{\n  \"name\": \"tool\",\n  \"private\": true,\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    let old = "import fs from 'node:fs';\n\nexport const a = fs.existsSync('x');\n";
    committed(&s.repo(), &[("package.json", package), ("bin/run.mjs", old)]);
    write(&s.repo(), &[("bin/run.mjs", &format!("{old}export const b = (1;\n"))]);
    let run = s.edit("Edit", "bin/run.mjs");
    let log = s.log();
    if log.contains("js skipped: ") {
        run.assert_silent();
        not_here(&format!("js stack skipped ({})", log.trim()));
        return;
    }
    run.assert_silent();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("js left bin/run.mjs unscanned: not parsed: ") && !log.contains("sourceType"), "{log}");
    write(&s.repo(), &[("bin/run.mjs", &format!("{old}var b = a;\nexport {{ b }};\n"))]);
    assert!(s.edit("Edit", "bin/run.mjs").context().contains("\nbin/run.mjs:4 no-var: "));
    assert_eq!(s.log(), log, "nothing more logged");
}

/// The pin is the nearest one on the file's way up: `pkg/pyproject.toml`
/// says Python 3.9, so `Optional[int]` (`X | None` from 3.10) on a changed
/// line of `pkg/x.py` is `needs-newer`, where the top level's 3.13 would make
/// it `modern`.
#[test]
fn a_nested_pin_makes_a_finding_needs_newer() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("nested-pin");
    let old = "from typing import Optional\n\nprint(1)\n";
    committed(
        &s.repo(),
        &[
            ("pyproject.toml", "[project]\nname = \"top\"\nversion = \"1\"\nrequires-python = \">=3.13\"\n"),
            ("pkg/pyproject.toml", "[project]\nname = \"pkg\"\nversion = \"1\"\nrequires-python = \">=3.9\"\n"),
            ("pkg/x.py", old),
            ("y.py", old),
        ],
    );
    let new = format!("{old}print(str(\"x\"))\n\n\ndef f(a: Optional[int]) -> None:\n    print(a)\n");
    write(&s.repo(), &[("pkg/x.py", &new), ("y.py", &new)]);
    let nested = s.edit("Edit", "pkg/x.py").context();
    assert!(nested.starts_with("modern-tara: 1 high-confidence modern finding(s) in pkg/x.py"), "{nested}");
    assert!(
        nested.contains("\npkg/x.py:4 UP018: ")
            && nested.split("\nSuggested patch").next().unwrap().ends_with("Also on changed lines, not listed: 1 needs-newer finding(s)."),
        "{nested}"
    );
    let top = s.edit("Edit", "y.py").context();
    assert!(!top.contains("needs-newer"), "the top level's 3.13 has `X | None`: {top}");
    assert_eq!(s.log(), "");
}

/// The budget covers the whole run, reading stdin too: a payload that never
/// ends is given up on after `MODERN_TARA_HOOK_TIMEOUT`, silently, exit 0.
#[test]
fn the_budget_ends_a_run_that_waits_forever() {
    let s = Scratch::new("budget-stdin");
    let mut child = s.command(&[], &[]).env("MODERN_TARA_HOOK_TIMEOUT", "1").spawn().expect("modern-tara");
    // Held open: the hook never sees the end of its input.
    let stdin = child.stdin.take();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("the hook ran past its 1 s budget for a minute");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    Run { code: out.status.code(), stdout: String::from_utf8(out.stdout).unwrap(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }.assert_silent();
    // The input never ends, so only the budget can have ended the run.
    assert!(s.log().contains("stopped: the scan took longer than the 1s budget (MODERN_TARA_HOOK_TIMEOUT)"), "{}", s.log());
}

/// A run slower than `MODERN_TARA_HOOK_SLOW` (here 1 s) is logged with its
/// time and its phases' times; the file's clean filter makes git take 2 s,
/// whatever the machine's load.
#[test]
fn a_slow_run_is_logged_with_its_stacks() {
    let s = Scratch::new("slow");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[(".gitattributes", "*.py filter=slow\n"), ("app.py", &format!("{OLD_PY}print(1)\n"))]);
    git(&s.repo(), &["config", "filter.slow.clean", "sleep 2; cat"]);
    s.run(&[], &payload("Edit", &s.file("app.py").to_string_lossy(), &s.repo()), &[("MODERN_TARA_HOOK_SLOW", OsStr::new("1"))]).assert_clean();
    let log = s.log();
    let slow: Vec<&str> = log.lines().filter(|l| l.contains("app.py: slow: the run took ")).collect();
    assert_eq!(slow.len(), 1, "{log}");
    assert!(slow[0].contains("s (python ") && slow[0].contains("s, locate ") && slow[0].contains("s, other ") && slow[0].ends_with("s)"), "{log}");
}

/// A scan the budget cuts short prints nothing, exits 0 and takes its tools
/// with it. The scan's `git diff` runs the file's clean filter, which sleeps
/// 6 s and then leaves a mark; the budget is 1 s.
#[test]
fn the_budget_ends_a_slow_scan_and_its_tools() {
    let s = Scratch::new("budget-scan");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[(".gitattributes", "*.py filter=slow\n"), ("app.py", &format!("{OLD_PY}print(1)\n"))]);
    git(&s.repo(), &["config", "filter.slow.clean", "sleep 6 && echo ran > ../filter-ran; cat"]);
    let started = Instant::now();
    let run = s.run(&[], &payload("Edit", &s.file("app.py").to_string_lossy(), &s.repo()), &[("MODERN_TARA_HOOK_TIMEOUT", OsStr::new("1"))]);
    // No mark yet: the run ended before the filter could finish, at the budget.
    let ended_first = !s.0.join("filter-ran").exists();
    run.assert_silent();
    assert!(ended_first, "the run waited for the filter");
    let log = s.log();
    assert!(log.contains("app.py: stopped: the scan took longer than the 1s budget (MODERN_TARA_HOOK_TIMEOUT)"), "{log}");
    std::thread::sleep(Duration::from_secs(12).saturating_sub(started.elapsed()));
    assert!(!s.0.join("filter-ran").exists(), "the filter outlived the hook");
}

/// The suggested patch is checked with a second scan inside the same budget.
/// When that one runs out (or panics), the findings of the first are printed
/// all the same, without the patch, and the stack is not left out afterwards.
/// Debug builds only: the stall and the panic are the hook's own test switches.
#[test]
fn the_budget_or_a_panic_in_the_patch_keeps_the_findings() {
    if !have_python() || !cfg!(debug_assertions) {
        return;
    }
    let s = Scratch::new("budget-patch");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[("app.py", &format!("{OLD_PY}print(str(\"y\"))\n"))]);
    let event = payload("Edit", &s.file("app.py").to_string_lossy(), &s.repo());
    for (switch, value) in [("MODERN_TARA_HOOK_STALL", "patch"), ("MODERN_TARA_HOOK_PANIC", "patch")] {
        let run = s.run(&[], &event, &[("MODERN_TARA_HOOK_TIMEOUT", OsStr::new("12")), (switch, OsStr::new(value))]);
        assert_eq!(run.code, Some(0), "{switch}: {}", run.stderr);
        let text = run.context();
        assert!(text.contains("1 high-confidence modern finding(s) in app.py") && !text.contains("Suggested patch"), "{switch}: {text}");
    }
    let log = s.log();
    assert!(log.contains("app.py: stopped: the suggested patch took longer than the 12s budget (MODERN_TARA_HOOK_TIMEOUT)"), "{log}");
    assert!(!log.contains("left out in this repository"), "{log}");
    assert!(s.edit("Edit", "app.py").context().contains("Suggested patch"), "{}", s.log());
}

/// After the budget stops a stack in a repository, edits there leave it out
/// for ten minutes, logging that once; then it runs again. The clean filter
/// (git takes 6 s) is gone after the first edit, so only the cooldown keeps
/// the second and third edits quiet.
#[test]
fn a_stack_the_budget_stopped_is_left_out_for_a_while() {
    let s = Scratch::new("cooldown");
    committed(&s.repo(), &[("app.py", OLD_PY)]);
    write(&s.repo(), &[(".gitattributes", "*.py filter=slow\n"), ("app.py", &format!("{OLD_PY}print(str(\"y\"))\n"))]);
    git(&s.repo(), &["config", "filter.slow.clean", "sleep 6; cat"]);
    s.run(&[], &payload("Edit", &s.file("app.py").to_string_lossy(), &s.repo()), &[("MODERN_TARA_HOOK_TIMEOUT", OsStr::new("1"))]).assert_silent();
    let log = s.log();
    assert!(
        log.contains("stopped: the scan took longer than the 1s budget (MODERN_TARA_HOOK_TIMEOUT); python left out in this repository for 10 minutes"),
        "{log}"
    );
    fs::remove_file(s.file(".gitattributes")).unwrap();
    git(&s.repo(), &["config", "--unset", "filter.slow.clean"]);
    let cooldown = s.0.join("cache").join("hook-cooldown");
    let marks: Vec<PathBuf> = fs::read_dir(&cooldown).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(marks.len(), 1, "{marks:?}");
    for _ in 0..2 {
        s.edit("Edit", "app.py").assert_silent();
    }
    let log = s.log();
    assert_eq!(log.lines().count(), 2, "one line for the stop, one for the first edit left out: {log}");
    assert!(log.lines().nth(1).is_some_and(|l| l.contains("python left out until ") && l.contains("budget stopped it in ")), "{log}");
    if !have_python() {
        return;
    }
    // Eleven minutes later.
    let text = fs::read_to_string(&marks[0]).unwrap();
    let (since, rest) = text.split_once('\n').unwrap();
    fs::write(&marks[0], format!("{}\n{rest}", since.parse::<u64>().unwrap() - 660)).unwrap();
    assert!(s.edit("Edit", "app.py").context().contains("\napp.py:5 UP018: "));
    assert!(!marks[0].exists(), "a cooldown that is over is removed");
}

/// `git mv old.py new.py` and a new line 5: the file is new in the index,
/// so the whole work tree is diffed and the rename pairs it with `old.py`.
/// Only line 5 is the edit's; line 4 came with the file.
#[test]
fn a_moved_file_reports_only_its_changed_line() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("git-mv");
    committed(&s.repo(), &[("old.py", OLD_PY)]);
    git(&s.repo(), &["mv", "old.py", "new.py"]);
    write(&s.repo(), &[("new.py", &format!("{OLD_PY}print(str(\"y\"))\n"))]);
    let context = s.edit("Edit", "new.py").context();
    assert!(context.contains("\nnew.py:5 UP018: "), "{context}");
    assert!(!context.contains("new.py:4 "), "{context}");
    assert_eq!(s.log(), "");
}

/// `a && a.b` under a tsconfig is `prefer-optional-chain`, a type-aware
/// rule: `scan` reports it, the hook (no type information) does not.
#[test]
fn the_hook_leaves_type_aware_rules_to_scan() {
    let s = Scratch::new("typed");
    let package = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    let tsconfig = "{\n  \"compilerOptions\": { \"strict\": true, \"target\": \"ES2022\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"noEmit\": true },\n  \"include\": [\"src\"]\n}\n";
    let old = "export interface Box { inner?: { value: number } }\n\nexport function f(box: Box | undefined): number | undefined {\n  return undefined;\n}\n";
    committed(&s.repo(), &[("package.json", package), ("tsconfig.json", tsconfig), ("src/a.ts", old)]);
    write(&s.repo(), &[("src/a.ts", &old.replace("return undefined;", "return box && box.inner && box.inner.value;"))]);
    let run = s.edit("Edit", "src/a.ts");
    if s.log().contains("js skipped: ") {
        run.assert_silent();
        not_here(&format!("js stack skipped ({})", s.log().trim()));
        return;
    }
    run.assert_clean();
    assert!(!run.stdout.contains("prefer-optional-chain"), "{}", run.stdout);
    assert_eq!(s.log(), "");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--quiet", "--repo"])
        .arg(s.repo())
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .env("MODERN_TARA_CACHE", s.0.join("cache"))
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    let rules: Vec<&str> = report["findings"].as_array().unwrap().iter().filter_map(|f| f["rule"].as_str()).collect();
    assert!(rules.contains(&"@typescript-eslint/prefer-optional-chain"), "{report}");
}

/// A path with Turkish letters, in the folder and the name, end to end.
#[test]
fn a_turkish_path_is_scanned() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("turkish");
    let rel = "öğrenci/İşlem_ı.py";
    committed(&s.repo(), &[(rel, OLD_PY)]);
    write(&s.repo(), &[(rel, &format!("{OLD_PY}print(str(\"y\"))\n"))]);
    let context = s.edit("Edit", rel).context();
    assert!(context.contains(&format!(" in {rel} on changed lines")) && context.contains(&format!("\n{rel}:5 UP018: ")), "{context}");
    assert!(!context.contains(&format!("{rel}:4 ")), "{context}");
    assert_eq!(s.log(), "");
}

/// A linked work tree (`git worktree add`) inside the main one, as
/// `.claude/worktrees/x`: its file is that tree's, against that tree's HEAD.
#[test]
fn a_file_in_a_nested_linked_work_tree_is_that_tree_s() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("worktree");
    committed(&s.repo(), &[(".gitignore", ".claude/\n"), ("app.py", OLD_PY)]);
    git(&s.repo(), &["worktree", "add", "-q", "-b", "side", ".claude/worktrees/x"]);
    let rel = ".claude/worktrees/x/app.py";
    write(&s.repo(), &[(rel, &format!("{OLD_PY}print(str(\"y\"))\n"))]);
    let context = s.edit("Edit", rel).context();
    assert!(context.contains(" in app.py on changed lines") && context.contains("\napp.py:5 UP018: "), "{context}");
    assert!(!context.contains("app.py:4 "), "{context}");
    assert_eq!(s.log(), "");
}

/// A repository without a commit: a staged new file is diffed against the
/// empty tree, so every line is new.
#[test]
fn a_staged_file_in_a_repository_without_commits_is_scanned_whole() {
    if !have_python() {
        return;
    }
    let s = Scratch::new("no-commits");
    write(&s.repo(), &[("app.py", OLD_PY)]);
    git(&s.repo(), &["init", "-q", "-b", "main"]);
    git(&s.repo(), &["add", "app.py"]);
    let context = s.edit("Write", "app.py").context();
    assert!(context.contains("\napp.py:4 UP018: "), "{context}");
    assert_eq!(s.log(), "");
}
