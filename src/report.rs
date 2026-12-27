//! Findings, per-stack results, JSON, GitHub annotations and the stderr summary.

use serde_json::{Map, Value, json};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Available under the current pins.
    Modern,
    /// Needs a newer toolchain or pin; `upgrade` says which.
    NeedsNewer,
    /// The target (browsers, PowerShell host) may lack what the code uses.
    Baseline,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Modern => "modern",
            Kind::NeedsNewer => "needs-newer",
            Kind::Baseline => "baseline",
        }
    }
}

/// Whether the finding's fix can be applied without a human judging it.
/// `--gate` stops only on `High` `modern` findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    /// The fix is exact, mechanical and behaviour-preserving: the tool's own
    /// safe fix (ruff `safe`, clippy `MachineApplicable`, an `ESLint` autofix,
    /// a Roslyn code fix), or a catalogue rule that matches the old form exactly.
    High,
    /// Anything a human must judge: no fix, an unsafe or partial one, or a
    /// catalogue heuristic where the old form is often right where it is.
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Low => "low",
        }
    }

    /// A rule's `metadata.confidence`; anything but `high` (or nothing) is `Low`.
    pub fn parse(text: &str) -> Confidence {
        if text.trim().eq_ignore_ascii_case("high") { Confidence::High } else { Confidence::Low }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgrade {
    pub pin: String,
    pub from: String,
    pub to: String,
    pub note: String,
}

/// One exact (stack, pin, target) group; only `unlocks` includes lower targets.
struct UpgradePlan<'a> {
    stack: &'a str,
    pin: &'a str,
    from: BTreeSet<&'a str>,
    to: &'a str,
    findings: usize,
    unlocks: usize,
    rules: BTreeSet<&'a str>,
    files: BTreeSet<&'a str>,
}

impl UpgradePlan<'_> {
    fn to_json(&self) -> Value {
        json!({
            "stack": self.stack, "pin": self.pin, "from": self.from, "to": self.to,
            "findings": self.findings, "unlocks": self.unlocks, "rules": self.rules, "files": self.files.len(),
        })
    }
}

/// The active list has already been tidied and separated from waivers.
fn upgrades(findings: &[Finding]) -> Vec<UpgradePlan<'_>> {
    let mut groups = BTreeMap::new();
    for f in findings.iter().filter(|f| f.kind == Kind::NeedsNewer) {
        let Some(u) = &f.upgrade else { continue };
        let group = groups.entry((f.stack, u.pin.as_str(), u.to.as_str())).or_insert_with(|| UpgradePlan {
            stack: f.stack,
            pin: &u.pin,
            from: BTreeSet::new(),
            to: &u.to,
            findings: 0,
            unlocks: 0,
            rules: BTreeSet::new(),
            files: BTreeSet::new(),
        });
        group.from.insert(u.from.as_str());
        group.findings += 1;
        group.rules.insert(f.rule.as_str());
        group.files.insert(f.file.as_str());
    }
    let mut plans: Vec<_> = groups.into_values().collect();
    for i in 0..plans.len() {
        plans[i].unlocks =
            plans.iter().filter(|p| p.stack == plans[i].stack && p.pin == plans[i].pin && target_covers(p.to, plans[i].to)).map(|p| p.findings).sum();
    }
    plans.sort_by(|a, b| {
        b.unlocks.cmp(&a.unlocks).then_with(|| (a.stack, a.pin).cmp(&(b.stack, b.pin))).then_with(|| target_cmp(a.to, b.to)).then(a.to.cmp(b.to))
    });
    plans
}

