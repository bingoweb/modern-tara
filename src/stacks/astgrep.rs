//! Catalogue rules no linter has, as ast-grep YAML under `rules/`. Each rule's
//! `metadata` says which pin gates it: `gate` (`rust-version`,
//! `requires-python`, `engines.node`, `TargetFramework`) and `min` (the first
//! release with the modern construct). `confidence` (`high` or `low`) says
//! whether the pattern is exact or a heuristic; `--gate` stops only on `high`.

use super::Ctx;
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, Upgrade};
use serde_json::Value;
use std::path::Path;

#[derive(Clone)]
pub struct Match {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub rule: String,
    pub message: String,
    pub gate: String,
    pub min: String,
    pub confidence: Confidence,
    pub edits: Vec<crate::patch::Edit>,
}

/// Runs every rule over `files` (relative to `copy`; files the copy lacks
/// are left out, the caller reports them). A file the copy cannot hold
/// ([`crate::change::Change::unholdable`]) is left out even when a file of
/// the same name in another letter case stands in its place. `Err` when
/// ast-grep exists but failed (see [`check`]); a missing ast-grep gives
/// `Ok(None)`. A `.cmd` shim (npm's) runs in chunks that fit `cmd.exe`.
pub fn scan(ctx: &Ctx, copy: &Path, files: &[String]) -> Result<Option<Vec<Match>>, String> {
    if ctx.tools.ast_grep.is_none() {
        return Ok(None);
    }
    let files: Vec<&String> = files.iter().filter(|f| !ctx.change.unholdable.contains_key(*f) && copy.join(f).is_file()).collect();
    if files.is_empty() {
        return Ok(Some(Vec::new()));
    }
    scan_with(ctx, copy, &files, None)
}

/// Hook scans load only the edited language's catalogue, including on recheck.
fn scan_with(ctx: &Ctx, copy: &Path, files: &[&String], stack: Option<&str>) -> Result<Option<Vec<Match>>, String> {
    let Some(exe) = &ctx.tools.ast_grep else { return Ok(None) };
    if files.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let config = stack.map_or_else(|| ctx.home.join("sgconfig.yml"), |s| ctx.home.join("rules").join(format!("{s}.yml")));
    if !config.is_file() {
        return Err(format!("{} is missing", config.display()));
    }
    let cmd = Cmd::new(exe)
        .arg("scan")
        .arg(if stack.is_some() { "--rule" } else { "--config" })
        .arg(&config)
        .args(["--json=stream", "--include-metadata", "--color", "never"])
        .cwd(copy)
        .timeout(ctx.timeout_or(60));
    let mut matches = Vec::new();
    for out in cmd.run_chunked(files)? {
        if out.timed_out {
            return Err("ast-grep timed out".into());
        }
        check(&out)?;
        matches.extend(parse_stream(&out.stdout_text())?);
    }
    Ok(Some(matches))
}

/// The matches of `--json=stream`, one JSON object per line and nothing else.
/// A line that is no match is an error: dropped, its finding would be lost
/// without a word.
fn parse_stream(text: &str) -> Result<Vec<Match>, String> {
    let lines = text.lines().filter(|l| !l.trim().is_empty());
    lines
        .map(|line| {
            let v: Option<Value> = serde_json::from_str(line).ok();
            v.as_ref()
                .and_then(parse_match)
                .ok_or_else(|| format!("ast-grep printed something that is no match: {}", line.chars().take(200).collect::<String>()))
        })
        .collect()
}

/// A build-free hook scan. Unknown pins never make gated rules modern.
pub fn hook_run(ctx: &Ctx, stack: &'static str, files: &[String]) -> crate::report::StackReport {
    let mut report = crate::report::StackReport::new(stack, files.to_vec());
    if ctx.tools.ast_grep.is_none() {
        report.skip("ast-grep not found");
        return report;
    }
    let result = (|| {
        let copy = ctx.temp.sub(&format!("hook-{stack}"))?;
        ctx.change.materialize(&copy, files)?;
        let files: Vec<_> = files.iter().filter(|f| !ctx.change.unholdable.contains_key(*f) && copy.join(f).is_file()).collect();
        scan_with(ctx, &copy, &files, Some(stack))
    })();
    match result {
        Ok(Some(matches)) => {
            for m in matches {
                let below = if m.gate.is_empty() {
                    false
                } else {
                    let Some(below) = hook_below(ctx.change, stack, &m) else { continue };
                    below
                };
                if ctx.patch && !below {
                    record_fix(&mut report, &m);
                }
                report.findings.push(to_finding(stack, m, None, below, ""));
            }
        }
        Ok(None) => report.skip("ast-grep not found"),
        Err(e) => report.fail(e),
    }
    report
}

