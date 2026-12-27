//! End-to-end runs for the Rust and Python stacks on tiny repositories built
//! at test time: per-crate pins in a workspace, clippy forced lints that are
//! deny-by-default, `[patch]` path dependencies, a `clippy.toml` above a
//! sub-workspace, the Python version a project really pins, and the stacks
//! failing closed when the catalogue cannot run. A test whose tool is not
//! installed returns early with a note, except in CI (env `CI` set), where the
//! tools are installed and a skip fails.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// The folder every test repository lives in (and is removed from).
fn scratch() -> PathBuf {
    std::env::temp_dir().join("usta-mt-rustpy")
}

fn cache_for(repo: &Path) -> PathBuf {
    PathBuf::from(format!("{}-cache", repo.display()))
}

struct TempRepo(PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir_all(cache_for(&self.0));
    }
}

fn git(dir: &Path, args: &[&str]) {
    let hooks = dir.join(".no-hooks");
    let out = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write_all(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
}

/// A repository with `base` as its first commit and, when not empty, `change`
/// overlaid as the second.
fn repo(name: &str, base: &[(&str, &str)], change: &[(&str, &str)]) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = scratch().join(format!("{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    write_all(&dir, base);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "base"]);
    if !change.is_empty() {
        write_all(&dir, change);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "--no-verify", "-m", "change"]);
    }
    guard
}

fn scan_with(dir: &Path, extra: &[&str], envs: &[(&str, &Path)]) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_modern-tara"));
    cmd.arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .arg("--quiet")
        .env("MODERN_TARA_CACHE", cache_for(dir))
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("modern-tara");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap_or(-1), v)
}

/// A scan of the last commit with `--gate`.
fn gate_last_commit(dir: &Path, stack: &str) -> (i32, Value) {
    scan_with(dir, &["--range", "HEAD~1..HEAD", "--stacks", stack, "--gate"], &[])
}

fn installed(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let home = std::env::home_dir().unwrap_or_default();
    let path: Vec<PathBuf> = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect());
    path.into_iter().chain([home.join(".local").join("bin"), home.join(".cargo").join("bin")]).map(|d| d.join(&file)).find(|p| p.is_file())
}

/// Whether this run is CI (`CI` set, not `false`/`0`), where cargo, ruff and ast-grep are installed.
fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
}

/// Whether every tool of `tools` is installed; when not, the test ends with a
/// note, and fails in CI: there a skip would let every assertion go unchecked.
fn have(tools: &[&str]) -> bool {
    let missing: Vec<&str> = tools.iter().copied().filter(|t| installed(t).is_none()).collect();
    assert!(!in_ci() || missing.is_empty(), "{missing:?} missing in CI, where they are installed: the test would check nothing");
    if !missing.is_empty() {
        eprintln!("{} missing: test skipped", missing.join(", "));
    }
    missing.is_empty()
}

fn have_rust() -> bool {
    have(&["cargo", "rustc", "ast-grep"])
}

fn have_python() -> bool {
    have(&["ruff", "ast-grep"])
}

fn stack<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == name).unwrap_or_else(|| panic!("no {name} stack in {v}"))
}

/// The findings of `rule` (a substring of the rule id) in `file`.
fn findings<'a>(v: &'a Value, file: &str, rule: &str) -> Vec<&'a Value> {
    v["findings"].as_array().unwrap().iter().filter(|f| f["file"] == file && f["rule"].as_str().is_some_and(|r| r.contains(rule))).collect()
}

/// A one-package workspace member manifest.
fn manifest(name: &str, edition: &str, rust_version: Option<&str>) -> String {
    let rv = rust_version.map_or_else(String::new, |v| format!("rust-version = \"{v}\"\n"));
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"{edition}\"\n{rv}")
}

const WORKSPACE: &str = "[workspace]\nresolver = \"3\"\nmembers = [\"a\", \"b\"]\n";
const TRIVIAL: &str = "pub fn one() -> u32 {\n    1\n}\n";
const TRIVIAL_EDITED: &str = "pub fn one() -> u32 {\n    2\n}\n";
const MINUTES: &str = "pub fn wait(x: u64) -> std::time::Duration {\n    std::time::Duration::from_secs(x * 60)\n}\n";

/// The audit's repro: crate a pins 1.85, crate b 1.95, b gets
/// `Duration::from_secs(x * 60)` (`from_mins` is 1.91) and a only a trivial
/// edit. The oldest pin of the workspace must not decide for b.
#[test]
fn catalogue_rule_uses_the_pin_of_its_own_crate() {
    if !have_rust() {
        return;
    }
    let (ma, mb) = (manifest("a", "2021", Some("1.85")), manifest("b", "2021", Some("1.95")));
    let base = [("Cargo.toml", WORKSPACE), ("a/Cargo.toml", &ma[..]), ("a/src/lib.rs", TRIVIAL), ("b/Cargo.toml", &mb[..]), ("b/src/lib.rs", TRIVIAL)];
    let change = [("a/src/lib.rs", TRIVIAL_EDITED), ("b/src/lib.rs", MINUTES)];
    let r = repo("ws-pins", &base, &change);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    let b = findings(&v, "b/src/lib.rs", "rust-duration-from-mins-hours");
    assert_eq!(b.len(), 1, "{v}");
    assert_eq!((b[0]["kind"].as_str(), b[0]["confidence"].as_str()), (Some("modern"), Some("high")), "b pins 1.95: {v}");
    assert_eq!(code, 1, "a high-confidence modern finding in b stops the gate: {v}");

    // The same line in the crate that pins 1.85 still needs a newer Rust.
    let change = [("a/src/lib.rs", MINUTES), ("b/src/lib.rs", TRIVIAL_EDITED)];
    let r = repo("ws-pins-a", &base, &change);
    let (code, v) = gate_last_commit(&r.0, "rust");
    let a = findings(&v, "a/src/lib.rs", "rust-duration-from-mins-hours");
    assert_eq!(a.len(), 1, "{v}");
    assert_eq!(a[0]["kind"], "needs-newer", "{v}");
    assert_eq!(a[0]["upgrade"]["from"], "1.85", "{v}");
    assert_eq!(code, 0, "{v}");
}

