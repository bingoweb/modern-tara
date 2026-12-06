//! Go stack runs on tiny repositories built at test time: each test pins one
//! way the stack once reported a clean gate (or a wrong verdict) for code it
//! had not analysed. A machine without Go 1.26+ skips them with a note,
//! except in CI (env `CI` set), where Go is installed and a skip fails.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct TempRepo(PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_dir_all(format!("{}-cache", self.0.display()));
        let _ = fs::remove_dir_all(format!("{}-home", self.0.display()));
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

/// `base` as the first commit and `change` as the second.
fn files_repo(name: &str, base: &[(&str, &str)], change: &[(&str, &str)]) -> TempRepo {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mt-gofix-{name}-{}-{n}", std::process::id()));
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
    write(change);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "change"]);
    guard
}

/// `modern-tara scan --range HEAD~1..HEAD --stacks go --gate` with the
/// repository's rules as home, or `home` instead.
fn gate(r: &TempRepo, home: Option<&Path>, env: &[(&str, &std::ffi::OsStr)]) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_modern-tara"));
    cmd.args(["scan", "--range", "HEAD~1..HEAD", "--stacks", "go", "--gate", "--quiet", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_CACHE", format!("{}-cache", r.0.display()))
        .env("MODERN_TARA_HOME", home.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR"))));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("modern-tara");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap_or(-1), v)
}

/// Whether this run is CI (`CI` set, not `false`/`0`), where Go 1.26+ and ast-grep are installed.
fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
}

/// The go report, or `None` (with a note) when the stack was skipped; in CI
/// a skip fails the test: there it would let every assertion go unchecked.
fn go_report(v: &Value) -> Option<Value> {
    let report = v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == "go").cloned().expect("go report");
    if report["status"] == "skipped" {
        assert!(!in_ci(), "go was skipped in CI, where Go is installed: {}", report["message"]);
        eprintln!("go: skipped ({})", report["message"]);
        return None;
    }
    Some(report)
}

fn has(v: &Value, file: &str, rule: &str) -> bool {
    v["findings"].as_array().unwrap().iter().any(|f| f["file"] == file && f["rule"] == rule)
}

const MOD: (&str, &str) = ("go.mod", "module example.com/m\n\ngo 1.27\n");