/// Pins are text only: no cargo metadata, go commands or `MSBuild` evaluation.
fn hook_below(change: &crate::change::Change, stack: &str, m: &Match) -> Option<bool> {
    use crate::{change as paths, pins};
    let dir = paths::parent(&m.file);
    match (stack, m.gate.as_str()) {
        ("rust", "rust-version" | "edition") => {
            let manifest = change.nearest(dir, "Cargo.toml")?;
            let text = change.read_text(&manifest)?;
            let workspace = paths::ancestors(paths::parent(&manifest)).into_iter().find_map(|d| {
                let t = change.read_text(&paths::join(&d, "Cargo.toml"))?;
                pins::cargo_pins(&t, None).ok()?.is_workspace.then_some(t)
            });
            let p = pins::cargo_pins(&text, workspace.as_deref()).ok()?;
            if m.gate == "edition" {
                Some(p.edition?.parse::<u32>().ok()? < m.min.parse::<u32>().ok()?)
            } else {
                Some(pins::rust_version(&p.rust_version?)? < pins::rust_version(&m.min)?)
            }
        }
        ("go", "go") => {
            let text = change.read_text(&change.nearest(dir, "go.mod")?)?;
            let have = pins::go_version(&pins::go_mod(&text).go?)?;
            let need = pins::go_version(&m.min)?;
            Some((have.major, have.minor) < (need.major, need.minor))
        }
        ("csharp", "TargetFramework" | "LangVersion") => {
            // Ambiguous projects require MSBuild; leave gated rules out instead.
            let projects = paths::ancestors(dir).into_iter().find_map(|d| {
                let projects: Vec<_> = if change.on_disk {
                    std::fs::read_dir(change.root.join(&d))
                        .ok()?
                        .flatten()
                        .filter_map(|e| e.file_name().to_str().map(str::to_string))
                        .filter(|n| n.ends_with(".csproj"))
                        .map(|n| paths::join(&d, &n))
                        .collect()
                } else {
                    // MCP may scan a revision or the index: project names, as
                    // well as their property values, must come from that source.
                    change.listing().ok()?.iter().filter(|p| paths::parent(p) == d && p.ends_with(".csproj")).cloned().collect()
                };
                (!projects.is_empty()).then_some(projects)
            })?;
            let [project] = projects.as_slice() else { return None };
            let props = super::csharp::effective_props(change, project);
            if m.gate == "LangVersion" {
                Some(pins::major_minor(props.get("LangVersion")?)? < pins::major_minor(&m.min)?)
            } else {
                let frameworks = props.get("TargetFrameworks").or_else(|| props.get("TargetFramework"))?;
                if frameworks.split(';').any(|t| pins::parse_tfm(t).is_none()) {
                    return None;
                }
                let (_, have) = pins::lowest_tfm(&props)?;
                let pins::Tfm::Core(a, b) = pins::parse_tfm(&m.min)? else { return None };
                Some(!pins::tfm_at_least(have, a, b))
            }
        }
        _ => None,
    }
}

/// An ast-grep run is clean only with exit 0, or exit 1 for error-severity
/// matches it printed, and no `Error:`/`ERROR:` line on stderr (a broken
/// rule file exits 8; a file it cannot read is an `ERROR:` line with exit 0).
fn check(out: &crate::proc::Output) -> Result<(), String> {
    let stderr = out.stderr_text();
    let found_in_code = stderr.contains("error(s) found in code");
    let has_matches = out.stdout_text().lines().any(|l| serde_json::from_str::<Value>(l).is_ok_and(|v| v.get("ruleId").is_some()));
    if let Some(line) = stderr.lines().map(str::trim).find(|l| (l.starts_with("Error:") || l.starts_with("ERROR:")) && !l.contains("error(s) found in code")) {
        return Err(format!("ast-grep failed: {}", line.chars().take(300).collect::<String>()));
    }
    match out.code {
        Some(0) => Ok(()),
        Some(1) if found_in_code && has_matches => Ok(()),
        code => Err(format!("ast-grep failed (exit {code:?}): {}", out.tail(2))),
    }
}

/// Ids of the catalogue rules (`<home>/rules/*.yml`) whose `metadata.gate`
/// is `gate`: the rules a stack keeps from the scan.
pub fn rule_ids(home: &Path, gate: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let Ok(entries) = std::fs::read_dir(home.join("rules")) else { return ids };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "yml" || e == "yaml")).collect();
    paths.sort();
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for doc in text.split("\n---") {
            let field = |key: &str| doc.lines().find_map(|l| l.trim().strip_prefix(key)).map(|v| v.trim().trim_matches('"').to_string());
            if let Some(id) = doc.lines().find_map(|l| l.strip_prefix("id:")).map(|v| v.trim().to_string())
                && field("gate:").as_deref() == Some(gate)
            {
                ids.push(id);
            }
        }
    }
    ids
}

