//! End-to-end runs on tiny repositories built at test time from
//! `tests/fixtures/<stack>/{base,change}`: `base` is the first commit,
//! `change` is overlaid as the second. Marker comments in `change` say what
//! must be found: `OLD:<rule part>:<kind>` on a line needs such a finding,
//! `DECOY` and `UNCHANGED` lines must have none. A stack whose tool is not
//! installed reports `skipped` and the test passes with a note.

mod common;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// The Rust stack's target-dir cache: a sibling of the test repository,
/// removed with it (never inside it: the repo must stay clean).
fn cache_for(repo: &Path) -> PathBuf {
    PathBuf::from(format!("{}-cache", repo.display()))
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

struct TempRepo(PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir_all(cache_for(&self.0));
    }
}

#[test]
fn init_writes_starter_workflow() {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-init-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir);
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["init", "--repo"]).arg(&guard.0).output().expect("modern-tara");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let workflow = fs::read_to_string(guard.0.join(".github/workflows/modern-tara.yml")).unwrap();
    assert!(workflow.ends_with(&format!("      - uses: bingoweb/modern-tara@v{}\n", env!("CARGO_PKG_VERSION"))));
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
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

fn repo(stack: &str) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-{stack}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    copy_tree(&fixtures().join(stack).join("base"), &dir);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "base"]);
    copy_tree(&fixtures().join(stack).join("change"), &dir);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "change"]);
    guard
}

fn scan(dir: &Path, extra: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .arg("--quiet")
        .env("MODERN_TARA_CACHE", cache_for(dir))
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("modern-tara");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap_or(-1), v)
}

/// `name` on PATH, else where the install scripts or cargo put it.
fn installed(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let home = std::env::home_dir().unwrap_or_default();
    let path: Vec<PathBuf> = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect());
    path.into_iter().chain([home.join(".local").join("bin"), home.join(".cargo").join("bin")]).map(|d| d.join(&file)).find(|p| p.is_file())
}

/// Like `scan`, for runs that may fail before a report exists: the exit
/// code, stdout and stderr as text (no `--quiet`, so stderr has the summary).
fn scan_raw(dir: &Path, extra: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .env("MODERN_TARA_CACHE", cache_for(dir))
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("modern-tara");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// A one-commit Python repository: `pyproject.toml` with `requires` and `app.py`.
fn python_repo(name: &str, requires: &str, code: &str) -> TempRepo {
    python_repo_with(name, requires, code, &[])
}

/// `python_repo` plus `extra` (path, content) files in the same commit.
fn python_repo_with(name: &str, requires: &str, code: &str, extra: &[(&str, &str)]) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    fs::write(dir.join("pyproject.toml"), format!("[project]\nname = \"gate\"\nversion = \"0\"\nrequires-python = \"{requires}\"\n")).unwrap();
    fs::write(dir.join("app.py"), code).unwrap();
    for (path, content) in extra {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "one"]);
    guard
}

/// `(file, line, marker)` for every marker in the `change` tree.
fn markers(stack: &str) -> Vec<(String, u32, String)> {
    let root = fixtures().join(stack).join("change");
    let mut out = Vec::new();
    let mut stack_dirs = vec![root.clone()];
    while let Some(d) = stack_dirs.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack_dirs.push(e.path());
                continue;
            }
            let rel = e.path().strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            for (i, line) in fs::read_to_string(e.path()).unwrap().lines().enumerate() {
                let n = u32::try_from(i + 1).unwrap();
                if let Some(at) = line.find("OLD:") {
                    let m = line[at + 4..].split([' ', '*']).next().unwrap().to_string();
                    out.push((rel.clone(), n, m));
                } else if line.contains("DECOY") || line.contains("UNCHANGED") {
                    out.push((rel.clone(), n, String::new()));
                }
            }
        }
    }
    out
}

/// Runs the fixture of `stack` and checks every marker.
fn check(stack: &str) {
    check_fixture(stack, stack);
}

/// Like `check`, for fixture folder `fixture` scanned as `stack`; returns
/// the stack's report (`None` when its tool is missing).
fn check_fixture(fixture: &str, stack: &str) -> Option<Value> {
    check_fixture_doc(fixture, stack).map(|(report, _)| report)
}

/// `check_fixture` that also returns the whole JSON document.
fn check_fixture_doc(fixture: &str, stack: &str) -> Option<(Value, Value)> {
    let r = repo(fixture);
    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", stack]);
    let report = v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == stack).cloned().expect("stack report");
    if report["status"] == "skipped" {
        eprintln!("{stack}: skipped ({})", report["message"]);
        return None;
    }
    assert_eq!(report["status"], "ok", "{stack}: {}", report["message"]);
    let findings = v["findings"].as_array().unwrap();
    let mut problems = Vec::new();
    for (file, line, marker) in markers(fixture) {
        let here: Vec<&Value> = findings.iter().filter(|f| f["file"] == file.as_str() && f["line"] == line).collect();
        if marker.is_empty() {
            if !here.is_empty() {
                problems.push(format!("{file}:{line} should be clean, got {:?}", here.iter().map(|f| f["rule"].clone()).collect::<Vec<_>>()));
            }
            continue;
        }
        let (rule, kind) = marker.rsplit_once(':').unwrap();
        if !here.iter().any(|f| f["rule"].as_str().unwrap().contains(rule) && f["kind"] == kind) {
            problems.push(format!(
                "{file}:{line} wants {rule} ({kind}), got {:?}",
                here.iter().map(|f| format!("{} {}", f["rule"], f["kind"])).collect::<Vec<_>>()
            ));
        }
        if kind == "needs-newer" && !here.iter().any(|f| f["upgrade"].is_object()) {
            problems.push(format!("{file}:{line} needs-newer without upgrade"));
        }
    }
    assert!(problems.is_empty(), "{stack}:\n{}\n{}", problems.join("\n"), serde_json::to_string_pretty(&v).unwrap());
    assert_eq!(code, 1, "findings mean exit 1");
    // Nothing written into the scanned repository (no obj/, caches, reports).
    let status = Command::new("git").args(["status", "--porcelain", "--ignored", "--untracked-files=all"]).current_dir(&r.0).output().unwrap();
    assert!(status.stdout.is_empty(), "{stack} wrote into the repo: {}", String::from_utf8_lossy(&status.stdout));
    Some((report, v))
}

#[test]
fn python_fixture() {
    check("python");
}

/// The confidences of `rule` among the findings of a report.
fn confidences<'a>(v: &'a Value, rule: &str) -> Vec<&'a str> {
    v["findings"].as_array().unwrap().iter().filter(|f| f["rule"].as_str().is_some_and(|r| r.contains(rule))).filter_map(|f| f["confidence"].as_str()).collect()
}

/// ruff's shortening families: `high` only where ruff's own fix is `safe`,
/// else `low`; every selected code is listed in `rules`.
#[test]
fn python_shortening_rules_are_high_only_with_a_safe_fix() {
    let Some((report, v)) = check_fixture_doc("python", "python") else { return };
    assert_eq!(confidences(&v, "PLR1736"), ["high"]);
    assert_eq!(confidences(&v, "RUF015"), ["low"]);
    assert_eq!(confidences(&v, "C411"), ["low"]);
    assert_eq!(confidences(&v, "PERF102"), ["low"]);
    // The older families too: PTH118 has no fix (`Path` is not a `str`), so `low`.
    assert_eq!(confidences(&v, "PTH118"), ["low"]);
    let rules: Vec<&str> = report["rules"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for id in ["PERF101", "PERF102", "PERF401", "PERF403", "C4", "RUF005", "RUF015", "RUF017", "PLR1714", "PLR1730", "PLR1733", "PLR1736", "FLY002"] {
        assert!(rules.contains(&id), "{id} in {rules:?}");
    }
}

/// ruff downgrades a fix to unsafe when a comment sits inside it, so the
/// `safe` case (PLR1730, `max()`) is scanned in code with no comment.
#[test]
fn python_safe_fix_is_high_and_an_unsafe_one_low() {
    let code = "def clamp(items):
    limit = 0
    if limit < 3:
        limit = 3
    return list(items)[0], limit
";
    let r = python_repo("shorter-safe", ">=3.12", code);
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(confidences(&v, "PLR1730"), ["high"], "{v}");
    assert_eq!(confidences(&v, "RUF015"), ["low"], "{v}");
}

#[test]
fn rust_fixture() {
    check("rust");
}

/// clippy's shortening lints: `high` only when its suggestion is
/// `MachineApplicable`; `explicit_counter_loop` is `MaybeIncorrect`, so `low`.
#[test]
fn rust_shortening_lints_are_high_only_when_machine_applicable() {
    let Some((report, v)) = check_fixture_doc("rust", "rust") else { return };
    for lint in ["filter_next", "map_clone", "len_zero", "bool_comparison", "needless_bool", "unnecessary_fold", "redundant_closure", "collapsible_else_if"] {
        let got = confidences(&v, &format!("clippy::{lint}"));
        assert!(!got.is_empty() && got.iter().all(|c| *c == "high"), "{lint}: {got:?}");
    }
    assert_eq!(confidences(&v, "clippy::explicit_counter_loop"), ["low"]);
    // The older lints keep `high`.
    let old = confidences(&v, "clippy::uninlined_format_args");
    assert!(!old.is_empty() && old.iter().all(|c| *c == "high"), "{old:?}");
    let rules: Vec<&str> = report["rules"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for lint in ["filter_next", "iter_nth_zero", "single_char_pattern", "unnecessary_lazy_evaluations", "redundant_closure"] {
        assert!(rules.contains(&format!("clippy::{lint}").as_str()), "{lint} in {rules:?}");
    }
    // Its fix is longer and clashes with redundant_closure: not run, never reported.
    assert!(!rules.contains(&"clippy::option_map_unit_fn"), "{rules:?}");
    assert_eq!(confidences(&v, "clippy::option_map_unit_fn"), Vec::<&str>::new());
}

/// Edition 2021 + rust-version 1.70: let chains (`collapsible_if`), `LazyLock`
/// and `Duration::from_mins` only show up as needs-newer.
#[test]
fn rust_raised_pass_fixture() {
    let Some(report) = check_fixture("rust-raised", "rust") else { return };
    let message = report["message"].as_str().unwrap();
    assert!(message.contains("raised copy (edition 2024, rust-version 1.100) compiled"), "{message}");
}

/// The csharp fixture targets net8.0; with SDK 11 installed the stack must
/// not claim the .NET 11 SDK is missing. A8: the report lists the IDE/CA ids.
#[test]
fn csharp_fixture() {
    let Some((report, v)) = check_fixture_doc("csharp", "csharp") else { return };
    // CA1866's fix swaps a culture-aware comparison for an ordinal one: a warning only.
    assert_eq!(confidences(&v, "CA1866"), ["low"]);
    for id in ["CA1865", "CA1847", "IDE0074", "CA1858"] {
        assert_eq!(confidences(&v, id), ["high"], "{id}");
    }
    let sdks = Command::new(installed("dotnet").unwrap()).arg("--list-sdks").output().unwrap();
    let has_11 = String::from_utf8_lossy(&sdks.stdout).lines().any(|l| l.split('.').next().and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| m >= 11));
    let message = report["message"].as_str().unwrap();
    if has_11 {
        assert!(!message.contains("need the .NET 11 SDK"), "SDK 11 is installed: {message}");
    }
    let rules: Vec<&str> = report["rules"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for id in [
        "IDE0090",
        "IDE0300",
        "CA1510",
        "SYSLIB1045",
        "csharp-new-random",
        "IDE0074",
        "IDE0031",
        "IDE0029",
        "IDE0030",
        "IDE0270",
        "CA1829",
        "CA1865",
        "CA1866",
        "CA1847",
        "CA1858",
        "CA1872",
    ] {
        assert!(rules.contains(&id), "{id} in {rules:?}");
    }
}

#[test]
fn js_and_ts_fixture() {
    check("js");
}

/// css/prefer-logical-properties: kept for horizontal physical properties
/// and values; `width`, `top`, `vh` dropped. Every finding is low: neither
/// @eslint/css nor stylelint has a fix, and a logical property is the
/// physical one only in a left-to-right, horizontal writing mode.
#[test]
fn css_fixture() {
    let Some((report, v)) = check_fixture_doc("css", "css") else { return };
    let line = |n: u64| -> Vec<(String, String)> {
        v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["line"] == n)
            .map(|f| (f["rule"].as_str().unwrap().to_string(), f["confidence"].as_str().unwrap().to_string()))
            .collect()
    };
    let low = ("css/prefer-logical-properties".to_string(), "low".to_string());
    assert_eq!(line(12), vec![low.clone()], "{v}");
    assert_eq!(line(13), vec![low.clone(), low.clone(), low.clone()], "{v}");
    assert_eq!(line(14), vec![low], "{v}");
    let rules: Vec<&str> = report["rules"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for id in ["css/prefer-logical-properties", "color-function-notation", "plugin/use-baseline"] {
        assert!(rules.contains(&id), "{id} in {rules:?}");
    }
}

#[test]
fn powershell_fixture() {
    check("powershell");
}

/// go 1.21: `interface{}` is modern, `strings.Split` ranges need 1.24, the
/// three-clause loop 1.22 and the ioutil inline the toolchain's own Go; the
/// Linux-only file is found by the GOOS=linux pass on other hosts. Skipped
/// (the stack says why) when Go 1.26 or newer is not installed.
#[test]
fn go_fixture() {
    let Some((report, v)) = check_fixture_doc("go", "go") else { return };
    let tool = report["tool"].as_str().unwrap();
    assert!(tool.ends_with(" cmd/fix"), "{tool}");
    let message = report["message"].as_str().unwrap();
    if !cfg!(target_os = "linux") {
        assert!(message.contains("GOOS=linux pass analysed 1 file(s)"), "{message}");
    }
    assert!(message.contains("never builds tools/gen.go"), "{message}");
    assert_eq!(report["pins"]["go"]["text.go"], "1.21 (go.mod)");
    let findings = v["findings"].as_array().unwrap();
    let find = |rule: &str| findings.iter().find(|f| f["rule"] == rule).unwrap_or_else(|| panic!("no {rule}: {v}"));
    let to = |rule: &str| -> String {
        let f = find(rule);
        assert_eq!(f["upgrade"]["pin"], "go.mod go", "{f}");
        f["upgrade"]["to"].as_str().unwrap().to_string()
    };
    assert_eq!(to("go/rangeint"), "1.22");
    assert_eq!(to("go/stringsseq"), "1.24");
    assert_eq!(to("go/omitzero"), "1.24");
    assert_eq!(find("go/omitzero")["confidence"], "low", "omitzero changes encoding/json output");
    assert_eq!(to("go-math-rand-v2"), "1.22");
    // std calls the inliner migrates: one catalogue finding each. The only
    // go/inline findings are the non-std callees declared with go1.24, one of
    // them on a line a low catalogue rule (ioutil.ReadDir) also matched.
    let inline: Vec<&Value> = findings.iter().filter(|f| f["rule"] == "go/inline").collect();
    assert_eq!(inline.len(), 2, "{inline:?}");
    for f in &inline {
        assert_eq!((f["kind"].as_str(), f["upgrade"]["to"].as_str()), (Some("needs-newer"), Some("1.24")), "{f}");
    }
    let readdir = find("go-ioutil-readdir");
    assert!(inline.iter().any(|f| f["line"] == readdir["line"]), "the low rule's line keeps its go/inline: {v}");
    let read_line = findings.iter().filter(|f| f["file"] == "text.go" && f["rule"] == "go-ioutil-io-os").collect::<Vec<_>>();
    assert_eq!(read_line.len(), 1, "{v}");
    let line = read_line[0]["line"].clone();
    let here: Vec<&Value> = findings.iter().filter(|f| f["file"] == "text.go" && f["line"] == line).collect();
    assert_eq!(here.len(), 1, "one finding on the ioutil.ReadAll line: {here:?}");
    assert_eq!((here[0]["kind"].as_str(), here[0]["confidence"].as_str()), (Some("modern"), Some("high")));
}

/// A go.work with two modules (`app` go 1.22, `lib` go 1.16): `app` imports
/// `lib` through the workspace, and an untouched package of `app` embeds a
/// folder git does not track. Both changes are found and nothing fails.
#[test]
fn go_workspace_fixture() {
    let Some((report, v)) = check_fixture_doc("go-work", "go") else { return };
    let message = report["message"].as_str().unwrap();
    assert!(!message.contains("failed"), "{message}");
    let lib: Vec<&Value> = v["findings"].as_array().unwrap().iter().filter(|f| f["file"] == "lib/lib.go").collect();
    assert_eq!(lib.len(), 1, "go 1.16: ioutil.ReadAll is one modern high finding, no needs-newer: {lib:?}");
    assert_eq!((lib[0]["rule"].as_str(), lib[0]["kind"].as_str(), lib[0]["confidence"].as_str()), (Some("go-ioutil-io-os"), Some("modern"), Some("high")));
    assert_eq!(report["pins"]["go"]["lib/lib.go"], "1.16 (lib/go.mod)");
    // The raised copy raises go.work too and runs without -mod=mod in a workspace.
    assert!(message.contains("app: raised copy (go "), "{message}");
    let seq = v["findings"].as_array().unwrap().iter().find(|f| f["file"] == "app/main.go" && f["rule"] == "go/stringsseq").unwrap_or_else(|| panic!("{v}"));
    assert_eq!((seq["kind"].as_str(), seq["upgrade"]["to"].as_str()), (Some("needs-newer"), Some("1.24")), "{seq}");
}

/// A change to a package whose `//go:embed` target git does not track leaves
/// that package out (named in `message`); the other changed package is analysed.
#[test]
fn go_package_go_cannot_load_is_left_out_not_fatal() {
    let r = files_repo(
        "go-embed",
        &[("go.mod", "module example.com/e\n\ngo 1.21\n"), (".gitignore", "web/dist/\n")],
        &[("web/web.go", "package web\n\nimport \"embed\"\n\n//go:embed dist\nvar FS embed.FS\n"), ("api/api.go", "package api\n\nfunc F(v interface{}) {}\n")],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go"]);
    let Some(report) = go_report(&v) else { return };
    let message = report["message"].as_str().unwrap();
    assert_eq!(report["status"], "ok", "{message}");
    assert!(message.contains("example.com/e/web not analysed") && message.contains("pattern dist: no matching files found"), "{message}");
    assert!(message.contains("build them before the scan"), "{message}");
    assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == "api/api.go" && f["rule"] == "go/any"), "{v}");
}

/// The only changed package type-checks on Linux alone (`log/syslog` has no
/// constants on Windows): the host pass fails, the GOOS=linux pass finds it.
#[test]
fn go_package_that_type_checks_only_on_linux_is_retried_there() {
    let r = files_repo(
        "go-syslog",
        &[("go.mod", "module example.com/m\n\ngo 1.21\n")],
        &[("svc/svc.go", "package svc\n\nimport \"log/syslog\"\n\nvar Level = syslog.LOG_INFO\n\nfunc F(v interface{}) {}\n")],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == "svc/svc.go" && f["line"] == 7 && f["rule"] == "go/any"), "{v}");
}

