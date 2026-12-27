//! C/C++ through the real clang-tidy, using tiny repositories. Like the
//! other fixture tests, a missing native tool reports skipped with a note.
//! YAML parsing, pin resolution and missing-tool behaviour also have unit tests.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", root.join(".no-hooks").display()))
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn repo(database: bool) -> Repo {
    let root = std::env::temp_dir().join(format!("mt-cpp-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&root).unwrap();
    let repo = Repo(root);
    if database {
        write(&repo.0, "compile_commands.json", include_str!("fixtures/cpp/database/compile_commands.json"));
        write(&repo.0, "src/example.cpp", "int *pointer() { return nullptr; }\n");
        write(&repo.0, "include/config.h", include_str!("fixtures/cpp/database/include/config.h"));
    } else {
        write(&repo.0, "example.cpp", "int *pointer() { return nullptr; }\n");
    }
    git(&repo.0, &["init", "-q", "-b", "main"]);
    git(&repo.0, &["add", "-A"]);
    git(&repo.0, &["commit", "-q", "--no-verify", "-m", "base"]);
    if database {
        write(&repo.0, "src/example.cpp", include_str!("fixtures/cpp/database/src/example.cpp"));
    } else {
        write(&repo.0, "example.cpp", include_str!("fixtures/cpp/standalone/example.cpp"));
    }
    git(&repo.0, &["add", "-A"]);
    git(&repo.0, &["commit", "-q", "--no-verify", "-m", "change"]);
    repo
}

fn raw(repo: &Repo, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--repo"])
        .arg(&repo.0)
        .args(args)
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap()
}

fn scan(repo: &Repo, args: &[&str]) -> (i32, Value) {
    let out = raw(repo, args);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap_or(-1), report)
}

fn missing(report: &Value) -> bool {
    let stack = &report["stacks"][0];
    if stack["status"] == "skipped" {
        assert!(stack["message"].as_str().unwrap().contains("clang-tidy"));
        assert!(!stack["unscanned"].as_array().unwrap().is_empty(), "{stack}");
        eprintln!("skipped: {}", stack["message"]);
        true
    } else {
        false
    }
}

fn gate() -> [&'static str; 5] {
    ["--range", "HEAD~1..HEAD", "--stacks", "cpp", "--gate"]
}

#[test]
fn standalone_default_pin_has_low_confidence_and_no_patch() {
    let repo = repo(false);
    let patch = repo.0.join("suggested.patch");
    let (code, report) = scan(&repo, &[&gate()[..], &["--patch", patch.to_str().unwrap()]].concat());
    if missing(&report) {
        assert_eq!(code, 2);
        return;
    }
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["stacks"][0]["pins"]["files"]["example.cpp"]["found"], false);
    assert_eq!(report["stacks"][0]["pins"]["files"]["example.cpp"]["standard"], "c++17");
    let hits = report["findings"].as_array().unwrap();
    assert!(hits.iter().any(|f| f["rule"] == "modernize-use-nullptr" && f["confidence"] == "low"), "{report}");
    assert_eq!(report["patch"]["files"], 0);
    assert_eq!(fs::read_to_string(repo.0.join("example.cpp")).unwrap(), include_str!("fixtures/cpp/standalone/example.cpp"));
}

#[test]
fn database_fixes_patch_and_upgrade_plan_preserve_the_source() {
    let repo = repo(true);
    let patch = repo.0.join("suggested.patch");
    let before = fs::read(repo.0.join("src/example.cpp")).unwrap();
    let (code, report) = scan(&repo, &[&gate()[..], &["--patch", patch.to_str().unwrap()]].concat());
    if missing(&report) {
        assert_eq!(code, 2);
        return;
    }
    assert_eq!(code, 1, "{report}");
    let hits = report["findings"].as_array().unwrap();
    assert!(hits.iter().any(|f| f["rule"] == "modernize-use-nullptr" && f["kind"] == "modern" && f["confidence"] == "high"), "{report}");
    assert!(
        hits.iter().any(|f| f["rule"] == "modernize-use-std-print"
            && f["kind"] == "needs-newer"
            && f["upgrade"]["pin"] == "-std"
            && f["upgrade"]["from"] == "c++17"
            && f["upgrade"]["to"] == "c++23"),
        "{report}"
    );
    assert!(report["upgrades"].as_array().unwrap().iter().any(|u| u["stack"] == "cpp" && u["to"] == "c++23"), "{report}");
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert!(fs::read_to_string(&patch).unwrap().contains("+int *pointer() { return nullptr; }"));
    git(&repo.0, &["apply", "--check", patch.to_str().unwrap()]);
    assert_eq!(fs::read(repo.0.join("src/example.cpp")).unwrap(), before);
    let pin = &report["stacks"][0]["pins"]["files"]["src/example.cpp"];
    assert_eq!(pin["source"], "compile_commands.json");
    assert_eq!(pin["found"], true);
}