fn parse_match(v: &Value) -> Option<Match> {
    let file = crate::change::normalize(v.get("file")?.as_str()?)?;
    let start = v.pointer("/range/start")?;
    let meta = v.get("metadata");
    let text = |key: &str| meta.and_then(|m| m.get(key)).and_then(Value::as_str).unwrap_or("").to_string();
    let edits = v
        .get("replacement")
        .and_then(Value::as_str)
        .zip(v.get("replacementOffsets"))
        .and_then(|(text, offsets)| {
            Some(vec![crate::patch::Edit {
                file: file.clone(),
                start: usize::try_from(offsets.get("start")?.as_u64()?).ok()?,
                end: usize::try_from(offsets.get("end")?.as_u64()?).ok()?,
                text: text.into(),
            }])
        })
        .unwrap_or_default();
    Some(Match {
        edits,
        file,
        line: u32::try_from(start.get("line")?.as_u64()? + 1).ok()?,
        column: u32::try_from(start.get("column")?.as_u64()? + 1).ok()?,
        rule: v.get("ruleId")?.as_str()?.to_string(),
        message: v.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        gate: text("gate"),
        min: text("min"),
        confidence: Confidence::parse(&text("confidence")),
    })
}

/// Save the catalogue's own fix before the caller classifies its pin.
pub fn record_fix(report: &mut crate::report::StackReport, m: &Match) {
    if !m.edits.is_empty() {
        report.fixes.push(crate::patch::Fix { finding: to_finding(report.stack, m.clone(), None, false, ""), edits: m.edits.clone() });
    }
}