/// A changed unconstrained package imports a Linux-only internal package: go
/// cannot load it on other hosts, so the GOOS=linux pass analyses it, alone
/// and next to a portable change.
#[test]
fn go_package_importing_linux_only_code_is_retried_on_linux() {
    let base = [
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        ("lnx/lnx.go", "//go:build linux\n\npackage lnx\n\n// Name is Linux-only.\nfunc Name() string { return \"lnx\" }\n"),
    ];
    let svc = ("svc/svc.go", "package svc\n\nimport \"example.com/m/lnx\"\n\nvar N = lnx.Name\n\nfunc F(v interface{}) {}\n");
    let api = ("api/api.go", "package api\n\nfunc G(v interface{}) {}\n");
    for (name, change) in [("go-lnx", vec![svc]), ("go-lnx-api", vec![svc, api])] {
        let r = files_repo(name, &base, &change);
        let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go"]);
        let Some(report) = go_report(&v) else { return };
        assert_eq!(report["status"], "ok", "{name}: {}", report["message"]);
        for (file, _) in &change {
            assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == *file && f["rule"] == "go/any"), "{name}: {file}: {v}");
        }
    }
}

/// Without the catalogue (a home with no rules/go.yml), a std call the
/// inliner refuses below the toolchain's go line is one `modern` finding.
#[test]
fn go_std_inline_without_a_rule_is_modern_with_its_note() {
    let r = files_repo(
        "go-std-inline",
        &[("go.mod", "module example.com/s\n\ngo 1.21\n")],
        &[("a.go", "package s\n\nimport (\n\t\"io\"\n\t\"io/ioutil\"\n)\n\nfunc R(r io.Reader) []byte { b, _ := ioutil.ReadAll(r); return b }\n")],
    );
    let home = PathBuf::from(format!("{}-home", r.0.display()));
    fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--range", "HEAD~1..HEAD", "--stacks", "go", "--quiet", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_HOME", &home)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&home);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    if go_report(&v).is_none() {
        return;
    }
    let findings = v["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{v}");
    let f = &findings[0];
    assert_eq!((f["rule"].as_str(), f["kind"].as_str(), f["confidence"].as_str()), (Some("go/inline"), Some("modern"), Some("high")), "{f}");
    assert!(f["message"].as_str().unwrap().contains("std replacement exists; go fix applies it once the go line reaches"), "{f}");
}

/// `--timeout` is one budget for all go calls: one second is not enough for
/// the fixture's passes, so the stack fails and says it timed out. An empty
/// build cache makes go compile the standard library first: with the cache
/// the earlier go tests left, a fast runner finished in 0.95s.
#[test]
fn go_timeout_is_one_budget_and_fails_the_stack() {
    let r = repo("go");
    let cache = r.0.join(".git").join("empty-gocache");
    fs::create_dir_all(&cache).unwrap();
    let cache = cache.display().to_string();
    let (code, v, _) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--timeout", "1"], &[("GOCACHE", cache.as_str())]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("timed out after 1s"), "{v}");
    assert_ne!(code, 0);
}

/// A repository from `(path, contents)` pairs: `base` as the first commit and,
/// when `change` is not empty, `change` as the second.
fn files_repo(name: &str, base: &[(&str, &str)], change: &[(&str, &str)]) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    let write = |files: &[(&str, &str)]| {
        for (p, body) in files {
            let f = dir.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
    };
    write(base);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "base"]);
    if !change.is_empty() {
        write(change);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "--no-verify", "-m", "change"]);
    }
    guard
}

fn go_report(v: &Value) -> Option<Value> {
    let report = v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == "go").cloned().expect("go report");
    if report["status"] == "skipped" {
        eprintln!("go: skipped ({})", report["message"]);
        return None;
    }
    Some(report)
}

/// The user's environment cannot change the run: GOOS/GOARCH (a linux/386
/// GOEXE has no `.exe`, darwin/386 does not exist), GOFLAGS, GO111MODULE,
/// GOWORK and GOTOOLCHAIN are all replaced for every go call.
#[test]
fn go_ignores_the_users_go_environment() {
    let r = files_repo(
        "go-env",
        &[
            ("go.mod", "module example.com/env\n\ngo 1.21\n"),
            ("a.go", "package env\n\nfunc F(v interface{}) {}\n"),
            ("d.go", "//go:build darwin\n\npackage env\n\nfunc G(v interface{}) {}\n"),
        ],
        &[],
    );
    let bogus_work = r.0.join("missing").join("go.work");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--all-lines", "--stacks", "go", "--quiet", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .env("GOOS", "linux")
        .env("GOARCH", "386")
        .env("GOFLAGS", "-mod=vendor")
        .env("GO111MODULE", "off")
        .env("GOWORK", &bogus_work)
        .env("GOTOOLCHAIN", "go1.99.0")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    let report = v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == "go").cloned().expect("go report");
    let message = report["message"].as_str().unwrap_or_default();
    if report["status"] == "skipped" && (message.starts_with("go not found") || message.contains("has no `go fix` modernizers")) {
        eprintln!("go: skipped ({message})");
        return;
    }
    assert_eq!(report["status"], "ok", "{message}");
    for (file, line) in [("a.go", 3), ("d.go", 5)] {
        assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["line"] == line && f["rule"] == "go/any"), "{file}:{line}: {v}");
    }
}

/// A change only under `vendor/` is never analysed: ast-grep included.
#[test]
fn go_vendored_change_does_not_stop_the_gate() {
    let dep = |body: &str| {
        format!("package dep\n\nimport (\n\t\"io\"\n\t\"io/ioutil\"\n\t\"sort\"\n)\n\nvar W io.Writer = ioutil.Discard\n\nfunc S(x []string) {{\n{body}}}\n")
    };
    let r = files_repo(
        "go-vendor",
        &[
            ("go.mod", "module example.com/v\n\ngo 1.21\n\nrequire example.com/dep v1.0.0\n"),
            ("main.go", "package main\n\nimport _ \"example.com/dep\"\n\nfunc main() {}\n"),
            ("vendor/modules.txt", "# example.com/dep v1.0.0\n## explicit\nexample.com/dep\n"),
            ("vendor/example.com/dep/dep.go", &dep("")),
        ],
        &[("vendor/example.com/dep/dep.go", &dep("\tsort.Strings(x)\n"))],
    );
    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(v["findings"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(code, 0, "{v}");
}

/// A changed file only a build tag or another GOOS includes is analysed by an
/// extra pass (`-tags`, `GOOS=freebsd`), never left unscanned; `ignore` stays out.
#[test]
fn go_files_behind_tags_or_other_goos_are_analysed() {
    let any = |pkg: &str| format!("package {pkg}\n\nfunc F(v interface{{}}) {{}}\n");
    let r = files_repo(
        "go-tags",
        &[("go.mod", "module example.com/t\n\ngo 1.21\n"), ("a.go", "package t\n")],
        &[
            ("it/it.go", &format!("//go:build integration\n\n{}", any("it"))),
            ("tools/tools.go", &format!("//go:build tools\n\n{}", any("tools"))),
            ("bsd/x_freebsd.go", &any("bsd")),
            ("gen/gen.go", &format!("//go:build ignore\n\n{}", any("main"))),
        ],
    );
    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    for file in ["it/it.go", "tools/tools.go", "bsd/x_freebsd.go"] {
        assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["rule"] == "go/any"), "{file}: {v}");
    }
    assert_eq!(unscanned(&v, "go"), vec![], "{v}");
    assert_eq!(code, 1, "findings, not a false stop: {v}");
}

/// More than three extra (GOOS, tags) passes per module: the files beyond the
/// cap are unscanned and the reason says so.
#[test]
fn go_extra_passes_are_capped_at_three() {
    let any = |tag: &str| format!("//go:build {tag}\n\npackage t\n\nfunc F{tag}(v interface{{}}) {{}}\n");
    let files: Vec<(String, String)> = (1..=4).map(|i| (format!("t{i}.go"), any(&format!("t{i}")))).collect();
    let change: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let r = files_repo("go-cap", &[("go.mod", "module example.com/c\n\ngo 1.21\n"), ("a.go", "package t\n")], &change);
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    let list = unscanned(&v, "go");
    assert_eq!(list.len(), 1, "{v}");
    assert_eq!(list[0].0, "t4.go");
    assert!(list[0].1.contains("more than 3 extra"), "{list:?}");
    let analysed = v["findings"].as_array().unwrap().iter().filter(|f| f["rule"] == "go/any").count();
    assert_eq!(analysed, 3, "{v}");
}

/// A go line newer than the toolchain is an error with the reason, never a download.
#[test]
fn go_module_newer_than_the_toolchain_is_an_error() {
    let r = files_repo("go-new", &[("go.mod", "module example.com/n\n\ngo 1.99\n"), ("a.go", "package n\n\nfunc F(v interface{}) {}\n")], &[]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "go"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("never downloads a toolchain"), "{v}");
    assert_eq!(code, 2);
}

