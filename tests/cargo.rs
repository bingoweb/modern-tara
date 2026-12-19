//! End-to-end runs of the cargo stack (`Cargo.toml`, `.cargo/config.toml`,
//! `rust-toolchain.toml`). It starts no tool, so nothing here is skipped.

use serde_json::Value;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct TempRepo(PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A repository whose one commit holds `files`.
fn repo(name: &str, files: &[(&str, &str)]) -> TempRepo {
    let dir = std::env::temp_dir().join("mt-cargo").join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let repo = TempRepo(dir);
    git(&repo.0, &["init", "-q", "-b", "main"]);
    write(&repo, files);
    git(&repo.0, &["add", "-A"]);
    git(&repo.0, &["commit", "-q", "--no-verify", "-m", "base"]);
    repo
}

fn write(repo: &TempRepo, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = repo.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn command(repo: &TempRepo) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_modern-tara"));
    cmd.env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR")).env("MODERN_TARA_CACHE", repo.0.join(".git").join("mt-cache"));
    cmd
}

fn scan(repo: &TempRepo, extra: &[&str]) -> (i32, Value, Output) {
    let out = command(repo).args(["scan", "--quiet", "--repo"]).arg(&repo.0).args(extra).output().unwrap();
    let doc = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), doc, out)
}

fn rules(doc: &Value) -> Vec<(&str, u64, &str)> {
    let of = |f: &'_ Value| -> (u64, bool) { (f["line"].as_u64().unwrap(), f["kind"] == "modern") };
    let mut out: Vec<(&str, u64, &str)> =
        doc["findings"].as_array().unwrap().iter().map(|f| (f["rule"].as_str().unwrap(), of(f).0, f["confidence"].as_str().unwrap())).collect();
    out.sort_unstable();
    out
}

const BASE: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\nrust-version = \"1.85\"\n\n[dependencies]\n";

/// Only changed lines count; a refused key stops the gate and `--patch`
/// rewrites it; the old edition (an unchanged line) says nothing.
#[test]
fn changed_manifest_lines_are_scanned_gated_and_patched() {
    let repo = repo("gate", &[("Cargo.toml", BASE)]);
    let (code, doc, _) = scan(&repo, &["--gate"]);
    assert_eq!((code, doc["stacks"].as_array().unwrap().len()), (0, 0), "{doc}");

    write(&repo, &[("Cargo.toml", &format!("{BASE}once_cell = \"1\"\ncfg-if = \"1\"\nserde = {{ version = \"1\", default_features = false }}\n"))]);
    let (code, doc, _) = scan(&repo, &["--gate"]);
    assert_eq!(code, 1, "{doc}");
    assert_eq!(rules(&doc), [("cargo/deprecated-key", 10, "high"), ("cargo/std-replaces-crate", 8, "low"), ("cargo/std-replaces-crate", 9, "low")], "{doc}");
    let newer: Vec<&Value> = doc["findings"].as_array().unwrap().iter().filter(|f| f["kind"] == "needs-newer").collect();
    assert_eq!((newer.len(), newer[0]["line"].as_u64(), newer[0]["upgrade"]["to"].as_str()), (1, Some(9), Some("1.95")), "{doc}");

    let (_, _, out) = scan(&repo, &["--format", "none", "--patch", "-"]);
    let patch = String::from_utf8(out.stdout).unwrap();
    assert!(patch.contains("+serde = { version = \"1\", default-features = false }"), "{patch}");
}

/// A `--stacks` or `--allow-skipped` list from before the stack existed keeps its meaning.
#[test]
fn rust_in_a_list_covers_the_cargo_files() {
    let repo = repo("lists", &[("Cargo.toml", BASE)]);
    write(&repo, &[("Cargo.toml", &format!("{BASE}atty = \"0.2\"\n"))]);
    let (code, doc, _) = scan(&repo, &["--gate", "--stacks", "rust"]);
    assert_eq!((code, rules(&doc).len()), (0, 1), "{doc}");
    let (code, _, _) = scan(&repo, &["--gate", "--stacks", "python", "--allow-skipped", "rust"]);
    assert_eq!(code, 0);
    let (code, doc, _) = scan(&repo, &["--gate", "--stacks", "python"]);
    assert_eq!(code, 2, "left out and not named: {doc}");
    assert_eq!(doc["excluded"]["stacks"]["cargo"], 1, "{doc}");
}

/// A manifest that cannot be read as TOML is unscanned, never clean.
#[test]
fn a_broken_manifest_stops_the_gate() {
    let repo = repo("broken", &[("Cargo.toml", BASE)]);
    write(&repo, &[("Cargo.toml", "[package\nname = 1\n")]);
    let (code, doc, _) = scan(&repo, &["--gate"]);
    assert_eq!(code, 2, "{doc}");
    assert!(doc["stacks"][0]["unscanned"][0].to_string().contains("not valid TOML"), "{doc}");
}

/// The hook answers for a manifest and for a file only its folder names.
#[test]
fn the_hook_scans_cargo_files() {
    let repo = repo("hook", &[("Cargo.toml", BASE), (".cargo/config.toml", "[build]\njobs = 2\n")]);
    let hook = |file: &str| {
        let log = repo.0.join(".git").join("hook.log");
        let payload = serde_json::json!({"hook_event_name": "PostToolUse", "tool_name": "Edit", "tool_input": {"file_path": repo.0.join(file)}});
        let mut child = command(&repo)
            .arg("hook")
            .env("MODERN_TARA_HOOK_LOG", &log)
            .env("MODERN_TARA_HOOK_SLOW", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        (String::from_utf8(out.stdout).unwrap(), fs::read_to_string(&log).unwrap_or_default())
    };
    write(&repo, &[("Cargo.toml", &format!("{BASE}x = {{ version = \"1\", default_features = false }}\n"))]);
    let (said, _) = hook("Cargo.toml");
    assert!(said.contains("Cargo.toml:8 cargo/deprecated-key") && said.contains("Suggested patch"), "{said}");
    // Low findings are never shown alone; the log says the stack ran.
    write(&repo, &[(".cargo/config.toml", "[registries.crates-io]\nprotocol = \"sparse\"\n")]);
    let (said, log) = hook(".cargo/config.toml");
    assert!(said.is_empty(), "{said}");
    assert!(log.lines().any(|l| l.contains("config.toml") && l.contains("(cargo ")), "{log}");
}