/// An external test package (`package a_test`) that type-checks only on Linux:
/// the host build fails only that variant (`# example.com/m/a_test`) while
/// the package itself has a JSON entry. The file must be retried on Linux,
/// never counted as analysed.
#[test]
fn go_external_test_package_failing_on_the_host_is_retried() {
    let r = files_repo(
        "xtest",
        // `a` itself has a finding on an unchanged line, so vet prints its entry.
        &[MOD, ("a/a.go", "package a\n\nfunc A(v interface{}) {}\n")],
        &[("a/x_test.go", "package a_test\n\nimport \"syscall\"\n\nfunc X(v interface{}) { _ = syscall.Kill(1, 9) }\n")],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(has(&v, "a/x_test.go", "go/any"), "{v}");
    assert_eq!(code, 1, "{v}");
}

/// A folder named `e2e_test` holds package `e2e` (import path
/// `example.com/m/e2e_test`) that compiles only on Linux: it is a package of
/// its own, not a test variant of `example.com/m/e2e`.
#[test]
fn go_folder_ending_in_test_is_a_package_not_a_test_variant() {
    let r = files_repo(
        "e2e",
        &[MOD, ("e2e/e.go", "package e2e\n\nfunc E() {}\n")],
        &[("e2e_test/run.go", "package e2e\n\nimport \"syscall\"\n\nfunc Run(v interface{}) { _ = syscall.Kill(1, 9) }\n")],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(has(&v, "e2e_test/run.go", "go/any"), "{v}");
    assert_eq!(code, 1, "{v}");
}

/// A changed package whose (unchanged) dependency compiles only on Linux: the
/// failure header names the dependency, the changed package prints nothing.
#[test]
fn go_package_whose_dependency_fails_on_the_host_is_retried() {
    let r = files_repo(
        "dep",
        &[MOD, ("b/b.go", "package b\n\nimport \"syscall\"\n\nfunc K() error { return syscall.Kill(1, 9) }\n"), ("svc/svc.go", "package svc\n")],
        &[("svc/svc.go", "package svc\n\nimport \"example.com/m/b\"\n\nvar _ = b.K\n\nfunc F(v interface{}) {}\n")],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(has(&v, "svc/svc.go", "go/any"), "{v}");
    assert_eq!(code, 1, "{v}");
}

/// `go fix` leaves generated files alone, so neither vet nor the catalogue
/// reports them; the hand-written file next to it still is.
#[test]
fn go_generated_files_are_not_reported() {
    let generated = "// Code generated by stringer; DO NOT EDIT.\n\npackage g\n\nimport \"sort\"\n\nfunc G(v interface{}, x []string) { sort.Strings(x) }\n";
    let r = files_repo("generated", &[MOD, ("g/doc.go", "package g\n")], &[("g/g.go", generated), ("g/hand.go", "package g\n\nfunc H(v interface{}) {}\n")]);
    let (code, v) = gate(&r, None, &[]);
    let Some(report) = go_report(&v) else { return };
    let files: Vec<&str> = v["findings"].as_array().unwrap().iter().map(|f| f["file"].as_str().unwrap()).collect();
    assert!(files.iter().all(|f| *f == "g/hand.go") && has(&v, "g/hand.go", "go/any"), "{v}");
    assert!(report["message"].as_str().unwrap().contains("1 generated file"), "{}", report["message"]);
    assert_eq!(code, 1, "{v}");

    let only = files_repo("generated-only", &[MOD, ("g/doc.go", "package g\n")], &[("g/g.go", generated)]);
    let (code, v) = gate(&only, None, &[]);
    assert!(v["findings"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(code, 0, "{v}");
}

/// Packages of the module named like std ones (`internal/ioutil`, `sort`,
/// `types`, `importer`, `reflect`): the catalogue rules need the std import.
#[test]
fn go_catalogue_rules_need_the_std_import() {
    let r = files_repo(
        "lookalike",
        &[
            MOD,
            ("internal/ioutil/u.go", "package ioutil\n\nfunc ReadAll(int) int { return 0 }\n\nvar Discard = 1\n"),
            ("internal/sort/s.go", "package sort\n\nfunc Strings([]string) {}\n"),
            ("internal/types/t.go", "package types\n\nfunc NewSignature(int) int { return 0 }\n"),
            ("internal/importer/i.go", "package importer\n\nfunc For(string) int { return 0 }\n"),
            ("internal/reflect/r.go", "package reflect\n\nconst Ptr = 1\n\nfunc PtrTo(int) int { return 0 }\n"),
            ("app/app.go", "package app\n"),
        ],
        &[(
            "app/app.go",
            "package app\n\nimport (\n\t\"example.com/m/internal/importer\"\n\t\"example.com/m/internal/ioutil\"\n\t\"example.com/m/internal/reflect\"\n\t\"example.com/m/internal/sort\"\n\t\"example.com/m/internal/types\"\n)\n\nfunc F() int {\n\tsort.Strings(nil)\n\treturn ioutil.ReadAll(1) + ioutil.Discard + types.NewSignature(1) + importer.For(\"gc\") + reflect.Ptr + reflect.PtrTo(1)\n}\n",
        )],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(v["findings"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(code, 0, "{v}");
}

const CLEAR_LOOP: &str = "package m\n\nfunc C(m map[string]int) {\n\tfor k := range m {\n\t\tdelete(m, k)\n\t}\n}\n";

/// A home without `rules/go.yml` cannot run the catalogue: the stack fails
/// instead of passing the `clear(m)` loop it would have reported.
#[test]
fn go_without_catalogue_rules_fails_the_stack() {
    let r = files_repo("norules", &[MOD, ("c.go", "package m\n")], &[("c.go", CLEAR_LOOP)]);
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    assert!(has(&v, "c.go", "go-map-delete-loop-clear"), "{v}");
    assert_eq!(code, 1);
    let home = PathBuf::from(format!("{}-home", r.0.display()));
    fs::create_dir_all(&home).unwrap();
    let (code, v) = gate(&r, Some(&home), &[]);
    let report = go_report(&v).unwrap();
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("go.yml is missing"), "{}", report["message"]);
    assert_eq!(code, 2, "{v}");
}

/// Without ast-grep the catalogue cannot run: the stack fails.
#[test]
fn go_without_ast_grep_fails_the_stack() {
    let Some(go) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(format!("go{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file())
    else {
        assert!(!in_ci(), "go is not on PATH in CI, where it is installed");
        return;
    };
    let r = files_repo("noastgrep", &[MOD, ("c.go", "package m\n")], &[("c.go", CLEAR_LOOP)]);
    let home = PathBuf::from(format!("{}-home", r.0.display()));
    fs::create_dir_all(&home).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .find(|d| d.join(format!("git{}", std::env::consts::EXE_SUFFIX)).is_file())
        .unwrap();
    let dirs = [go.parent().unwrap().to_path_buf(), git];
    if dirs.iter().any(|d| d.join(format!("ast-grep{}", std::env::consts::EXE_SUFFIX)).is_file()) {
        eprintln!("ast-grep sits next to go or git: cannot hide it");
        return;
    }
    let path = std::env::join_paths(dirs).unwrap();
    // No ast-grep on PATH, in ~/.local/bin or in CARGO_HOME/bin; the rules stay the repository's.
    let env: Vec<(&str, &std::ffi::OsStr)> =
        vec![("PATH", path.as_os_str()), ("USERPROFILE", home.as_os_str()), ("HOME", home.as_os_str()), ("CARGO_HOME", home.as_os_str())];
    let (code, v) = gate(&r, None, &env);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("ast-grep not found"), "{}", report["message"]);
    assert_eq!(code, 2, "{v}");
}

/// A file excluded only by the legacy `// +build ignore` line is one the go
/// tool never builds: named in the message, not an unscanned file.
#[test]
fn go_legacy_plus_build_ignore_is_never_built() {
    let r = files_repo("plusbuild", &[MOD, ("a.go", "package m\n")], &[("gen.go", "// +build ignore\n\npackage main\n\nfunc main() { var _ interface{} }\n")]);
    let (code, v) = gate(&r, None, &[]);
    let Some(report) = go_report(&v) else { return };
    assert!(report["message"].as_str().unwrap().contains("never builds gen.go"), "{v}");
    assert_eq!(report["unscanned"].as_array().map_or(0, Vec::len), 0, "{v}");
    assert_eq!(code, 0, "{v}");
}

/// `./...` skips `vendor` folders at any depth, not only the module's own.
#[test]
fn go_nested_vendor_is_never_built() {
    let dep = |body: &str| format!("package dep\n\nfunc D(v interface{{}}) {{{body}}}\n");
    let r = files_repo(
        "nestedvendor",
        &[MOD, ("a.go", "package m\n"), ("tools/vendor/example.com/dep/dep.go", &dep(""))],
        &[("tools/vendor/example.com/dep/dep.go", &dep(" _ = v "))],
    );
    let (code, v) = gate(&r, None, &[]);
    let Some(report) = go_report(&v) else { return };
    assert!(report["message"].as_str().unwrap().contains("never builds tools/vendor/example.com/dep/dep.go"), "{v}");
    assert!(v["findings"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(code, 0, "{v}");
}

/// A catalogue rule on a line hides only the `go/inline` finding of its own
/// callee: another `//go:fix inline` callee on the same line stays.
#[test]
fn go_catalogue_line_keeps_inline_findings_of_other_callees() {
    let r = files_repo(
        "inlinecallee",
        &[
            MOD,
            (
                "lib/lib.go",
                "package lib\n\nimport \"io\"\n\n//go:fix inline\nfunc Old(r io.Reader) io.Reader { return New(r) }\n\nfunc New(r io.Reader) io.Reader { return r }\n",
            ),
            ("a.go", "package m\n"),
        ],
        &[(
            "a.go",
            "package m\n\nimport (\n\t\"io\"\n\t\"io/ioutil\"\n\n\t\"example.com/m/lib\"\n)\n\nfunc R(r io.Reader) { _, _ = ioutil.ReadAll(lib.Old(r)) }\n",
        )],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    let on_line: Vec<(String, String)> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == "a.go" && f["line"] == 10)
        .map(|f| (f["rule"].as_str().unwrap().to_string(), f["message"].as_str().unwrap().to_string()))
        .collect();
    assert!(on_line.iter().any(|(r, _)| r == "go-ioutil-io-os"), "{on_line:?}");
    assert!(on_line.iter().any(|(r, m)| r == "go/inline" && m.contains("lib.Old")), "{on_line:?}");
    assert!(!on_line.iter().any(|(r, m)| r == "go/inline" && m.contains("ioutil.ReadAll")), "{on_line:?}");
    assert_eq!(code, 1);
}

/// `(line, kind, confidence, upgrade from, upgrade to)` of a finding.
type Verdict = (u64, String, String, Option<String>, Option<String>);

/// The [`Verdict`] of each `go/inline` finding in `file`.
fn inline_verdicts(v: &Value, file: &str) -> Vec<Verdict> {
    let text = |x: &Value| x.as_str().map(String::from);
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == file && f["rule"] == "go/inline")
        .map(|f| {
            (f["line"].as_u64().unwrap(), text(&f["kind"]).unwrap(), text(&f["confidence"]).unwrap(), text(&f["upgrade"]["from"]), text(&f["upgrade"]["to"]))
        })
        .collect()
}

/// A std call the inliner refuses only for the Go version (a parenthesised
/// callee, so no catalogue rule takes the line) is still reported when the
/// raised copy does not load: go 1.13 leaves an inconsistent
/// `vendor/modules.txt` alone, the raised go line reads it and fails. The
/// gate used to pass with only a note. `importer.ForCompiler` (Go 1.12) is
/// there at go 1.13: high `modern`. `io.ReadAll` (Go 1.16) is not: like the
/// catalogue rule, `needs-newer` from 1.13 to 1.16, never `modern`.
#[test]
fn go_std_inline_call_survives_a_raised_copy_that_does_not_load() {
    let r = files_repo(
        "raisedfail",
        &[
            ("go.mod", "module example.com/m\n\ngo 1.13\n"),
            ("vendor/modules.txt", "# example.com/x v1.0.0\n## explicit\nexample.com/x\n"),
            ("a.go", "package m\n"),
        ],
        &[(
            "a.go",
            "package m\n\nimport (\n\t\"go/importer\"\n\t\"io\"\n\t\"io/ioutil\"\n)\n\nfunc R(r io.Reader) { _, _ = (ioutil.ReadAll)(r) }\n\nfunc I() { _ = (importer.For)(\"gc\", nil) }\n",
        )],
    );
    let (code, v) = gate(&r, None, &[]);
    let Some(report) = go_report(&v) else { return };
    let message = report["message"].as_str().unwrap();
    assert!(message.contains("the raised copy (go") && message.contains("did not load"), "{message}");
    let modern = (11, "modern".to_string(), "high".to_string(), None, None);
    let held = (9, "needs-newer".to_string(), "high".to_string(), Some("1.13".to_string()), Some("1.16".to_string()));
    assert_eq!(inline_verdicts(&v, "a.go"), vec![held, modern], "{v}");
    let messages: Vec<&str> = v["findings"].as_array().unwrap().iter().filter(|f| f["rule"] == "go/inline").filter_map(|f| f["message"].as_str()).collect();
    assert!(messages[0].starts_with("Call of ioutil.ReadAll should be inlined"), "{messages:?}");
    assert!(
        messages.iter().all(|m| m.contains("the newer-Go check could not run: its copy did not load, so this comes from go fix's refusal alone")),
        "{messages:?}"
    );
    assert_eq!(code, 1, "{v}");
}

/// The inliner names `iu.ReadAll` (`iu "io/ioutil"`) and a dot import's
/// `ReadAll` by the package's own name, `ioutil.ReadAll`: both are std calls,
/// high `modern` like the plain import at go 1.21, never a `needs-newer` the
/// gate passes. At go 1.15 `io.ReadAll` (Go 1.16) does not exist yet: there
/// the same calls are `needs-newer` to 1.16, as the catalogue rule would say.
#[test]
fn go_std_inline_call_through_an_aliased_or_dot_import_is_modern() {
    let alias = "\t\"io\"\n\tiu \"io/ioutil\"\n)\n\nfunc A(r io.Reader) { _, _ = iu.ReadAll(r) }\n";
    let dot = "\t\"io\"\n\t. \"io/ioutil\"\n)\n\nfunc B(r io.Reader) { _, _ = ReadAll(r) }\n";
    let (m_alias, m_dot) = (format!("package m\n\nimport (\n{alias}"), format!("package m\n\nimport (\n{dot}"));
    let (o_alias, o_dot) = (format!("package old\n\nimport (\n{alias}"), format!("package old\n\nimport (\n{dot}"));
    let r = files_repo(
        "aliasstd",
        &[
            ("go.mod", "module example.com/m\n\ngo 1.21\n"),
            ("a.go", "package m\n"),
            ("b.go", "package m\n"),
            ("old/go.mod", "module example.com/old\n\ngo 1.15\n"),
            ("old/a.go", "package old\n"),
            ("old/b.go", "package old\n"),
        ],
        &[("a.go", &m_alias), ("b.go", &m_dot), ("old/a.go", &o_alias), ("old/b.go", &o_dot)],
    );
    let (code, v) = gate(&r, None, &[]);
    if go_report(&v).is_none() {
        return;
    }
    for file in ["a.go", "b.go"] {
        assert_eq!(inline_verdicts(&v, file), vec![(8, "modern".into(), "high".into(), None, None)], "{file}: {v}");
    }
    for file in ["old/a.go", "old/b.go"] {
        let held = (8, "needs-newer".to_string(), "high".to_string(), Some("1.15".to_string()), Some("1.16".to_string()));
        assert_eq!(inline_verdicts(&v, file), vec![held], "{file}: {v}");
    }
    assert_eq!(code, 1, "{v}");
}

/// A go.mod the scan cannot read (over the 8 MiB read cap) is an error, not
/// a module without a go line (Go 1.16).
#[test]
fn go_unreadable_go_mod_is_an_error() {
    let big = format!("module example.com/m\n\ngo 1.27\n{}", "// padding padding padding padding padding\n".repeat(220_000));
    let r = files_repo("bigmod", &[("go.mod", &big), ("a.go", "package m\n")], &[("a.go", "package m\n\nfunc F(v interface{}) {}\n")]);
    let (code, v) = gate(&r, None, &[]);
    let Some(report) = go_report(&v) else { return };
    assert_eq!(report["status"], "error", "{v}");
    assert!(report["message"].as_str().unwrap().contains("cannot read go.mod"), "{}", report["message"]);
    assert!(!report["pins"]["go"].to_string().contains("1.16"), "{v}");
    assert_ne!(code, 0, "{v}");
}