/// Numeric dotted parts, optionally prefixed (`net9.0`, `ES2024`, `py312`).
/// Keep digits as text to compare arbitrarily large parts without overflow.
fn target_parts(value: &str) -> Option<(&str, Vec<&str>)> {
    let value = value.trim().trim_start_matches(">=");
    let start = value.find(|c: char| c.is_ascii_digit())?;
    let (prefix, number) = value.split_at(start);
    let parts: Vec<_> = number.split('.').collect();
    ((prefix.bytes().all(|b| b.is_ascii_alphabetic()) || matches!(prefix, "c++" | "gnu++" | "cxx_std_" | "c_std_"))
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
    .then_some((prefix, parts))
}

/// Numeric parts compare by magnitude, with absent trailing parts as zero.
/// Unknown labels sort lexically; that order alone never implies coverage.
fn target_cmp(a: &str, b: &str) -> Ordering {
    let (ap, an) = target_parts(a).unwrap_or((a, Vec::new()));
    let (bp, bn) = target_parts(b).unwrap_or((b, Vec::new()));
    ap.cmp(bp).then_with(|| {
        for i in 0..an.len().max(bn.len()) {
            let a = an.get(i).unwrap_or(&"0").trim_start_matches('0');
            let b = bn.get(i).unwrap_or(&"0").trim_start_matches('0');
            let order = a.len().cmp(&b.len()).then(a.cmp(b));
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    })
}

fn target_covers(required: &str, target: &str) -> bool {
    if required == target {
        return true;
    }
    let Some((prefix, _)) = target_parts(required) else { return false };
    if prefix == "ES" && target == "ESNext" {
        return true;
    }
    target_parts(target).is_some_and(|(p, _)| p == prefix && target_cmp(required, target) != Ordering::Greater)
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub stack: &'static str,
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub rule: String,
    pub message: String,
    pub kind: Kind,
    pub confidence: Confidence,
    /// "tool" or "ast-grep".
    pub source: &'static str,
    pub upgrade: Option<Upgrade>,
}

impl Finding {
    pub fn to_json(&self) -> Value {
        json!({
            "stack": self.stack,
            "file": self.file,
            "line": self.line,
            "column": self.column,
            "rule": self.rule,
            "message": self.message,
            "kind": self.kind.as_str(),
            "confidence": self.confidence.as_str(),
            "source": self.source,
            "upgrade": self.upgrade.as_ref().map(|u| json!({"pin": u.pin, "from": u.from, "to": u.to, "note": u.note})),
        })
    }

    /// Whether `--gate` stops on this finding.
    pub fn stops_gate(&self) -> bool {
        self.kind == Kind::Modern && self.confidence == Confidence::High
    }
}

/// GitHub workflow commands for every active finding, in report order.
/// Waived findings live separately and never reach this list. GitHub limits
/// displayed annotations, but the log still gets every command.
pub fn github_annotations(findings: &[Finding]) -> String {
    let mut out = String::new();
    for f in findings {
        let level = if f.stops_gate() { "error" } else { "warning" };
        let file = github_escape(&f.file, true);
        let title = github_escape(&format!("modern-tara: {}", f.rule), true);
        let message = github_escape(&f.message, false);
        let _ = writeln!(out, "::{level} file={file},line={},col={},title={title}::{message}", f.line, f.column);
    }
    out
}

/// actions/toolkit's escapeData / escapeProperty: escape percent first so
/// literal encoded sequences cannot become command separators on decoding.
fn github_escape(text: &str, property: bool) -> String {
    let escaped = text.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A");
    if property { escaped.replace(':', "%3A").replace(',', "%2C") } else { escaped }
}

/// The exit code: `1` when a finding counts (with `gate`, only high-confidence
/// `modern` findings count; the rest are warnings), else `2` when a stack
/// failed (with `gate` also when one did not scan all its touched files, see
/// [`StackReport::incomplete`], or when `left_out` names a touched stack
/// `--stacks` left out and `--allow-skipped` does not name), else `0`.
pub fn exit_code(findings: &[Finding], stacks: &[StackReport], left_out: &NoStack, gate: bool) -> i32 {
    let counted = if gate { findings.iter().any(Finding::stops_gate) } else { !findings.is_empty() };
    let failed = stacks.iter().any(|s| s.status == Status::Error || (gate && s.incomplete())) || (gate && !left_out.is_empty());
    if counted {
        1
    } else if failed {
        2
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Skipped,
    Error,
}

impl Status {
    /// The name in the JSON report (`ok`, `skipped`, `error`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Skipped => "skipped",
            Status::Error => "error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StackReport {
    pub stack: &'static str,
    pub files: Vec<String>,
    pub pins: Map<String, Value>,
    pub newest: Map<String, Value>,
    pub tool: String,
    pub status: Status,
    pub messages: Vec<String>,
    /// Texts for the top-level `warnings` (and the stderr `warning:` lines).
    pub warnings: Vec<String>,
    pub duration_ms: u64,
    pub findings: Vec<Finding>,
    /// Tool-owned edits, internal only; the patch pipeline filters and rechecks them.
    pub fixes: Vec<crate::patch::Fix>,
    /// Touched files the stack could not scan, with the reason.
    pub unscanned: BTreeMap<String, String>,
    /// Scanned files a pass for newer versions did not get to in time: what
    /// was found there cannot be compared with another scan.
    pub partial: BTreeSet<String>,
    /// The rule ids that ran (tool rules and catalogue rules).
    pub rules: Vec<String>,
    /// `--allow-skipped` names this stack: skipped or unscanned does not fail `--gate`.
    pub allowed: bool,
}

impl StackReport {
    pub fn new(stack: &'static str, files: Vec<String>) -> StackReport {
        StackReport {
            stack,
            files,
            pins: Map::new(),
            newest: Map::new(),
            tool: String::new(),
            status: Status::Ok,
            messages: Vec::new(),
            warnings: Vec::new(),
            duration_ms: 0,
            findings: Vec::new(),
            fixes: Vec::new(),
            unscanned: BTreeMap::new(),
            partial: BTreeSet::new(),
            rules: Vec::new(),
            allowed: false,
        }
    }
    /// A touched file this stack could not scan; the first reason stays.
    pub fn unscanned(&mut self, file: impl Into<String>, why: impl Into<String>) {
        self.unscanned.entry(file.into()).or_insert_with(|| why.into());
    }
    /// Rule ids that ran, once each, in order.
    pub fn ran<S: Into<String>>(&mut self, ids: impl IntoIterator<Item = S>) {
        for id in ids {
            let id = id.into();
            if !self.rules.contains(&id) {
                self.rules.push(id);
            }
        }
    }
    /// Whether `--gate` fails on this stack (besides an error): it has
    /// touched files, `--allow-skipped` does not name it, and it was skipped
    /// or left a touched file unscanned.
    pub fn incomplete(&self) -> bool {
        !self.files.is_empty() && !self.allowed && (self.status == Status::Skipped || !self.unscanned.is_empty())
    }
    pub fn note(&mut self, text: impl Into<String>) {
        let t = text.into();
        if !t.is_empty() && !self.messages.contains(&t) {
            self.messages.push(t);
        }
    }
    /// A warning for the whole report, once.
    pub fn warn(&mut self, text: impl Into<String>) {
        let t = text.into();
        if !t.is_empty() && !self.warnings.contains(&t) {
            self.warnings.push(t);
        }
    }
    /// Skipped: every touched file is unscanned, for `why`.
    pub fn skip(&mut self, why: impl Into<String>) {
        let why = why.into();
        self.status = Status::Skipped;
        for f in self.files.clone() {
            self.unscanned(f, why.clone());
        }
        self.note(why);
    }
    pub fn fail(&mut self, why: impl Into<String>) {
        self.status = Status::Error;
        self.note(why);
    }
    pub fn pin(&mut self, key: &str, value: impl Into<Value>) {
        self.pins.insert(key.to_string(), value.into());
    }
    pub fn newest(&mut self, key: &str, value: impl Into<Value>) {
        self.newest.insert(key.to_string(), value.into());
    }
    pub fn to_json(&self) -> Value {
        json!({
            "stack": self.stack,
            "files": self.files,
            "pins": self.pins,
            "newest": self.newest,
            "tool": self.tool,
            "status": self.status.as_str(),
            "message": self.messages.join(" "),
            "duration_ms": self.duration_ms,
            "unscanned": self.unscanned.iter().map(|(file, reason)| json!({"file": file, "reason": reason})).collect::<Vec<_>>(),
            "allowed": self.allowed,
            "rules": self.rules,
        })
    }
}

/// Changed files no stack takes, per extension (lowercase, `(none)` without one).
pub type NoStack = BTreeMap<String, usize>;

/// Sorted, de-duplicated findings (same place, rule and kind once).
pub fn tidy(findings: &mut Vec<Finding>) {
    findings.sort_by(|a, b| (a.file.as_str(), a.line, a.column, a.rule.as_str(), a.stack).cmp(&(b.file.as_str(), b.line, b.column, b.rule.as_str(), b.stack)));
    findings.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.column == b.column && a.rule == b.rule && a.kind == b.kind);
}

/// What a scan adds next to the findings: waived findings (as JSON, with their
/// `waiver`), the `waivers` object, the warning texts, the changed files no
/// stack takes (per extension) and those of stacks `--stacks` left out (per
/// stack), all of them and those `--allow-skipped` does not name.
pub struct Extras<'a> {
    pub waived: &'a [Value],
    pub waivers: &'a Value,
    pub warnings: &'a [String],
    pub no_stack: &'a NoStack,
    pub excluded: &'a NoStack,
    /// The part of `excluded` that stops `--gate`.
    pub left_out: &'a NoStack,
}

pub fn document(version: &str, repo: &str, change: &Value, stacks: &[StackReport], findings: &[Finding], extras: &Extras) -> Value {
    json!({
        "tool": "modern-tara",
        "version": version,
        "repo": repo,
        "change": change,
        "stacks": stacks.iter().map(StackReport::to_json).collect::<Vec<_>>(),
        "findings": findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
        "upgrades": upgrades(findings).iter().map(UpgradePlan::to_json).collect::<Vec<_>>(),
        "waived": extras.waived,
        "waivers": extras.waivers,
        "warnings": extras.warnings,
        "no_stack": {"files": extras.no_stack.values().sum::<usize>(), "extensions": extras.no_stack},
        "excluded": {
            "files": extras.excluded.values().sum::<usize>(),
            "stacks": extras.excluded,
            "left_out": extras.left_out.keys().collect::<Vec<_>>(),
        },
    })
}

/// `2 modern high, 1 modern low, 1 needs-newer high`, or `no findings`.
fn counts<'a>(findings: impl Iterator<Item = &'a Finding>) -> String {
    let mut by: BTreeMap<(Kind, Confidence), usize> = BTreeMap::new();
    for f in findings {
        *by.entry((f.kind, f.confidence)).or_default() += 1;
    }
    if by.is_empty() {
        return "no findings".to_string();
    }
    by.iter().map(|((k, c), n)| format!("{n} {} {}", k.as_str(), c.as_str())).collect::<Vec<_>>().join(", ")
}