#[test]
fn cpp_waivers_and_baseline_use_the_shared_contract() {
    let repo = repo(true);
    let (_, probe) = scan(&repo, &gate());
    if missing(&probe) {
        return;
    }
    let baseline = repo.0.join("debt.json");
    let out = raw(&repo, &["--stacks", "cpp", "--baseline-write", baseline.to_str().unwrap()]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    if missing(&report) {
        return;
    }
    assert!(baseline.is_file(), "{report}");
    let (code, compared) = scan(&repo, &["--stacks", "cpp", "--baseline", baseline.to_str().unwrap(), "--gate"]);
    assert_eq!(code, 0, "{compared}");
    assert_eq!(compared["baseline"]["regressions"], serde_json::json!([]));
    write(
        &repo.0,
        "modern-tara.toml",
        "[[waiver]]\nrule = \"modernize-use-nullptr\"\npaths = [\"src/*.cpp\"]\nreason = \"Keep this pointer spelling for now\"\n",
    );
    git(&repo.0, &["add", "modern-tara.toml"]);
    git(&repo.0, &["commit", "-q", "--no-verify", "-m", "waiver"]);
    let (code, waived) = scan(&repo, &["--range", "HEAD~2..HEAD", "--stacks", "cpp", "--gate"]);
    assert_eq!(code, 0, "{waived}");
    assert!(waived["waived"].as_array().unwrap().iter().any(|w| w["rule"] == "modernize-use-nullptr"), "{waived}");
}

#[test]
fn every_output_format_and_stack_selection_accept_cpp() {
    let repo = repo(true);
    let (_, probe) = scan(&repo, &gate());
    for format in ["json", "sarif", "github", "none"] {
        let out = raw(&repo, &[&gate()[..], &["--format", format]].concat());
        if missing(&probe) {
            assert_eq!(out.status.code(), Some(2));
            continue;
        }
        assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        match format {
            "json" => {
                assert!(serde_json::from_str::<Value>(&text).is_ok());
            }
            "sarif" => {
                let sarif: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(sarif["version"], "2.1.0");
                assert!(!sarif["runs"][0]["results"].as_array().unwrap().is_empty(), "{sarif}");
            }
            "github" => assert!(text.contains("::error file=src/example.cpp")),
            "none" => assert_eq!(text, ""),
            _ => unreachable!(),
        }
    }
    let (code, _) = scan(&repo, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--gate"]);
    assert_eq!(code, 2);
    let (code, _) = scan(&repo, &["--range", "HEAD~1..HEAD", "--stacks", "python", "--gate", "--allow-skipped", "cpp"]);
    assert_eq!(code, 0);
}

#[test]
fn c23_is_separate_and_compile_errors_do_not_pass_the_gate() {
    let repo = repo(false);
    write(&repo.0, "example.c", "int *pointer(void) { return 0; }\n");
    write(&repo.0, "CMakeLists.txt", "set(CMAKE_C_STANDARD 17)\n");
    let (code, report) = scan(&repo, &["--files", "example.c", "--all-lines", "--stacks", "cpp", "--gate"]);
    if missing(&report) {
        assert_eq!(code, 2);
        return;
    }
    assert_eq!(code, 0, "{report}");
    assert!(
        report["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "modernize-use-nullptr" && f["kind"] == "needs-newer" && f["upgrade"]["to"] == "23"),
        "{report}"
    );
    write(&repo.0, "example.c", "this is not C;\n");
    let (code, broken) = scan(&repo, &["--files", "example.c", "--all-lines", "--stacks", "cpp", "--gate"]);
    assert_eq!(code, 2, "{broken}");
    // The compiler's first error, in the repository's path.
    let reason = broken["stacks"][0]["unscanned"][0]["reason"].as_str().unwrap();
    assert!(reason.starts_with("clang-tidy could not analyse it: example.c:1:1: error: "), "{broken}");
}

#[test]
fn range_and_staged_scans_use_their_own_pins_and_bytes() {
    let repo = repo(true);
    write(
        &repo.0,
        "compile_commands.json",
        "[{\"directory\":\".\",\"file\":\"src/example.cpp\",\"arguments\":[\"clang++\",\"-std=c++23\",\"-Iinclude\",\"-c\",\"src/example.cpp\"]}]",
    );
    write(&repo.0, "src/example.cpp", "int *pointer() { return nullptr; }\n");
    let (_, historical) = scan(&repo, &gate());
    if missing(&historical) {
        return;
    }
    assert_eq!(historical["stacks"][0]["pins"]["files"]["src/example.cpp"]["value"], "c++17");
    assert!(historical["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "modernize-use-nullptr"), "{historical}");
    git(&repo.0, &["add", "compile_commands.json", "src/example.cpp"]);
    write(&repo.0, "src/example.cpp", "not C++;\n");
    let (code, staged) = scan(&repo, &["--staged", "--stacks", "cpp", "--gate"]);
    assert_eq!(code, 0, "{staged}");
    assert_eq!(staged["stacks"][0]["pins"]["files"]["src/example.cpp"]["value"], "c++23");
}

#[test]
fn an_unqualified_h_header_is_c_even_with_a_cpp_driver() {
    let repo = repo(false);
    write(&repo.0, "api.h", "typedef _Bool Flag;\nFlag enabled(void) { return 1; }\n");
    write(&repo.0, "compile_commands.json", r#"[{"directory":".","file":"api.h","arguments":["clang++","-c","api.h"]}]"#);
    let (code, report) = scan(&repo, &["--files", "api.h", "--all-lines", "--stacks", "cpp", "--gate"]);
    if missing(&report) {
        assert_eq!(code, 2);
        return;
    }
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["stacks"][0]["pins"]["files"]["api.h"]["standard"], "c17");
    assert_eq!(report["stacks"][0]["unscanned"], serde_json::json!([]));
}
