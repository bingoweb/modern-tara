//! Line-independent, explicitly requested whole-repository debt inventories.

use crate::change::{Change, Source};
use crate::report::{Finding, NoStack, StackReport, Status};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

type Key = (String, String, String);
type Counts = BTreeMap<Key, Count>;

#[derive(Clone, Copy, Default)]
struct Count {
    total: u64,
    high_modern: u64,
}

pub struct Inventory {
    commit: String,
    counts: Counts,
}

fn counts(findings: &[Finding]) -> Counts {
    let mut counts = Counts::new();
    for f in findings {
        let n = counts.entry((f.stack.into(), f.rule.clone(), f.file.clone())).or_default();
        n.total += 1;
        n.high_modern += u64::from(f.stops_gate());
    }
    counts
}

fn entries(counts: &Counts) -> Vec<Value> {
    counts.iter().map(|((stack, rule, file), n)| json!({"stack": stack, "rule": rule, "file": file, "count": n.total, "high_modern": n.high_modern})).collect()
}

fn commit(change: &Change) -> Result<String, String> {
    match &change.source {
        Source::Rev(_, rev) => Ok(rev.clone()),
        Source::Index(g) | Source::WorkTree(g) => g.resolve("HEAD"),
        Source::Dir => Err("baseline needs a git repository".into()),
    }
}

pub fn snapshot(change: &Change, findings: &[Finding], reports: &[StackReport], excluded: &NoStack) -> Result<Value, String> {
    if !excluded.is_empty() || reports.iter().any(|r| r.status != Status::Ok || !r.unscanned.is_empty() || !r.partial.is_empty()) {
        return Err("cannot write baseline from an incomplete scan (including allowed skips); no inventory written".into());
    }
    let (y, m, d) = crate::waiver::today_utc();
    Ok(json!({
        "schema_version": 1, "version": crate::VERSION, "date": format!("{y:04}-{m:02}-{d:02}"),
        "commit": commit(change)?, "counts": entries(&counts(findings)),
    }))
}

/// Reject ambiguous or malformed inventories rather than treating them as zero debt.
pub fn read(path: &Path) -> Result<Inventory, String> {
    let parse = || -> Result<Inventory, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if doc["schema_version"] != 1 || doc["version"].as_str().is_none_or(str::is_empty) || doc["date"].as_str().and_then(crate::waiver::parse_day).is_none()
        {
            return Err("invalid baseline schema, version or date".into());
        }
        let commit = doc["commit"]
            .as_str()
            .filter(|s| [40, 64].contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("invalid baseline commit")?
            .to_string();
        let mut counts = Counts::new();
        for entry in doc["counts"].as_array().ok_or("baseline counts must be an array")? {
            let text = |key: &str| entry[key].as_str().filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| format!("invalid baseline {key}"));
            let stack = text("stack")?;
            let rule = text("rule")?;
            let file = text("file")?;
            if !crate::stacks::ALL.contains(&stack.as_str())
                || file.contains('\\')
                || file.starts_with('/')
                || file.split('/').any(|p| p.is_empty() || p == ".." || p == ".")
            {
                return Err("invalid baseline stack or repository-relative file".into());
            }
            let total = entry["count"].as_u64().filter(|n| *n > 0).ok_or("invalid baseline count")?;
            let high_modern = entry["high_modern"].as_u64().filter(|n| *n <= total).ok_or("invalid baseline high_modern count")?;
            if counts.insert((stack, rule, file), Count { total, high_modern }).is_some() {
                return Err("duplicate baseline stack/rule/file".into());
            }
        }
        // Bound the sum so even hand-authored inventories cannot overflow later.
        counts.values().try_fold(0_u64, |sum, n| sum.checked_add(n.total)).ok_or("baseline total is too large")?;
        Ok(Inventory { commit, counts })
    };
    parse().map_err(|e| format!("{}: {e}", path.display()))
}

/// Git's rename detection carries counts across a move, including moves with edits.
/// A missing baseline commit is an error: silently losing rename information can
/// turn old debt into regressions (CI clones need enough history).
pub fn renames(change: &Change, old: &Inventory) -> Result<Vec<(String, String)>, String> {
    let (g, target) = match &change.source {
        Source::Rev(g, rev) => (g, Some(rev.as_str())),
        Source::Index(g) => (g, Some("")),
        Source::WorkTree(g) => (g, None),
        Source::Dir => return Err("baseline needs a git repository".into()),
    };
    g.resolve(&old.commit)?;
    let mut moves = g.diff(&old.commit, target, None)?.renames;
    // A staged/committed move followed by unstaged edits can fall below git's
    // similarity threshold. Keep the known move when its destination survives.
    if matches!(change.source, Source::WorkTree(_) | Source::Index(_)) {
        for to in [Some(""), Some("HEAD")] {
            for (from, to) in g.diff(&old.commit, to, None)?.renames {
                if !moves.iter().any(|(f, _)| f == &from) && !change.files.contains_key(&from) && change.files.contains_key(&to) {
                    moves.push((from, to));
                }
            }
        }
    }
    Ok(moves)
}

pub struct Comparison {
    pub json: Value,
}

impl Comparison {
    pub fn fails(&self, gate: bool) -> bool {
        self.json["regressions"].as_array().is_some_and(|r| r.iter().any(|r| !gate || r["gate"] == true))
    }