/// A few lines for a human: per stack, status, counts per kind and
/// confidence, time. `gate` is the `--gate` exit code: a final line says
/// whether the gate passed or what failed it. From `extras`: the warnings
/// print before the totals line, the number of waived findings, the changed
/// files no stack takes and those of stacks `--stacks` left out.
pub fn summary(stacks: &[StackReport], findings: &[Finding], extras: &Extras, total_ms: u64, gate: Option<i32>) -> String {
    let (waived, warnings, no_stack) = (extras.waived.len(), extras.warnings, extras.no_stack);
    let mut out = String::new();
    for s in stacks {
        let mut counts = counts(findings.iter().filter(|f| f.stack == s.stack));
        if !s.unscanned.is_empty() {
            let _ = write!(counts, ", {} unscanned", s.unscanned.len());
        }
        // An error stands out in capitals.
        let status = if s.status == Status::Error { s.status.as_str().to_ascii_uppercase() } else { s.status.as_str().to_string() };
        let mut line = format!("{:<10} {:<7} {:>3} files  {:<44} {:>6.1}s", s.stack, status, s.files.len(), counts, ms_to_s(s.duration_ms));
        if s.status != Status::Ok && !s.messages.is_empty() {
            let msg: String = s.messages.join(" ").chars().take(160).collect();
            line.push_str("  ");
            line.push_str(&msg);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    for s in stacks.iter().filter(|s| s.status == Status::Ok && !s.unscanned.is_empty()) {
        let first: Vec<String> = s.unscanned.iter().take(3).map(|(f, why)| format!("{f}: {}", why.chars().take(80).collect::<String>())).collect();
        let more = if s.unscanned.len() > 3 { format!("; {} more", s.unscanned.len() - 3) } else { String::new() };
        let _ = writeln!(out, "modern-tara: {} unscanned: {}{more}", s.stack, first.join("; "));
    }
    if !no_stack.is_empty() {
        let by: Vec<String> = no_stack.iter().map(|(ext, n)| format!("{ext} {n}")).collect();
        let _ = writeln!(out, "modern-tara: {} changed file(s) match no stack ({})", no_stack.values().sum::<usize>(), by.join(", "));
    }
    if !extras.excluded.is_empty() {
        let by: Vec<String> = extras.excluded.iter().map(|(stack, n)| format!("{stack} {n}")).collect();
        let _ = writeln!(out, "modern-tara: {} changed file(s) left out by --stacks ({})", extras.excluded.values().sum::<usize>(), by.join(", "));
    }
    for w in warnings {
        let _ = writeln!(out, "modern-tara: warning: {w}");
    }
    let waived_text = if waived > 0 { format!(", {waived} waived") } else { String::new() };
    if findings.is_empty() {
        let _ = writeln!(out, "modern-tara: 0 findings{waived_text} in {:.1}s", ms_to_s(total_ms));
    } else {
        let _ = writeln!(out, "modern-tara: {} findings ({}){waived_text} in {:.1}s", findings.len(), counts(findings.iter()), ms_to_s(total_ms));
    }
    let plans = upgrades(findings);
    if !plans.is_empty() {
        out.push_str("upgrades:\n");
        for p in plans.iter().take(5) {
            let from = p.from.iter().copied().collect::<Vec<_>>().join(", ");
            let _ = writeln!(out, "  {} {}: {from} -> {} (unlocks {} findings)", p.stack, p.pin, p.to, p.unlocks);
        }
    }
    match gate {
        Some(0) => out.push_str("modern-tara: gate passed\n"),
        Some(1) => {
            let n = findings.iter().filter(|f| f.stops_gate()).count();
            let _ = writeln!(out, "modern-tara: gate stopped ({n} high-confidence modern findings)");
        }
        Some(2) => {
            let mut why: Vec<String> = stacks
                .iter()
                .filter_map(|s| match s.status {
                    Status::Error => Some(format!("{} error", s.stack)),
                    Status::Skipped if s.incomplete() => Some(format!("{} skipped", s.stack)),
                    _ if s.incomplete() => Some(format!("{} {} unscanned", s.stack, s.unscanned.len())),
                    _ => None,
                })
                .collect();
            why.extend(extras.left_out.iter().map(|(stack, n)| format!("{stack} {n} left out by --stacks")));
            if !why.is_empty() {
                let _ = writeln!(out, "modern-tara: gate failed ({}; --allow-skipped <stack> accepts skipped, unscanned or left out)", why.join(", "));
            }
        }
        _ => {}
    }
    out
}

#[expect(clippy::cast_precision_loss, reason = "durations are far below 2^52 ms")]
fn ms_to_s(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_names_are_the_reports_and_the_summarys() {
        assert_eq!([Status::Ok, Status::Skipped, Status::Error].map(Status::as_str), ["ok", "skipped", "error"]);
        let mut r = StackReport::new("python", vec!["a.py".into()]);
        r.fail("boom");
        assert_eq!(r.to_json()["status"], "error");
        let (none, empty) = (NoStack::new(), json!({}));
        let extras = Extras { waived: &[], waivers: &empty, warnings: &[], no_stack: &none, excluded: &none, left_out: &none };
        let text = summary(&[r], &[], &extras, 0, None);
        assert!(text.starts_with("python     ERROR "), "{text}");
    }

    fn finding(file: &str, line: u32, kind: Kind) -> Finding {
        Finding {
            stack: "python",
            file: file.into(),
            line,
            column: 1,
            rule: "UP006".into(),
            message: "m".into(),
            kind,
            source: "tool",
            confidence: crate::report::Confidence::High,
            upgrade: (kind == Kind::NeedsNewer).then(|| Upgrade { pin: "requires-python".into(), from: ">=3.8".into(), to: "3.9".into(), note: String::new() }),
        }
    }

    #[test]
    fn json_shape() {
        let mut s = StackReport::new("python", vec!["a.py".into()]);
        s.pin("requires-python", ">=3.8");
        s.newest("python", "3.15");
        s.tool = "ruff 0.17.6".into();
        let f = vec![finding("a.py", 3, Kind::Modern), finding("a.py", 4, Kind::NeedsNewer)];
        let none = Extras {
            waived: &[],
            waivers: &json!({"file": null, "entries": []}),
            warnings: &[],
            no_stack: &NoStack::new(),
            excluded: &NoStack::new(),
            left_out: &NoStack::new(),
        };
        let doc = document("0.1.0", "C:/r", &json!({"mode": "range"}), &[s], &f, &none);
        assert_eq!(doc["tool"], "modern-tara");
        assert_eq!(doc["waived"], json!([]));
        assert_eq!(doc["waivers"], json!({"file": null, "entries": []}));
        assert_eq!(doc["warnings"], json!([]));
        let stack = &doc["stacks"][0];
        for key in ["stack", "files", "pins", "newest", "tool", "status", "message", "duration_ms", "unscanned", "allowed", "rules"] {
            assert!(stack.get(key).is_some(), "stack.{key}");
        }
        assert_eq!(stack["status"], "ok");
        let f0 = &doc["findings"][0];
        for key in ["stack", "file", "line", "column", "rule", "message", "kind", "confidence", "source", "upgrade"] {
            assert!(f0.get(key).is_some(), "finding.{key}");
        }
        assert!(f0["upgrade"].is_null());
        assert_eq!(f0["confidence"], "high");
        assert_eq!(doc["findings"][1]["kind"], "needs-newer");
        assert_eq!(doc["findings"][1]["upgrade"]["pin"], "requires-python");
        assert_eq!(
            doc["upgrades"],
            json!([{
                "stack": "python", "pin": "requires-python", "from": [">=3.8"], "to": "3.9",
                "findings": 1, "unlocks": 1, "rules": ["UP006"], "files": 1,
            }])
        );
        assert_eq!(document("0", "r", &json!({}), &[], &[], &none)["upgrades"], json!([]));
    }

    fn upgrade_finding(stack: &'static str, pin: &str, to: &str, file: &str, rule: &str) -> Finding {
        let mut f = finding(file, 1, Kind::NeedsNewer);
        f.stack = stack;
        f.rule = rule.into();
        f.upgrade = Some(Upgrade { pin: pin.into(), from: "old".into(), to: to.into(), note: String::new() });
        f
    }

    #[test]
    fn upgrades_group_targets_and_count_lower_targets_without_other_pins_or_stacks() {
        let mut findings = vec![
            upgrade_finding("python", "requires-python", "3.9", "a.py", "Z"),
            upgrade_finding("python", "requires-python", "3.12", "a.py", "Z"),
            upgrade_finding("python", "requires-python", "3.12", "a.py", "A"),
            upgrade_finding("python", "requires-python", "3.12", "b.py", "A"),
            upgrade_finding("python", "target-version", "3.9", "c.py", "X"),
            upgrade_finding("rust", "requires-python", "3.9", "a.rs", "X"),
            finding("modern.py", 1, Kind::Modern),
            finding("baseline.py", 1, Kind::Baseline),
        ];
        findings[2].upgrade.as_mut().unwrap().from = "another".into();
        findings[3].confidence = Confidence::Low;
        let mut missing = finding("missing.py", 1, Kind::NeedsNewer);
        missing.upgrade = None;
        findings.push(missing);
        let none = NoStack::new();
        let mut extras = extras(0, &[], &none, &none);
        let waived = vec![upgrade_finding("python", "requires-python", "3.13", "waived.py", "W").to_json()];
        extras.waived = &waived;
        let doc = document("0", "r", &json!({}), &[], &findings, &extras);
        assert_eq!(
            doc["upgrades"],
            json!([
                {"stack": "python", "pin": "requires-python", "from": ["another", "old"], "to": "3.12",
                 "findings": 3, "unlocks": 4, "rules": ["A", "Z"], "files": 2},
                {"stack": "python", "pin": "requires-python", "from": ["old"], "to": "3.9",
                 "findings": 1, "unlocks": 1, "rules": ["Z"], "files": 1},
                {"stack": "python", "pin": "target-version", "from": ["old"], "to": "3.9",
                 "findings": 1, "unlocks": 1, "rules": ["X"], "files": 1},
                {"stack": "rust", "pin": "requires-python", "from": ["old"], "to": "3.9",
                 "findings": 1, "unlocks": 1, "rules": ["X"], "files": 1},
            ])
        );
        findings.reverse();
        assert_eq!(document("0", "r", &json!({}), &[], &findings, &extras)["upgrades"], doc["upgrades"]);
    }

    #[test]
    fn upgrade_targets_compare_numeric_parts_prefixes_and_editions() {
        for (lower, higher) in [("3.9", "3.12"), (">=3.9", ">=3.12"), ("1.99.9", "1.100"), ("net9.0", "net10.0"), ("2021", "2024"), ("ES2024", "ESNext")] {
            let findings = vec![upgrade_finding("test", "pin", higher, "a", "A"), upgrade_finding("test", "pin", lower, "b", "B")];
            let plans = upgrades(&findings);
            assert_eq!((plans[0].to, plans[0].unlocks), (higher, 2), "{lower} < {higher}");
            assert_eq!((plans[1].to, plans[1].unlocks), (lower, 1));
        }
        assert_eq!(target_cmp("3.12", "3.12.0"), std::cmp::Ordering::Equal);
        assert!(target_covers("c++20", "c++23"));
        assert!(target_covers("gnu++20", "gnu++23"));
        assert!(target_covers("cxx_std_20", "cxx_std_23"));
        assert!(!target_covers("c++23", "c++20"));
        assert_eq!(target_cmp("net09.00", "net9.0"), std::cmp::Ordering::Equal);
        assert!(target_covers(">=3.9", "3.12") && target_covers("3.9", ">=3.12"));
        assert!(target_cmp("1.999999999999999999999999999999", "1.1000000000000000000000000000000").is_lt());
        for (a, b) in [("net9.0", "netstandard2.1"), ("custom-a", "custom-b"), ("net9.0", "9.0"), ("ES2024", "other")] {
            assert!(!target_covers(a, b) && !target_covers(b, a), "unrelated targets: {a}, {b}");
            assert!(target_covers(a, a));
        }
    }

    #[test]
    fn summary_lists_at_most_five_upgrades_by_unlocks_and_keeps_gate_last() {
        let mut findings = Vec::new();
        for version in 9..=15 {
            findings.push(upgrade_finding("python", "requires-python", &format!("3.{version}"), "a.py", "A"));
        }
        let none = NoStack::new();
        let extras = extras(1, &[], &none, &none);
        let text = summary(&[], &findings, &extras, 0, Some(0));
        let lines: Vec<_> = text.lines().skip_while(|l| *l != "upgrades:").skip(1).take(5).collect();
        assert_eq!(lines.len(), 5, "{text}");
        for (line, version) in lines.iter().zip((11..=15).rev()) {
            assert_eq!(*line, format!("  python requires-python: old -> 3.{version} (unlocks {} findings)", version - 8));
        }
        assert!(!text.contains(" -> 3.10 ") && !text.contains(" -> 3.9 "), "{text}");
        assert!(text.ends_with("modern-tara: gate passed\n"), "{text}");
        assert!(!summary(&[], &[], &extras, 0, None).contains("upgrades:"));
    }

    fn low(mut f: Finding) -> Finding {
        f.confidence = Confidence::Low;
        f
    }

    #[test]
    fn github_levels_follow_the_gate_for_every_kind_and_confidence() {
        let mut findings = Vec::new();
        for kind in [Kind::Modern, Kind::NeedsNewer, Kind::Baseline] {
            findings.push(finding("src/app.py", 7, kind));
            findings.push(low(finding("src/app.py", 8, kind)));
        }
        let text = github_annotations(&findings);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0], "::error file=src/app.py,line=7,col=1,title=modern-tara%3A UP006::m");
        assert!(lines[1..].iter().all(|l| l.starts_with("::warning file=src/app.py,")), "{text}");
        assert_eq!(github_annotations(&[]), "");
    }

    #[test]
    fn github_escapes_data_and_properties_without_double_decoding() {
        let mut f = finding("src/a:%0A,b\r\n.py", 12, Kind::Modern);
        f.column = 9;
        f.rule = "rule:%,\r\nname".into();
        f.message = "100%: yes,no\r\n::error::injected %0A".into();
        assert_eq!(
            github_annotations(&[f]),
            "::error file=src/a%3A%250A%2Cb%0D%0A.py,line=12,col=9,title=modern-tara%3A rule%3A%25%2C%0D%0Aname::100%25: yes,no%0D%0A::error::injected %250A\n"
        );
    }

    #[test]
    fn github_emits_every_finding_even_above_the_display_limit() {
        let findings: Vec<_> = (1..=24).map(|line| finding("a.py", line, if line <= 12 { Kind::Modern } else { Kind::Baseline })).collect();
        let text = github_annotations(&findings);
        assert_eq!(text.lines().filter(|l| l.starts_with("::error ")).count(), 12);
        assert_eq!(text.lines().filter(|l| l.starts_with("::warning ")).count(), 12);
        assert!(text.contains(",line=24,"), "{text}");
    }

    /// Placeholder waived findings: `summary` only counts them.
    static WAIVED: [Value; 2] = [Value::Null, Value::Null];
    static NO_WAIVERS: Value = Value::Null;

    /// `Extras` with `waived` waived findings and the rest as given.
    fn extras<'a>(waived: usize, warnings: &'a [String], no_stack: &'a NoStack, excluded: &'a NoStack) -> Extras<'a> {
        Extras { waived: &WAIVED[..waived], waivers: &NO_WAIVERS, warnings, no_stack, excluded, left_out: excluded }
    }

    #[test]
    fn gate_counts_only_high_confidence_modern() {
        let high = vec![finding("a.py", 1, Kind::Modern), low(finding("a.py", 2, Kind::Modern))];
        let warnings = vec![low(finding("a.py", 2, Kind::Modern)), finding("a.py", 3, Kind::NeedsNewer), finding("a.py", 4, Kind::Baseline)];
        let ok = [StackReport::new("python", vec!["a.py".into()])];
        let mut failed = ok.clone();
        failed[0].fail("boom");
        assert_eq!(exit_code(&high, &ok, &NoStack::new(), true), 1);
        assert_eq!(exit_code(&warnings, &ok, &NoStack::new(), true), 0);
        assert_eq!(exit_code(&warnings, &ok, &NoStack::new(), false), 1, "without --gate every finding counts");
        assert_eq!(exit_code(&warnings, &failed, &NoStack::new(), true), 2, "a failed stack is a tool error");
        assert_eq!(exit_code(&high, &failed, &NoStack::new(), true), 1);
        assert_eq!(exit_code(&[], &ok, &NoStack::new(), true), 0);
        assert_eq!(exit_code(&[], &failed, &NoStack::new(), false), 2);
    }

    #[test]
    fn gate_fails_on_skipped_or_unscanned_unless_allowed() {
        let mut skipped = StackReport::new("js", vec!["a.js".into(), "b.ts".into()]);
        skipped.skip("node not found");
        assert_eq!(skipped.unscanned.len(), 2, "skipped: every touched file is unscanned");
        let mut partial = StackReport::new("rust", vec!["a.rs".into()]);
        partial.unscanned("a.rs", "no Cargo.toml above it");
        let mut empty = StackReport::new("go", Vec::new());
        empty.skip("go not found");
        let high = vec![finding("a.py", 1, Kind::Modern)];
        for s in [&skipped, &partial] {
            let one = std::slice::from_ref(s);
            assert_eq!(exit_code(&[], one, &NoStack::new(), true), 2, "{}", s.stack);
            assert_eq!(exit_code(&[], one, &NoStack::new(), false), 0, "{}: without --gate only reported", s.stack);
            assert_eq!(exit_code(&high, one, &NoStack::new(), true), 1, "findings that stop the gate come first");
            let mut allowed = s.clone();
            allowed.allowed = true;
            assert_eq!(exit_code(&[], &[allowed], &NoStack::new(), true), 0);
        }
        assert_eq!(exit_code(&[], &[empty], &NoStack::new(), true), 0, "a stack with no touched file never fails");
        let mut error = StackReport::new("css", vec!["a.css".into()]);
        error.fail("stylelint crashed");
        error.allowed = true;
        assert_eq!(exit_code(&[], &[error], &NoStack::new(), true), 2, "--allow-skipped never covers an error");

        let text = summary(&[skipped.clone(), partial.clone()], &[], &extras(0, &[], &NoStack::from([("html".into(), 2)]), &NoStack::new()), 10, Some(2));
        assert!(text.contains("no findings, 2 unscanned"), "{text}");
        assert!(text.contains("modern-tara: rust unscanned: a.rs: no Cargo.toml above it\n"), "{text}");
        assert!(text.contains("modern-tara: 2 changed file(s) match no stack (html 2)\n"), "{text}");
        assert!(
            text.ends_with("modern-tara: gate failed (js skipped, rust 1 unscanned; --allow-skipped <stack> accepts skipped, unscanned or left out)\n"),
            "{text}"
        );
        let json = partial.to_json();
        assert_eq!(json["unscanned"], json!([{"file": "a.rs", "reason": "no Cargo.toml above it"}]));
    }

    #[test]
    fn summary_counts_kind_and_confidence_and_says_the_gate() {
        let s = StackReport::new("python", vec!["a.py".into()]);
        let f = vec![
            finding("a.py", 1, Kind::Modern),
            finding("a.py", 2, Kind::Modern),
            low(finding("a.py", 3, Kind::Modern)),
            finding("a.py", 4, Kind::NeedsNewer),
        ];
        let none = NoStack::new();
        let text = summary(std::slice::from_ref(&s), &f, &extras(0, &[], &none, &none), 1500, Some(1));
        assert!(text.contains("2 modern high, 1 modern low, 1 needs-newer high"), "{text}");
        assert!(text.contains("modern-tara: 4 findings (2 modern high, 1 modern low, 1 needs-newer high) in 1.5s"), "{text}");
        assert!(text.ends_with("modern-tara: gate stopped (2 high-confidence modern findings)\n"), "{text}");
        let passed = summary(std::slice::from_ref(&s), &f[2..], &extras(0, &[], &none, &none), 0, Some(0));
        assert!(passed.ends_with("modern-tara: gate passed\n"), "{passed}");
        assert!(!summary(&[s], &[], &extras(0, &[], &none, &none), 0, None).contains("modern-tara: gate"));
        assert_eq!(Confidence::parse("HIGH"), Confidence::High);
        assert_eq!(Confidence::parse(""), Confidence::Low);
    }

    #[test]
    fn summary_says_waived_and_warns_before_the_totals() {
        let s = StackReport::new("python", vec!["a.py".into()]);
        let f = vec![finding("a.py", 1, Kind::Modern), finding("a.py", 2, Kind::NeedsNewer)];
        let warnings = vec!["--files x* matches nothing".to_string(), "waiver 1 (UP006) matched nothing".to_string()];
        let none = NoStack::new();
        let text = summary(std::slice::from_ref(&s), &f, &extras(2, &warnings, &none, &none), 1200, None);
        assert!(text.contains("modern-tara: 2 findings (1 modern high, 1 needs-newer high), 2 waived in 1.2s\n"), "{text}");
        let totals = text.find("modern-tara: 2 findings").unwrap();
        let first = text.find("modern-tara: warning: --files x* matches nothing\n").unwrap();
        let second = text.find("modern-tara: warning: waiver 1 (UP006) matched nothing\n").unwrap();
        assert!(first < second && second < totals, "{text}");
        let zero = summary(std::slice::from_ref(&s), &[], &extras(2, &[], &none, &none), 1200, None);
        assert!(zero.ends_with("modern-tara: 0 findings, 2 waived in 1.2s\n"), "{zero}");
        let none = summary(&[s], &[], &extras(0, &[], &none, &none), 1200, None);
        assert!(none.ends_with("modern-tara: 0 findings in 1.2s\n") && !none.contains("waived"), "{none}");
    }

    /// Changed files of stacks `--stacks` left out are counted in the JSON
    /// and on stderr, never silently gone.
    #[test]
    fn left_out_stacks_are_counted() {
        let excluded = NoStack::from([("rust".into(), 2), ("go".into(), 1)]);
        let none = NoStack::new();
        let with = extras(0, &[], &none, &excluded);
        let doc = document("0", "r", &json!({}), &[], &[], &with);
        assert_eq!(doc["excluded"], json!({"files": 3, "stacks": {"go": 1, "rust": 2}, "left_out": ["go", "rust"]}));
        assert_eq!(document("0", "r", &json!({}), &[], &[], &extras(0, &[], &none, &none))["excluded"], json!({"files": 0, "stacks": {}, "left_out": []}));
        let text = summary(&[], &[], &with, 0, None);
        assert!(text.contains("modern-tara: 3 changed file(s) left out by --stacks (go 1, rust 2)\n"), "{text}");
        assert!(!summary(&[], &[], &extras(0, &[], &none, &none), 0, None).contains("left out"));
    }

    /// `--stacks python --gate` with a touched `.rs` used to pass (user
    /// decision 2026-12-06): a left-out stack stops the gate with exit 2
    /// unless `--allow-skipped` names it; a finding that stops the gate comes first.
    #[test]
    fn a_left_out_stack_stops_the_gate() {
        let ok = [StackReport::new("python", vec!["a.py".into()])];
        let rust = NoStack::from([("rust".into(), 2)]);
        let none = NoStack::new();
        assert_eq!(exit_code(&[], &ok, &rust, true), 2);
        assert_eq!(exit_code(&[], &[], &rust, true), 2, "also when no selected stack has a touched file");
        assert_eq!(exit_code(&[], &ok, &rust, false), 0, "without --gate only reported");
        assert_eq!(exit_code(&[finding("a.py", 1, Kind::Modern)], &ok, &rust, true), 1);
        assert_eq!(exit_code(&[], &ok, &none, true), 0, "allowed (or nothing left out)");
        let blocking = Extras { left_out: &rust, ..extras(0, &[], &none, &rust) };
        let text = summary(&ok, &[], &blocking, 0, Some(2));
        assert!(
            text.ends_with("modern-tara: gate failed (rust 2 left out by --stacks; --allow-skipped <stack> accepts skipped, unscanned or left out)\n"),
            "{text}"
        );
        let allowed = Extras { left_out: &none, ..extras(0, &[], &none, &rust) };
        assert!(summary(&ok, &[], &allowed, 0, Some(0)).ends_with("modern-tara: gate passed\n"));
        // The JSON names the stacks that stop the gate, not only how many files.
        let doc = document("0", "r", &json!({}), &ok, &[], &blocking);
        assert_eq!(doc["excluded"]["left_out"], json!(["rust"]), "{doc}");
        let doc = document("0", "r", &json!({}), &ok, &[], &allowed);
        assert_eq!(doc["excluded"], json!({"files": 2, "stacks": {"rust": 2}, "left_out": []}), "allowed: counted, stops nothing: {doc}");
        let go = NoStack::from([("go".into(), 1)]);
        let both = NoStack::from([("go".into(), 1), ("rust".into(), 2)]);
        let half = Extras { left_out: &go, ..extras(0, &[], &none, &both) };
        assert_eq!(document("0", "r", &json!({}), &ok, &[], &half)["excluded"]["left_out"], json!(["go"]), "--allow-skipped rust");
    }

    #[test]
    fn tidy_dedups() {
        let mut v = vec![finding("b.py", 1, Kind::Modern), finding("a.py", 2, Kind::Modern), finding("a.py", 2, Kind::Modern)];
        tidy(&mut v);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].file, "a.py");
    }
}