/// `incompatible_msrv` names the pin of the crate that uses the API, not the
/// oldest pin of the workspace.
#[test]
fn incompatible_msrv_names_the_pin_of_its_own_crate() {
    if !have_rust() {
        return;
    }
    let from_mins = "pub fn five() -> std::time::Duration {\n    std::time::Duration::from_mins(5)\n}\n";
    let (ma, mb) = (manifest("a", "2021", Some("1.85")), manifest("b", "2021", Some("1.90")));
    let base = [("Cargo.toml", WORKSPACE), ("a/Cargo.toml", &ma[..]), ("a/src/lib.rs", TRIVIAL), ("b/Cargo.toml", &mb[..]), ("b/src/lib.rs", TRIVIAL)];
    let change = [("a/src/lib.rs", TRIVIAL_EDITED), ("b/src/lib.rs", from_mins)];
    let r = repo("ws-msrv", &base, &change);
    let (_, v) = gate_last_commit(&r.0, "rust");
    let hits = findings(&v, "b/src/lib.rs", "incompatible_msrv");
    assert_eq!(hits.len(), 1, "{v}");
    assert_eq!(
        (hits[0]["kind"].as_str(), hits[0]["upgrade"]["from"].as_str(), hits[0]["upgrade"]["to"].as_str()),
        (Some("needs-newer"), Some("1.90"), Some("1.91")),
        "{v}"
    );
}