#[test]
fn plain_folder_with_files_and_all_lines() {
    let dir = std::env::temp_dir().join(format!("mt-test-plain-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    fs::write(dir.join("bench.py"), "import os\nx = str('a')\n").unwrap();
    let (code, v) = scan(&guard.0, &["--files", "bench.py", "--all-lines"]);
    assert_eq!(v["change"]["mode"], "files");
    let report = &v["stacks"][0];
    if report["status"] == "skipped" {
        eprintln!("js: skipped ({})", report["message"]);
        return;
    }
    assert!(v["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "UP018" && f["line"] == 2), "{v}");
    assert_eq!(code, 1);
    let entries: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(entries.len(), 1, "plain folder gained files: {entries:?}");
}

/// Turkish names: a folder with `ş`, a file with `İ` (lowercase is longer
/// in bytes) given as an absolute path. Used to panic on a byte cut.
#[test]
fn turkish_absolute_files_path_in_plain_folder() {
    let dir = std::env::temp_dir().join(format!("mt-rev-ş-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    let file = dir.join("İİ.py");
    fs::write(&file, "import os\nx = str('a')\n").unwrap();
    let file_arg = file.to_string_lossy().into_owned();
    let (code, v) = scan(&guard.0, &["--files", &file_arg, "--all-lines"]);
    assert_ne!(code, 101);
    assert_eq!(v["stacks"][0]["files"][0], "İİ.py", "{v}");
}

/// Probes run from a neutral folder: a bogus rust-toolchain.toml in the
/// caller's folder must not make rustup install or fail.
#[test]
fn version_ignores_callers_toolchain_file() {
    let dir = std::env::temp_dir().join(format!("mt-toolchain-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir);
    fs::write(guard.0.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.0.0-modern-tara-bogus\"\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).arg("--version").current_dir(&guard.0).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let rustc = text.lines().find(|l| l.trim_start().starts_with("rustc ")).unwrap_or_default();
    if rustc.contains("not found") {
        return;
    }
    assert!(rustc.contains("rustc 1.") && !rustc.contains("bogus") && !rustc.contains("failed"), "{text}");
}

/// The tool's own sources use the modern forms it reports.
#[test]
fn own_sources_have_no_strip_unwrap_or_and_no_regex_replace() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(exe) = installed("ast-grep") {
        let out = Command::new(exe)
            .args(["scan", "--config", "sgconfig.yml", "--filter", "rust-strip-unwrap-or-trim", "--json=stream", "src"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    }
    for f in ["js/modern-tara.mjs", "js/modern-tara.eslint.mjs"] {
        let text = fs::read_to_string(root.join(f)).unwrap();
        // `p.replace(/\\/g, '/')` is unicorn prefer-string-replace-all.
        assert!(!text.contains(r"replace(/\\/g"), "{f} still uses a regex replace instead of replaceAll");
    }
}

/// `--repo <subdir>` spelled in another case still limits to that subdir
/// (Windows: paths ignore case there, so `SUB` is the folder `sub`).
#[cfg(windows)]
#[test]
fn repo_subdir_in_other_case_limits_files() {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-subdir-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("sub")).unwrap();
    let guard = TempRepo(dir.clone());
    for f in ["top.py", "sub/a.py"] {
        fs::write(dir.join(f), "import os\nx = str('a')\n").unwrap();
    }
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "one"]);
    let (code, v) = scan(&guard.0.join("SUB"), &["--all-lines", "--stacks", "python"]);
    assert_eq!(v["stacks"][0]["files"], serde_json::json!(["sub/a.py"]), "{v}");
    if v["stacks"][0]["status"] == "ok" {
        assert_eq!(code, 1);
    }
}

#[test]
fn not_a_repo_without_all_lines_is_a_tool_error() {
    let dir = std::env::temp_dir().join(format!("mt-test-norepo-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir);
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).arg("scan").arg("--repo").arg(&guard.0).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// A stand-in `git`: `--version` says 2.29.2, any other call goes to the
/// real git named in `MT_REAL_GIT`.
const OLD_GIT_SHIM: &str = r#"fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("git version 2.29.2");
        return;
    }
    let real = std::env::var_os("MT_REAL_GIT").expect("MT_REAL_GIT");
    let status = std::process::Command::new(real).args(&args).status().expect("the real git");
    std::process::exit(status.code().unwrap_or(1));
}
"#;

/// A git below 2.30 (no `rev-parse --end-of-options`) is refused before the
/// scan with a message that names the cause, and the run is exit 2: the first
/// `git` on PATH is a stand-in that reports 2.29.2 (built with rustc, so it is
/// an executable on Windows too, where a `git.exe` is found before any shim).
#[test]
fn a_git_older_than_2_30_is_refused_as_too_old() {
    let real = installed("git").expect("git is on PATH");
    let r = repo("python");
    let shims = PathBuf::from(format!("{}-old-git", r.0.display()));
    fs::create_dir_all(&shims).unwrap();
    let _shims = TempRepo(shims.clone());
    let source = shims.join("git_shim.rs");
    fs::write(&source, OLD_GIT_SHIM).unwrap();
    let exe = shims.join(format!("git{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let built = Command::new(rustc).args(["--edition", "2024", "-o"]).arg(&exe).arg(&source).current_dir(&shims).output().expect("rustc");
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    let path = std::env::join_paths(std::iter::once(shims.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--stacks", "python", "--repo"])
        .arg(&r.0)
        .env("PATH", path)
        .env("MT_REAL_GIT", &real)
        .env("MODERN_TARA_CACHE", cache_for(&r.0))
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("modern-tara");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("git 2.29 is too old: modern-tara needs git 2.30 or newer"), "{stderr}");
}

#[test]
fn clean_change_exits_zero_with_shape() {
    let r = repo("python");
    // Only the base commit's untouched line differs from nothing: scan the
    // index against HEAD, which is empty.
    let (code, v) = scan(&r.0, &["--staged"]);
    assert_eq!(code, 0, "{v}");
    for key in ["tool", "version", "repo", "change", "stacks", "findings"] {
        assert!(v.get(key).is_some(), "missing {key}");
    }
    assert_eq!(v["tool"], "modern-tara");
    assert_eq!(v["findings"].as_array().unwrap().len(), 0);
}

/// With `engines.node >=22` the `reduce` grouping is a plain `modern` finding.
#[test]
fn js_group_by_is_modern_on_node_22() {
    let r = repo("js");
    fs::write(
        r.0.join("package.json"),
        "{\n  \"name\": \"fixture-js\",\n  \"private\": true,\n  \"type\": \"commonjs\",\n  \"engines\": { \"node\": \">=22\" }\n}\n",
    )
    .unwrap();
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "raise node"]);
    let (_, v) = scan(&r.0, &["--range", "HEAD~2..HEAD", "--stacks", "js"]);
    let report = v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == "js").cloned().expect("stack report");
    if report["status"] == "skipped" {
        eprintln!("js: skipped ({})", report["message"]);
        return;
    }
    let found = v["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "unicorn/prefer-group-by" && f["kind"] == "modern");
    assert!(found, "{v}");
}

/// The confidence of `rule` on the first line of the js fixture file `file` that contains `needle`.
fn js_confidence_at(v: &Value, file: &str, needle: &str, rule: &str) -> String {
    let text = fs::read_to_string(fixtures().join("js").join("change").join(file)).unwrap();
    let line = u64::try_from(text.lines().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no {needle}")) + 1).unwrap();
    let found = v["findings"].as_array().unwrap().iter().find(|f| f["file"] == file && f["line"] == line && f["rule"] == rule);
    found.unwrap_or_else(|| panic!("{rule} at {file}:{line}: {v}"))["confidence"].as_str().unwrap().to_string()
}

/// unicorn's shortening rules: `high` only when `ESLint`'s message carries a
/// fix. `no-for-loop` (strings iterate by code point), `substring()` (its fix
/// is longer) and `no-array-sort`/`no-array-reverse` (no fix; with the Node
/// pin below 20 also `needs-newer`) are always `low`.
#[test]
fn js_shortening_rules_are_high_only_with_an_autofix() {
    let Some((report, v)) = check_fixture_doc("js", "js") else { return };
    let at = |needle: &str, rule: &str| js_confidence_at(&v, "src/index.js", needle, &format!("unicorn/{rule}"));
    assert_eq!(at("for (let i = 0", "no-for-loop"), "low");
    assert_eq!(at("[...[1, 2]]", "no-useless-spread"), "high");
    assert_eq!(at("nums.length - 1", "prefer-negative-index"), "high");
    assert_eq!(at("'abc'.substr(1, 2)", "prefer-string-slice"), "high");
    assert_eq!(at("'abc'.substring(1)", "prefer-string-slice"), "low");
    // Reported without a fix: the fix-gated rules must come out low.
    assert_eq!(at("'abc'.substr(...nums)", "prefer-string-slice"), "low");
    assert_eq!(at("of [...nums]", "no-useless-spread"), "low");
    for rule in ["no-array-sort", "no-array-reverse"] {
        let got = confidences(&v, &format!("unicorn/{rule}"));
        assert!(!got.is_empty() && got.iter().all(|c| *c == "low"), "{rule}: {got:?}");
    }
    let rules: Vec<&str> = report["rules"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for rule in ["no-for-loop", "no-useless-spread", "prefer-negative-index", "prefer-string-slice", "no-array-sort", "no-array-reverse"] {
        assert!(rules.contains(&format!("unicorn/{rule}").as_str()), "{rule} in {rules:?}");
    }
}

/// With Node 22 the two ES2023 rules are `modern` in JS, but a TypeScript
/// file whose tsconfig `target` is below ES2023 stays `needs-newer` (its
/// upgrade names the tsconfig); with `ESNext` it is `modern`.
#[test]
fn js_to_sorted_follows_the_es_target() {
    for (target, kind) in [("ES2022", "needs-newer"), ("ESNext", "modern")] {
        let r = repo("js");
        fs::write(
            r.0.join("package.json"),
            "{
  \"name\": \"fixture-js\",
  \"private\": true,
  \"type\": \"commonjs\",
  \"engines\": { \"node\": \">=22\" }
}
",
        )
        .unwrap();
        let tsconfig = format!(
            "{{
  \"compilerOptions\": {{ \"strict\": true, \"target\": \"{target}\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"noEmit\": true }},
  \"include\": [\"src/**/*.ts\"]
}}
"
        );
        fs::write(r.0.join("tsconfig.json"), tsconfig).unwrap();
        git(&r.0, &["add", "-A"]);
        git(&r.0, &["commit", "-q", "--no-verify", "-m", "raise node"]);
        let (_, v) = scan(&r.0, &["--range", "HEAD~2..HEAD", "--stacks", "js"]);
        if v["stacks"][0]["status"] == "skipped" {
            eprintln!("js: skipped ({})", v["stacks"][0]["message"]);
            return;
        }
        let of = |file: &str| -> Value {
            v["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["file"] == file && f["rule"] == "unicorn/no-array-sort")
                .cloned()
                .unwrap_or_else(|| panic!("{file}: {v}"))
        };
        let ts = of("src/types.ts");
        assert_eq!((ts["kind"].as_str(), ts["confidence"].as_str()), (Some(kind), Some("low")), "{target}: {ts}");
        if kind == "needs-newer" {
            assert_eq!(ts["upgrade"]["pin"], "tsconfig target", "{ts}");
        }
        let js = of("src/index.js");
        assert_eq!((js["kind"].as_str(), js["confidence"].as_str()), (Some("modern"), Some("low")), "{js}");
    }
}

/// `--gate`: a high-confidence `modern` finding stops the gate (exit 1).
#[test]
fn gate_stops_on_high_confidence_modern() {
    let r = python_repo("gate-high", ">=3.12", "import os\n\nx = str('a')\n");
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    if v["stacks"][0]["status"] != "ok" {
        eprintln!("python: {}", v["stacks"][0]["message"]);
        return;
    }
    let findings = v["findings"].as_array().unwrap();
    assert!(findings.iter().any(|f| f["kind"] == "modern" && f["confidence"] == "high"), "{v}");
    assert_eq!(code, 1, "{v}");
}

/// `--gate`: low-confidence and needs-newer findings are warnings (exit 0);
/// without `--gate` the same findings give exit 1.
#[test]
fn gate_passes_on_low_confidence_and_needs_newer() {
    let cases = [
        // `asyncio.gather` is a low-confidence catalogue heuristic (modern on 3.12).
        ("gate-low", ">=3.12", "import asyncio\n\n\nasync def both(a, b):\n    return await asyncio.gather(a, b)\n"),
        // `List[int]` needs Python 3.9 (UP006, UP035): needs-newer under >=3.8.
        ("gate-newer", ">=3.8", "from typing import List\n\n\ndef ints() -> List[int]:\n    return [1]\n"),
    ];
    for (name, requires, code_text) in cases {
        let r = python_repo(name, requires, code_text);
        let (gated, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
        if v["stacks"][0]["status"] != "ok" {
            eprintln!("python: {}", v["stacks"][0]["message"]);
            return;
        }
        let findings = v["findings"].as_array().unwrap();
        for f in findings {
            assert!(f["confidence"] == "high" || f["confidence"] == "low", "{f}");
            assert!(!(f["kind"] == "modern" && f["confidence"] == "high"), "{name}: unexpected gate finding {f}");
        }
        if name == "gate-newer" {
            assert!(findings.iter().any(|f| f["kind"] == "needs-newer"), "{v}");
        }
        if let Some(f) = findings.iter().find(|f| f["rule"] == "python-asyncio-gather") {
            assert_eq!((f["kind"].as_str(), f["confidence"].as_str()), (Some("modern"), Some("low")), "{f}");
        } else if name == "gate-low" && installed("ast-grep").is_some() {
            panic!("ast-grep is installed but python-asyncio-gather is missing: {v}");
        }
        assert_eq!(gated, 0, "{name}: {v}");
        let (plain, _) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
        assert_eq!(plain, i32::from(!findings.is_empty()), "{name}: without --gate every finding counts");
    }
}

const OLD_STR: &str = "import os\n\nx = str('a')\n";
const STR_RULE: &str = "UP018";

fn waiver_file(extra: &str) -> String {
    format!("[[waiver]]\nrule = \"{STR_RULE}\"\npaths = [\"*.py\"]\nreason = \"legacy paths\"\ncard = \"MT7\"\n{extra}")
}

/// Whether the python stack of a `--stacks python` run did not run (tool missing).
fn python_unusable(v: &Value) -> bool {
    let stack = &v["stacks"][0];
    let skipped = stack["status"] != "ok";
    if skipped {
        eprintln!("python: {}", stack["message"]);
    }
    skipped
}

fn rules_of(list: &Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|f| f["rule"].as_str().unwrap().to_string()).collect()
}

fn warnings_of(v: &Value) -> Vec<String> {
    v["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).collect()
}

#[test]
fn waiver_takes_a_finding_out_of_the_count() {
    let r = python_repo_with("waive", ">=3.12", OLD_STR, &[("modern-tara.toml", &waiver_file(""))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(v["findings"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(rules_of(&v["waived"]), vec![STR_RULE], "{v}");
    assert_eq!(v["waived"][0]["waiver"], serde_json::json!({"index": 1, "rule": STR_RULE, "reason": "legacy paths", "card": "MT7"}));
    assert_eq!(v["waived"][0]["file"], "app.py");
    assert_eq!(code, 0, "{v}");
    let (gated, _) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    assert_eq!(gated, 0);
    assert_eq!(v["waivers"]["file"], "modern-tara.toml");
    let entry = &v["waivers"]["entries"][0];
    assert_eq!((entry["matched"].as_u64(), entry["status"].as_str()), (Some(1), Some("active")), "{v}");
    assert!(warnings_of(&v).is_empty(), "{v}");
    let (_, _, stderr) = scan_raw(&r.0, &["--all-lines", "--stacks", "python"]);
    assert!(stderr.contains("modern-tara: 0 findings, 1 waived in "), "{stderr}");
}

#[test]
fn expired_waiver_counts_again_with_a_warning() {
    let r = python_repo_with("expired", ">=3.12", OLD_STR, &[("modern-tara.toml", &waiver_file("expires = \"2020-01-01\"\n"))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(rules_of(&v["findings"]), vec![STR_RULE], "{v}");
    assert_eq!(v["waived"].as_array().unwrap().len(), 0);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["waivers"]["entries"][0]["status"], "expired");
    assert_eq!(v["waivers"]["entries"][0]["expires"], "2020-01-01");
    assert_eq!(warnings_of(&v), vec![format!("waiver 1 ({STR_RULE}) expired on 2020-01-01 (card MT7); its findings count again")]);
    let (_, _, stderr) = scan_raw(&r.0, &["--all-lines", "--stacks", "python"]);
    assert!(stderr.contains("modern-tara: warning: waiver 1"), "{stderr}");
}

#[test]
fn no_waivers_ignores_the_file_and_waivers_reads_another() {
    let r = python_repo_with("nowaive", ">=3.12", OLD_STR, &[("modern-tara.toml", &waiver_file(""))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--no-waivers"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(code, 1, "{v}");
    assert_eq!(rules_of(&v["findings"]), vec![STR_RULE]);
    assert_eq!(v["waived"], serde_json::json!([]));
    assert!(v["waivers"]["file"].is_null() && v["waivers"]["entries"].as_array().unwrap().is_empty(), "{v}");

    // Another file, outside the repository; the repository file has its own waiver, which is ignored.
    let bare = python_repo_with("otherfile", ">=3.12", OLD_STR, &[("modern-tara.toml", &waiver_file("").replace("legacy paths", "from the repository"))]);
    let outside = std::env::temp_dir().join(format!("mt-test-waivers-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&outside).unwrap();
    let _guard = TempRepo(outside.clone());
    let path = outside.join("elsewhere.toml");
    fs::write(&path, waiver_file("")).unwrap();
    let path_text = path.to_string_lossy().into_owned();
    let (code, v) = scan(&bare.0, &["--all-lines", "--stacks", "python", "--waivers", &path_text]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["waivers"]["file"], path_text.as_str());
    assert_eq!(rules_of(&v["waived"]), vec![STR_RULE]);
    assert_eq!(v["waived"][0]["waiver"]["reason"], "legacy paths", "the --waivers file replaces the repository list");

    let missing = outside.join("missing.toml").to_string_lossy().into_owned();
    let (code, stdout, stderr) = scan_raw(&bare.0, &["--all-lines", "--stacks", "python", "--waivers", &missing]);
    assert_eq!(code, 2, "{stdout}{stderr}");
    assert!(stderr.contains("--waivers") && stdout.is_empty(), "{stderr}");
    let (code, _, stderr) = scan_raw(&bare.0, &["--all-lines", "--waivers", &missing, "--no-waivers"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("'--waivers <FILE>' cannot be used with '--no-waivers'"), "{stderr}");
}

#[test]
fn waiver_whose_paths_do_not_match_waives_nothing() {
    let text = waiver_file("").replace("[\"*.py\"]", "[\"lib/*.py\"]");
    let r = python_repo_with("nomatch", ">=3.12", OLD_STR, &[("modern-tara.toml", &text)]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(code, 1, "{v}");
    assert_eq!(rules_of(&v["findings"]), vec![STR_RULE]);
    assert_eq!(v["waivers"]["entries"][0]["matched"], 0);
    assert_eq!(warnings_of(&v), vec![format!("waiver 1 ({STR_RULE}) matched nothing")], "{v}");

    // A diff scan: an unmatched waiver is normal and says nothing.
    fs::write(r.0.join("new.py"), OLD_STR).unwrap();
    let (code, v) = scan(&r.0, &["--stacks", "python"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["findings"][0]["file"], "new.py");
    assert!(warnings_of(&v).is_empty(), "{v}");
}

#[test]
fn malformed_waiver_file_is_a_tool_error_naming_the_entry() {
    let text = format!("{}\n[[waiver]]\nrule = \"X\"\npaths = [\"a\"]\nreason = \"r\"\ncolour = \"red\"\n", waiver_file(""));
    let r = python_repo_with("badwaiver", ">=3.12", OLD_STR, &[("modern-tara.toml", &text)]);
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "--stacks", "python"]);
    assert_eq!(code, 2, "{stdout}{stderr}");
    assert!(stdout.is_empty(), "no JSON on a tool error: {stdout}");
    assert!(stderr.contains("modern-tara.toml: waiver 2: unknown key `colour`"), "{stderr}");
    // The audit switch does not read the file at all.
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--no-waivers"]);
    assert!(v["waivers"]["file"].is_null(), "{v}");
}

#[test]
fn waiver_is_read_from_the_scanned_revision() {
    let r = python_repo_with("revwaiver", ">=3.12", "x = 1\n", &[("modern-tara.toml", &waiver_file(""))]);
    fs::write(r.0.join("more.py"), OLD_STR).unwrap();
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "two"]);
    fs::remove_file(r.0.join("modern-tara.toml")).unwrap();

    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python"]);
    if python_unusable(&v) {
        return;
    }
    assert_eq!(code, 0, "the committed waiver applies to the revision: {v}");
    assert_eq!(rules_of(&v["waived"]), vec![STR_RULE], "{v}");
    assert_eq!(v["waivers"]["file"], "modern-tara.toml");

    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    assert_eq!(code, 1, "the work tree has no waiver file: {v}");
    assert_eq!(rules_of(&v["findings"]), vec![STR_RULE]);
    assert!(v["waivers"]["file"].is_null());
}

#[test]
fn files_globs_with_classes_and_braces() {
    let extra = [("lib.py", OLD_STR), ("zeta.py", OLD_STR), ("notes.md", "x\n")];
    let r = python_repo_with("globs", ">=3.12", OLD_STR, &extra);
    let files_of = |v: &Value| v["stacks"][0]["files"].clone();

    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--files", "[a-l]*.py"]);
    assert_eq!(files_of(&v), serde_json::json!(["app.py", "lib.py"]), "{v}");
    assert!(v["change"].get("unmatched").is_none());
    assert_eq!(v["warnings"], serde_json::json!([]));

    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--files", "{app,lib}.py"]);
    assert_eq!(files_of(&v), serde_json::json!(["app.py", "lib.py"]), "{v}");

    // One glob matches, one does not: a warning, and the scan goes on.
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--files", "a*.py", "*.rs"]);
    assert_eq!(files_of(&v), serde_json::json!(["app.py"]), "{v}");
    assert_eq!(v["change"]["unmatched"], serde_json::json!(["*.rs"]));
    assert_eq!(warnings_of(&v), vec!["--files *.rs matches nothing"]);
    if !python_unusable(&v) {
        assert_eq!(code, 1, "{v}");
    }
    let (_, _, stderr) = scan_raw(&r.0, &["--all-lines", "--stacks", "python", "--files", "a*.py", "*.rs"]);
    assert!(stderr.contains("modern-tara: warning: --files *.rs matches nothing"), "{stderr}");

    // Every glob unmatched: a tool error.
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "--stacks", "python", "--files", "*.rs", "[x-z].md"]);
    assert_eq!(code, 2, "{stdout}{stderr}");
    assert!(stderr.contains("--files matched nothing: *.rs, [x-z].md"), "{stderr}");
    // A plain path that does not exist is still its own error.
    let (code, _, stderr) = scan_raw(&r.0, &["--all-lines", "--files", "gone.py"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("--files gone.py: no such file"), "{stderr}");
}

/// A repository of plain files, one commit.
fn plain_repo(name: &str, files: &[(&str, &str)]) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    for (path, content) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "one"]);
    guard
}

/// Browser code: a directive, a top-level promise chain, and two constructs
/// that have nothing to do with modules (`var`, `items[items.length - 1]`).
const BROWSER_SCRIPT: &str = "'use strict';\n\nfetch('/api/items')\n  .then((response) => response.json())\n  .catch((error) => console.error(error));\n\nvar items = [1, 2, 3];\nvar last = items[items.length - 1];\n";
const NODE_SCRIPT: &str = "const fs = require('node:fs');\n\nmodule.exports = fs.readFileSync('x', 'utf8');\n";

fn js_files(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut files = vec![
        ("package.json", "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"engines\": { \"node\": \">=24\" }\n}\n"),
        ("public/app.js", BROWSER_SCRIPT),
        ("server.js", NODE_SCRIPT),
    ];
    files.extend_from_slice(extra);
    files
}

/// `(rule, line)` of the findings in `file`.
fn findings_in(v: &Value, file: &str) -> Vec<(String, u64)> {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == file)
        .map(|f| (f["rule"].as_str().unwrap().to_string(), f["line"].as_u64().unwrap()))
        .collect()
}

#[test]
fn classic_scripts_are_not_asked_to_become_modules() {
    let toml = "[js]\nclassic-scripts = [\"public/**/*.js\"]\n";
    let rules = |found: &[(String, u64)]| found.iter().map(|(rule, _)| rule.clone()).collect::<Vec<_>>();
    // Without the table: the module rules do flag the browser script.
    let plain = plain_repo("classic-off", &js_files(&[]));
    let (_, v) = scan(&plain.0, &["--all-lines", "--stacks", "js"]);
    if v["stacks"][0]["status"] != "ok" {
        eprintln!("js: skipped ({})", v["stacks"][0]["message"]);
        return;
    }
    let before = findings_in(&v, "public/app.js");
    assert!(before.contains(&("unicorn/prefer-module".to_string(), 1)), "{before:?}");
    for rule in ["unicorn/prefer-top-level-await", "no-var", "unicorn/prefer-at"] {
        assert!(rules(&before).iter().any(|r| r == rule), "{rule} in {before:?}");
    }
    let files = &v["stacks"][0]["pins"]["files"];
    assert_eq!((files["public/app.js"]["type"].as_str(), files["public/app.js"]["sourceType"].as_str()), (Some("commonjs"), Some("commonjs")));

    // With it: neither module rule, every other rule still there, the CommonJS server still flagged.
    let classic = plain_repo("classic-on", &js_files(&[("modern-tara.toml", toml)]));
    let (_, v) = scan(&classic.0, &["--all-lines", "--stacks", "js"]);
    let after = findings_in(&v, "public/app.js");
    let after_rules = rules(&after);
    for gone in ["unicorn/prefer-module", "unicorn/prefer-top-level-await", "unicorn/prefer-import-meta-properties"] {
        assert!(!after_rules.iter().any(|r| r == gone), "{gone} in {after:?}");
    }
    for stays in ["no-var", "unicorn/prefer-at"] {
        assert!(after_rules.iter().any(|r| r == stays), "{stays} must stay for a classic script: {after:?}");
    }
    assert!(findings_in(&v, "server.js").iter().any(|(rule, _)| rule == "unicorn/prefer-module"), "{v}");
    let files = &v["stacks"][0]["pins"]["files"];
    assert_eq!(files["public/app.js"]["sourceType"], "script", "{v}");
    assert_eq!(files["public/app.js"]["type"], "commonjs", "`type` stays the package kind: {v}");
    assert_eq!((files["server.js"]["type"].as_str(), files["server.js"]["sourceType"].as_str()), (Some("commonjs"), Some("commonjs")));
    assert_eq!(v["stacks"][0]["message"], "", "no note without .mjs/.cjs/TS files: {v}");
    assert_eq!(v["warnings"], serde_json::json!([]), "{v}");

    // `--no-waivers` keeps `[js]`.
    let (_, v) = scan(&classic.0, &["--all-lines", "--stacks", "js", "--no-waivers"]);
    assert_eq!(v["stacks"][0]["pins"]["files"]["public/app.js"]["sourceType"], "script", "{v}");

    // An `.mjs` the glob matches is still parsed as a module, and says nothing about it. A `.js` that is
    // really an ES module is linted as one (all rules) and raises a warning.
    let es_module = "import x from './mod.mjs';\n\nvar y = x;\nconsole.log(y);\n";
    let mixed_files = js_files(&[
        ("modern-tara.toml", "[js]\nclassic-scripts = [\"public/**\"]\n"),
        ("public/mod.mjs", "export const x = 1;\n"),
        ("public/bad.js", es_module),
    ]);
    let mixed = plain_repo("classic-mixed", &mixed_files);
    let (_, v) = scan(&mixed.0, &["--all-lines", "--stacks", "js"]);
    let message = v["stacks"][0]["message"].as_str().unwrap();
    assert!(message.contains("1 file(s) in classic-scripts keep their own module kind (.mjs/.cjs/TS)"), "{message}");
    let warnings: Vec<&str> = v["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
    assert_eq!(warnings, vec!["public/bad.js is in classic-scripts but parses only as an ES module"], "the .mjs must not be parsed as a script: {v}");
    assert!(rules(&findings_in(&v, "public/bad.js")).iter().any(|r| r == "no-var"), "module findings for bad.js: {v}");
    let files = &v["stacks"][0]["pins"]["files"];
    assert_eq!(files["public/mod.mjs"]["sourceType"], "module", "{v}");
    assert_eq!(files["public/bad.js"]["sourceType"], "module", "the kind that finally parsed: {v}");
    assert_eq!(files["public/app.js"]["sourceType"], "script", "{v}");
    // The gate sees the findings, and stderr carries the warning.
    let (code, _, stderr) = scan_raw(&mixed.0, &["--all-lines", "--stacks", "js", "--gate"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("modern-tara: warning: public/bad.js is in classic-scripts but parses only as an ES module"), "{stderr}");

    // The same file without the table is just retried as a module: findings, no warning.
    let retried = plain_repo("classic-retry", &js_files(&[("public/bad.js", es_module), ("public/mod.mjs", "export const x = 1;\n")]));
    let (_, v) = scan(&retried.0, &["--all-lines", "--stacks", "js"]);
    assert!(!v["stacks"][0]["message"].as_str().unwrap().contains("not parsed"), "{v}");
    assert_eq!(v["warnings"], serde_json::json!([]), "{v}");
    assert!(rules(&findings_in(&v, "public/bad.js")).iter().any(|r| r == "no-var"), "{v}");

    // Neither a script nor a module: a note, no warning.
    let garbage = plain_repo("classic-garbage", &js_files(&[("modern-tara.toml", toml), ("public/broken.js", "const = ;\n")]));
    let (_, v) = scan(&garbage.0, &["--all-lines", "--stacks", "js"]);
    assert!(v["stacks"][0]["message"].as_str().unwrap().contains("public/broken.js: not parsed as a classic script or as an ES module: "), "{v}");
    assert_eq!(v["warnings"], serde_json::json!([]), "{v}");

    // A broken `[js]` table is a tool error naming it.
    let broken = plain_repo("classic-broken", &js_files(&[("modern-tara.toml", "[js]\nclassic-scripts = []\n")]));
    let (code, stdout, stderr) = scan_raw(&broken.0, &["--all-lines", "--stacks", "js"]);
    assert_eq!(code, 2, "{stdout}{stderr}");
    assert!(stderr.contains("modern-tara.toml: [js]: "), "{stderr}");
}

/// No personal paths or user names in the published files. The licence's
/// copyright line is the one place a name belongs.
#[test]
fn no_personal_paths_or_user_names() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let placeholders = ["x", "runner", "user", "me", "you", "name"];
    let me: Vec<String> = ["USERNAME", "USER"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|u| u.to_lowercase())
        .filter(|u| u.len() >= 3 && !["runner", "runneradmin", "root", "user", "admin"].contains(&u.as_str()))
        .collect();
    let mut bad = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                let skip = ["node_modules", ".git"].contains(&name.as_str()) || (d == root && ["target", "bin"].contains(&name.as_str()));
                if !skip {
                    dirs.push(e.path());
                }
                continue;
            }
            // `.git` is a file in a linked worktree (`gitdir: <main clone>/.git/worktrees/...`).
            if ["LICENSE", "Cargo.lock", "package-lock.json", ".git"].contains(&name.as_str()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(e.path()) else { continue };
            let lower = text.to_lowercase();
            let rel = e.path().strip_prefix(root).unwrap().display().to_string();
            bad.extend(me.iter().filter(|u| lower.contains(u.as_str())).map(|_| format!("{rel}: names the current user")));
            for marker in ["users\\", "users/", "/home/"] {
                let mut from = 0;
                while let Some(at) = lower[from..].find(marker) {
                    from += at + marker.len();
                    let seg: String =
                        lower[from..].trim_start_matches(['\\', '/']).chars().take_while(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
                    if !seg.is_empty() && !placeholders.contains(&seg.as_str()) {
                        bad.push(format!("{rel}: {marker}{seg}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// `scan` with another tool home (`MODERN_TARA_HOME`); also returns stderr.
fn scan_home(dir: &Path, home: &Path, extra: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .env("MODERN_TARA_CACHE", cache_for(dir))
        .env("MODERN_TARA_HOME", home)
        .output()
        .expect("modern-tara");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {stderr}"));
    (out.status.code().unwrap_or(-1), v, stderr)
}

fn own_home() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// A tool home with `sgconfig.yml`, `rules/` (plus `extra_rule` as
/// `rules/extra.yml` when given) and the `js/*.mjs` drivers, but no
/// `js/node_modules`: the js and css stacks are `skipped` there.
fn bare_home(name: &str, extra_rule: Option<&str>) -> TempRepo {
    let home = std::env::temp_dir().join(format!("mt-test-home-{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(home.join("rules")).unwrap();
    fs::create_dir_all(home.join("js")).unwrap();
    fs::copy(own_home().join("sgconfig.yml"), home.join("sgconfig.yml")).unwrap();
    copy_tree(&own_home().join("rules"), &home.join("rules"));
    for f in ["modern-tara.mjs", "modern-tara.eslint.mjs", "modern-tara.stylelint.mjs"] {
        fs::copy(own_home().join("js").join(f), home.join("js").join(f)).unwrap();
    }
    if let Some(rule) = extra_rule {
        fs::write(home.join("rules").join("extra.yml"), rule).unwrap();
    }
    TempRepo(home)
}

fn stack_of<'a>(v: &'a Value, stack: &str) -> &'a Value {
    v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == stack).unwrap_or_else(|| panic!("no {stack} report: {v}"))
}

/// `(file, reason)` of a stack's unscanned files.
fn unscanned(v: &Value, stack: &str) -> Vec<(String, String)> {
    stack_of(v, stack)["unscanned"]
        .as_array()
        .unwrap_or_else(|| panic!("{stack}: no unscanned list: {v}"))
        .iter()
        .map(|u| (u["file"].as_str().unwrap().to_string(), u["reason"].as_str().unwrap().to_string()))
        .collect()
}

fn rule_list(v: &Value, stack: &str) -> Vec<String> {
    stack_of(v, stack)["rules"].as_array().unwrap_or_else(|| panic!("{stack}: no rules: {v}")).iter().map(|r| r.as_str().unwrap().to_string()).collect()
}

/// A3: a skipped stack with touched files fails the gate (exit 2) unless
/// `--allow-skipped` names it; without `--gate` the exit stays 0.
#[test]
fn gate_fails_on_a_skipped_stack_unless_allowed() {
    let r = plain_repo("gate-skip", &[("package.json", "{\"name\":\"s\",\"private\":true}\n"), ("app.js", "const a = 1;\nconsole.log(a);\n")]);
    let home = bare_home("skip", None);
    let (code, v, stderr) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "js", "--gate"]);
    assert_eq!(stack_of(&v, "js")["status"], "skipped", "{v}");
    assert_eq!(code, 2, "a skipped stack with a touched file is no pass: {stderr}");
    let list = unscanned(&v, "js");
    assert_eq!(list.len(), 1, "{v}");
    assert_eq!(list[0].0, "app.js");
    assert!(list[0].1.contains("eslint is not installed"), "{list:?}");
    assert!(stderr.contains("1 unscanned"), "{stderr}");
    for allow in ["js", "all", "python,js"] {
        let (code, v, stderr) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "js", "--gate", "--allow-skipped", allow]);
        assert_eq!(code, 0, "--allow-skipped {allow}: {stderr}");
        assert_eq!(stack_of(&v, "js")["allowed"], true, "{v}");
    }
    let (code, _, _) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "js", "--gate", "--allow-skipped", "python"]);
    assert_eq!(code, 2, "another stack's allowance does not cover js");
    let (code, _, _) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "js"]);
    assert_eq!(code, 0, "without --gate a skipped stack keeps exit 0");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["scan", "--all-lines", "--allow-skipped", "cobol"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown stack: cobol"));
}

/// A3: a `.rs` file with no Cargo.toml above it is unscanned by clippy:
/// the gate fails and the report says why. Files no stack scans are
/// counted, never a failure; a stack with no touched file never fails.
#[test]
fn gate_fails_on_an_unscanned_file_and_lists_it() {
    if installed("cargo").is_none() {
        return;
    }
    let r = plain_repo("gate-loose", &[("scripts/tool.rs", "fn main() {}\n"), ("notes.html", "<p>x</p>\n"), ("site.styl", "a\n  b c\n"), ("README", "x\n")]);
    let (code, v, stderr) = scan_home(&r.0, own_home(), &["--all-lines", "--gate"]);
    let list = unscanned(&v, "rust");
    assert_eq!(list.len(), 1, "{v}");
    assert_eq!(list[0].0, "scripts/tool.rs");
    assert!(list[0].1.contains("Cargo.toml"), "{list:?}");
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("1 unscanned"), "{stderr}");
    assert_eq!(v["no_stack"]["files"], 3, "{v}");
    assert_eq!(v["no_stack"]["extensions"], serde_json::json!({"(none)": 1, "html": 1, "styl": 1}), "{v}");
    assert!(stderr.contains("3 changed file(s) match no stack"), "{stderr}");
    let (code, _, _) = scan_home(&r.0, own_home(), &["--all-lines", "--gate", "--allow-skipped", "rust"]);
    assert_eq!(code, 0);
    let (code, _, _) = scan_home(&r.0, own_home(), &["--all-lines"]);
    assert_eq!(code, 0, "without --gate unscanned files are reported only");
    // A touched stack left out by --stacks stops the gate unless --allow-skipped names it (user decision 2026-12-06).
    let (code, v, _) = scan_home(&r.0, own_home(), &["--all-lines", "--gate", "--stacks", "python"]);
    assert_eq!(code, 2, "an unselected touched stack: {v}");
    let (code, v, _) = scan_home(&r.0, own_home(), &["--all-lines", "--gate", "--stacks", "python", "--allow-skipped", "rust"]);
    assert_eq!(code, 0, "only no-stack files and an unselected stack it allows: {v}");
}

/// A3: an `ESLint` fatal parse error and a ruff syntax error are unscanned
/// files, not clean ones (and never a finding).
#[test]
fn parse_errors_are_unscanned_files() {
    let r = plain_repo(
        "parse-err",
        &[
            ("package.json", "{\"name\":\"p\",\"private\":true,\"type\":\"module\"}\n"),
            ("broken.js", "const = ;\n"),
            ("fine.js", "var x = 1;\nconsole.log(x);\n"),
            ("bad.py", "import os\nx = str('a')\ndef (:\n"),
            ("broken.ps1", "function f {\n  Get-Date\n"),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "js,python,powershell", "--gate"]);
    if stack_of(&v, "powershell")["status"] == "ok" {
        let list = unscanned(&v, "powershell");
        assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["broken.ps1"], "{v}");
        assert!(findings_in(&v, "broken.ps1").is_empty(), "a parse error is never a finding: {v}");
    }
    if stack_of(&v, "js")["status"] == "ok" {
        let list = unscanned(&v, "js");
        assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["broken.js"], "{v}");
        assert!(list[0].1.contains("not parsed"), "{list:?}");
    }
    if stack_of(&v, "python")["status"] == "ok" {
        let list = unscanned(&v, "python");
        assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["bad.py"], "{v}");
        assert!(v["findings"].as_array().unwrap().iter().all(|f| f["rule"] != "invalid-syntax"), "{v}");
    }
    // `var` in fine.js is a high modern finding: 1 comes before 2. Without
    // ESLint (`js/node_modules` missing) the js stack is skipped: 2.
    let js_ran = stack_of(&v, "js")["status"] == "ok";
    assert_eq!(code, if js_ran { 1 } else { 2 }, "{v}");
}

/// A3: a broken ast-grep rule file makes the stack an error, never clean.
#[test]
fn broken_ast_grep_rule_is_a_stack_error() {
    if installed("ast-grep").is_none() || installed("ruff").is_none() {
        return;
    }
    let home = bare_home("badrule", Some("id: broken\nlanguage: python\nrule:\n  patern: x\n"));
    let r = python_repo("sg-broken", ">=3.12", "x = 1\n");
    let (code, v, stderr) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "python"]);
    let report = stack_of(&v, "python");
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("ast-grep"), "{v}");
    assert_eq!(code, 2, "{stderr}");
}

/// A3: `--all-lines` alone in a plain folder scans every file, build and
/// dependency folders left out; in a git repository also untracked files
/// that are not ignored.
#[test]
fn all_lines_alone_scans_every_file() {
    let dir = std::env::temp_dir().join(format!("mt-test-alldir-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&dir);
    let guard = TempRepo(dir.clone());
    for f in [
        "a.py",
        "sub/b.py",
        "node_modules/m.py",
        "dist/d.py",
        "build/x.py",
        ".venv/v.py",
        "__pycache__/c.py",
        "target/t.py",
        "obj/o.py",
        "bin/k.py",
        "src/bin/s.py",
    ] {
        let p = dir.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, OLD_STR).unwrap();
    }
    let (code, v) = scan(&guard.0, &["--all-lines", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["a.py", "src/bin/s.py", "sub/b.py"]), "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(code, 1, "{v}");
    }

    let r = python_repo_with("all-untracked", ">=3.12", "x = 1\n", &[(".gitignore", "ignored.py\n")]);
    fs::write(r.0.join("new.py"), OLD_STR).unwrap();
    fs::write(r.0.join("ignored.py"), OLD_STR).unwrap();
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py", "new.py"]), "{v}");
}

/// A7: a member crate of a workspace whose root is also a package is
/// linted; A8: the report lists the lints and catalogue rules that ran.
#[test]
fn rust_lints_workspace_members() {
    if installed("cargo").is_none() {
        return;
    }
    let r = plain_repo(
        "rust-ws",
        &[
            ("Cargo.toml", "[package]\nname = \"wsroot\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\nmembers = [\"member\"]\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("member/Cargo.toml", "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            ("member/src/lib.rs", "pub fn show(s: &str) {\n    println!(\"{}\", s);\n}\n"),
        ],
    );
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "rust"]);
    let report = stack_of(&v, "rust");
    if report["status"] == "skipped" {
        return;
    }
    assert_eq!(report["status"], "ok", "{v}");
    assert!(findings_in(&v, "member/src/lib.rs").contains(&("clippy::uninlined_format_args".to_string(), 2)), "{v}");
    let rules = rule_list(&v, "rust");
    for r in ["clippy::uninlined_format_args", "clippy::manual_*", "clippy::map_unwrap_or", "rust-oncelock-static-lazylock"] {
        assert!(rules.iter().any(|x| x == r), "{r} in {rules:?}");
    }
}

/// A7: inline suppressions do not hide findings: `# noqa` (ruff) and
/// `eslint-disable` comments; only modern-tara.toml waives.
#[test]
fn inline_suppressions_do_not_hide_findings() {
    let r = plain_repo(
        "suppress",
        &[
            ("pyproject.toml", "[project]\nname = \"s\"\nversion = \"0\"\nrequires-python = \">=3.12\"\n"),
            ("app.py", "import os\n\nx = str('a')  # noqa: UP018\ny = str('c')  # noqa\n"),
            ("package.json", "{\"name\":\"s\",\"private\":true,\"type\":\"module\"}\n"),
            ("a.js", "/* eslint-disable */\nvar a = 1;\n// eslint-disable-next-line no-var\nvar b = 2;\nconsole.log(a, b);\n"),
        ],
    );
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python,js"]);
    if stack_of(&v, "python")["status"] == "ok" {
        let lines: Vec<u64> = findings_in(&v, "app.py").into_iter().filter(|(rule, _)| rule == STR_RULE).map(|(_, l)| l).collect();
        assert_eq!(lines, vec![3, 4], "{v}");
        let rules = rule_list(&v, "python");
        for r in ["UP", "FURB", "PTH", "SIM", "python-asyncio-gather"] {
            assert!(rules.iter().any(|x| x == r), "{r} in {rules:?}");
        }
    }
    if stack_of(&v, "js")["status"] == "ok" {
        let lines: Vec<u64> = findings_in(&v, "a.js").into_iter().filter(|(rule, _)| rule == "no-var").map(|(_, l)| l).collect();
        assert_eq!(lines, vec![2, 4], "{v}");
        let rules = rule_list(&v, "js");
        for r in ["no-var", "unicorn/prefer-at", "object-shorthand", "javascript-http-client-package"] {
            assert!(rules.iter().any(|x| x == r), "{r} in {rules:?}");
        }
    }
}

/// A7: `--range a...b` diffs b against merge-base(a, b): a change made on
/// `a` after the fork is not part of it; `a..b` stays a plain diff.
#[test]
fn range_with_three_dots_uses_the_merge_base() {
    let r = python_repo("three-dots", ">=3.12", "x = 1\n");
    git(&r.0, &["checkout", "-q", "-b", "topic"]);
    fs::write(r.0.join("topic.py"), OLD_STR).unwrap();
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "topic"]);
    git(&r.0, &["checkout", "-q", "main"]);
    fs::write(r.0.join("app.py"), OLD_STR).unwrap();
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "main moves on"]);
    let (_, v) = scan(&r.0, &["--range", "main...topic", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["topic.py"]), "{v}");
    assert_eq!((v["change"]["mode"].as_str(), v["change"]["merge_base"].as_bool()), (Some("range"), Some(true)));
    let (_, v) = scan(&r.0, &["--range", "main..topic", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py", "topic.py"]), "{v}");
    // Unrelated histories: the hint names the revisions as typed, not their hashes.
    git(&r.0, &["checkout", "-q", "--orphan", "other"]);
    git(&r.0, &["commit", "-q", "--allow-empty", "--no-verify", "-m", "orphan"]);
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["scan", "--quiet", "--range", "main...other", "--repo"]).arg(&r.0).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("no common ancestor of main and other (unrelated histories): use main..other"), "{stderr}");
}

/// A7: ~600 long paths run in chunks; one command line would be over the
/// Windows limit (os error 206).
#[test]
fn long_file_lists_are_chunked() {
    let deep = format!("{}/{}", "d".repeat(60), "e".repeat(60));
    let files: Vec<(String, &str)> = (0..600).map(|i| (format!("{deep}/module_with_a_long_name_{i:04}.py"), OLD_STR)).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), *c)).collect();
    let r = plain_repo("chunks", &refs);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    let report = stack_of(&v, "python");
    if report["status"] == "skipped" {
        return;
    }
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    let found = v["findings"].as_array().unwrap().iter().filter(|f| f["rule"] == STR_RULE).count();
    assert_eq!(found, 600, "{}", report["message"]);
    assert_eq!(code, 1);
}

