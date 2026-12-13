//! Native patches on fixture repositories, including the unchanged and waived
//! occurrences of the same rule. No tool may alter the scanned repository.

use serde_json::Value;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new("git")
        .args([
            "-c",
            "user.name=modern-tara-test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let path = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &path);
        } else {
            fs::write(path, fs::read(e.path()).unwrap()).unwrap();
        }
    }
}

impl Scratch {
    fn fixture(name: &str) -> Scratch {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let s = Scratch(std::env::temp_dir().join(format!("mt-patch-{name}-{}-{n}", std::process::id())));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(format!("patch-{name}"));
        copy(&source.join("base"), &s.repo());
        git(&s.repo(), &["init", "-q", "-b", "main"], b"");
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "base"], b"");
        copy(&source.join("change"), &s.repo());
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "change"], b"");
        s
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
    fn patch(&self) -> PathBuf {
        self.0.join("fix.patch")
    }

    fn scan(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_modern-tara"))
            .arg("scan")
            .arg("--repo")
            .arg(self.repo())
            .args(args)
            .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
            .env("MODERN_TARA_CACHE", self.0.join("cache"))
            .output()
            .unwrap()
    }

    fn scan_patch(&self) -> (Value, String) {
        let out = self.scan(&["--range", "HEAD~1..HEAD", "--gate", "--patch", self.patch().to_str().unwrap()]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        for stack in report["stacks"].as_array().unwrap() {
            assert_eq!(stack["status"], "ok", "native tool must run: {report}");
        }
        assert_eq!(out.status.code(), Some(1), "{report}");
        (report, fs::read_to_string(self.patch()).unwrap())
    }
}

fn changed_lines(diff: &str) -> Vec<&str> {
    diff.lines().filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || (l.starts_with('-') && !l.starts_with("---"))).collect()
}

#[test]
fn python_patch_applies_without_fixing_unchanged_or_waived_occurrences() {
    let s = Scratch::fixture("python");
    let original = fs::read(s.repo().join("app.py")).unwrap();
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert_eq!(report["patch"]["hunks"], 1);
    assert!(diff.contains("--- a/app.py\n+++ b/app.py\n"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("untouched") && !l.contains("waived")), "{diff}");
    assert!(diff.contains("+label = \"ç\"; value = \"changed\""), "{diff}");
    assert!(!diff.contains("b/waived.py"), "{diff}");
    assert!(report["waived"].as_array().unwrap().iter().any(|f| f["rule"] == "UP018"));
    assert_eq!(fs::read(s.repo().join("app.py")).unwrap(), original);
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    let after = s.scan(&["--gate", "--quiet"]);
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stdout));
    assert!(fs::read_to_string(s.repo().join("app.py")).unwrap().starts_with("untouched = str(\"old\")"));
}

#[test]
fn javascript_patch_applies_and_keeps_same_rule_on_unchanged_and_waived_lines() {
    let s = Scratch::fixture("js");
    let original = fs::read(s.repo().join("app.cjs")).unwrap();
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert!(diff.contains("+const changed = require(\"node:path\");"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("untouched") && !l.contains("waived")), "{diff}");
    assert!(!diff.contains("b/waived.cjs"), "{diff}");
    assert_eq!(fs::read(s.repo().join("app.cjs")).unwrap(), original);
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    let after = s.scan(&["--gate", "--quiet"]);
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stdout));
}

#[test]
fn patch_stdout_is_only_diff_with_json_saved_separately() {
    let s = Scratch::fixture("python");
    let json = s.0.join("report.json");
    let out = s.scan(&["--range", "HEAD~1..HEAD", "--patch", "-", "--format", "none", "--json", json.to_str().unwrap(), "--quiet"]);
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
    assert_eq!(report["patch"]["file"], "-");
    assert!(out.stdout.starts_with(b"diff --git "));
    git(&s.repo(), &["apply", "--check", "-"], &out.stdout);
    let plain = s.scan(&["--range", "HEAD~1..HEAD", "--quiet"]);
    let plain: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain.get("patch").is_none());
}