/// A match as a finding: `needs-newer` when `below_min` says the pin is
/// older than the rule's `min`.
pub fn to_finding(stack: &'static str, m: Match, pin_value: Option<&str>, below_min: bool, note: &str) -> Finding {
    let upgrade =
        below_min.then(|| Upgrade { pin: m.gate.clone(), from: pin_value.unwrap_or("unknown").to_string(), to: m.min.clone(), note: note.to_string() });
    Finding {
        stack,
        file: m.file,
        line: m.line,
        column: m.column,
        rule: m.rule,
        message: m.message,
        kind: if below_min { Kind::NeedsNewer } else { Kind::Modern },
        source: "ast-grep",
        confidence: m.confidence,
        upgrade,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(id, metadata.confidence)` of every rule in `rules/*.yml`.
    fn rule_confidences() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("rules");
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for doc in text.split("\n---") {
                let field = |key: &str| doc.lines().find_map(|l| l.trim().strip_prefix(key)).map(|v| v.trim().trim_matches('"').to_string());
                if let Some(id) = doc.lines().find_map(|l| l.strip_prefix("id: ")) {
                    out.push((id.trim().to_string(), field("confidence:").unwrap_or_default()));
                }
            }
        }
        out
    }

    #[test]
    fn every_rule_names_its_confidence_and_heuristics_are_low() {
        let rules = rule_confidences();
        assert!(rules.len() >= 9, "{rules:?}");
        for (id, c) in &rules {
            assert!(c == "high" || c == "low", "{id}: metadata.confidence is {c:?}");
        }
        let low = [
            "csharp-datetime-now",
            "csharp-httpclient-per-call",
            "csharp-new-random",
            "python-asyncio-gather",
            "javascript-http-client-package",
            "rust-strip-unwrap-or-trim",
            "rust-oncelock-static-lazylock-captures",
            "rust-oncelock-static-lazylock-pub",
            "rust-partial-cmp-unwrap",
            "rust-cfg-if-macro",
        ];
        for id in low {
            assert!(rules.iter().any(|(r, c)| r == id && c == "low"), "{id} must be low");
        }
        assert!(rules.iter().any(|(r, c)| r == "rust-oncelock-static-lazylock" && c == "high"));
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> crate::proc::Output {
        crate::proc::Output { code: Some(code), stdout: stdout.into(), stderr: stderr.into(), ..Default::default() }
    }

    #[test]
    fn ast_grep_errors_are_never_clean() {
        let line = r#"{"file":"a.rs","range":{"start":{"line":0,"column":0}},"ruleId":"x","message":"m"}"#;
        assert!(check(&output(0, "", "")).is_ok());
        assert!(check(&output(0, line, "")).is_ok());
        assert!(check(&output(1, line, "Error: 1 error(s) found in code.\nHelp: Scan succeeded and found error level diagnostics in the codebase.\n")).is_ok());
        let broken = check(&output(8, "", "Error: Cannot parse rule rules/x.yml\nHelp: The file is not a valid ast-grep rule.")).unwrap_err();
        assert!(broken.contains("Cannot parse rule"), "{broken}");
        let missing = check(&output(0, line, "ERROR: b.rs: The system cannot find the file specified. (os error 2)\n")).unwrap_err();
        assert!(missing.contains("b.rs"), "{missing}");
        assert!(check(&output(1, "", "")).is_err(), "exit 1 without matches");
        assert!(check(&output(2, "garbage", "")).is_err());
    }

    #[test]
    fn rule_ids_follow_the_gate() {
        let home = Path::new(env!("CARGO_MANIFEST_DIR"));
        let rust = rule_ids(home, "rust-version");
        assert!(rust.contains(&"rust-oncelock-static-lazylock".to_string()) && rust.contains(&"rust-strip-unwrap-or-trim".to_string()), "{rust:?}");
        assert!(!rust.iter().any(|r| r.starts_with("csharp-") || r.starts_with("go-")), "{rust:?}");
        let go = rule_ids(home, "go");
        assert!(go.contains(&"go-ioutil-io-os".to_string()) && go.iter().all(|r| r.starts_with("go-")), "{go:?}");
        assert!(rule_ids(home, "engines.node").contains(&"javascript-http-client-package".to_string()));
    }

    /// Whether this run is CI (`CI` set, not `false`/`0`), where ast-grep is installed.
    fn in_ci() -> bool {
        std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
    }

    /// The repository's catalogue on one Rust file, found the way a scan finds
    /// ast-grep ([`crate::stacks::Tools::find`]); `None` (with a note) without
    /// one, which fails in CI: there a skip would leave every assertion unchecked.
    fn rust_scan(code: &str) -> Option<Vec<Match>> {
        rust_scan_as("a.rs", code)
    }

    /// [`rust_scan`] with the file named `name` (`src/main.rs`, say).
    fn rust_scan_as(name: &str, code: &str) -> Option<Vec<Match>> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let Some(exe) = crate::stacks::Tools::find().ast_grep else {
            assert!(!in_ci(), "ast-grep not found in CI, where it is installed: the catalogue test would check nothing");
            eprintln!("ast-grep not found: test skipped");
            return None;
        };
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mt-sg-rust-{}-{n}", std::process::id()));
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, code).unwrap();
        let home = Path::new(env!("CARGO_MANIFEST_DIR"));
        let out = Cmd::new(exe)
            .arg("scan")
            .arg("--config")
            .arg(home.join("sgconfig.yml"))
            .args(["--json=stream", "--include-metadata", name])
            .cwd(&dir)
            .run()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        check(&out).unwrap();
        let mut found = parse_stream(&out.stdout_text()).unwrap();
        found.sort_by(|a, b| (&a.rule, a.line).cmp(&(&b.rule, b.line)));
        Some(found)
    }

    /// `(rule, 1-based line)` of the repository's catalogue on one Rust file.
    fn rust_matches(code: &str) -> Option<Vec<(String, u32)>> {
        Some(rust_scan(code)?.into_iter().map(|m| (m.rule, m.line)).collect())
    }

    /// The 1-based lines `id` matched.
    fn lines_of(found: &[(String, u32)], id: &str) -> Vec<u32> {
        found.iter().filter(|(r, _)| r == id).map(|(_, l)| *l).collect()
    }

    /// `strip_prefix(..).unwrap_or(..)` on a `Path` has no `trim_prefix`;
    /// ast-grep cannot see the type, so every match is `low`.
    #[test]
    fn strip_unwrap_or_is_low_because_a_path_matches_too() {
        let code = "use std::path::Path;
pub fn rel<'a>(p: &'a Path, base: &Path) -> &'a Path {
    p.strip_prefix(base).unwrap_or(p)
}
pub fn word(s: &str) -> &str {
    s.strip_prefix(\"x\").unwrap_or(s)
}
";
        let Some(found) = rust_scan(code) else { return };
        let strip: Vec<(u32, Confidence)> = found.iter().filter(|m| m.rule == "rust-strip-unwrap-or-trim").map(|m| (m.line, m.confidence)).collect();
        assert_eq!(strip, vec![(3, Confidence::Low), (6, Confidence::Low)], "the Path case on line 3 is not a str");
    }

    #[test]
    fn oncelock_rule_skips_runtime_set_statics() {
        let code = "use std::sync::OnceLock;
static INIT_ONLY: OnceLock<String> = OnceLock::new();
static RUNTIME: OnceLock<String> = OnceLock::new();
static PATHED: OnceLock<u32> = OnceLock::new();
static UNUSED: OnceLock<u32> = OnceLock::new();
mod inner {
    pub static NESTED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    pub fn n() -> u32 { *NESTED.get_or_init(|| 1) }
}
pub fn init_only() -> &'static str { INIT_ONLY.get_or_init(|| \"x\".to_string()) }
pub fn configure(v: String) { let _ = RUNTIME.set(v); }
pub fn runtime() -> &'static str { RUNTIME.get_or_init(String::new) }
pub fn pathed() { let _ = crate::PATHED.set(2); PATHED.get_or_init(|| 1); }
pub fn local() -> u32 { static LOCAL: OnceLock<u32> = OnceLock::new(); *LOCAL.get_or_init(|| 2) }
pub fn cell() { let c = std::cell::Cell::new(1); c.set(2); }
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock"), vec![2, 14], "get_or_init only; never a static that is also .set(): {found:?}");
        // `pub static NESTED`: another file may `.set()` it.
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock-pub"), vec![7], "{found:?}");
    }

    /// A static the file reads without initialising (`get`, `get_mut`, `take`,
    /// `into_inner`) has no `LazyLock` form; a `pub` or `pub(crate)` one may be
    /// set by another file, so it is only `low` (`-pub`).
    #[test]
    fn oncelock_rule_skips_read_statics_and_is_low_for_visible_ones() {
        let code = "use std::sync::OnceLock;
static GOT: OnceLock<u32> = OnceLock::new();
static mut MUT: OnceLock<u32> = OnceLock::new();
static TAKEN: OnceLock<u32> = OnceLock::new();
static INNER: OnceLock<u32> = OnceLock::new();
pub static OPEN: OnceLock<u32> = OnceLock::new();
pub(crate) static CRATE: OnceLock<u32> = OnceLock::new();
static PLAIN: OnceLock<u32> = OnceLock::new();
pub fn got() -> Option<&'static u32> { GOT.get_or_init(|| 1); GOT.get() }
pub fn muts() -> u32 { unsafe { *MUT.get_or_init(|| 1) } }
pub fn mut_get() -> Option<u32> { unsafe { MUT.get_mut().copied() } }
pub fn taken() -> u32 { TAKEN.get_or_init(|| 1); 0 }
pub fn take_it() -> Option<u32> { crate::TAKEN.take() }
pub fn inner() -> u32 { *INNER.get_or_init(|| 1) }
pub fn inner_owned() -> Option<u32> { INNER.into_inner() }
pub fn open() -> u32 { *OPEN.get_or_init(|| 1) }
pub fn krate() -> u32 { *CRATE.get_or_init(|| 1) }
pub fn plain() -> u32 { *PLAIN.get_or_init(|| 1) }
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock"), vec![8], "{found:?}");
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock-pub"), vec![6, 7], "{found:?}");
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock-captures"), Vec::<u32>::new(), "{found:?}");
    }

    /// The `-captures` message names both things a closure may capture.
    #[test]
    fn captures_message_names_parameters_and_locals() {
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("rules").join("rust.yml")).unwrap();
        let doc = text.split("\n---").find(|d| d.contains("id: rust-oncelock-static-lazylock-captures")).unwrap();
        let message = doc.lines().find_map(|l| l.strip_prefix("message: ")).unwrap();
        assert!(message.contains("parameter") && message.contains("local"), "{message}");
    }

    /// A `get_or_init` whose argument names a local binding of its function
    /// (`let`, `for`, `if let`, a match arm, a closure parameter) may capture
    /// it, which `LazyLock` cannot: `low` (`-captures`). A local only the
    /// rest of the function uses, or a path such as `String::new`, stays `high`.
    #[test]
    fn oncelock_rule_is_low_when_the_closure_may_capture_a_local() {
        let code = "use std::sync::OnceLock;
static FROM_LET: OnceLock<u32> = OnceLock::new();
static FROM_TUPLE: OnceLock<u32> = OnceLock::new();
static FROM_IF_LET: OnceLock<u32> = OnceLock::new();
static FROM_FOR: OnceLock<u32> = OnceLock::new();
static FROM_MATCH: OnceLock<u32> = OnceLock::new();
static FROM_STRUCT: OnceLock<u32> = OnceLock::new();
static FROM_CLOSURE: OnceLock<u32> = OnceLock::new();
static LOCAL_FN: OnceLock<u32> = OnceLock::new();
static UNRELATED: OnceLock<String> = OnceLock::new();
static PATH_ONLY: OnceLock<String> = OnceLock::new();
struct P { x: u32 }
fn seed() -> u32 { 1 }
pub fn from_let() -> u32 { let n = seed(); *FROM_LET.get_or_init(|| n + 1) }
pub fn from_tuple() -> u32 { let (_, mut m) = (1, 2); m += 1; *FROM_TUPLE.get_or_init(|| m) }
pub fn from_if_let() { if let Some(v) = Some(3) { FROM_IF_LET.get_or_init(|| v); } }
pub fn from_for() { for i in 0..3 { FROM_FOR.get_or_init(|| i); } }
pub fn from_match() { match Some(4) { Some(w) => { FROM_MATCH.get_or_init(|| w); } None => {} } }
pub fn from_struct() { let P { x } = P { x: 5 }; FROM_STRUCT.get_or_init(|| x); }
pub fn from_closure() { let f = |k: u32| *FROM_CLOSURE.get_or_init(|| k); f(6); }
pub fn local_fn() -> u32 { let make = || 7; *LOCAL_FN.get_or_init(make) }
pub fn unrelated() -> usize { let len = 8; UNRELATED.get_or_init(|| String::from(\"x\")).len() + len }
pub fn path_only() -> &'static str { let s = String::new(); drop(s); PATH_ONLY.get_or_init(String::new) }
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock-captures"), (2..=9).collect::<Vec<_>>(), "{found:?}");
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock"), vec![10, 11], "{found:?}");
    }

    /// A `get_or_init` in a function with parameters may capture them, which
    /// `LazyLock` cannot: low confidence (`-captures`); parameterless stays high.
    #[test]
    fn oncelock_rule_is_low_when_the_closure_may_capture_parameters() {
        let code = "use std::sync::OnceLock;
static PLAIN: OnceLock<u32> = OnceLock::new();
static CAPTURING: OnceLock<u32> = OnceLock::new();
static METHOD: OnceLock<u32> = OnceLock::new();
pub fn plain() -> u32 { *PLAIN.get_or_init(|| 1) }
pub fn capturing(n: u32) -> u32 { *CAPTURING.get_or_init(|| n) }
pub struct S(u32);
impl S {
    pub fn method(&self) -> u32 { *METHOD.get_or_init(|| self.0) }
}
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock"), vec![2], "{found:?}");
        assert_eq!(lines_of(&found, "rust-oncelock-static-lazylock-captures"), vec![3, 4], "{found:?}");
    }

    /// `(rule, line)` of the three `OnceLock` rules on `code` in a file named
    /// `name`, by line: every static is in one rule at most.
    fn oncelock_matches(name: &str, code: &str) -> Option<Vec<(String, u32)>> {
        let mut found: Vec<(String, u32)> =
            rust_scan_as(name, code)?.into_iter().filter(|m| m.rule.starts_with("rust-oncelock-")).map(|m| (m.rule, m.line)).collect();
        found.sort_by_key(|(_, line)| *line);
        Some(found)
    }

    /// A captured name can hide inside a string: `format!("v{version}")`
    /// captures `version`, which `LazyLock` cannot. Any macro in the
    /// argument, or a string with `{name`, may capture: `low` (`-captures`).
    #[test]
    fn oncelock_rule_is_low_when_a_macro_or_a_format_string_may_capture() {
        let code = "use std::sync::OnceLock;
static FMT: OnceLock<String> = OnceLock::new();
static MACRO: OnceLock<Vec<u32>> = OnceLock::new();
static BRACED: OnceLock<String> = OnceLock::new();
static PLAIN: OnceLock<String> = OnceLock::new();
pub fn fmt() -> &'static str { let version = 3; FMT.get_or_init(|| format!(\"v{version}\")) }
pub fn mac() -> &'static [u32] { MACRO.get_or_init(|| vec![1, 2]) }
pub fn braced() -> &'static str { BRACED.get_or_init(|| String::from(\"{x}\")) }
pub fn plain() -> &'static str { PLAIN.get_or_init(|| String::from(\"x\")) }
";
        let Some(found) = oncelock_matches("a.rs", code) else { return };
        assert_eq!(found, [(CAPTURES, 2), (CAPTURES, 3), (CAPTURES, 4), (HIGH, 5)].map(|(r, l)| (r.to_string(), l)), "{found:?}");
    }

    /// A `get_or_init` closure that can panic is no `LazyLock`: a panic in
    /// `OnceLock::get_or_init` leaves it empty for the next call to retry, a
    /// `LazyLock` is poisoned for good. `.unwrap()`, `.expect(`, `Option::unwrap`, indexing,
    /// `panic!`, `unreachable!` and `todo!` in it make the finding `low` (`-captures`);
    /// `unwrap_or*` cannot panic.
    #[test]
    fn oncelock_rule_is_low_when_the_closure_can_panic() {
        let code = "use std::sync::OnceLock;
static UNWRAP: OnceLock<u32> = OnceLock::new();
static EXPECT: OnceLock<u32> = OnceLock::new();
static PANIC: OnceLock<u32> = OnceLock::new();
static UNREACHABLE: OnceLock<u32> = OnceLock::new();
static TODO: OnceLock<u32> = OnceLock::new();
static CHAINED: OnceLock<u32> = OnceLock::new();
static INDEXED: OnceLock<u32> = OnceLock::new();
static PATHED: OnceLock<u32> = OnceLock::new();
static OR_ELSE: OnceLock<u32> = OnceLock::new();
static DEFAULT: OnceLock<u32> = OnceLock::new();
static PLAIN: OnceLock<u32> = OnceLock::new();
pub fn unwrap() -> u32 { *UNWRAP.get_or_init(|| \"1\".parse().unwrap()) }
pub fn expect() -> u32 { *EXPECT.get_or_init(|| \"1\".parse().expect(\"a number\")) }
pub fn panics() -> u32 { *PANIC.get_or_init(|| panic!(\"no\")) }
pub fn unreachables() -> u32 { *UNREACHABLE.get_or_init(|| unreachable!()) }
pub fn todos() -> u32 { *TODO.get_or_init(|| todo!()) }
pub fn chained() -> u32 { *CHAINED.get_or_init(|| { u32::try_from(1_u64).ok().unwrap() }) }
pub fn indexed() -> u32 { *INDEXED.get_or_init(|| [1_u32, 2][1]) }
pub fn pathed() -> u32 { *PATHED.get_or_init(|| Option::unwrap(Some(1_u32))) }
pub fn or_else() -> u32 { *OR_ELSE.get_or_init(|| \"1\".parse().unwrap_or(0)) }
pub fn default() -> u32 { *DEFAULT.get_or_init(|| \"1\".parse().unwrap_or_default()) }
pub fn plain() -> u32 { *PLAIN.get_or_init(|| 1) }
";
        let Some(found) = oncelock_matches("a.rs", code) else { return };
        let mut want: Vec<(&str, u32)> = (2..=9).map(|line| (CAPTURES, line)).collect();
        want.extend([(HIGH, 10), (HIGH, 11), (HIGH, 12)]);
        assert_eq!(found, want.into_iter().map(|(r, l)| (r.to_string(), l)).collect::<Vec<_>>(), "{found:?}");
    }

    const HIGH: &str = "rust-oncelock-static-lazylock";
    const CAPTURES: &str = "rust-oncelock-static-lazylock-captures";
    const PUB: &str = "rust-oncelock-static-lazylock-pub";

    /// A private static is visible to the file's child modules: one that
    /// `mod child;` loads from another file (or code `include!` pulls in)
    /// may `.set()` it, which this file cannot show, so it is only `low`
    /// (`-pub`). Inline modules are in the file. A crate root without a
    /// `mod x;` has no module in another file, so its name changes nothing.
    #[test]
    fn oncelock_rule_is_low_where_another_file_may_set_a_private_static() {
        let body = "use std::sync::OnceLock;
static ROOT: OnceLock<u32> = OnceLock::new();
pub fn root() -> u32 { *ROOT.get_or_init(|| 1) }
";
        let with = |item: &str| format!("{body}{item}\n");
        let Some(child) = oncelock_matches("a.rs", &with("mod child;")) else { return };
        assert_eq!(child, [(PUB.to_string(), 2)], "mod child;");
        let pathed = oncelock_matches("src/lib.rs", &with("#[path = \"other.rs\"]\nmod other;")).unwrap();
        assert_eq!(pathed, [(PUB.to_string(), 2)], "#[path] mod other;");
        let included = oncelock_matches("a.rs", &with("include!(\"more.rs\");")).unwrap();
        assert_eq!(included, [(PUB.to_string(), 2)], "include!");
        let inline = oncelock_matches("a.rs", &with("mod inner { pub fn f() -> u32 { 1 } }")).unwrap();
        assert_eq!(inline, [(HIGH.to_string(), 2)], "an inline module");
        for root in ["src/main.rs", "src/lib.rs"] {
            assert_eq!(oncelock_matches(root, body).unwrap(), [(HIGH.to_string(), 2)], "{root} without a mod x;");
        }
    }

    /// `high` only where every use of the static in the file is the receiver
    /// of its one `.get_or_init`: a second `get_or_init` (two initialisers
    /// `LazyLock` cannot hold), `&X` handed on (a `&OnceLock` parameter), or a
    /// call `LazyLock` lacks (`.wait()`) make it `low` (`-pub`).
    #[test]
    fn oncelock_rule_is_high_only_when_one_get_or_init_is_its_only_use() {
        let code = "use std::sync::OnceLock;
static TWICE: OnceLock<u32> = OnceLock::new();
static PASSED: OnceLock<u32> = OnceLock::new();
static WAITED: OnceLock<u32> = OnceLock::new();
static NESTED: OnceLock<u32> = OnceLock::new();
static ONCE: OnceLock<u32> = OnceLock::new();
static PATHED: OnceLock<u32> = OnceLock::new();
fn takes(_: &OnceLock<u32>) {}
pub fn a() -> u32 { *TWICE.get_or_init(|| 1) }
pub fn b() -> u32 { *TWICE.get_or_init(|| 2) }
pub fn passed() -> u32 { takes(&PASSED); *PASSED.get_or_init(|| 3) }
pub fn waited() -> u32 { WAITED.get_or_init(|| 4); *WAITED.wait() }
pub fn nested() -> u32 { *NESTED.get_or_init(|| *NESTED.get_or_init(|| 5)) }
pub fn once() -> u32 { *ONCE.get_or_init(|| 6) }
pub fn pathed() -> u32 { *crate::PATHED.get_or_init(|| 7) }
";
        let Some(found) = oncelock_matches("a.rs", code) else { return };
        let want = [(PUB, 2), (PUB, 3), (PUB, 4), (PUB, 5), (HIGH, 6), (HIGH, 7)];
        assert_eq!(found, want.map(|(r, l)| (r.to_string(), l)), "{found:?}");
    }

    /// The three rules' copies of their utils stay the same: a fix to one
    /// copy must reach the others. ast-grep loses a rule's metavariables in a
    /// global utility rule that another utility calls, so they cannot share one.
    #[test]
    fn oncelock_rules_share_their_utils() {
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("rules").join("rust.yml")).unwrap();
        let utils_of = |id: &str| {
            let doc = text.split("\n---").find(|d| d.contains(&format!("id: {id}\n"))).unwrap();
            let start = doc.find("\nutils:\n").unwrap();
            let end = doc.find("\nrule:\n").unwrap();
            doc[start..end].to_string()
        };
        let (high, low_pub, captures) = (utils_of(HIGH), utils_of(PUB), utils_of(CAPTURES));
        assert_eq!(high, low_pub);
        assert!(high.starts_with(&captures), "-captures carries the first utils of the other two:\n{captures}");
        assert!(captures.contains("may-capture:") && high.contains("other-use:"));
    }

    /// The whole-path forms only, and nothing in a file with its own item of that name.
    #[test]
    fn mem_size_of_rule_needs_the_full_path() {
        let code = "use std::mem; use std::mem::size_of;
pub fn f(v: &[u8]) -> usize {
    std::mem::size_of::<u32>()
        + core::mem::align_of::<u32>()
        + ::std::mem::size_of_val(v)
        + std::mem::align_of_val(&v)
        + mem::size_of::<u8>()
        + size_of::<u8>()
        + v.iter().map(std::mem::size_of_val).sum::<usize>()
        + std::mem::take(&mut 1)
        + other::mem::size_of::<u8>()
}
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-mem-size-of-prelude"), vec![3, 4, 5, 6, 9], "{found:?}");
        for own in [
            "fn size_of<T>() -> usize { 0 }",
            "use own::bytes as size_of_val;",
            "use own::size_of;",
            "pub use own::{a, size_of};",
            "use own::prelude::*;",
            "use super::*;",
            "fn g() { let size_of = 1; }",
            "fn g(align_of: usize) {}",
            "fn g() { h(|size_of| 1); }",
        ] {
            let found = rust_matches(&format!("{code}{own}\n")).unwrap();
            assert_eq!(lines_of(&found, "rust-mem-size-of-prelude"), Vec::<u32>::new(), "{own}: {found:?}");
        }
        for harmless in [
            "use std::{mem::{align_of}, fmt};",
            "pub(crate) use std::mem::*;",
            "mod tests { use super::*; }",
            "use own::{a, b};",
            "use core::mem::{\n    self, align_of,\n};",
        ] {
            let found = rust_matches(&format!("{code}{harmless}\n")).unwrap();
            // A nested list is not looked into: no finding, rather than a wrong one.
            let expected = if harmless.contains("{align_of}") { 0 } else { 5 };
            assert_eq!(lines_of(&found, "rust-mem-size-of-prelude").len(), expected, "{harmless}: {found:?}");
        }
    }

    #[test]
    fn partial_cmp_and_cfg_if_rules() {
        let code = "pub fn f(a: &mut [f64]) -> Option<std::cmp::Ordering> {
    a.sort_by(|x, y| x.partial_cmp(y).unwrap());
    a.sort_by(|x, y| x.partial_cmp(y).expect(\"no NaN\"));
    a.sort_by(|x, y| x.total_cmp(y));
    a[0].partial_cmp(&a[1])
}
cfg_if::cfg_if! { if #[cfg(unix)] { mod a; } }
cfg_select! { unix => {} _ => {} }
";
        let Some(found) = rust_matches(code) else { return };
        assert_eq!(lines_of(&found, "rust-partial-cmp-unwrap"), vec![2, 3], "{found:?}");
        assert_eq!(lines_of(&found, "rust-cfg-if-macro"), vec![7], "{found:?}");
    }

    #[test]
    fn duration_rule_is_only_from_secs_times_60_or_3600() {
        let code = "use std::time::Duration;
pub fn f(x: u64, y: u64) -> u64 {
    let a = x * 60;
    let b = 60 * y;
    let _ = Duration::from_secs(x * 60);
    let _ = Duration::from_secs(60 * x);
    let _ = std::time::Duration::from_secs(x * 60);
    let _ = std::time::Duration::from_secs(60 * x);
    let _ = Duration::from_secs(x * 3600);
    let _ = std::time::Duration::from_secs(3600 * x);
    let _ = Duration::from_millis(x * 60);
    let _ = Duration::from_secs(x * 61);
    let _ = Duration::from_secs(x + 60);
    let _ = other::from_secs(x * 60);
    println!(\"{}\", x * 60);
    a + b
}
";
        let Some(found) = rust_matches(code) else { return };
        let lines = lines_of(&found, "rust-duration-from-mins-hours");
        assert_eq!(lines, vec![5, 6, 7, 8, 9, 10], "{found:?}");
    }

    #[test]
    fn match_reads_confidence_from_metadata() {
        let v: Value = serde_json::from_str(
            r#"{"file":"a.py","range":{"start":{"line":0,"column":0}},"ruleId":"python-asyncio-gather","message":"m","metadata":{"gate":"requires-python","min":"3.11","confidence":"low"}}"#,
        )
        .unwrap();
        let m = parse_match(&v).unwrap();
        assert_eq!(m.confidence, Confidence::Low);
        let f = to_finding("python", m, Some(">=3.12"), false, "");
        assert_eq!((f.kind, f.confidence), (Kind::Modern, Confidence::Low));
        assert!(!f.stops_gate());
    }

    #[test]
    fn output_that_is_no_match_is_an_error_not_clean() {
        assert!(parse_stream("").is_ok_and(|m| m.is_empty()));
        for text in ["garbage", "{}", "null", "[]", "{\"file\":\"a.rs\""] {
            assert!(parse_stream(text).is_err(), "{text}");
        }
    }
}