/// Modern CSS @eslint/css rejects as a syntax error (`@custom-variant`,
/// `@import ... source(none)`, CSS `if()`) does not make the file unscanned,
/// and the finding on the physical property is still reported.
#[test]
fn modern_css_syntax_is_scanned_not_unscanned() {
    let Some((_, v)) = check_fixture_doc("css-modern", "css") else { return };
    assert_eq!(unscanned(&v, "css"), vec![], "{v}");
}

/// `using module` of a module that is not installed is a parse error
/// `PSScriptAnalyzer` reports as a record, but a note, not an unscanned file:
/// the rest of the file is analysed.
#[test]
fn powershell_using_a_missing_module_is_scanned() {
    let Some((report, v)) = check_fixture_doc("powershell-using", "powershell") else { return };
    assert!(report["message"].as_str().unwrap_or_default().contains("ModuleNotFoundDuringParse"), "{v}");
    assert_eq!(unscanned(&v, "powershell"), vec![], "{v}");
}

/// `[SuppressMessage]` does not hide a finding: `PSScriptAnalyzer` runs with
/// `-IncludeSuppressed`.
#[test]
fn powershell_suppress_message_does_not_hide_findings() {
    check_fixture_doc("powershell-suppressed", "powershell");
}

/// A file ruff cannot read (Windows-1254 bytes, not UTF-8) is an unscanned
/// file, never a clean one and never an E902 finding.
#[test]
fn python_file_that_is_not_utf8_is_unscanned() {
    let r = python_repo("non-utf8", ">=3.12", "x = 1\n");
    fs::write(r.0.join("latin.py"), b"# \xfe\xfd\nimport os\nx = str('a')\n").unwrap();
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    if stack_of(&v, "python")["status"] != "ok" {
        eprintln!("python: {}", stack_of(&v, "python")["message"]);
        return;
    }
    let list = unscanned(&v, "python");
    assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["latin.py"], "{v}");
    assert!(list[0].1.contains("valid UTF-8"), "{list:?}");
    assert!(v["findings"].as_array().unwrap().iter().all(|f| f["rule"] != "E902"), "{v}");
    assert_eq!(code, 2, "{v}");
}