#[test]
fn patch_uses_index_bytes_and_does_not_change_the_worktree_or_index() {
    let s = Scratch::fixture("python");
    git(&s.repo(), &["reset", "--soft", "HEAD~1"], b"");
    fs::write(s.repo().join("app.py"), "worktree = str(\"different\")\n").unwrap();
    let index = git(&s.repo(), &["ls-files", "--stage"], b"").stdout;
    let out = s.scan(&["--staged", "--patch", s.patch().to_str().unwrap(), "--gate", "--quiet"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let diff = fs::read_to_string(s.patch()).unwrap();
    assert!(diff.contains("value = str(\"changed\")") && !diff.contains("different"), "{diff}");
    assert_eq!(git(&s.repo(), &["ls-files", "--stage"], b"").stdout, index);
    assert_eq!(fs::read_to_string(s.repo().join("app.py")).unwrap(), "worktree = str(\"different\")\n");
    git(&s.repo(), &["apply", "--cached", "--check", s.patch().to_str().unwrap()], b"");
}

#[test]
fn small_patch_is_in_hook_context_and_remains_applicable() {
    let s = Scratch::fixture("python");
    fs::write(s.repo().join("app.py"), "untouched = str(\"old\")\n\nlabel = \"ç\"; value = str(\"hook\")\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("hook")
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .env("MODERN_TARA_CACHE", s.0.join("cache"))
        .env("MODERN_TARA_HOOK_TIMEOUT", "15")
        .env("MODERN_TARA_HOOK_LOG", s.0.join("hook.log"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({"hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{"file_path":s.repo().join("app.py")}});
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", fs::read_to_string(s.0.join("hook.log"))));
    let text = report["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    let start = text.find("diff --git ").expect("small diff in context");
    let diff = &text[start..];
    assert!(diff.lines().count() <= 40);
    git(&s.repo(), &["apply", "--check", "-"], diff.as_bytes());
}

#[test]
fn patch_output_cannot_overwrite_source_and_aliased_outputs_are_refused() {
    let s = Scratch::fixture("python");
    let source = s.repo().join("app.py");
    let original = fs::read(&source).unwrap();
    let out = s.scan(&["--all-lines", "--patch", source.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("overwrite"));
    assert_eq!(fs::read(source).unwrap(), original);
    let output = s.0.join("report");
    fs::write(&output, "").unwrap();
    let alias = s.0.join("./report");
    let out = s.scan(&["--all-lines", "--patch", output.to_str().unwrap(), "--json", alias.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("distinct paths"));
}

/// Each native provider must produce a checked patch, beyond the required
/// Python/JS fixtures. These fixtures have no external package dependencies.
fn native_patch(name: &str, expected: &str) {
    let s = Scratch::fixture(name);
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert!(diff.contains(expected), "{diff}");
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--ignored", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
}

#[test]
fn rust_machine_applicable_patch() {
    native_patch("rust", ".find(");
}

#[test]
fn css_native_fix_patch() {
    native_patch("css", "rgb(1 2 3)");
}

#[test]
fn go_native_suggested_fix_patch() {
    native_patch("go", "v any");
}

#[test]
fn csharp_dotnet_format_patch() {
    native_patch("csharp", "Contains('a')");
}

#[test]
fn catalogue_uses_its_fix_field_only_for_definite_findings() {
    let s = Scratch::fixture("ast");
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/patch-ast/home");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(s.repo())
        .args(["--range", "HEAD~1..HEAD", "--gate", "--patch"])
        .arg(s.patch())
        .env("MODERN_TARA_HOME", home)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(report["patch"]["files"], 1, "{report}");
    let diff = fs::read_to_string(s.patch()).unwrap();
    assert!(diff.contains("+value = 1"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("other")), "{diff}");
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
}