    pub fn summary(&self) -> String {
        let before = self.json["total_before"].as_u64().unwrap_or(0);
        let now = self.json["total_now"].as_u64().unwrap_or(0);
        let delta = if now < before { format!("−{}", before - now) } else { format!("+{}", now - before) };
        let mut out = format!("debt: {before} → {now} ({delta})\n");
        for kind in ["regressions", "improved"] {
            for row in self.json[kind].as_array().into_iter().flatten() {
                let _ = writeln!(
                    out,
                    "  {kind}: {} {} {}: {} → {}{}",
                    row["stack"].as_str().unwrap_or_default(),
                    row["rule"].as_str().unwrap_or_default(),
                    row["file"].as_str().unwrap_or_default(),
                    row["before"],
                    row["now"],
                    if row["gate"] == true {
                        " (gate)"
                    } else if kind == "regressions" {
                        " (warning)"
                    } else {
                        ""
                    }
                );
            }
        }
        out
    }
}

pub fn compare(path: &Path, old: &Inventory, findings: &[Finding], renames: &[(String, String)], reports: &[StackReport], excluded: &NoStack) -> Comparison {
    let now = counts(findings);
    let mut before = Counts::new();
    for ((stack, rule, file), n) in &old.counts {
        let file = renames.iter().find(|(from, _)| from == file).map_or(file, |(_, to)| to);
        let count = before.entry((stack.clone(), rule.clone(), file.clone())).or_default();
        count.total += n.total;
        count.high_modern += n.high_modern;
    }
    let mut regressions = Vec::new();
    let mut improved = Vec::new();
    let keys: std::collections::BTreeSet<_> = before.keys().chain(now.keys()).collect();
    for key @ (stack, rule, file) in keys {
        // Observed regressions still count on a partial scan; absence of findings
        // there cannot establish an improvement.
        let incomplete = excluded.contains_key(stack)
            || reports.iter().any(|r| r.stack == stack && (r.status != Status::Ok || r.unscanned.contains_key(file) || r.partial.contains(file)));
        let a = before.get(key).copied().unwrap_or_default();
        let b = now.get(key).copied().unwrap_or_default();
        let row = json!({"stack": stack, "rule": rule, "file": file, "before": a.total, "now": b.total, "delta": b.total.abs_diff(a.total), "gate": b.total > a.total && b.high_modern > a.high_modern});
        if b.total > a.total {
            regressions.push(row);
        } else if b.total < a.total && !incomplete {
            improved.push(row);
        }
    }
    Comparison {
        json: json!({"file": path, "total_before": old.counts.values().map(|n| n.total).sum::<u64>(), "total_now": now.values().map(|n| n.total).sum::<u64>(), "regressions": regressions, "improved": improved}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Confidence, Kind};

    fn finding(kind: Kind, confidence: Confidence) -> Finding {
        Finding {
            stack: "python",
            rule: "R".into(),
            file: "app.py".into(),
            line: 1,
            column: 1,
            message: String::new(),
            kind,
            confidence,
            source: "test",
            upgrade: None,
        }
    }

    #[test]
    fn only_increased_high_modern_counts_in_a_regressing_pair_stop_the_gate() {
        let high = finding(Kind::Modern, Confidence::High);
        let low = finding(Kind::Modern, Confidence::Low);
        let newer = finding(Kind::NeedsNewer, Confidence::High);
        let compatibility = finding(Kind::Baseline, Confidence::High);
        let old = Inventory { commit: String::new(), counts: counts(std::slice::from_ref(&high)) };
        let compare = |f: &[Finding]| super::compare(Path::new("debt.json"), &old, f, &[], &[], &NoStack::new());
        for warning in [low, newer, compatibility] {
            let c = compare(&[high.clone(), warning]);
            assert!(c.fails(false), "without --gate any regression counts");
            assert!(!c.fails(true), "only warning debt grew");
        }
        assert!(!compare(std::slice::from_ref(&high)).fails(false));
        assert!(compare(&[high.clone(), high]).fails(true));
        assert!(!compare(&[]).fails(true));
    }

    #[test]
    fn counts_and_order_ignore_finding_order_and_line_numbers() {
        let a = finding(Kind::Modern, Confidence::High);
        let mut b = a.clone();
        b.file = "z.py".into();
        let expected = entries(&counts(&[a.clone(), b.clone()]));
        b.line = 100;
        assert_eq!(entries(&counts(&[b, a])), expected);
        assert!(expected.iter().all(|r| r.get("line").is_none()));
    }

    #[test]
    fn partial_scans_keep_observed_regressions_but_cannot_claim_improvements() {
        let high = finding(Kind::Modern, Confidence::High);
        let old = Inventory { commit: String::new(), counts: counts(std::slice::from_ref(&high)) };
        let mut failed = StackReport::new("python", vec!["app.py".into()]);
        failed.fail("fixture failure");
        let mut partial = StackReport::new("python", vec!["app.py".into()]);
        partial.partial.insert("app.py".into());
        for reports in [[failed], [partial]] {
            let compare = |f: &[Finding]| super::compare(Path::new("debt.json"), &old, f, &[], &reports, &NoStack::new());
            let c = compare(&[high.clone(), high.clone()]);
            assert!(c.fails(true));
            let c = compare(&[]);
            assert_eq!(c.json["improved"], json!([]));
            assert!(!c.fails(true));
            let change = Change::new(std::env::temp_dir(), Source::Dir, BTreeMap::new(), json!({}));
            assert!(snapshot(&change, &[], &reports, &NoStack::new()).unwrap_err().contains("incomplete scan"));
        }
    }
}