/// Inline comments do not hide CSS findings: `stylelint-disable` (stylelint
/// `ignoreDisables`) and `eslint-disable` (@eslint/css `noInlineConfig`).
#[test]
fn css_inline_disable_comments_do_not_hide_findings() {
    let r = plain_repo(
        "css-inline",
        &[(
            "a.css",
            "/* stylelint-disable color-function-notation */\na { color: rgba(0, 0, 0, 0.5); }\n/* eslint-disable css/prefer-logical-properties */\nb { margin-left: 1px; }\n",
        )],
    );
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "css"]);
    if stack_of(&v, "css")["status"] != "ok" {
        return;
    }
    let found = findings_in(&v, "a.css");
    assert!(found.contains(&("color-function-notation".to_string(), 2)), "stylelint-disable hid it: {v}");
    assert!(found.contains(&("css/prefer-logical-properties".to_string(), 4)), "eslint-disable hid it: {v}");
}

/// A CSS file that does not parse is unscanned, never clean.
#[test]
fn css_that_does_not_parse_is_unscanned() {
    let r = plain_repo("css-broken", &[("broken.css", "a {\n  color: red;\n")]);
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "css", "--gate"]);
    if stack_of(&v, "css")["status"] != "ok" {
        return;
    }
    let list = unscanned(&v, "css");
    assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["broken.css"], "{v}");
    assert!(list[0].1.contains("not parsed"), "{list:?}");
}

