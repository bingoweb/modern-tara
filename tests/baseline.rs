//! Whole-repository inventories exercise native ruff, waivers, git moves and the gate.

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

impl Repo {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let s = Self(std::env::temp_dir().join(format!("mt-baseline-{}-{n}", std::process::id())));
        fs::create_dir_all(s.repo()).unwrap();
        s.git(&["init", "-q", "-b", "main"]);
        s.write("pyproject.toml", "[project]\nname = 'debt-fixture'\nversion = '0.0.0'\nrequires-python = '>=3.12'\n");
        s.write("app.py", "a = str('old')\n");
        s.write("other.py", "b = str('old')\n");
        s.write("waived.py", "c = str('old')\n");
        s.write("modern-tara.toml", "[[waiver]]\nrule = 'UP018'\npaths = ['waived.py']\nreason = 'fixture'\n");
        s.commit();
        s
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
    fn baseline(&self) -> PathBuf {
        self.0.join("debt.json")
    }
    fn write(&self, path: &str, text: &str) {
        fs::write(self.repo().join(path), text).unwrap();
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(self.repo())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().into()
    }
    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "fixture"]);
    }
    fn scan(&self, args: &[&str]) -> Output {
        self.scan_at(&self.repo(), args)
    }
    fn scan_at(&self, repo: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_modern-tara"))
            .args(["scan", "--repo"])
            .arg(repo)
            .args(args)
            .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
            .env("MODERN_TARA_CACHE", self.0.join("cache"))
            .output()
            .unwrap()
    }
    fn capture(&self) -> Vec<u8> {
        let out = self.scan(&["--baseline-write", self.baseline().to_str().unwrap(), "--gate"]);
        assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
        let doc = document(&out);
        assert!(doc["stacks"].as_array().unwrap().iter().all(|s| s["status"] == "ok"), "{doc}");
        assert_eq!(doc["waived"].as_array().unwrap().len(), 1, "{doc}");
        fs::read(self.baseline()).unwrap()
    }
    fn compare(&self, extra: &[&str]) -> Output {
        let path = self.baseline();
        let mut args = vec!["--baseline", path.to_str().unwrap(), "--gate"];
        args.extend(extra);
        self.scan(&args)
    }
}

fn document(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn inventory_round_trip_is_sorted_line_independent_and_excludes_waivers_and_untracked_files() {
    let r = Repo::new();
    r.write("untracked.py", "u = str('untracked')\n");
    let bytes = r.capture();
    let doc: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["commit"], r.git(&["rev-parse", "HEAD"]));
    assert_eq!(doc["version"], env!("CARGO_PKG_VERSION"));
    let rows = doc["counts"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{doc}");
    assert_eq!(rows[0]["file"], "app.py");
    assert_eq!(rows[1]["file"], "other.py");
    assert!(rows.iter().all(|r| r["rule"] == "UP018" && r["count"] == 1 && r.get("line").is_none()), "{doc}");
    assert_eq!(r.capture(), bytes, "same inventory must be byte-stable");
    r.write("app.py", "# lines can move\n\n\na = str('old')\n");
    assert_eq!(r.capture(), bytes, "line shifts must not change counts or metadata");
    let out = r.compare(&[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(document(&out)["baseline"]["regressions"], serde_json::json!([]));
    assert!(String::from_utf8_lossy(&out.stderr).contains("debt: 2 → 2 (+0)"));
    assert_eq!(fs::read(r.baseline()).unwrap(), bytes, "comparison never updates the input");
    assert_eq!(r.scan(&["--baseline", r.baseline().to_str().unwrap()]).status.code(), Some(0), "existing debt passes without --gate too");
    assert_eq!(r.git(&["diff", "--name-only"]), "app.py", "no implicit repository writes");
}

#[test]
fn per_file_regressions_block_even_when_total_debt_is_unchanged_and_improvements_pass() {
    let r = Repo::new();
    r.capture();
    r.write("app.py", "a = str('old')\nb = str('added')\n");
    r.write("other.py", "b = 'fixed'\n");
    let out = r.compare(&[]);
    assert_eq!(out.status.code(), Some(1));
    let debt = &document(&out)["baseline"];
    assert_eq!(debt["total_before"], 2);
    assert_eq!(debt["total_now"], 2);
    assert_eq!(debt["regressions"][0]["file"], "app.py");
    assert_eq!(debt["regressions"][0]["delta"], 1);
    assert_eq!(debt["regressions"][0]["gate"], true);
    assert_eq!(debt["improved"][0]["file"], "other.py");
    r.write("app.py", "a = str('old')\n");
    let out = r.compare(&[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("debt: 2 → 1 (−1)"));
    assert_eq!(r.compare(&["--quiet"]).stderr, Vec::<u8>::new());
}

#[test]
fn moves_carry_debt_deletions_improve_and_range_scans_use_the_target_revision() {
    let r = Repo::new();
    r.capture();
    r.git(&["mv", "app.py", "moved.py"]);
    fs::remove_file(r.repo().join("other.py")).unwrap();
    let out = r.compare(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(document(&out)["baseline"]["regressions"], serde_json::json!([]));
    r.commit();
    r.write("moved.py", "a = str('old')\nb = str('extra')\n");
    let out = r.compare(&["--range", "HEAD~1..HEAD"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(document(&out)["baseline"]["total_now"], 1);
    let out = r.compare(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(document(&out)["baseline"]["regressions"][0]["before"], 1);
}

#[test]
fn explicit_repository_output_is_allowed_and_bad_or_incomplete_inputs_exit_two() {
    let r = Repo::new();
    let local = r.repo().join("debt.json");
    let out = r.scan(&["--baseline-write", local.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(local.is_file());
    let out = r.scan(&["--baseline-write", r.baseline().to_str().unwrap(), "--stacks", "rust", "--allow-skipped", "all"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!r.baseline().exists(), "partial inventories must not be written");
    fs::write(r.baseline(), "{}").unwrap();
    assert_eq!(r.compare(&[]).status.code(), Some(2));
    r.capture();
    let out = r.compare(&["--stacks", "rust"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(document(&out)["baseline"]["improved"], serde_json::json!([]));
    let out = r.compare(&["--json", r.baseline().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let alias = r.0.join(".").join("debt.json");
    assert_eq!(r.compare(&["--sarif", alias.to_str().unwrap()]).status.code(), Some(2));
    let out = r.scan(&["--baseline-write", r.0.join("missing/debt.json").to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!Path::new(&r.0.join("missing")).exists());
}

#[test]
fn staged_inventory_uses_index_contents_and_a_subfolder_still_scans_the_whole_repository() {
    let r = Repo::new();
    fs::create_dir_all(r.repo().join("sub")).unwrap();
    r.write("sub/nested.py", "n = str('nested')\n");
    r.commit();
    r.capture();
    r.write("app.py", "a = 'fixed'\n");
    r.git(&["add", "app.py"]);
    r.write("app.py", "a = str('old')\nb = str('extra')\n");
    let out = r.scan_at(&r.repo().join("sub"), &["--baseline", r.baseline().to_str().unwrap(), "--staged", "--gate"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(document(&out)["baseline"]["total_now"], 2);
    assert_eq!(document(&out)["baseline"]["improved"][0]["file"], "app.py");
    assert_eq!(r.compare(&[]).status.code(), Some(1));
}
