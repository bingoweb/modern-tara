//! Python: ruff's stable UP, FURB, PTH and SIM rules, and the families that
//! turn long code into a shorter construct (PERF, C4, RUF, PLR, FLY in `SELECT`), at the project's
//! Python pin (see [`pin_for`]), then at 3.15; findings only the newer targets
//! show are `needs-newer`, with the first version that enables them.

use super::{Ctx, astgrep};
use crate::change::{self, Change};
use crate::pins::{self, NEWEST_PYTHON};
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// E902 (io-error) is selected so a file ruff cannot read is reported, not skipped.
pub const SELECT: &str = "UP,FURB,PTH,SIM,PERF101,PERF102,PERF401,PERF403,C4,RUF005,RUF015,RUF017,PLR1714,PLR1730,PLR1733,PLR1736,FLY002,E902";
/// Codes of those families that name no old construct: SIM300 is about the
/// order of a comparison, and takes `X == width` for one with a constant.
const IGNORE: &str = "SIM300";
/// Oldest target ruff accepts.
const RUFF_MIN: (u32, u32) = (3, 7);

/// What a Python pin is called in an `upgrade`, and how its new value reads.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PinKind {
    /// `target-version` of the nearest ruff config; the value reads `py312`.
    RuffTarget,
    RequiresPython,
    Poetry,
    SetupCfg,
    SetupPy,
    PythonVersionFile,
    Unknown,
}