/// A file over 8 MiB is not copied: unscanned, in every stack that touched it.
#[test]
fn file_over_8_mib_is_unscanned() {
    let r = python_repo("big-file", ">=3.12", "x = 1\n");
    fs::write(r.0.join("big.py"), format!("x = '{}'\n", "a".repeat(9 << 20))).unwrap();
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    if stack_of(&v, "python")["status"] != "ok" {
        return;
    }
    let list = unscanned(&v, "python");
    assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["big.py"], "{v}");
    assert!(list[0].1.contains("over 8 MiB"), "{list:?}");
}

/// A `.go` file with no go.mod above it is unscanned.
#[test]
fn go_file_without_go_mod_is_unscanned() {
    let r = plain_repo("go-no-mod", &[("a.go", "package a\n")]);
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "go", "--gate"]);
    if go_report(&v).is_none() {
        return;
    }
    assert_eq!(unscanned(&v, "go"), vec![("a.go".to_string(), "no go.mod above it: not analysed".to_string())], "{v}");
}

/// A package go cannot load (`//go:embed` of an untracked folder) leaves its
/// file unscanned with that reason; a package that fails to type-check under
/// every GOOS leaves its file unscanned as "no GOOS pass compiled it".
#[test]
fn go_unloadable_and_uncompilable_packages_are_unscanned() {
    let r = files_repo(
        "go-unscanned",
        &[("go.mod", "module example.com/u\n\ngo 1.21\n"), (".gitignore", "web/dist/\n")],
        &[
            ("web/web.go", "package web\n\nimport \"embed\"\n\n//go:embed dist\nvar FS embed.FS\n"),
            ("bad/bad.go", "package bad\n\nvar X int = \"s\"\n"),
            ("ok/ok.go", "package ok\n\nfunc F(v interface{}) {}\n"),
        ],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    if go_report(&v).is_none() {
        return;
    }
    let list = unscanned(&v, "go");
    let reason = |f: &str| list.iter().find(|(file, _)| file == f).map(|(_, r)| r.clone());
    assert!(reason("web/web.go").is_some_and(|r| r.contains("go cannot load its package")), "{v}");
    assert_eq!(reason("bad/bad.go").as_deref(), Some("no GOOS pass compiled it"), "{v}");
    assert_eq!(reason("ok/ok.go"), None, "{v}");
}

/// A `.cs` file with no `.csproj` above it is unscanned (dotnet format never ran).
#[test]
fn csharp_file_without_csproj_is_unscanned() {
    let r = plain_repo("cs-no-proj", &[("a.cs", "class A { }\n")]);
    let (_, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate"]);
    if stack_of(&v, "csharp")["status"] == "skipped" {
        return;
    }
    let list = unscanned(&v, "csharp");
    assert_eq!(list.len(), 1, "{v}");
    assert!(list[0].0 == "a.cs" && list[0].1.contains("no .csproj above it"), "{list:?}");
}

/// A file `PSScriptAnalyzer` fails on (the runner lists it under `failed`) is
/// unscanned. The runner is replaced by a stub that fails every file.
#[test]
fn powershell_file_the_analyzer_failed_on_is_unscanned() {
    if installed("pwsh").is_none() {
        return;
    }
    let home = bare_home("pssa-failed", None);
    fs::create_dir_all(home.0.join("ps")).unwrap();
    let stub = "param($Job, $Out)\n$spec = Get-Content -LiteralPath $Job -Raw | ConvertFrom-Json\n$failed = @($spec.groups | ForEach-Object { $_.files })\n[ordered]@{ pssa = '1.0'; missing = $false; results = @(); errors = @('boom'); failed = $failed } | ConvertTo-Json -Depth 4 -Compress | Set-Content -LiteralPath $Out -Encoding utf8\n";
    fs::write(home.0.join("ps").join("run-pssa.ps1"), stub).unwrap();
    let r = plain_repo("pssa-failed", &[("a.ps1", "Write-Output 1\n")]);
    let (_, v, _) = scan_home(&r.0, &home.0, &["--all-lines", "--stacks", "powershell", "--gate"]);
    let report = stack_of(&v, "powershell");
    if report["status"] == "skipped" {
        return;
    }
    assert_eq!(unscanned(&v, "powershell"), vec![("a.ps1".to_string(), "PSScriptAnalyzer failed on it".to_string())], "{v}");
}

/// A file only another GOARCH includes (`*_arm64.go`, `linux && arm64`) is
/// analysed by a pass for that CPU type, never left unscanned.
#[test]
fn go_files_for_another_goarch_are_analysed() {
    let any = |pkg: &str| format!("package {pkg}\n\nfunc F(v interface{{}}) {{}}\n");
    let r = files_repo(
        "go-arch",
        &[("go.mod", "module example.com/a\n\ngo 1.21\n"), ("a.go", "package a\n")],
        &[("cpu/y_arm64.go", &any("cpu")), ("tagged/t.go", &format!("//go:build linux && arm64\n\n{}", any("tagged")))],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    assert_eq!(unscanned(&v, "go"), vec![], "{v}");
    for file in ["cpu/y_arm64.go", "tagged/t.go"] {
        assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["rule"] == "go/any"), "{file}: {v}");
    }
}

/// Fallback files whose constraint only negates (`*_generic.go`, `*_other.go`)
/// are compiled by a GOOS/GOARCH they do not name.
#[test]
fn go_files_behind_negated_constraints_are_analysed() {
    let any = |pkg: &str| format!("package {pkg}\n\nfunc F(v interface{{}}) {{}}\n");
    let r = files_repo(
        "go-negated",
        &[("go.mod", "module example.com/a\n\ngo 1.21\n"), ("a.go", "package a\n")],
        &[
            ("generic/g.go", &format!("//go:build !amd64 && !arm64\n\n{}", any("generic"))),
            ("other/o.go", &format!("//go:build !windows && !linux && !darwin\n\n{}", any("other"))),
        ],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    assert_eq!(unscanned(&v, "go"), vec![], "{v}");
    for file in ["generic/g.go", "other/o.go"] {
        assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["rule"] == "go/any"), "{file}: {v}");
    }
}

/// A GOOS with no amd64 port (`wasip1`, `js`) is vetted with a GOARCH it has
/// (wasm): two extra passes, both analysed, nothing unscanned.
#[test]
fn go_files_for_goos_without_amd64_are_analysed() {
    let any = |pkg: &str| format!("package {pkg}\n\nfunc F(v interface{{}}) {{}}\n");
    let r = files_repo(
        "go-wasm",
        &[("go.mod", "module example.com/w\n\ngo 1.21\n"), ("a.go", "package w\n")],
        &[("web/z_wasip1.go", &any("web")), ("x_js.go", &any("w"))],
    );
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    assert_eq!(unscanned(&v, "go"), vec![], "{v}");
    for file in ["web/z_wasip1.go", "x_js.go"] {
        assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["rule"] == "go/any"), "{file}: {v}");
    }
}

/// Files beyond the three-pass cap stay candidates until every pass has run:
/// one a later pass compiles is analysed, not listed unscanned; only a file
/// still uncovered carries the cap reason.
#[test]
fn go_over_cap_files_that_a_later_pass_compiles_are_not_unscanned() {
    let file = |tag: &str, name: &str| (format!("{name}.go"), format!("//go:build {tag}\n\npackage t\n\nfunc F{name}(v interface{{}}) {{}}\n"));
    let files = [file("z", "z1"), file("z", "z2"), file("ta", "ta"), file("tb", "tb"), file("tc", "tc"), file("ua || z", "f")];
    let change: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let r = files_repo("go-cap-late", &[("go.mod", "module example.com/c\n\ngo 1.21\n"), ("a.go", "package t\n")], &change);
    let (_, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "go", "--gate"]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "ok", "{}", report["message"]);
    let list = unscanned(&v, "go");
    assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), vec!["tc.go"], "{v}");
    assert!(list[0].1.contains("more than 3 extra"), "{list:?}");
    assert!(v["findings"].as_array().unwrap().iter().any(|f| f["file"] == "f.go" && f["rule"] == "go/any"), "f.go is compiled by the z pass: {v}");
}

// ---------- Change sources, the temp copy and line numbers ----------

/// The `pyproject.toml` of the core tests' Python repositories.
const PYPROJECT: &str = "[project]\nname = \"core\"\nversion = \"0\"\nrequires-python = \">=3.12\"\n";

/// A repository with no commit yet.
fn empty_repo(name: &str) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-test-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    git(&dir, &["init", "-q", "-b", "main"]);
    guard
}

/// Writes `(path, bytes)` pairs below `dir`.
fn write_files(dir: &Path, files: &[(&str, &[u8])]) {
    for (path, body) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", message]);
}

/// `scan` with the own home and extra environment variables; also returns stderr.
fn scan_env(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> (i32, Value, String) {
    let (code, stdout, stderr) = scan_raw_env(dir, extra, env);
    let v: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {stderr}"));
    (code, v, stderr)
}

/// `scan_raw` with extra environment variables.
fn scan_raw_env(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .envs(env.iter().copied())
        .env("MODERN_TARA_CACHE", cache_for(dir))
        .env("MODERN_TARA_HOME", own_home())
        .output()
        .expect("modern-tara");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Whether the file system holding `dir` treats `A` and `a` as one name.
fn folds_case(dir: &Path) -> bool {
    let probe = dir.join(format!("mt-case-PROBE-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::write(&probe, b"").unwrap();
    let lower = probe.with_file_name(probe.file_name().unwrap().to_string_lossy().to_lowercase());
    let folds = lower.exists();
    let _ = fs::remove_file(&probe);
    folds
}

fn utf16le(text: &str) -> Vec<u8> {
    [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect()
}

/// git prints "Binary files differ" for UTF-16 and for a `-diff` attribute:
/// such a change of a stack's file is scanned whole, never dropped (the
/// gate used to pass on it). A binary file no stack takes stays out.
#[test]
fn binary_changes_of_stack_files_are_scanned_whole() {
    let r = empty_repo("binary");
    let ps_base = utf16le("Get-Date\r\n");
    let ps_change = utf16le("Get-Date\r\nGet-WmiObject Win32_OperatingSystem\r\n");
    write_files(
        &r.0,
        &[
            ("pyproject.toml", PYPROJECT.as_bytes()),
            (".gitattributes", b"gen.py -diff\n"),
            ("s.ps1", &ps_base),
            ("gen.py", b"x = 1\n"),
            ("logo.png", b"\x89PNG\0\0"),
        ],
    );
    commit_all(&r.0, "base");
    write_files(&r.0, &[("s.ps1", &ps_change), ("gen.py", OLD_STR.as_bytes()), ("logo.png", b"\x89PNG\0\x01")]);
    commit_all(&r.0, "change");
    let (code, v, stderr) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "powershell,python", "--gate"], &[]);
    assert_eq!(stack_of(&v, "powershell")["files"], serde_json::json!(["s.ps1"]), "{v}");
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["gen.py"]), "{v}");
    assert_eq!(v["change"]["files"], 2, "the png is no stack's file: {v}");
    assert_ne!(code, 0, "{stderr}");
    let shell_ok = stack_of(&v, "powershell")["status"] == "ok";
    let python_ok = stack_of(&v, "python")["status"] == "ok";
    if shell_ok {
        assert!(findings_in(&v, "s.ps1").contains(&("PSAvoidUsingWMICmdlet".to_string(), 2)), "{v}");
    }
    if python_ok {
        assert!(findings_in(&v, "gen.py").contains(&(STR_RULE.to_string(), 3)), "{v}");
    }
    if shell_ok || python_ok {
        assert_eq!(code, 1, "{stderr}");
    }
}

/// Paths the temp copy cannot hold apart are unscanned, never silently
/// lost: `Mod.py` next to `mod.py` where the file system ignores case,
/// `a:b.py` on Windows. Elsewhere they are scanned like any other file.
#[test]
fn changed_files_the_copy_cannot_hold_are_unscanned() {
    let r = empty_repo("unholdable");
    write_files(&r.0, &[("README", b"x\n")]);
    commit_all(&r.0, "base");
    // git refuses such names in the index on Windows; a tree from another OS can hold them.
    common::commit_tree(&r.0, "change", &[("Mod.py", OLD_STR.as_bytes()), ("mod.py", b"x = 1\n"), ("a:b.py", OLD_STR.as_bytes())]);
    let (code, v, stderr) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--gate"], &[]);
    let report = stack_of(&v, "python");
    assert_eq!(report["files"], serde_json::json!(["Mod.py", "a:b.py", "mod.py"]), "{v}");
    if report["status"] != "ok" {
        return;
    }
    let ignores_case = folds_case(&std::env::temp_dir());
    let mut want: Vec<&str> = Vec::new();
    if ignores_case {
        want.extend(["Mod.py", "mod.py"]);
    }
    if cfg!(windows) {
        want.push("a:b.py");
    }
    want.sort_unstable();
    let list = unscanned(&v, "python");
    assert_eq!(list.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(), want, "{v}");
    for (file, why) in &list {
        let expected = if file == "a:b.py" { "Windows" } else { "letter case" };
        assert!(why.contains(expected) && why.contains("not copied"), "{file}: {why}");
        assert!(findings_in(&v, file).is_empty(), "no finding on a file that was not copied: {v}");
    }
    if !ignores_case {
        assert!(findings_in(&v, "Mod.py").contains(&(STR_RULE.to_string(), 3)), "{v}");
    }
    if !cfg!(windows) {
        assert!(findings_in(&v, "a:b.py").contains(&(STR_RULE.to_string(), 3)), "{v}");
    }
    let high = v["findings"].as_array().unwrap().iter().any(|f| f["kind"] == "modern" && f["confidence"] == "high");
    assert_eq!(code, if high { 1 } else { 2 }, "{stderr}");
}

/// ruff counts a lone CR as a line break and `ESLint` also U+2028; git counts
/// `\n` only. A finding's line is turned into git's before it is matched to
/// the changed lines (the gate used to pass here, `--all-lines` said line 5).
#[test]
fn tool_lines_are_turned_into_git_lines() {
    let base = "import os\n# a\rb = 1\nx = 1\n";
    let js_base = "// note\u{2028}more\nconst a = 1;\n";
    let py_change = format!("{base}y = str('a')\n");
    let js_change = format!("{js_base}var b = a;\nconsole.log(b);\n");
    let r = files_repo(
        "lone-cr",
        &[("pyproject.toml", PYPROJECT), ("app.py", base), ("package.json", "{\"name\":\"l\",\"private\":true,\"type\":\"module\"}\n"), ("app.js", js_base)],
        &[("app.py", &py_change), ("app.js", &js_change)],
    );
    let (code, v, stderr) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python,js", "--gate"], &[]);
    assert_eq!(v["change"]["changed_lines"], 3, "{v}");
    let py_ok = stack_of(&v, "python")["status"] == "ok";
    let js_ok = stack_of(&v, "js")["status"] == "ok";
    if py_ok {
        assert_eq!(findings_in(&v, "app.py"), vec![(STR_RULE.to_string(), 4)], "{v}");
    }
    if js_ok {
        assert!(findings_in(&v, "app.js").contains(&("no-var".to_string(), 3)), "{v}");
    }
    if py_ok || js_ok {
        assert_eq!(code, 1, "{stderr}");
    }
}

/// `--stacks ""` used to scan nothing and pass. Changed files of the
/// stacks `--stacks` leaves out are counted, not silently gone, and under
/// `--gate` they stop it (exit 2) unless `--allow-skipped` names their stack
/// (user decision 2026-12-06; `--stacks python --gate` with a touched `.rs` used to pass).
#[test]
fn empty_stacks_list_is_refused_and_left_out_stacks_are_counted() {
    let r = plain_repo("excluded", &[("app.py", "x = 1\n"), ("tool.rs", "fn main() {}\n"), ("b.rs", "pub fn b() {}\n"), ("notes.html", "<p></p>\n")]);
    for list in ["", ",", " , "] {
        let (code, _, stderr) = scan_raw_env(&r.0, &["--all-lines", "--stacks", list, "--gate"], &[]);
        assert_eq!(code, 2, "--stacks {list:?}: {stderr}");
        assert!(stderr.contains("--stacks needs at least one stack"), "{stderr}");
    }
    let (code, v, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "python", "--gate"], &[]);
    assert_eq!(v["excluded"], serde_json::json!({"files": 2, "stacks": {"rust": 2}, "left_out": ["rust"]}), "{v}");
    assert!(stderr.contains("modern-tara: 2 changed file(s) left out by --stacks (rust 2)\n"), "{stderr}");
    assert_eq!(v["no_stack"]["files"], 1, "{v}");
    assert_eq!(code, 2, "a touched stack left out stops the gate: {stderr}");
    assert!(stderr.contains("rust 2 left out by --stacks; --allow-skipped <stack> accepts skipped, unscanned or left out)\n"), "{stderr}");
    let python_ok = stack_of(&v, "python")["status"] == "ok";
    let (code, _, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "python"], &[]);
    if python_ok {
        assert_eq!(code, 0, "without --gate a left-out stack is only reported: {stderr}");
    }
    let (code, v, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "python", "--gate", "--allow-skipped", "rust"], &[]);
    assert_eq!(v["excluded"], serde_json::json!({"files": 2, "stacks": {"rust": 2}, "left_out": []}), "still counted: {v}");
    if python_ok {
        assert_eq!(code, 0, "--allow-skipped rust accepts it: {stderr}");
    }
    let (code, _, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "python", "--gate", "--allow-skipped", "js"], &[]);
    assert_eq!(code, 2, "--allow-skipped must name the left-out stack: {stderr}");
    let (_, v, _) = scan_env(&r.0, &["--all-lines", "--stacks", "python,rust"], &[]);
    assert_eq!(v["excluded"], serde_json::json!({"files": 0, "stacks": {}, "left_out": []}), "{v}");
}