/// The raised run's needs-newer pin is the crate's own: a crate that only
/// lacks edition 2024 is told so (not "raise rust-version"), and one that only
/// lacks the Rust version is told that.
#[test]
fn raised_run_classifies_per_crate() {
    if !have_rust() {
        return;
    }
    let chain = "pub fn first(a: Option<u32>, b: bool) -> u32 {\n    if let Some(x) = a {\n        if b {\n            return x;\n        }\n    }\n    0\n}\n";
    let (ma, mb) = (manifest("a", "2021", Some("1.100")), manifest("b", "2024", Some("1.85")));
    let base = [("Cargo.toml", WORKSPACE), ("a/Cargo.toml", &ma[..]), ("a/src/lib.rs", TRIVIAL), ("b/Cargo.toml", &mb[..]), ("b/src/lib.rs", TRIVIAL)];
    let change = [("a/src/lib.rs", chain), ("b/src/lib.rs", chain)];
    let r = repo("ws-raised", &base, &change);
    let (_, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    let a = findings(&v, "a/src/lib.rs", "collapsible_if");
    assert_eq!(a.len(), 1, "{v}");
    assert_eq!((a[0]["upgrade"]["pin"].as_str(), a[0]["upgrade"]["from"].as_str()), (Some("edition"), Some("2021")), "{v}");
    assert!(!a[0]["upgrade"]["note"].as_str().unwrap().contains("rust-version"), "a already pins the newest Rust: {v}");
    let b = findings(&v, "b/src/lib.rs", "collapsible_if");
    assert_eq!(b.len(), 1, "{v}");
    assert_eq!((b[0]["upgrade"]["pin"].as_str(), b[0]["upgrade"]["from"].as_str()), (Some("rust-version"), Some("1.85")), "{v}");
}

/// `absurd_extreme_comparisons` is deny-by-default; forced to warn with the
/// groups it must not become a build error that leaves the file unscanned.
#[test]
fn deny_by_default_clippy_lint_is_not_a_build_error() {
    if !have_rust() {
        return;
    }
    let code = "pub fn big(x: u8) -> bool {\n    x > 255\n}\n\npub fn next(o: Option<u32>) -> u32 {\n    o.map(|v| v + 1).unwrap_or(0)\n}\n";
    let m = manifest("deny", "2021", Some("1.70"));
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)];
    let r = repo("deny", &base, &[("src/lib.rs", code)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    let rust = stack(&v, "rust");
    assert_eq!(rust["status"], "ok", "{v}");
    assert_eq!(rust["unscanned"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(findings(&v, "src/lib.rs", "map_unwrap_or").len(), 1, "{v}");
    assert!(rust["message"].as_str().unwrap().contains("compiled"), "the raised run must not be skipped: {v}");
    assert_eq!(code, 1, "{v}");
}

/// Only the touched crate is compiled: a broken crate next to it does not
/// matter. `#[allow]` does not hide the `deprecated` call, which stays `low`.
#[test]
fn only_the_touched_crate_of_a_workspace_is_compiled() {
    if !have_rust() {
        return;
    }
    let code = "#[deprecated(note = \"use two\")]\npub fn one() -> u32 {\n    1\n}\n\n#[allow(deprecated)]\npub fn two() -> u32 {\n    one()\n}\n";
    let (ma, mb) = (manifest("a", "2024", Some("1.100")), manifest("b", "2024", Some("1.100")));
    let base = [
        ("Cargo.toml", WORKSPACE),
        ("a/Cargo.toml", &ma[..]),
        ("a/src/lib.rs", TRIVIAL),
        ("b/Cargo.toml", &mb[..]),
        ("b/src/lib.rs", "pub fn broken() -> u32 {\n    \"no\"\n}\n"),
    ];
    let r = repo("ws-narrow", &base, &[("a/src/lib.rs", code)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    assert!(stack(&v, "rust")["message"].as_str().unwrap().contains("only the touched crate(s) a."), "{v}");
    let hits = findings(&v, "a/src/lib.rs", "rustc::deprecated");
    assert_eq!(hits.len(), 1, "{v}");
    assert_eq!((hits[0]["line"].as_u64(), hits[0]["confidence"].as_str()), (Some(8), Some("low")), "{v}");
    assert!(hits[0]["message"].as_str().unwrap().contains("use two"), "{v}");
    assert_eq!(code, 0, "{v}");
}

/// A crate that builds only with the features another member turns on in a
/// shared dependency is checked with the whole workspace, as before.
#[test]
fn a_crate_that_does_not_build_alone_is_checked_with_its_workspace() {
    if !have_rust() {
        return;
    }
    let workspace = "[workspace]\nresolver = \"3\"\nmembers = [\"a\", \"b\", \"c\"]\n";
    let ma = format!("{}[dependencies]\nc = {{ path = \"../c\" }}\n", manifest("a", "2024", Some("1.100")));
    let mb = format!("{}[dependencies]\nc = {{ path = \"../c\", features = [\"x\"] }}\n", manifest("b", "2024", Some("1.100")));
    let mc = format!("{}[features]\nx = []\n", manifest("c", "2024", Some("1.100")));
    let base = [
        ("Cargo.toml", workspace),
        ("a/Cargo.toml", &ma[..]),
        ("a/src/lib.rs", TRIVIAL),
        ("b/Cargo.toml", &mb[..]),
        ("b/src/lib.rs", TRIVIAL),
        ("c/Cargo.toml", &mc[..]),
        ("c/src/lib.rs", "#[cfg(feature = \"x\")]\npub fn gated() -> u32 {\n    1\n}\n"),
    ];
    let code = "pub fn one(o: Option<u32>) -> u32 {\n    o.map(|v| v + c::gated()).unwrap_or(0)\n}\n";
    let r = repo("ws-fallback", &base, &[("a/src/lib.rs", code)]);
    let (_, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    assert!(!stack(&v, "rust")["message"].as_str().unwrap_or_default().contains("only the touched"), "{v}");
    assert_eq!(findings(&v, "a/src/lib.rs", "map_unwrap_or").len(), 1, "{v}");
}

/// A real compile error stays an error (exit 2, file unscanned).
#[test]
fn genuine_compile_error_stays_an_error() {
    if !have_rust() {
        return;
    }
    let m = manifest("broken", "2021", None);
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)];
    let r = repo("broken", &base, &[("src/lib.rs", "pub fn one() -> u32 {\n    \"one\"\n}\n")]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "error", "{v}");
    assert_eq!(stack(&v, "rust")["unscanned"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(code, 2, "{v}");
}

/// A raised copy that cannot compile is a warning, not a silent note. Edition
/// 2024 reserves `gen`, so this crate compiles on 2021 only.
#[test]
fn raised_copy_that_does_not_compile_is_a_warning() {
    if !have_rust() {
        return;
    }
    let code = "pub fn gen(x: u32) -> u32 {\n    x\n}\n";
    let m = manifest("reserved", "2021", None);
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)];
    let r = repo("reserved", &base, &[("src/lib.rs", code)]);
    let (_, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    let warnings = v["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().is_some_and(|w| w.contains("raised copy") && w.contains("did not compile"))), "{v}");
}

/// A `[patch]` path dependency outside the workspace is copied with it.
#[test]
fn patch_path_dependency_is_copied() {
    if !have_rust() {
        return;
    }
    let app = "[workspace]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\npatched = \"1.0\"\n\n[patch.crates-io]\npatched = { path = \"../patched\" }\n";
    let patched = "[package]\nname = \"patched\"\nversion = \"1.0.0\"\nedition = \"2021\"\n";
    let base = [
        ("app/Cargo.toml", app),
        ("app/src/lib.rs", "pub fn one() -> u32 {\n    patched::one()\n}\n"),
        ("patched/Cargo.toml", patched),
        ("patched/src/lib.rs", TRIVIAL),
    ];
    let r = repo("patch", &base, &[("app/src/lib.rs", "pub fn one() -> u32 {\n    patched::one() + 1\n}\n")]);
    let offline = Path::new("true");
    let (code, v) = scan_with(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "rust", "--gate"], &[("CARGO_NET_OFFLINE", offline)]);
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    assert_eq!(stack(&v, "rust")["unscanned"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(code, 0, "{v}");
}

/// A `clippy.toml` above the workspace root still sets the msrv.
#[test]
fn clippy_toml_above_a_sub_workspace_is_copied() {
    if !have_rust() {
        return;
    }
    let from_mins = "pub fn five() -> std::time::Duration {\n    std::time::Duration::from_mins(5)\n}\n";
    let base = [
        ("clippy.toml", "msrv = \"1.70\"\n"),
        ("sub/Cargo.toml", "[workspace]\n\n[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        ("sub/src/lib.rs", TRIVIAL),
    ];
    let r = repo("clippy-above", &base, &[("sub/src/lib.rs", from_mins)]);
    let (_, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["status"], "ok", "{v}");
    let hits = findings(&v, "sub/src/lib.rs", "incompatible_msrv");
    assert_eq!(hits.len(), 1, "the msrv of ../clippy.toml applies: {v}");
    assert_eq!((hits[0]["kind"].as_str(), hits[0]["upgrade"]["from"].as_str()), (Some("needs-newer"), Some("clippy.toml msrv")), "{v}");
}

/// A home without the stack's catalogue file fails the stack; it is never a clean pass.
#[test]
fn missing_catalogue_rules_fail_the_stack() {
    let have = |s: &str| if s == "rust" { have_rust() } else { have_python() };
    let cases = [
        ("rust", vec![("Cargo.toml", manifest("cat", "2021", None)), ("src/lib.rs", TRIVIAL.into())], "src/lib.rs"),
        ("python", vec![("app.py", "x = 1\n".into())], "app.py"),
    ];
    for (stack_name, files, edited) in cases {
        if !have(stack_name) {
            continue;
        }
        let base: Vec<(&str, &str)> = files.iter().map(|(p, c)| (*p, c.as_str())).collect();
        let r = repo("no-rules", &base, &[(edited, if stack_name == "rust" { TRIVIAL_EDITED } else { "x = 2\n" })]);
        let home = scratch().join(format!("home-{}-{stack_name}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        write_all(&home, &[("sgconfig.yml", "ruleDirs:\n  - rules\n"), ("rules/other.yml", "# no rules for this stack\n")]);
        let (code, v) = scan_with(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", stack_name, "--gate"], &[("MODERN_TARA_HOME", &home)]);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(stack(&v, stack_name)["status"], "error", "{stack_name}: {v}");
        assert_eq!(code, 2, "{stack_name}: {v}");
    }
}

/// `app.py` with a `TypeAlias`: UP040 needs Python 3.12.
const TYPE_ALIAS: &str = "from typing import TypeAlias\n\nIntList: TypeAlias = list[int]\n";

/// UP040 in `app.py` as `(kind, upgrade.from, exit code)` for a project made of `files`.
fn up040(files: &[(&str, &str)]) -> (Option<String>, Option<String>, i32) {
    let mut all = vec![("app.py", TYPE_ALIAS)];
    all.extend_from_slice(files);
    let r = repo("py-pin", &all, &[]);
    let (code, v) = scan_with(&r.0, &["--all-lines", "--stacks", "python", "--gate"], &[]);
    assert_eq!(stack(&v, "python")["status"], "ok", "{v}");
    let hits = findings(&v, "app.py", "UP040");
    assert_eq!(hits.len(), 1, "{v}");
    let text = |k: &Value| k.as_str().map(String::from);
    (text(&hits[0]["kind"]), text(&hits[0]["upgrade"]["from"]), code)
}

fn pyproject(body: &str) -> (&'static str, String) {
    ("pyproject.toml", body.to_string())
}

#[test]
fn poetry_python_constraint_is_the_pin() {
    if !have_python() {
        return;
    }
    let poetry = |python: &str| pyproject(&format!("[tool.poetry]\nname = \"p\"\nversion = \"0\"\n\n[tool.poetry.dependencies]\npython = \"{python}\"\n"));
    // UP040's fix is unsafe (a `type` statement is evaluated lazily), so the
    // `modern` finding is `low` and `--gate` passes as well.
    for (spec, kind, exit) in
        [("^3.8", "needs-newer", 0), ("~3.9", "needs-newer", 0), (">=3.8,<4.0", "needs-newer", 0), ("^3.13", "modern", 0), (">=3.12", "modern", 0)]
    {
        let (path, text) = poetry(spec);
        let (k, from, code) = up040(&[(path, &text)]);
        assert_eq!((k.as_deref(), code), (Some(kind), exit), "poetry python = {spec}");
        if kind == "needs-newer" {
            assert_eq!(from.as_deref(), Some(spec), "{spec}");
        }
    }
}

#[test]
fn ruff_target_version_beats_requires_python() {
    if !have_python() {
        return;
    }
    let project = |requires: &str, extra: &str| format!("[project]\nname = \"p\"\nversion = \"0\"\nrequires-python = \"{requires}\"\n{extra}");
    // ruff takes its own target-version over requires-python, so the pin does too.
    let cases = [
        (project(">=3.13", "\n[tool.ruff]\ntarget-version = \"py38\"\n"), "pyproject.toml", "needs-newer"),
        (project(">=3.8", "\n[tool.ruff]\ntarget-version = \"py313\"\n"), "pyproject.toml", "modern"),
        (project(">=3.8", ""), "ruff.toml", "modern"),
        (project(">=3.13", ""), "ruff.toml", "needs-newer"),
        (project(">=3.13", ""), ".ruff.toml", "needs-newer"),
    ];
    for (i, (pyproject_text, config, kind)) in cases.iter().enumerate() {
        let mut files = vec![("pyproject.toml", pyproject_text.as_str())];
        if *config != "pyproject.toml" {
            files.push((config, if *kind == "modern" { "target-version = \"py313\"\n" } else { "target-version = \"py38\"\n" }));
        }
        let (k, _, _) = up040(&files);
        assert_eq!(k.as_deref(), Some(*kind), "case {i} ({config})");
    }
}

#[test]
fn setup_cfg_python_requires_is_the_pin() {
    if !have_python() {
        return;
    }
    let (k, from, code) = up040(&[("setup.cfg", "[metadata]\nname = p\n\n[options]\npython_requires = >=3.8\n")]);
    assert_eq!((k.as_deref(), from.as_deref(), code), (Some("needs-newer"), Some(">=3.8"), 0));
}

/// requires-python comes before `.python-version`, which is the last resort.
#[test]
fn requires_python_beats_the_python_version_file() {
    if !have_python() {
        return;
    }
    let project = "[project]\nname = \"p\"\nversion = \"0\"\nrequires-python = \">=3.8\"\n";
    let (k, _, _) = up040(&[("pyproject.toml", project), (".python-version", "3.13\n")]);
    assert_eq!(k.as_deref(), Some("needs-newer"));
    let (k, _, _) = up040(&[(".python-version", "3.13\n")]);
    assert_eq!(k.as_deref(), Some("modern"));
}

/// ast-grep knows a language by its lower-case extension and skips the rest
/// without a word: the catalogue rules reached neither a `.pyw` file (a
/// python-stack file) nor an upper-case `.PY` (sgconfig.yml `languageGlobs`).
#[test]
fn catalogue_rules_reach_pyw_and_upper_case_extensions() {
    if !have_python() {
        return;
    }
    let gather = "import asyncio\n\n\nasync def main(a, b):\n    await asyncio.gather(a(), b())\n";
    let r = repo("py-pyw", &[("gui/app.pyw", gather), ("TOOL.PY", gather), ("lib.py", gather)], &[]);
    let (_, v) = scan_with(&r.0, &["--all-lines", "--stacks", "python"], &[]);
    assert_eq!(stack(&v, "python")["status"], "ok", "{v}");
    for file in ["gui/app.pyw", "TOOL.PY", "lib.py"] {
        let hits = findings(&v, file, "python-asyncio-gather");
        assert_eq!(hits.iter().map(|f| f["line"].as_u64()).collect::<Vec<_>>(), vec![Some(5)], "{file}: {v}");
    }
}

/// Without ast-grep the stack fails; the catalogue rules are never silently skipped.
#[test]
fn python_without_ast_grep_fails_closed() {
    let Some(ruff) = installed("ruff") else { return };
    let r = repo("py-no-sg", &[("app.py", "x = 1\n")], &[]);
    let bin = scratch().join(format!("bin-{}", std::process::id()));
    let home = scratch().join(format!("userprofile-{}", std::process::id()));
    let _ = fs::remove_dir_all(&bin);
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::copy(&ruff, bin.join(ruff.file_name().unwrap())).unwrap();
    let git_dir = Command::new(if cfg!(windows) { "where" } else { "which" })
        .arg("git")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(PathBuf::from));
    let mut path = vec![bin.clone()];
    path.extend(git_dir.and_then(|g| g.parent().map(Path::to_path_buf)));
    let joined = std::env::join_paths(path).unwrap();
    let envs: [(&str, &Path); 5] = [("PATH", Path::new(&joined)), ("USERPROFILE", &home), ("HOME", &home), ("XDG_CACHE_HOME", &home), ("CARGO_HOME", &home)];
    let (code, v) = scan_with(&r.0, &["--all-lines", "--stacks", "python", "--gate"], &envs);
    let _ = fs::remove_dir_all(&bin);
    let _ = fs::remove_dir_all(&home);
    assert_eq!(stack(&v, "python")["status"], "error", "{v}");
    assert!(stack(&v, "python")["message"].as_str().unwrap().contains("ast-grep"), "{v}");
    assert_eq!(code, 2, "{v}");
}

/// Without ast-grep the Rust stack fails too, after clippy has run.
#[test]
fn rust_without_ast_grep_fails_closed() {
    let (Some(cargo), Some(rustc), Some(_)) = (installed("cargo"), installed("rustc"), installed("ast-grep")) else { return };
    let m = manifest("no-sg", "2021", None);
    let r = repo("rs-no-sg", &[("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)], &[("src/lib.rs", TRIVIAL_EDITED)]);
    let cargo_home = scratch().join(format!("cargo-home-{}", std::process::id()));
    let bin = cargo_home.join("bin");
    let _ = fs::remove_dir_all(&cargo_home);
    fs::create_dir_all(&bin).unwrap();
    for tool in [&cargo, &rustc] {
        fs::copy(tool, bin.join(tool.file_name().unwrap())).unwrap();
    }
    // `cargo clippy` runs the `cargo-clippy` subcommand found on PATH; rustup
    // puts the toolchain folder on PATH only on Windows, so copy it too.
    let clippy = cargo.with_file_name(format!("cargo-clippy{}", std::env::consts::EXE_SUFFIX));
    if !clippy.is_file() {
        let _ = fs::remove_dir_all(&cargo_home);
        eprintln!("cargo-clippy is not next to {}: test skipped", cargo.display());
        return;
    }
    fs::copy(&clippy, bin.join(clippy.file_name().unwrap())).unwrap();
    let real_home = std::env::var_os("RUSTUP_HOME").map_or_else(|| std::env::home_dir().unwrap_or_default().join(".rustup"), PathBuf::from);
    let git_dir = Command::new(if cfg!(windows) { "where" } else { "which" })
        .arg("git")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(PathBuf::from));
    let mut path = vec![bin.clone()];
    path.extend(git_dir.and_then(|g| g.parent().map(Path::to_path_buf)));
    let joined = std::env::join_paths(path).unwrap();
    let envs: [(&str, &Path); 5] =
        [("PATH", Path::new(&joined)), ("CARGO_HOME", &cargo_home), ("RUSTUP_HOME", &real_home), ("USERPROFILE", &cargo_home), ("HOME", &cargo_home)];
    let (code, v) = scan_with(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "rust", "--gate"], &envs);
    let _ = fs::remove_dir_all(&cargo_home);
    let rust = stack(&v, "rust");
    assert!(rust["tool"].as_str().is_some_and(|t| t.contains("clippy")), "clippy must have run: {v}");
    assert_eq!(rust["status"], "error", "{v}");
    assert!(rust["message"].as_str().unwrap().contains("ast-grep"), "{v}");
    assert_eq!(code, 2, "{v}");
}

/// Nested `if let` in a crate that already has edition 2024 and Rust 1.88 or
/// newer (also when it names no rust-version: the toolchain is newer) is a
/// `modern` finding, because let chains work there now. A plain nested `if`
/// is clippy's style lint, not a modernisation, and stays unreported.
#[test]
fn let_chain_collapsible_if_is_modern_when_the_crate_can_use_it() {
    if !have_rust() {
        return;
    }
    let code = "pub fn chained(a: Option<u32>, b: bool) -> u32 {\n    if let Some(x) = a {\n        if b {\n            return x;\n        }\n    }\n    0\n}\n\npub fn plain(a: bool, b: bool) -> u8 {\n    if a {\n        if b {\n            return 1;\n        }\n    }\n    0\n}\n";
    for (name, rust_version) in [("ready", Some("1.100")), ("ready-bare", None), ("ready-88", Some("1.88"))] {
        let m = manifest(name, "2024", rust_version);
        let r = repo(name, &[("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)], &[("src/lib.rs", code)]);
        let (exit, v) = gate_last_commit(&r.0, "rust");
        assert_eq!(stack(&v, "rust")["status"], "ok", "{name}: {v}");
        let hits = findings(&v, "src/lib.rs", "collapsible_if");
        assert_eq!(hits.len(), 1, "{name}: only the let chain, not the plain nesting: {v}");
        assert_eq!(
            (hits[0]["line"].as_u64(), hits[0]["kind"].as_str(), hits[0]["confidence"].as_str()),
            (Some(2), Some("modern"), Some("high")),
            "{name}: {v}"
        );
        assert_eq!(exit, 1, "{name}: {v}");
    }
}

/// `map_unwrap_or` in every edition and version: old code clippy must see.
const OLD_CODE: &str = "pub fn next(o: Option<u32>) -> u32 {\n    o.map(|v| v + 1).unwrap_or(0)\n}\n";

fn unscanned_reason(v: &Value, name: &str, file: &str) -> Option<String> {
    let list = stack(v, name)["unscanned"].as_array().unwrap();
    list.iter().find(|u| u["file"] == file).and_then(|u| u["reason"].as_str()).map(String::from)
}

/// A changed file no target compiles used to pass as clean: a module behind a
/// feature is now compiled with `--all-features`, and one that nothing
/// reaches is unscanned.
#[test]
fn rust_files_clippy_never_compiled_are_not_clean() {
    if !have_rust() {
        return;
    }
    let m = format!("{}\n[features]\nextra = []\n", manifest("gates", "2024", Some("1.100")));
    let lib = "#[cfg(feature = \"extra\")]\npub mod gated;\npub mod used;\n";
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", lib), ("src/used.rs", TRIVIAL), ("src/gated.rs", TRIVIAL), ("src/orphan.rs", TRIVIAL)];
    let r = repo("gates", &base, &[("src/gated.rs", OLD_CODE), ("src/orphan.rs", OLD_CODE)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(findings(&v, "src/gated.rs", "map_unwrap_or").len(), 1, "{v}");
    assert_eq!(unscanned_reason(&v, "rust", "src/gated.rs"), None, "{v}");
    let why = unscanned_reason(&v, "rust", "src/orphan.rs").unwrap_or_else(|| panic!("orphan.rs passed as clean: {v}"));
    assert!(why.contains("clippy did not compile it"), "{why}");
    assert_eq!(code, 1, "{v}");
    // Without the finding, the unscanned file alone stops the gate.
    let (code, v) = scan_with(&r.0, &["--files", "src/orphan.rs", "--all-lines", "--stacks", "rust", "--gate"], &[]);
    assert_eq!(code, 2, "{v}");
}

/// A module of another OS is checked for an installed target of that OS, else
/// it is unscanned: never clean without a word.
#[test]
fn a_module_of_another_os_is_checked_or_unscanned() {
    if !have_rust() {
        return;
    }
    let m = manifest("osgate", "2024", Some("1.100"));
    let os = if cfg!(windows) { "unix" } else { "windows" };
    let lib = format!("#[cfg({os})]\npub mod other;\n");
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", &lib[..]), ("src/other.rs", TRIVIAL)];
    let r = repo("osgate", &base, &[("src/other.rs", OLD_CODE)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    let found = findings(&v, "src/other.rs", "map_unwrap_or").len();
    if let Some(why) = unscanned_reason(&v, "rust", "src/other.rs") {
        assert!(found == 0 && why.contains("rustup target add"), "{why}");
        assert_eq!(code, 2, "{v}");
    } else {
        assert_eq!((found, code), (1, 1), "{v}");
    }
}

/// Integration tests, examples, build scripts and `#[path]` modules are
/// compiled by clippy: they must not be called unscanned.
#[test]
fn every_kind_of_target_counts_as_compiled() {
    if !have_rust() {
        return;
    }
    let m = manifest("kinds", "2024", Some("1.100"));
    let lib = "#[path = \"../shared/deep one.rs\"]\npub mod deep;\n";
    let files = ["shared/deep one.rs", "src/bin/tool.rs", "tests/it.rs", "examples/ex.rs", "benches/b.rs", "build.rs"];
    let main = |body: &str| format!("fn main() {{\n    {body}\n}}\n");
    let (old, new) = (main("println!(\"a\");"), main("println!(\"b\");"));
    let mut base = vec![("Cargo.toml", &m[..]), ("src/lib.rs", lib)];
    base.extend(files.iter().map(|f| (*f, if f.starts_with("shared") { TRIVIAL } else { &old[..] })));
    let change: Vec<(&str, &str)> = files.iter().map(|f| (*f, if f.starts_with("shared") { TRIVIAL_EDITED } else { &new[..] })).collect();
    let r = repo("kinds", &base, &change);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["unscanned"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(code, 0, "{v}");
}

/// The compiler names a file as the source spells it (`#[path = "Foo.rs"]`);
/// where paths ignore letter case that is git's `foo.rs`.
#[test]
fn a_file_named_in_another_letter_case_keeps_its_findings() {
    if !cfg!(any(windows, target_os = "macos")) || !have_rust() {
        return;
    }
    let m = manifest("casing", "2024", Some("1.100"));
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", "#[path = \"Foo.rs\"]\npub mod foo;\n"), ("src/foo.rs", TRIVIAL)];
    let r = repo("casing", &base, &[("src/foo.rs", OLD_CODE)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(findings(&v, "src/foo.rs", "map_unwrap_or").len(), 1, "{v}");
    assert_eq!(code, 1, "{v}");
}

/// Compiler flags from the caller's environment or the repository's cargo
/// config must not silence the lints.
#[test]
fn cap_lints_outside_the_scan_hides_nothing() {
    if !have_rust() {
        return;
    }
    let m = manifest("caps", "2024", Some("1.100"));
    let config = "[build]\nrustflags = [\"--cap-lints\", \"allow\", \"--cfg\", \"kept\"]\n";
    let lib = "#[cfg(kept)]\npub mod kept;\n";
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", lib), ("src/kept.rs", TRIVIAL), (".cargo/config.toml", config)];
    let r = repo("caps", &base, &[("src/kept.rs", OLD_CODE)]);
    let (code, v) = gate_last_commit(&r.0, "rust");
    assert_eq!((findings(&v, "src/kept.rs", "map_unwrap_or").len(), code), (1, 1), "{v}");

    let r = repo("caps-env", &[("Cargo.toml", &m[..]), ("src/lib.rs", TRIVIAL)], &[("src/lib.rs", OLD_CODE)]);
    for (key, value) in [("CARGO_ENCODED_RUSTFLAGS", "--cap-lints\u{1f}allow"), ("CARGO_BUILD_RUSTFLAGS", "--cap-lints allow")] {
        let (code, v) = scan_with(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "rust", "--gate"], &[(key, Path::new(value))]);
        assert_eq!((findings(&v, "src/lib.rs", "map_unwrap_or").len(), code), (1, 1), "{key}: {v}");
    }
}

/// `python_requires` in setup.py and a pin with only an upper bound used to be
/// read as the newest Python: false alarms that stopped the gate.
#[test]
fn setup_py_and_an_upper_bound_are_pins() {
    if !have_python() {
        return;
    }
    let setup = "from setuptools import setup\n\nsetup(\n    name=\"p\",\n    python_requires=\">=3.8\",\n)\n";
    let (k, from, _) = up040(&[("setup.py", setup)]);
    assert_eq!((k.as_deref(), from.as_deref()), (Some("needs-newer"), Some(">=3.8")));
    let (path, text) = pyproject("[project]\nname = \"p\"\nversion = \"0\"\nrequires-python = \"<3.12\"\n");
    let (k, from, _) = up040(&[(path, &text)]);
    assert_eq!((k.as_deref(), from.as_deref()), (Some("needs-newer"), Some("<3.12")));
}

/// A repository git cannot read is that error, never "not a git repository"
/// and never a scan of the plain folder.
#[test]
fn a_broken_repository_is_gits_error() {
    let r = repo("broken-git", &[("a.py", "x = 1\n")], &[]);
    let config = r.0.join(".git").join("config");
    let mut text = fs::read_to_string(&config).unwrap();
    text.push_str("[broken\n");
    fs::write(&config, text).unwrap();
    for extra in [&[][..], &["--all-lines"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["scan", "--stacks", "python", "--repo"]).arg(&r.0).args(extra).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{extra:?}: {err}");
        assert!(err.contains("bad config") && !err.contains("is not a git repository"), "{extra:?}: {err}");
    }
}

/// The empty tree of a SHA-256 repository has another id.
#[test]
fn a_sha256_repository_without_commits_is_scanned() {
    if !have_python() {
        return;
    }
    let r = repo("sha256", &[("a.py", "x = str(\"a\")\n")], &[]);
    fs::remove_dir_all(r.0.join(".git")).unwrap();
    git(&r.0, &["init", "-q", "-b", "main", "--object-format=sha256"]);
    git(&r.0, &["add", "-A"]);
    for extra in [&["--stacks", "python"][..], &["--stacks", "python", "--staged"][..]] {
        let (_, v) = scan_with(&r.0, extra, &[]);
        assert_eq!(findings(&v, "a.py", "UP018").len(), 1, "{v}");
    }
}

/// A symlink's blob is the path it points to: read as code, a link named
/// `link.py` gave findings (or a syntax error) for that text.
#[test]
fn a_symlink_is_no_source_file() {
    if !have_python() {
        return;
    }
    let r = repo("symlink", &[("ok.py", "x = 1\n")], &[]);
    fs::write(r.0.join("target.txt"), "str(\"a\")").unwrap();
    let blob = Command::new("git").args(["hash-object", "-w", "target.txt"]).current_dir(&r.0).output().unwrap();
    let entry = format!("120000,{},link.py", String::from_utf8_lossy(&blob.stdout).trim());
    git(&r.0, &["update-index", "--add", "--cacheinfo", &entry]);
    write_all(&r.0, &[("new.py", "x = str(\"a\")\n")]);
    git(&r.0, &["add", "new.py"]);
    for extra in [&["--staged"][..], &["--staged", "--all-lines"][..]] {
        let (_, v) = scan_with(&r.0, extra, &[]);
        assert_eq!((findings(&v, "link.py", "").len(), findings(&v, "new.py", "UP018").len()), (0, 1), "{extra:?}: {v}");
        assert!(!stack(&v, "python")["files"].as_array().unwrap().iter().any(|f| f == "link.py"), "{extra:?}: {v}");
    }
    // Named on its own, the link is an error, never a clean scan of nothing.
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--staged", "--all-lines", "--gate", "--files", "link.py", "--repo"])
        .arg(&r.0)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("only symlinks (link.py)"));
    // Renamed into a stack, it is still no source.
    git(&r.0, &["update-index", "--add", "--cacheinfo", &entry.replace("link.py", "plain")]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "link"]);
    git(&r.0, &["rm", "-q", "--cached", "plain"]);
    git(&r.0, &["update-index", "--add", "--cacheinfo", &entry.replace("link.py", "moved.py")]);
    let (_, v) = scan_with(&r.0, &["--staged"], &[]);
    assert_eq!(findings(&v, "moved.py", "").len(), 0, "{v}");
    git(&r.0, &["reset", "-q"]);
    for extra in [&["--range", "HEAD~1..HEAD"][..], &["--range", "HEAD~1..HEAD", "--all-lines"][..]] {
        let (_, v) = scan_with(&r.0, extra, &[]);
        assert_eq!((findings(&v, "link.py", "").len(), findings(&v, "new.py", "UP018").len()), (0, 1), "{extra:?}: {v}");
    }
}

/// A flag string in one piece stays valid TOML, and a `--cfg` from the
/// caller's `RUSTFLAGS` still decides what compiles; `-D warnings` there is no
/// build error.
#[test]
fn compiler_flags_keep_their_cfgs() {
    if !have_rust() {
        return;
    }
    let m = manifest("flags", "2024", Some("1.100"));
    let config = "[build]\nrustflags = \"--cap-lints=allow\"\n";
    let base = [("Cargo.toml", &m[..]), ("src/lib.rs", "#[cfg(kept)]\npub mod kept;\n"), ("src/kept.rs", TRIVIAL), (".cargo/config.toml", config)];
    let r = repo("flags", &base, &[("src/kept.rs", OLD_CODE)]);
    let args = ["--range", "HEAD~1..HEAD", "--stacks", "rust", "--gate"];
    let (code, v) = scan_with(&r.0, &args, &[("RUSTFLAGS", Path::new("-D warnings --cfg kept"))]);
    assert_eq!((findings(&v, "src/kept.rs", "map_unwrap_or").len(), code), (1, 1), "{v}");
    let (code, v) = scan_with(&r.0, &args, &[]);
    assert_eq!((stack(&v, "rust")["status"].as_str(), code), (Some("ok"), 2), "{v}");
}

/// The extra runs cover what the base run needed: a crate that builds only
/// with its whole workspace is checked behind its feature too, and the raised
/// copy repeats the extra run.
#[test]
fn an_extra_run_falls_back_to_the_workspace_and_is_raised_too() {
    if !have_rust() {
        return;
    }
    let ma = format!("{}[features]\nmore = []\n\n[dependencies]\nc = {{ path = \"../c\" }}\n", manifest("a", "2021", Some("1.85")));
    let mb = format!("{}[dependencies]\nc = {{ path = \"../c\", features = [\"x\"] }}\n", manifest("b", "2024", Some("1.100")));
    let mc = format!("{}[features]\nx = []\n", manifest("c", "2024", Some("1.85")));
    let lib = "#[cfg(feature = \"more\")]\npub mod more;\npub fn b() -> u32 {\n    c::gated()\n}\n";
    let base = [
        ("Cargo.toml", "[workspace]\nresolver = \"3\"\nmembers = [\"a\", \"b\", \"c\"]\n"),
        ("a/Cargo.toml", &ma[..]),
        ("a/src/lib.rs", lib),
        ("a/src/more.rs", TRIVIAL),
        ("b/Cargo.toml", &mb[..]),
        ("b/src/lib.rs", TRIVIAL),
        ("c/Cargo.toml", &mc[..]),
        ("c/src/lib.rs", "#[cfg(feature = \"x\")]\npub fn gated() -> u32 {\n    1\n}\n"),
    ];
    let code = "pub fn chained(a: Option<u32>, b: bool) -> u32 {\n    if let Some(x) = a {\n        if b {\n            return x;\n        }\n    }\n    a.map(|v| v + 1).unwrap_or(0)\n}\n";
    let r = repo("extra-ws", &base, &[("a/src/more.rs", code)]);
    let (_, v) = gate_last_commit(&r.0, "rust");
    assert_eq!(stack(&v, "rust")["unscanned"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(findings(&v, "a/src/more.rs", "map_unwrap_or").len(), 1, "{v}");
    let raised = findings(&v, "a/src/more.rs", "collapsible_if");
    assert_eq!((raised.len(), raised[0]["kind"].as_str()), (1, Some("needs-newer")), "{v}");
}

/// `X == width` is no old construct: ruff's SIM300 takes an upper-case name for
/// a constant and wanted the operands swapped, with high confidence.
#[test]
fn the_order_of_a_comparison_is_no_finding() {
    if !have_python() {
        return;
    }
    let r = repo("yoda", &[("a.py", "x = 1\n")], &[("a.py", "def f(X, width):\n    return (X == width) * 1.0, 0 == width, str(\"a\")\n")]);
    let (_, v) = scan_with(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python"], &[]);
    assert_eq!((findings(&v, "a.py", "SIM300").len(), findings(&v, "a.py", "UP018").len()), (0, 1), "{v}");
}