impl PinKind {
    fn name(self) -> &'static str {
        match self {
            PinKind::RuffTarget => "ruff target-version",
            PinKind::RequiresPython | PinKind::Unknown => "requires-python",
            PinKind::Poetry => "poetry python",
            PinKind::SetupCfg => "setup.cfg python_requires",
            PinKind::SetupPy => "setup.py python_requires",
            PinKind::PythonVersionFile => ".python-version",
        }
    }

    /// The pin's value that would enable `(major, minor)`.
    fn value_for(self, (major, minor): (u32, u32)) -> String {
        if self == PinKind::RuffTarget { format!("py{major}{minor}") } else { format!(">={major}.{minor}") }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Pin {
    /// Where it came from: the file's path (`pyproject.toml`, `.python-version`, ...), or "".
    source: String,
    kind: PinKind,
    spec: String,
    /// The Python the file is judged on: the lowest the pin allows, or the
    /// newest one when it has only an upper bound.
    min: Option<(u32, u32)>,
}

#[expect(clippy::too_many_lines, reason = "one linear pipeline: pins, copy, run, parse")]
pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("python", files.to_vec());
    report.newest("python", format!("{}.{}", NEWEST_PYTHON.0, NEWEST_PYTHON.1));
    let Some(ruff) = ctx.tools.ruff.clone() else {
        report.skip("ruff not found: install it with scripts/install-tools.ps1 (Windows) or scripts/install-tools.sh (Linux).");
        return report;
    };
    report.tool = super::version_line(&ruff, &["--version"]).unwrap_or_else(|| "ruff".into());
    report.ran(SELECT.split(','));

    let mut groups: BTreeMap<Pin, Vec<String>> = BTreeMap::new();
    for f in files {
        groups.entry(pin_for(ctx.change, f)).or_default().push(f.clone());
    }
    let mut pin_json = serde_json::Map::new();
    for (pin, members) in &groups {
        let label = if pin.source.is_empty() { "unknown (assumed newest)".to_string() } else { format!("{} ({})", pin.spec, pin.source) };
        for m in members {
            pin_json.insert(m.clone(), Value::String(label.clone()));
        }
    }
    report.pin("requires-python", Value::Object(pin_json));

    let copy = match ctx.temp.sub("python") {
        Ok(d) => d,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    if let Err(e) = ctx.change.materialize(&copy, files) {
        report.fail(e);
        return report;
    }

    for (pin, all) in &groups {
        // A file too large or unreadable to copy is unscanned by the caller, not a ruff error.
        let members = &all.iter().filter(|m| copy.join(m).is_file()).cloned().collect::<Vec<_>>();
        let base = pin.min.map_or(NEWEST_PYTHON, |v| v.max(RUFF_MIN).min(NEWEST_PYTHON));
        let base_hits = match ruff_run(ctx, &ruff, &copy, members, base) {
            Ok((h, broken)) => {
                for (file, why) in broken {
                    report.unscanned(file, why);
                }
                h
            }
            Err(e) => {
                report.fail(e);
                return report;
            }
        };
        let base_keys: HashSet<(String, u32, String)> = base_hits.iter().map(Hit::key).collect();
        for h in &base_hits {
            let finding = h.finding(Kind::Modern, None);
            if ctx.patch && finding.stops_gate() && !h.edits.is_empty() {
                report.fixes.push(crate::patch::Fix { finding: finding.clone(), edits: h.edits.clone() });
            }
            report.findings.push(finding);
        }
        if base < NEWEST_PYTHON {
            let newest_hits = match ruff_run(ctx, &ruff, &copy, members, NEWEST_PYTHON) {
                Ok((h, _)) => h,
                Err(e) => {
                    report.warn(format!(
                        "python: the needs-newer pass (ruff at py{}{}) failed, so there are no needs-newer findings for {}: {e}",
                        NEWEST_PYTHON.0, NEWEST_PYTHON.1, pin.source
                    ));
                    continue;
                }
            };
            let extra: Vec<Hit> = newest_hits.into_iter().filter(|h| !base_keys.contains(&h.key())).collect();
            if extra.is_empty() {
                continue;
            }
            // The first target that shows each extra finding is its upgrade.
            let mut first_seen: HashMap<(String, u32, String), (u32, u32)> = HashMap::new();
            for minor in base.1 + 1..NEWEST_PYTHON.1 {
                if let Ok((hits, _)) = ruff_run(ctx, &ruff, &copy, members, (3, minor)) {
                    for h in hits {
                        first_seen.entry(h.key()).or_insert((3, minor));
                    }
                }
            }
            for h in &extra {
                let to = first_seen.get(&h.key()).copied().unwrap_or(NEWEST_PYTHON);
                let upgrade = Upgrade {
                    pin: pin.kind.name().into(),
                    from: pin.spec.clone(),
                    to: pin.kind.value_for(to),
                    note: format!("ruff reports it from target py{}{}; newest stable Python is {}.{}", to.0, to.1, NEWEST_PYTHON.0, NEWEST_PYTHON.1),
                };
                report.findings.push(h.finding(Kind::NeedsNewer, Some(upgrade)));
            }
        }
    }

    // The catalogue rules are part of the scan: without them the stack is not clean.
    let rule_ids = astgrep::rule_ids(&ctx.home, "requires-python");
    if !ctx.home.join("rules").join("python.yml").is_file() || rule_ids.is_empty() {
        report.fail(format!("{}: rules/python.yml is missing or has no requires-python rule, so the catalogue rules cannot run.", ctx.home.display()));
        return report;
    }
    match astgrep::scan(ctx, &copy, files) {
        Ok(Some(matches)) => {
            report.ran(rule_ids);
            for m in matches.into_iter().filter(|m| m.gate == "requires-python") {
                if ctx.patch {
                    astgrep::record_fix(&mut report, &m);
                }
                let pin = pin_for(ctx.change, &m.file);
                let min = pins::major_minor(&m.min);
                let below = matches!((pin.min, min), (Some(have), Some(need)) if have < need);
                let note = format!("newest stable Python is {}.{}", NEWEST_PYTHON.0, NEWEST_PYTHON.1);
                let mut f = astgrep::to_finding("python", m, Some(&pin.spec), below, &note);
                if let (Some(u), Some(to)) = (&mut f.upgrade, min) {
                    u.pin = pin.kind.name().into();
                    u.to = pin.kind.value_for(to);
                }
                report.findings.push(f);
            }
        }
        Ok(None) => report.fail("ast-grep not found: the catalogue rules cannot run (install it with scripts/install-tools.ps1 or scripts/install-tools.sh)."),
        Err(e) => report.fail(e),
    }
    report
}

struct Hit {
    file: String,
    line: u32,
    column: u32,
    code: String,
    message: String,
    confidence: Confidence,
    edits: Vec<crate::patch::Edit>,
}

impl Hit {
    fn key(&self) -> (String, u32, String) {
        (self.file.clone(), self.line, self.code.clone())
    }
    fn finding(&self, kind: Kind, upgrade: Option<Upgrade>) -> Finding {
        Finding {
            stack: "python",
            file: self.file.clone(),
            line: self.line,
            column: self.column,
            rule: self.code.clone(),
            message: self.message.clone(),
            kind,
            source: "tool",
            confidence: self.confidence,
            upgrade,
        }
    }
}

/// The hits, and the files ruff could not parse or read (with the reason).
/// `--ignore-noqa`: a `# noqa` comment never hides a finding (only
/// modern-tara.toml waives).
fn ruff_run(ctx: &Ctx, ruff: &Path, copy: &Path, files: &[String], target: (u32, u32)) -> Result<(Vec<Hit>, BTreeMap<String, String>), String> {
    let mut hits = Vec::new();
    let mut broken = BTreeMap::new();
    let cmd = Cmd::new(ruff)
        .args(["check", "--no-cache", "--isolated", "--exit-zero", "--ignore-noqa", "--select", SELECT, "--ignore", IGNORE, "--output-format", "json"])
        .arg("--target-version")
        .arg(format!("py{}{}", target.0, target.1))
        .arg("--")
        .cwd(copy)
        .env("NO_COLOR", "1")
        .timeout(ctx.timeout_or(120));
    for out in cmd.run_chunked(files)? {
        if out.timed_out {
            return Err("ruff timed out".into());
        }
        if !out.ok() {
            return Err(format!("ruff failed: {}", out.tail(3)));
        }
        for (file, why) in lint_failures(&out.stderr_text(), files) {
            broken.entry(file).or_insert_with(|| format!("ruff could not read it: {why}"));
        }
        let v = report_of(&out.stdout)?;
        let (h, b) = parse_ruff(copy, &v, ctx.patch);
        hits.extend(h);
        for (file, why) in b {
            broken.entry(file).or_insert(why);
        }
    }
    Ok((hits, broken))
}

/// ruff's JSON report: a list, empty when it found nothing. Anything else is
/// no report, and must not pass for a clean one.
fn report_of(stdout: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(stdout).map_err(|e| format!("ruff output: {e}"))?;
    if v.is_array() { Ok(v) } else { Err("ruff output: not a list of diagnostics".into()) }
}

/// The hits of one ruff JSON report, and the files it could not check (with
/// the reason): a parse error, an E902 read error, or a record with no rule
/// code (`null` or missing), which is no finding and must not pass for a
/// clean file.
fn parse_ruff(copy: &Path, v: &Value, collect_fixes: bool) -> (Vec<Hit>, BTreeMap<String, String>) {
    let mut hits = Vec::new();
    let mut broken = BTreeMap::new();
    let mut texts: HashMap<String, Option<String>> = HashMap::new();
    for item in v.as_array().into_iter().flatten() {
        let Some(file) = item.get("filename").and_then(Value::as_str).and_then(|p| super::rel_to(copy, p)) else { continue };
        let num = |ptr: &str| item.pointer(ptr).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        let message = item.get("message").and_then(Value::as_str).unwrap_or("");
        let Some(code) = item.get("code").and_then(Value::as_str) else {
            broken.entry(file).or_insert_with(|| format!("ruff reported it without a rule code: {message} (line {})", num("/location/row")));
            continue;
        };
        if code == "invalid-syntax" {
            broken.entry(file).or_insert_with(|| format!("ruff could not parse it: {message} (line {})", num("/location/row")));
            continue;
        }
        if code == "E902" {
            broken.entry(file).or_insert_with(|| format!("ruff could not read it: {message}"));
            continue;
        }
        let safe_fix = item.pointer("/fix/applicability").and_then(Value::as_str) == Some("safe");
        let edits = if safe_fix && collect_fixes {
            let text = texts.entry(file.clone()).or_insert_with(|| std::fs::read_to_string(copy.join(&file)).ok());
            text.as_deref().and_then(|text| ruff_edits(text, &file, item)).unwrap_or_default()
        } else {
            Vec::new()
        };
        hits.push(Hit {
            edits,
            file,
            line: num("/location/row"),
            column: num("/location/column"),
            code: code.to_string(),
            message: message.to_string(),
            confidence: confidence_for(safe_fix),
        });
    }
    (hits, broken)
}

/// The same atomic edits ruff --fix applies without --unsafe-fixes.
fn ruff_edits(text: &str, file: &str, item: &Value) -> Option<Vec<crate::patch::Edit>> {
    item.pointer("/fix/edits")?
        .as_array()?
        .iter()
        .map(|e| {
            let at = |key: &str| {
                let p = e.get(key)?;
                crate::patch::ruff_offset(text, p.get("row")?.as_u64()?, p.get("column")?.as_u64()?)
            };
            Some(crate::patch::Edit { file: file.into(), start: at("location")?, end: at("end_location")?, text: e.get("content")?.as_str()?.into() })
        })
        .collect()
}

/// `high` only when ruff's own fix is `safe` (mechanical and
/// behaviour-preserving), for every code; `unsafe`, `display-only` or no fix
/// at all is `low`. No code is `high` without a safe fix: every selected code
/// that ruff leaves without one (PTH118 `os.path.join` → `Path /` gives a
/// `Path`, not a `str`; FURB/SIM/UP rules without one) needs a human to judge
/// the types or the control flow around it.
fn confidence_for(safe_fix: bool) -> Confidence {
    if safe_fix { Confidence::High } else { Confidence::Low }
}

/// `(file, why)` of each `Failed to lint <file>: <why>` line on ruff's stderr
/// that names one of `files`.
fn lint_failures(stderr: &str, files: &[String]) -> Vec<(String, String)> {
    let failures = stderr.lines().filter_map(|l| l.split_once("Failed to lint ")).map(|(_, rest)| rest.replace('\\', "/"));
    failures.filter_map(|f| files.iter().find_map(|file| f.strip_prefix(&format!("{file}: ")).map(|why| (file.clone(), why.to_string())))).collect()
}

/// The Python a file is written for. The first source that applies wins:
///
/// 1. `target-version` of the ruff config ruff itself would load for the file
///    (`.ruff.toml`, `ruff.toml`, else `pyproject.toml` with a `[tool.ruff]`
///    table, in the nearest folder that has one; `extend` is followed). ruff
///    takes it over `requires-python`, so the pin does too, and the scan's
///    `ruff --isolated` would not read it.
/// 2. then folder by folder from the file's own up: `pyproject.toml`
///    `project.requires-python`, `[tool.poetry.dependencies] python`,
///    `setup.cfg` `[options] python_requires`, a literal `python_requires` in
///    `setup.py`, `.python-version`.
///
/// A value that cannot be read falls through to the next source; no source
/// at all is "unknown" (assumed newest).
fn pin_for(change: &Change, file: &str) -> Pin {
    let version = |spec: &str| pins::requires_python_min(spec).or_else(|| pins::requires_python_max(spec));
    let dirs = change::ancestors(change::parent(file));
    if let Some(pin) = ruff_target_pin(change, &dirs) {
        return pin;
    }
    for dir in &dirs {
        let pyproject = change::join(dir, "pyproject.toml");
        let table = change.exists(&pyproject).then(|| change.read_text(&pyproject)).flatten().and_then(|t| t.parse::<toml::Table>().ok());
        if let Some(table) = &table {
            if let Some(spec) = table.get("project").and_then(|p| p.get("requires-python")).and_then(|v| v.as_str()) {
                return Pin { source: pyproject, kind: PinKind::RequiresPython, spec: spec.to_string(), min: version(spec) };
            }
            let python = table.get("tool").and_then(|t| t.get("poetry")).and_then(|p| p.get("dependencies")).and_then(|d| d.get("python"));
            let spec = python.and_then(|v| v.as_str().or_else(|| v.get("version")?.as_str()));
            if let Some(spec) = spec
                && let Some(min) = pins::poetry_python_min(spec).or_else(|| pins::requires_python_max(spec))
            {
                return Pin { source: pyproject, kind: PinKind::Poetry, spec: spec.to_string(), min: Some(min) };
            }
        }
        let setup_cfg = change::join(dir, "setup.cfg");
        if change.exists(&setup_cfg)
            && let Some(spec) = change.read_text(&setup_cfg).and_then(|t| pins::setup_cfg_python_requires(&t))
            && let Some(min) = version(&spec)
        {
            return Pin { source: setup_cfg, kind: PinKind::SetupCfg, spec, min: Some(min) };
        }
        let setup_py = change::join(dir, "setup.py");
        if change.exists(&setup_py)
            && let Some(spec) = change.read_text(&setup_py).and_then(|t| pins::setup_py_python_requires(&t))
            && let Some(min) = version(&spec)
        {
            return Pin { source: setup_py, kind: PinKind::SetupPy, spec, min: Some(min) };
        }
        let pv = change::join(dir, ".python-version");
        if change.exists(&pv)
            && let Some(text) = change.read_text(&pv)
        {
            let min = pins::python_version_file(&text);
            return Pin { source: pv, kind: PinKind::PythonVersionFile, spec: text.lines().next().unwrap_or("").trim().to_string(), min };
        }
    }
    Pin { source: String::new(), kind: PinKind::Unknown, spec: "unknown".into(), min: None }
}

/// The `target-version` of the nearest ruff config of `dirs` (nearest first).
fn ruff_target_pin(change: &Change, dirs: &[String]) -> Option<Pin> {
    for dir in dirs {
        for name in [".ruff.toml", "ruff.toml", "pyproject.toml"] {
            let path = change::join(dir, name);
            if !change.exists(&path) {
                continue;
            }
            let Some(table) = ruff_table(change, &path) else { continue };
            // ruff does not merge with a farther config: this one decides.
            let (source, spec) = target_version(change, path, &table, 0)?;
            let min = pins::ruff_target_version(&spec)?;
            return Some(Pin { source, kind: PinKind::RuffTarget, spec, min: Some(min) });
        }
    }
    None
}

/// The ruff settings of a config file: the whole `ruff.toml`, or the
/// `[tool.ruff]` table of a `pyproject.toml` (none without one).
fn ruff_table(change: &Change, path: &str) -> Option<toml::Table> {
    let table: toml::Table = change.read_text(path)?.parse().ok()?;
    if change::file_name(path) == "pyproject.toml" { table.get("tool")?.get("ruff")?.as_table().cloned() } else { Some(table) }
}

/// `target-version` of `table`, else of the file its `extend` names (inside
/// the repository, at most 8 deep): `(config path, value)`.
fn target_version(change: &Change, path: String, table: &toml::Table, depth: u32) -> Option<(String, String)> {
    if let Some(v) = table.get("target-version").and_then(|v| v.as_str()) {
        return Some((path, v.to_string()));
    }
    let extend = table.get("extend").and_then(|v| v.as_str()).filter(|_| depth < 8)?;
    let next = change::normalize(&change::join(change::parent(&path), extend))?;
    let base = ruff_table(change, &next).filter(|_| change.exists(&next))?;
    target_version(change, next, &base, depth + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the code (the newer families or the older ones), only ruff's
    /// `safe` fix makes a finding `high`: PTH118 has no fix (`Path` is not a
    /// `str`), SIM108's is unsafe, a `display-only` one is no edit at all.
    #[test]
    fn every_code_is_high_only_with_a_safe_fix() {
        let record =
            |code: &str, fix: &str| format!(r#"{{"filename":"/copy/a.py","code":"{code}","message":"m","location":{{"row":1,"column":1}},"fix":{fix}}}"#);
        let safe = r#"{"applicability":"safe"}"#;
        let records = [
            record("PLR1736", safe),
            record("C408", r#"{"applicability":"unsafe"}"#),
            record("UP006", safe),
            record("PTH118", "null"),
            record("SIM108", r#"{"applicability":"unsafe"}"#),
            record("FURB105", r#"{"applicability":"display-only"}"#),
        ];
        let (hits, broken) = ruff_json(&records.iter().map(String::as_str).collect::<Vec<_>>());
        let got: Vec<(&str, Confidence)> = hits.iter().map(|h| (h.code.as_str(), h.confidence)).collect();
        let (high, low) = (Confidence::High, Confidence::Low);
        assert_eq!(got, [("PLR1736", high), ("C408", low), ("UP006", high), ("PTH118", low), ("SIM108", low), ("FURB105", low)]);
        assert!(broken.is_empty(), "{broken:?}");
    }

    fn ruff_json(items: &[&str]) -> (Vec<Hit>, BTreeMap<String, String>) {
        let v: Value = serde_json::from_str(&format!("[{}]", items.join(","))).unwrap();
        parse_ruff(Path::new("/copy"), &v, false)
    }

    /// A ruff record without a rule code (`null` or missing) is no finding but
    /// a file ruff did not check as asked: unscanned, never dropped.
    #[test]
    fn a_record_without_a_code_leaves_its_file_unscanned() {
        let null = r#"{"filename":"/copy/a.py","code":null,"message":"SyntaxError: Expected an expression","location":{"row":3,"column":1},"fix":null}"#;
        let fixed = r#"{"filename":"/copy/b.py","code":"UP006","message":"m","location":{"row":1,"column":1},"fix":{"applicability":"safe"}}"#;
        let missing = r#"{"filename":"/copy/c.py","message":"no code at all","location":{"row":2,"column":1}}"#;
        let (hits, broken) = ruff_json(&[null, fixed, missing]);
        assert_eq!(hits.iter().map(|h| (h.file.as_str(), h.code.as_str(), h.confidence)).collect::<Vec<_>>(), vec![("b.py", "UP006", Confidence::High)]);
        assert_eq!(broken.keys().map(String::as_str).collect::<Vec<_>>(), vec!["a.py", "c.py"], "{broken:?}");
        assert!(broken["a.py"].contains("SyntaxError: Expected an expression") && broken["a.py"].contains("line 3"), "{broken:?}");
    }

    #[test]
    fn poetry_constraints_give_their_lower_bound() {
        let min = pins::poetry_python_min;
        assert_eq!(min("^3.8"), Some((3, 8)));
        assert_eq!(min("^3.8.1"), Some((3, 8)));
        assert_eq!(min("^3"), Some((3, 0)));
        assert_eq!(min("~3.9"), Some((3, 9)));
        assert_eq!(min("~=3.10"), Some((3, 10)));
        assert_eq!(min(">=3.8,<4.0"), Some((3, 8)));
        assert_eq!(min(">=3.8 <4.0"), Some((3, 8)));
        assert_eq!(min(">= 3.9, < 4"), Some((3, 9)));
        assert_eq!(min(">3.8"), Some((3, 8)));
        assert_eq!(min("3.11.*"), Some((3, 11)));
        assert_eq!(min("3.11"), Some((3, 11)));
        assert_eq!(min("==3.12"), Some((3, 12)));
        assert_eq!(min("^3.9 || ^3.11"), Some((3, 9)));
        assert_eq!(min(">=3.8,!=3.9.0,<4"), Some((3, 8)));
        // No lower bound: unknown, never a guess.
        assert_eq!(min("*"), None);
        assert_eq!(min("<4"), None);
        assert_eq!(min(">=3.8 || <3"), None);
        assert_eq!(min(""), None);
        assert_eq!(min("not a version"), None);
    }

    #[test]
    fn ruff_target_versions_and_setup_cfg() {
        assert_eq!(pins::ruff_target_version("py38"), Some((3, 8)));
        assert_eq!(pins::ruff_target_version("py312"), Some((3, 12)));
        assert_eq!(pins::ruff_target_version(" py315 "), Some((3, 15)));
        assert_eq!(pins::ruff_target_version("py3"), None);
        assert_eq!(pins::ruff_target_version("3.12"), None);
        assert_eq!(pins::ruff_target_version("pyx12"), None);
        let cfg = "[metadata]\npython_requires = >=3.1\n\n[options]\nzip_safe = False\nPython-Requires : >=3.9 , <4\n";
        assert_eq!(pins::setup_cfg_python_requires(cfg).as_deref(), Some(">=3.9 , <4"));
        assert_eq!(pins::setup_cfg_python_requires("[options]\npython_requires = >=3.8\n").as_deref(), Some(">=3.8"));
        assert_eq!(pins::setup_cfg_python_requires("[metadata]\npython_requires = >=3.8\n"), None);
        assert_eq!(pins::setup_cfg_python_requires("[options]\npython_requires =\n"), None);
    }

    /// `pin_for` over a plain folder holding `files`: `(kind name, spec, min)`.
    fn pin_in(files: &[(&str, &str)], file: &str) -> (&'static str, String, Option<(u32, u32)>) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("usta-mt-rustpy-pin-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, text) in files {
            let target = dir.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, text).unwrap();
        }
        let change = Change::new(dir.clone(), crate::change::Source::Dir, BTreeMap::new(), Value::Null);
        let pin = pin_for(&change, file);
        let _ = std::fs::remove_dir_all(&dir);
        (pin.kind.name(), pin.spec, pin.min)
    }

    #[test]
    fn the_pin_follows_ruff_then_requires_python_then_poetry_then_setup_cfg_then_python_version() {
        let requires = ("pyproject.toml", "[project]\nrequires-python = \">=3.10\"\n");
        let poetry = ("pyproject.toml", "[tool.poetry.dependencies]\npython = \"^3.9\"\n");
        let setup = ("setup.cfg", "[options]\npython_requires = >=3.8\n");
        let version = (".python-version", "3.7.2\n");
        assert_eq!(pin_in(&[poetry_in_same(), setup, version], "a.py"), ("requires-python", ">=3.10".into(), Some((3, 10))));
        assert_eq!(pin_in(&[poetry, setup, version], "a.py"), ("poetry python", "^3.9".into(), Some((3, 9))));
        assert_eq!(pin_in(&[setup, version], "a.py"), ("setup.cfg python_requires", ">=3.8".into(), Some((3, 8))));
        assert_eq!(pin_in(&[version], "a.py"), (".python-version", "3.7.2".into(), Some((3, 7))));
        assert_eq!(pin_in(&[], "a.py"), ("requires-python", "unknown".into(), None));
        // Poetry's `python = { version = ... }` table form.
        let table = ("pyproject.toml", "[tool.poetry.dependencies]\npython = { version = \"~3.11\" }\n");
        assert_eq!(pin_in(&[table], "a.py").2, Some((3, 11)));
        // The nearest folder wins, not the strongest source.
        assert_eq!(pin_in(&[requires, ("sub/.python-version", "3.8\n")], "sub/a.py").0, ".python-version");
        // A pyproject.toml that gives no Python falls through.
        assert_eq!(pin_in(&[("pyproject.toml", "[project]\nname = \"x\"\n"), version], "a.py").0, ".python-version");
    }

    fn poetry_in_same() -> (&'static str, &'static str) {
        // Both `project.requires-python` and Poetry's table in one file: requires-python wins.
        ("pyproject.toml", "[project]\nrequires-python = \">=3.10\"\n[tool.poetry.dependencies]\npython = \"^3.9\"\n")
    }

    #[test]
    fn ruff_target_version_is_read_from_the_config_ruff_would_load() {
        let requires = ("pyproject.toml", "[project]\nrequires-python = \">=3.13\"\n");
        let spec = |files: &[(&str, &str)], file: &str| pin_in(files, file);
        let ruff = |text: &'static str| ("ruff.toml", text);
        assert_eq!(spec(&[requires, ruff("target-version = \"py38\"\n")], "a.py"), ("ruff target-version", "py38".into(), Some((3, 8))));
        // `.ruff.toml` is read before `ruff.toml`, which is read before pyproject.toml.
        assert_eq!(spec(&[ruff("target-version = \"py38\"\n"), (".ruff.toml", "target-version = \"py310\"\n")], "a.py").2, Some((3, 10)));
        let tool = ("pyproject.toml", "[project]\nrequires-python = \">=3.13\"\n[tool.ruff]\ntarget-version = \"py39\"\n");
        assert_eq!(spec(&[tool], "a.py").2, Some((3, 9)));
        assert_eq!(spec(&[tool, ruff("target-version = \"py311\"\n")], "a.py").2, Some((3, 11)), "ruff.toml before pyproject.toml");
        // A pyproject.toml without [tool.ruff] is not a ruff config.
        assert_eq!(spec(&[requires], "a.py").0, "requires-python");
        // A config without target-version leaves the choice to requires-python, and a farther config is not merged in.
        let no_target = ("pyproject.toml", "[project]\nrequires-python = \">=3.13\"\n[tool.ruff]\nline-length = 100\n");
        assert_eq!(
            spec(&[no_target, ruff("target-version = \"py38\"\n")], "sub/a.py"),
            ("ruff target-version", "py38".into(), Some((3, 8))),
            "ruff.toml is read before pyproject.toml in the same folder"
        );
        assert_eq!(spec(&[no_target], "a.py").0, "requires-python");
        assert_eq!(spec(&[("sub/ruff.toml", "line-length = 100\n"), ruff("target-version = \"py38\"\n"), requires], "sub/a.py").0, "requires-python");
        // `extend` is followed inside the repository.
        let child = ("sub/ruff.toml", "extend = \"../base.toml\"\nline-length = 90\n");
        assert_eq!(spec(&[child, ("base.toml", "target-version = \"py312\"\n")], "sub/a.py").2, Some((3, 12)));
        // An unreadable target-version is no pin.
        assert_eq!(spec(&[requires, ruff("target-version = \"nope\"\n")], "a.py").0, "requires-python");
    }

    #[test]
    fn a_pin_names_itself_and_its_new_value() {
        assert_eq!(PinKind::RuffTarget.value_for((3, 12)), "py312");
        assert_eq!(PinKind::Poetry.value_for((3, 12)), ">=3.12");
        assert_eq!(PinKind::PythonVersionFile.name(), ".python-version");
        assert_eq!(PinKind::RequiresPython.name(), "requires-python");
    }

    #[test]
    fn lint_failures_name_the_file() {
        let files = ["a.py".to_string(), "a.pyi".to_string(), "src/b.py".to_string()];
        let stderr = "warning: Failed to lint src\\b.py: stream did not contain valid UTF-8\nwarning: Failed to lint other.py: x\nwarning: Failed to lint a.pyi: y\nunrelated\n";
        let named = |f: &str, why: &str| (f.to_string(), why.to_string());
        assert_eq!(lint_failures(stderr, &files), vec![named("src/b.py", "stream did not contain valid UTF-8"), named("a.pyi", "y")]);
    }

    #[test]
    fn output_that_is_no_list_is_an_error_not_clean() {
        assert!(report_of(b"[]").is_ok());
        for text in ["", "{}", "null", "\"x\""] {
            assert!(report_of(text.as_bytes()).is_err(), "{text}");
        }
    }
}