/// `git mv notes.txt tool.py` adds no line, but the file is new to the
/// Python stack: it is scanned whole. A rename inside one stack adds nothing.
#[test]
fn rename_into_a_stack_is_scanned_whole() {
    let same = format!("{OLD_STR}# same\n");
    let r = files_repo("rename", &[("pyproject.toml", PYPROJECT), ("notes.txt", OLD_STR), ("same.py", &same)], &[]);
    git(&r.0, &["mv", "notes.txt", "tool.py"]);
    git(&r.0, &["mv", "same.py", "moved.py"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "rename"]);
    let (code, v, stderr) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--gate"], &[]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["tool.py"]), "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(findings_in(&v, "tool.py"), vec![(STR_RULE.to_string(), 3)], "{v}");
        assert_eq!(code, 1, "{stderr}");
    }
}

/// A component file is js and css: `--stacks js` leaves its `<style>` blocks
/// out, and the report counts it under css instead of nowhere.
#[test]
fn a_component_left_half_out_by_stacks_is_counted() {
    let r = plain_repo("excluded-vue", &[("src/App.vue", "<template><p>x</p></template>\n<style>\np { margin-left: 1px; }\n</style>\n")]);
    let (_, v, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "js", "--gate"], &[]);
    assert_eq!(v["excluded"], serde_json::json!({"files": 1, "stacks": {"css": 1}, "left_out": ["css"]}), "{v}");
    assert!(stderr.contains("modern-tara: 1 changed file(s) left out by --stacks (css 1)\n"), "{stderr}");
    let (_, v, _) = scan_env(&r.0, &["--all-lines", "--stacks", "js,css"], &[]);
    assert_eq!(v["excluded"], serde_json::json!({"files": 0, "stacks": {}, "left_out": []}), "{v}");
}

/// `git mv a.js a.vue` stays in js but moves into css: the file is scanned
/// whole. A rename between two components adds nothing.
#[test]
fn rename_into_a_second_stack_is_scanned_whole() {
    let a = "<style>\na { margin-left: 1px; }\n</style>\n";
    let b = "<template><b>y</b></template>\n<style>\nb { padding-right: 2px; }\n</style>\n";
    let r = files_repo("rename-vue", &[("a.js", a), ("b.vue", b)], &[]);
    git(&r.0, &["mv", "a.js", "a.vue"]);
    git(&r.0, &["mv", "b.vue", "c.vue"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "rename"]);
    let (_, v, _) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "css"], &[]);
    assert_eq!(stack_of(&v, "css")["files"], serde_json::json!(["a.vue"]), "{v}");
}

/// The user's diff settings cannot widen the changed lines: `GIT_DIFF_OPTS`
/// (context lines), `diff.interHunkContext`, prefixes, colour, relative
/// paths and an external diff. Line 12 holds an old form nobody touched.
#[test]
fn users_diff_settings_do_not_widen_the_changed_lines() {
    let lines = |changed: bool| -> String {
        (1..=20)
            .map(|i| match i {
                1 => "import os\n".to_string(),
                12 => "y = str('a')\n".to_string(),
                5 | 9 if changed => format!("v{i} = {}\n", i * 10),
                _ => format!("v{i} = {i}\n"),
            })
            .collect()
    };
    let r = files_repo("diff-opts", &[("pyproject.toml", PYPROJECT), ("app.py", &lines(false))], &[("app.py", &lines(true))]);
    for (key, value) in [
        ("diff.interHunkContext", "5"),
        ("diff.context", "4"),
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("diff.relative", "true"),
        ("diff.external", "mt-no-such-differ"),
        ("color.ui", "always"),
        ("color.diff", "always"),
        ("core.quotePath", "true"),
    ] {
        git(&r.0, &["config", key, value]);
    }
    let env = [("GIT_DIFF_OPTS", "--unified=3"), ("GIT_EXTERNAL_DIFF", "mt-no-such-differ")];
    let (code, v, stderr) = scan_env(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--gate"], &env);
    assert_eq!(v["change"]["changed_lines"], 2, "{v}");
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py"]), "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert!(findings_in(&v, "app.py").is_empty(), "line 12 did not change: {v}");
        assert_eq!(code, 0, "{stderr}");
    }
}

/// The default mode: edits in the work tree against HEAD and untracked files
/// whole, but never an untracked file under a dependency folder or in build
/// output (`--all-lines` always left those out).
#[test]
fn worktree_mode_leaves_dependency_and_build_folders_out() {
    let cargo = "[package]\nname = \"w\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let r = files_repo("worktree", &[("pyproject.toml", PYPROJECT), ("app.py", "import os\n\nx = 1\n"), ("Cargo.toml", cargo)], &[]);
    write_files(
        &r.0,
        &[
            ("app.py", b"import os\n\nx = 1\ny = str('a')\n"),
            ("new.py", OLD_STR.as_bytes()),
            ("src/bin/keep.py", OLD_STR.as_bytes()),
            ("node_modules/dep/dep.py", OLD_STR.as_bytes()),
            (".venv/lib/site.py", OLD_STR.as_bytes()),
            ("target/debug/out.py", OLD_STR.as_bytes()),
        ],
    );
    let (code, v) = scan(&r.0, &["--stacks", "python"]);
    assert_eq!(v["change"]["mode"], "worktree", "{v}");
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py", "new.py", "src/bin/keep.py"]), "{v}");
    assert_eq!(v["change"]["changed_lines"], 1, "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(findings_in(&v, "app.py"), vec![(STR_RULE.to_string(), 4)], "{v}");
        assert_eq!(findings_in(&v, "new.py"), vec![(STR_RULE.to_string(), 3)], "{v}");
        assert_eq!(code, 1);
    }
}

/// `--staged` scans what the index holds, not the work tree, and no untracked file.
#[test]
fn staged_mode_scans_the_index() {
    let r = files_repo("staged", &[("pyproject.toml", PYPROJECT), ("app.py", "import os\n\nx = 1\n")], &[]);
    write_files(&r.0, &[("app.py", b"import os\n\nx = 1\ny = str('a')\n")]);
    git(&r.0, &["add", "app.py"]);
    // The work tree moves on after staging; the index stays what is scanned.
    write_files(&r.0, &[("app.py", b"import os\n\nx = 1\n"), ("loose.py", OLD_STR.as_bytes())]);
    let (code, v) = scan(&r.0, &["--staged", "--stacks", "python"]);
    assert_eq!((v["change"]["mode"].as_str(), v["change"]["to"].as_str()), (Some("staged"), Some("index")), "{v}");
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py"]), "{v}");
    assert_eq!(v["change"]["changed_lines"], 1, "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(findings_in(&v, "app.py"), vec![(STR_RULE.to_string(), 4)], "{v}");
        assert_eq!(code, 1);
    }
}

/// A repository without a commit diffs against the empty tree: the work tree
/// mode sees staged and untracked files, `--staged` only the staged one.
#[test]
fn unborn_head_diffs_against_the_empty_tree() {
    let r = empty_repo("unborn");
    write_files(&r.0, &[("pyproject.toml", PYPROJECT.as_bytes()), ("staged.py", OLD_STR.as_bytes())]);
    git(&r.0, &["add", "pyproject.toml", "staged.py"]);
    write_files(&r.0, &[("loose.py", OLD_STR.as_bytes())]);
    let (_, v) = scan(&r.0, &["--stacks", "python"]);
    assert_eq!(v["change"]["from"], "4b825dc642cb6eb9a060e54bf8d69288fbee4904", "{v}");
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["loose.py", "staged.py"]), "{v}");
    let (code, v) = scan(&r.0, &["--staged", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["staged.py"]), "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(findings_in(&v, "staged.py"), vec![(STR_RULE.to_string(), 3)], "{v}");
        assert_eq!(code, 1);
    }
}

/// `--repo <subdir>` with a range keeps only the changes below that folder
/// (`sub2/` shares the prefix but is not below `sub/`).
#[test]
fn repo_subdir_limits_a_range_scan() {
    let r = files_repo(
        "subdir-range",
        &[("pyproject.toml", PYPROJECT), ("sub/a.py", "x = 1\n"), ("top.py", "x = 1\n")],
        &[("sub/a.py", OLD_STR), ("top.py", OLD_STR), ("sub2/c.py", OLD_STR)],
    );
    let (_, v) = scan(&r.0.join("sub"), &["--range", "HEAD~1..HEAD", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["sub/a.py"]), "{v}");
    assert_eq!(v["change"]["files"], 1, "{v}");
}

/// `--git-safe` from a subfolder trusts the top level: git compares
/// `safe.directory` with the work tree's top, never with a subfolder.
#[test]
fn git_safe_from_a_subfolder_trusts_the_top_level() {
    let r = files_repo("git-safe", &[("sub/a.py", "x = 1\n")], &[("sub/a.py", OLD_STR)]);
    let sub = r.0.join("sub");
    // git's own switch for "owned by someone else" (its test suite uses it).
    // The machine's git config stays out: GitHub's Ubuntu image trusts every
    // folder (`safe.directory = *` in /etc/gitconfig).
    let global = r.0.join(".git").join("empty-global.gitconfig");
    fs::write(&global, "").unwrap();
    let global = global.display().to_string();
    let env = [("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", global.as_str())];
    let (code, _, stderr) = scan_raw_env(&sub, &["--range", "HEAD~1..HEAD", "--stacks", "python"], &env);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--git-safe"), "{stderr}");
    let (_, v, stderr) = scan_env(&sub, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--git-safe"], &env);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["sub/a.py"]), "{v} {stderr}");
    assert_eq!(v["change"]["git_safe"], true);
}

/// No arguments at all is a usage error, not a successful run.
#[test]
fn no_arguments_is_a_usage_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage: modern-tara"));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

/// `--timeout 18446744073709551615` used to panic in every child process
/// (the stack ended as an internal error).
#[test]
fn a_huge_timeout_is_no_panic() {
    let r = python_repo("huge-timeout", ">=3.12", OLD_STR);
    let (code, v, stderr) = scan_env(&r.0, &["--all-lines", "--stacks", "python", "--timeout", "18446744073709551615"], &[]);
    let report = stack_of(&v, "python");
    assert_ne!(report["status"], "error", "{v}");
    if report["status"] == "ok" {
        assert_eq!(code, 1, "{stderr}");
    }
}

/// `.pyw` (a Python script without a console) belongs to the Python stack.
#[test]
fn pyw_files_are_python() {
    let r = python_repo_with("pyw", ">=3.12", "x = 1\n", &[("gui.pyw", OLD_STR)]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "python"]);
    assert_eq!(stack_of(&v, "python")["files"], serde_json::json!(["app.py", "gui.pyw"]), "{v}");
    if stack_of(&v, "python")["status"] == "ok" {
        assert_eq!(findings_in(&v, "gui.pyw"), vec![(STR_RULE.to_string(), 3)], "{v}");
        assert_eq!(code, 1);
    }
}

/// `modern-tara <args>` with no repository: exit code, stdout, stderr.
fn run_cli(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(args).env("MODERN_TARA_HOME", own_home()).output().expect("modern-tara");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// A clean repository: one text file no stack takes, so nothing is scanned.
fn notes_repo(name: &str) -> TempRepo {
    files_repo(name, &[("notes.txt", "a\n")], &[])
}

#[test]
fn help_goes_to_stdout_with_exit_0() {
    for args in [&["--help"][..], &["-h"], &["help"], &["scan", "--help"], &["scan", "-h"], &["help", "scan"]] {
        let (code, stdout, stderr) = run_cli(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert!(stdout.contains("scan") && stderr.is_empty(), "{args:?}: {stdout}{stderr}");
    }
    let (_, stdout, _) = run_cli(&["scan", "--help"]);
    assert!(stdout.contains("--repo") && stdout.contains("--gate") && stdout.contains("--allow-skipped"), "{stdout}");
}

#[test]
fn a_bad_option_is_exit_2_with_the_message_on_stderr_alone() {
    let (code, stdout, stderr) = run_cli(&["scan", "--bogus"]);
    assert_eq!(code, 2, "{stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("error:") && stderr.contains("--bogus"), "{stderr}");
    let (code, stdout, _) = run_cli(&["lint"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
}

#[test]
fn a_repeated_single_value_option_is_exit_2() {
    let r = notes_repo("cli-repeat");
    let dir = r.0.to_string_lossy().into_owned();
    let first = r.0.join("first.json");
    let (first_text, second) = (first.to_string_lossy().into_owned(), r.0.join("second.json").to_string_lossy().into_owned());
    let (code, stdout, stderr) = run_cli(&["scan", "--repo", &dir, "--all-lines", "--json", &first_text, "--json", &second]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.is_empty() && stderr.contains("--json") && !first.exists(), "{stderr}");
    let (code, _, stderr) = run_cli(&["scan", "--repo", &dir, "--repo", &dir]);
    assert_eq!(code, 2, "{stderr}");
    let (code, _, stderr) = run_cli(&["scan", "--timeout", "5", "--timeout=6"]);
    assert_eq!(code, 2, "{stderr}");
}

#[test]
fn option_values_may_follow_an_equals_sign_and_a_flag_ends_the_files() {
    let r = notes_repo("cli-equals");
    let dir = r.0.to_string_lossy().into_owned();
    let (code, stdout, stderr) = run_cli(&["scan", &format!("--repo={dir}"), "--all-lines", "--stacks=python", "--timeout=30"]);
    assert_eq!(code, 0, "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["tool"], "modern-tara");
    // `-q` after `--files a` is the flag, not another path.
    let (code, stdout, stderr) = run_cli(&["scan", "--repo", &dir, "--all-lines", "--files", "notes.txt", "-q"]);
    assert_eq!(code, 0, "{stderr}");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert!(stderr.is_empty() && v["change"]["files"] == 1, "{stdout}{stderr}");
}

#[test]
fn quiet_leaves_stderr_empty_on_a_clean_scan() {
    let r = notes_repo("cli-quiet");
    for flag in ["--quiet", "-q"] {
        let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", flag]);
        assert_eq!(code, 0, "{stderr}");
        assert!(stderr.is_empty() && stdout.contains("\"tool\""), "{flag}: {stdout}{stderr}");
    }
    let (_, _, stderr) = scan_raw(&r.0, &["--all-lines"]);
    assert!(!stderr.is_empty(), "without --quiet the summary is there");
}

#[test]
fn json_goes_to_the_file_and_stdout_stays_empty() {
    let r = notes_repo("cli-json");
    let report = r.0.with_extension("report.json");
    let _cleanup = TempRepo(report.clone());
    let path = report.to_string_lossy().into_owned();
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "--quiet", "--json", &path]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "");
    let v: Value = serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(v["tool"], "modern-tara");
}

#[test]
fn no_stdout_format_preserves_staged_gate_summary_and_optional_json() {
    let r = python_repo("cli-none", ">=3.12", "x = 'clean'\n");
    // The index is red, the work tree green: a commit hook must read the index.
    fs::write(r.0.join("app.py"), OLD_STR).unwrap();
    git(&r.0, &["add", "app.py", "pyproject.toml"]);
    fs::write(r.0.join("app.py"), "x = 'clean'\n").unwrap();
    let report = r.0.join("report.json").display().to_string();
    let base = ["--staged", "--gate", "--format", "none", "--stacks", "python"];
    for extra in [vec![], vec!["--quiet"], vec!["--json", report.as_str()]] {
        let (code, stdout, stderr) = scan_raw(&r.0, &[base.as_slice(), extra.as_slice()].concat());
        assert_eq!(code, 1, "the staged Python finding must stop the gate: {stdout}{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert_eq!(stderr.is_empty(), extra.contains(&"--quiet"), "{stderr}");
        if extra.contains(&"--json") {
            let doc: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
            assert_eq!(doc["change"]["mode"], "staged");
            assert!(!doc["findings"].as_array().unwrap().is_empty(), "{doc}");
        }
    }
    git(&r.0, &["add", "app.py"]);
    let (code, stdout, stderr) = scan_raw(&r.0, &base);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.is_empty() && stderr.contains("gate passed"), "{stdout}{stderr}");
    fs::write(r.0.join("loose.rs"), "fn main() {}\n").unwrap();
    git(&r.0, &["add", "loose.rs"]);
    let (code, stdout, stderr) = scan_raw(&r.0, &base);
    assert_eq!(code, 2, "an excluded stack must still fail: {stderr}");
    assert!(stdout.is_empty() && stderr.contains("left out"), "{stdout}{stderr}");
    let (code, stdout, stderr) = scan_raw(&r.0, &[base.as_slice(), &["--allow-skipped", "rust,csharp,go"]].concat());
    assert_eq!(code, 0, "the fast hook explicitly allows build stacks: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    let missing = r.0.join("missing").join("report.json").display().to_string();
    let (code, stdout, stderr) = scan_raw(&r.0, &["--staged", "--stacks", "python", "--format", "none", "--json", &missing]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.is_empty() && stderr.contains("report.json"), "{stdout}{stderr}");
}

#[test]
fn github_output_keeps_json_summary_gate_and_waivers() {
    let r = python_repo("cli-github", ">=3.12", OLD_STR);
    fs::write(r.0.join("waived.py"), OLD_STR).unwrap();
    fs::write(r.0.join("modern-tara.toml"), "[[waiver]]\nrule = \"UP018\"\npaths = [\"waived.py\"]\nreason = \"keep\"\n").unwrap();
    let (code, reference) = scan(&r.0, &["--all-lines", "--stacks", "python", "--gate"]);
    assert_eq!(reference["stacks"][0]["status"], "ok", "the python tools are needed: {reference}");
    assert_eq!(code, 1, "{reference}");
    assert!(!reference["waived"].as_array().unwrap().is_empty(), "{reference}");
    let report = r.0.join("report.json");
    let path = report.to_string_lossy().into_owned();
    for (file, quiet) in [(false, false), (true, false), (true, true)] {
        let mut args = vec!["--all-lines", "--stacks", "python", "--gate", "--format", "github"];
        if file {
            args.extend(["--json", path.as_str()]);
        }
        if quiet {
            args.push("--quiet");
        }
        let (got, stdout, stderr) = scan_raw(&r.0, &args);
        assert_eq!(got, code, "{stdout}{stderr}");
        assert!(stdout.starts_with("::error file=app.py,line=3,col="), "{stdout}");
        assert_eq!(stdout.lines().count(), reference["findings"].as_array().unwrap().len(), "{stdout}");
        assert!(!stdout.contains("file=waived.py,"), "{stdout}");
        assert_eq!(stderr.is_empty(), quiet, "{stderr}");
        if !quiet {
            assert!(stderr.contains("gate stopped") && stderr.contains("waived"), "{stderr}");
        }
        if file {
            let doc: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
            assert_eq!(doc["findings"], reference["findings"]);
            assert_eq!(doc["waived"], reference["waived"]);
        }
    }
}

#[test]
fn upgrades_use_active_findings_and_survive_quiet_and_github_output() {
    let code = "from typing import List\n\ndef old(xs: List[int]) -> List[int]:\n    return xs\n";
    let r = python_repo_with(
        "cli-upgrades",
        ">=3.8",
        code,
        &[("waived.py", code), ("modern-tara.toml", "[[waiver]]\nrule = \"UP*\"\nstack = \"python\"\npaths = [\"waived.py\"]\nreason = \"keep\"\n")],
    );
    let report = r.0.join("report.json").display().to_string();
    let mut reference = Value::Null;
    for (format, quiet) in [("json", false), ("json", true), ("github", false), ("github", true)] {
        let mut args = vec!["--all-lines", "--stacks", "python", "--gate", "--format", format, "--json", report.as_str()];
        if quiet {
            args.push("-q");
        }
        let (exit, stdout, stderr) = scan_raw(&r.0, &args);
        assert_eq!(exit, 0, "{stdout}{stderr}");
        let doc: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
        assert_eq!(doc["stacks"][0]["status"], "ok", "the python tools are needed: {doc}");
        assert!(!doc["waived"].as_array().unwrap().is_empty(), "{doc}");
        let plans = doc["upgrades"].as_array().unwrap();
        assert!(!plans.is_empty(), "{doc}");
        assert_eq!(
            plans.iter().map(|p| p["findings"].as_u64().unwrap()).sum::<u64>(),
            doc["findings"].as_array().unwrap().iter().filter(|f| f["kind"] == "needs-newer").count() as u64,
            "{doc}"
        );
        assert!(plans.iter().all(|p| p["files"] == 1 && p["from"] == serde_json::json!([">=3.8"])), "{doc}");
        if reference.is_null() {
            reference = doc["upgrades"].clone();
        }
        assert_eq!(doc["upgrades"], reference);
        assert_eq!(stderr.is_empty(), quiet, "{stderr}");
        if !quiet {
            assert_eq!(stderr.matches("upgrades:\n").count(), 1, "{stderr}");
        }
        if format == "github" {
            assert!(stdout.starts_with("::warning file=app.py,"), "{stdout}");
        } else {
            assert!(stdout.is_empty(), "{stdout}");
        }
    }
}

#[test]
fn an_unwritable_json_path_is_exit_2() {
    let r = notes_repo("cli-json-bad");
    let path = r.0.join("no-such-folder").join("r.json").to_string_lossy().into_owned();
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "--quiet", "--json", &path]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.is_empty() && stderr.contains("modern-tara:") && stderr.contains("r.json"), "{stdout}{stderr}");
}

#[test]
fn sarif_stdout_and_file_preserve_json_waivers_and_the_gate() {
    let r = python_repo_with(
        "cli-sarif",
        ">=3.12",
        OLD_STR,
        &[("waived.py", OLD_STR), ("modern-tara.toml", "[[waiver]]\nrule = \"UP018\"\npaths = [\"waived.py\"]\nreason = 'keep \"this\" \\ form'\n")],
    );
    let report = r.0.join("report.json").display().to_string();
    let sarif = r.0.join("report.sarif").display().to_string();
    for format in ["sarif", "github", "none", "json"] {
        let (code, stdout, stderr) =
            scan_raw(&r.0, &["--all-lines", "--stacks", "python", "--gate", "-q", "--format", format, "--json", &report, "--sarif", &sarif]);
        assert_eq!(code, 1, "{stdout}{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        let doc: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
        let log: Value = serde_json::from_slice(&fs::read(&sarif).unwrap()).unwrap();
        assert_eq!(log["version"], "2.1.0");
        assert!(log["$schema"].as_str().unwrap().starts_with("https://"));
        assert_eq!(log["runs"].as_array().unwrap().len(), 1);
        let run = &log["runs"][0];
        assert_eq!(run["tool"]["driver"]["name"], "modern-tara");
        assert_eq!(run["tool"]["driver"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(run["invocations"][0]["executionSuccessful"], true, "findings do not mean a failed execution");
        let results = run["results"].as_array().unwrap();
        assert_eq!(results.len(), doc["findings"].as_array().unwrap().len() + doc["waived"].as_array().unwrap().len());
        let active = results.iter().find(|f| f["ruleId"] == "UP018" && f["suppressions"].is_null()).unwrap();
        assert_eq!(active["level"], "error");
        assert_eq!(active["locations"][0]["physicalLocation"]["artifactLocation"], serde_json::json!({"uri": "app.py", "uriBaseId": "%SRCROOT%"}));
        assert_eq!(active["locations"][0]["physicalLocation"]["region"]["startLine"], 3);
        for key in ["kind", "confidence", "stack", "source"] {
            assert!(active["properties"][key].is_string(), "{active}");
        }
        assert!(!active["partialFingerprints"].as_object().unwrap().is_empty());
        let waived = results.iter().find(|f| f["suppressions"].is_array()).unwrap();
        assert_eq!(waived["suppressions"], serde_json::json!([{"kind": "external", "justification": "keep \"this\" \\ form"}]));
        match format {
            "sarif" => assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), log),
            "github" => assert!(stdout.starts_with("::error file=app.py,"), "{stdout}"),
            _ => assert!(stdout.is_empty(), "{stdout}"),
        }
    }
}

#[test]
fn sarif_fingerprints_follow_scanned_content_across_line_moves_and_revisions() {
    let r = python_repo("sarif-fingerprints", ">=3.12", OLD_STR);
    let read = |args: &[&str]| {
        let mut flags = vec!["--stacks", "python", "--format", "sarif", "-q"];
        flags.extend_from_slice(args);
        let (code, stdout, stderr) = scan_raw(&r.0, &flags);
        assert_eq!(code, 1, "{stdout}{stderr}");
        let log: Value = serde_json::from_str(&stdout).unwrap();
        log["runs"][0]["results"].as_array().unwrap().iter().find(|f| f["ruleId"] == "UP018").unwrap().clone()
    };
    let before = read(&["--all-lines"]);
    let revision = common::git_stdin(&r.0, &["rev-parse", "HEAD"], b"");
    fs::write(r.0.join("app.py"), format!("# moved\n\n{OLD_STR}")).unwrap();
    let after = read(&["--all-lines"]);
    assert_ne!(before["locations"], after["locations"]);
    assert_eq!(before["partialFingerprints"], after["partialFingerprints"]);
    git(&r.0, &["add", "app.py"]);
    fs::write(r.0.join("app.py"), "# a different work tree\nx = 0\n").unwrap();
    let staged = read(&["--staged", "--all-lines"]);
    assert_eq!(after["partialFingerprints"], staged["partialFingerprints"]);
    let from_revision = read(&["--range", &format!("{revision}..{revision}"), "--all-lines"]);
    assert_eq!(before["partialFingerprints"], from_revision["partialFingerprints"]);
}

#[test]
fn an_unwritable_sarif_path_is_exit_2() {
    let r = notes_repo("cli-sarif-bad");
    let path = r.0.join("missing/report.sarif").display().to_string();
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "--quiet", "--format", "none", "--sarif", &path]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stdout.is_empty() && stderr.contains("report.sarif"), "{stdout}{stderr}");
}

#[test]
fn sarif_file_does_not_redirect_default_json_stdout() {
    let r = notes_repo("cli-sarif-file");
    let path = r.0.join("report.sarif").display().to_string();
    let (code, stdout, stderr) = scan_raw(&r.0, &["--all-lines", "-q", "--sarif", &path]);
    assert_eq!(code, 0, "{stderr}");
    let json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["tool"], "modern-tara");
    let sarif: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(sarif["runs"][0]["results"], serde_json::json!([]));
    assert_eq!(sarif["runs"][0]["invocations"][0]["executionSuccessful"], true);
}

/// A reader that went away (`modern-tara --version | head -0`) is no panic (exit 101).
#[test]
fn a_closed_stdout_or_stderr_is_no_panic() {
    use std::process::Stdio;
    for args in [&["--help"][..], &["--version"], &["help", "scan"]] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(args).env("MODERN_TARA_HOME", own_home()).stdout(Stdio::piped()).spawn().unwrap();
        drop(child.stdout.take());
        assert_eq!(child.wait().unwrap().code(), Some(0), "{args:?}: stdout closed");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara")).args(["scan", "--bogus"]).stderr(Stdio::piped()).spawn().unwrap();
    drop(child.stderr.take());
    assert_eq!(child.wait().unwrap().code(), Some(2), "stderr closed");
}

/// A scan whose reader went away is no panic (101) and no failed scan (2): the
/// result is the gate's own, 0 or 1.
#[test]
fn a_scan_with_stdout_closed_ends_with_the_gates_code() {
    use std::process::Stdio;
    let r = notes_repo("cli-closed-stdout");
    let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--all-lines", "--quiet", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_CACHE", cache_for(&r.0))
        .env("MODERN_TARA_HOME", own_home())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let code = out.status.code();
    assert!(matches!(code, Some(0 | 1)), "{code:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Any other failed write to stdout (here, a full disk) is exit 2 with a message.
#[cfg(target_os = "linux")]
#[test]
fn a_scan_that_cannot_write_to_stdout_is_exit_2() {
    let r = notes_repo("cli-full-stdout");
    let full = fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--all-lines", "--quiet", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_CACHE", cache_for(&r.0))
        .env("MODERN_TARA_HOME", own_home())
        .stdout(full)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot write to stdout"), "{stderr}");
}

/// `--version` warns about a tool that differs from the pin, and still exits 0.
#[test]
fn version_warns_when_a_tool_differs_from_tools_toml() {
    let home = bare_home("pin", None);
    fs::write(home.0.join("tools.toml"), "[tools]\nruff = \"0.0.1\"\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).arg("--version").env("MODERN_TARA_HOME", &home.0).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.starts_with("modern-tara ") && text.lines().any(|l| l.starts_with("warning: ruff:")), "{text}");
    for alias in ["-V", "version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_modern-tara")).arg(alias).env("MODERN_TARA_HOME", &home.0).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{alias}");
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("modern-tara "), "{alias}");
    }
}

/// An empty `CARGO_HOME` made `bin/cargo` in the current folder a candidate:
/// a planted file there must never be found, let alone run.
#[test]
fn an_empty_cargo_home_does_not_pick_up_tools_from_the_current_folder() {
    let dir = std::env::temp_dir().join(format!("mt-test-relative-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&dir);
    let guard = TempRepo(dir.clone());
    let exe = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["cargo", "rustc", "ast-grep"] {
        fs::write(bin.join(exe(name)), "not a program").unwrap();
    }
    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("--version")
        .current_dir(&dir)
        .env("CARGO_HOME", "")
        .env("PATH", &empty)
        .env("HOME", &empty)
        .env("USERPROFILE", &empty)
        .env("MODERN_TARA_HOME", own_home())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    for name in ["rustc", "clippy", "ast-grep"] {
        let line = text.lines().find(|l| l.trim_start().starts_with(name)).unwrap_or_default();
        assert!(line.ends_with("not found"), "{name}: {text}");
    }
    drop(guard);
}
