//! Checked, tool-owned fixes. Only active gate findings enter this pipeline.
//! Edits are atomic: an import or a second span outside the changed lines
//! excludes the whole file. Rechecking always uses the original source's pins.

use crate::change::Lines;
use crate::copy::TempRoot;
use crate::proc::Cmd;
use crate::report::{Finding, StackReport, Status};
use crate::stacks::Ctx;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edit {
    pub file: String,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

impl Edit {
    pub fn json(file: &str, v: &Value) -> Option<Edit> {
        Some(Edit {
            file: file.into(),
            start: usize::try_from(v.get("start")?.as_u64()?).ok()?,
            end: usize::try_from(v.get("end")?.as_u64()?).ok()?,
            text: v.get("text")?.as_str()?.into(),
        })
    }

    /// Trim unchanged edges on character boundaries; a compiler may suggest
    /// replacing a whole expression while changing just one token.
    fn trimmed(&self, old: &str) -> Option<Edit> {
        let part = old.get(self.start..self.end)?;
        let head = part.chars().zip(self.text.chars()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum::<usize>();
        let tail = part[head..].chars().rev().zip(self.text[head..].chars().rev()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum::<usize>();
        Some(Edit { start: self.start + head, end: self.end - tail, text: self.text[head..self.text.len() - tail].into(), ..self.clone() })
    }
}

#[derive(Debug, Clone)]
pub struct Fix {
    pub finding: Finding,
    pub edits: Vec<Edit>,
}

impl Fix {
    pub fn driver(finding: &Finding, value: &Value) -> Option<Fix> {
        let edits: Option<Vec<_>> = value.get("edits")?.as_array()?.iter().map(|e| Edit::json(&finding.file, e)).collect();
        Some(Fix { finding: finding.clone(), edits: edits? })
    }
}

#[derive(Default)]
pub struct Patch {
    pub diff: String,
    pub files: usize,
    pub hunks: usize,
    pub skipped: BTreeSet<(String, String)>,
}

impl Patch {
    pub fn summary(&self, file: &Path) -> Value {
        json!({
            "file": file.to_string_lossy(), "files": self.files, "hunks": self.hunks,
            "skipped": self.skipped.iter().map(|(file, reason)| json!({"file": file, "reason": reason})).collect::<Vec<_>>(),
        })
    }

    pub fn warnings(&self) -> Vec<String> {
        self.skipped.iter().map(|(f, why)| format!("patch: {f}: {why}")).collect()
    }

    pub fn skip(&mut self, file: &str, reason: impl Into<String>) {
        self.skipped.insert((file.into(), reason.into()));
    }
}

fn key(f: &Finding) -> (&str, &str, &str, u32, u32) {
    (&f.file, f.source, &f.rule, f.line, f.column)
}

/// Byte offset of a ruff position (Unicode scalar columns, CR/LF lines).
pub fn ruff_offset(text: &str, row: u64, column: u64) -> Option<usize> {
    let mut line = 1;
    let mut col = 1;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if line == row && col == column {
            return Some(i);
        }
        if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek().is_some_and(|(_, c)| *c == '\n') {
                chars.next();
            }
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line == row && col == column).then_some(text.len())
}

fn line_at(text: &str, byte: usize) -> u32 {
    u32::try_from(text.as_bytes()[..byte].split(|b| *b == b'\n').count()).unwrap_or(u32::MAX)
}

fn allowed(edit: &Edit, text: &str, lines: &Lines) -> bool {
    if edit.start > edit.end || edit.end > text.len() {
        return false;
    }
    let start = line_at(text, edit.start);
    let end = line_at(text, edit.end.saturating_sub(usize::from(edit.end > edit.start)));
    (start..=end).all(|line| lines.contains(line))
}

fn apply(text: &str, edits: &[Edit]) -> String {
    let mut out = text.to_string();
    for e in edits.iter().rev() {
        out.replace_range(e.start..e.end, &e.text);
    }
    out
}

/// Prepare the combined patch, recheck until every remaining file passes,
/// and ask git to check the exact final bytes against the scanned originals.
#[expect(clippy::too_many_lines, reason = "one pipeline: select, edit, recheck, diff, apply check")]
pub fn generate(ctx: &Ctx, findings: &[Finding], before: &[Finding], reports: &[StackReport]) -> Result<Patch, String> {
    let mut patch = Patch::default();
    let active: Vec<_> = findings.iter().filter(|f| f.stops_gate()).collect();
    if active.is_empty() {
        return Ok(patch);
    }
    let mut candidates: Vec<_> = reports.iter().flat_map(|r| r.fixes.iter().cloned()).collect();
    for fix in &mut candidates {
        crate::to_git_lines(ctx.change, std::slice::from_mut(&mut fix.finding))?;
    }
    candidates.extend(crate::stacks::csharp::patch_fixes(ctx, &active, before, &mut patch)?);
    let mut selected: BTreeMap<String, Vec<Fix>> = BTreeMap::new();
    for f in active {
        if let Some(r) = reports.iter().find(|r| r.stack == f.stack && (r.status != Status::Ok || r.unscanned.contains_key(&f.file))) {
            let why = r.unscanned.get(&f.file).cloned().unwrap_or_else(|| r.messages.join(" "));
            patch.skip(&f.file, format!("the original scan was incomplete; no verified fix: {why}"));
            continue;
        }
        if let Some(fix) = candidates.iter().find(|fix| key(&fix.finding) == key(f) && !fix.edits.is_empty()) {
            selected.entry(f.file.clone()).or_default().push(fix.clone());
        } else {
            patch.skip(&f.file, format!("{}: no safe native edit available (suggestions without an autofix are skipped)", f.rule));
        }
    }
    let paths: Vec<_> = selected.keys().cloned().collect();
    let originals = ctx.change.read(&paths)?;
    let mut edits_by_file = BTreeMap::new();
    let mut patched = HashMap::new();
    for (file, fixes) in &selected {
        if matches!(&ctx.change.source, crate::change::Source::WorkTree(_) | crate::change::Source::Dir)
            && ctx
                .change
                .root
                .join(file)
                .ancestors()
                .take_while(|p| *p != ctx.change.root)
                .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
        {
            patch.skip(file, "source path crosses a symlink; a text patch would not apply to that path");
            continue;
        }
        let Some(text) = originals.get(file).and_then(|b| std::str::from_utf8(b).ok()).filter(|t| !t.contains('\0')) else {
            patch.skip(file, "patches require readable UTF-8 text");
            continue;
        };
        let raw: Vec<_> = fixes.iter().flat_map(|f| &f.edits).collect();
        let edits: Option<Vec<_>> = raw.iter().map(|e| e.trimmed(text)).collect();
        let Some(mut edits) = edits.filter(|_| raw.iter().all(|e| e.file == *file)) else {
            patch.skip(file, "invalid or cross-file native edit; the whole file was excluded");
            continue;
        };
        edits.retain(|e| e.start != e.end || !e.text.is_empty());
        edits.sort();
        edits.dedup();
        let lines = &ctx.change.files[file];
        if edits.iter().any(|e| !allowed(e, text, lines)) {
            patch.skip(file, "a native fix touches unchanged lines; cannot trim an atomic fix, so the whole file was excluded");
            continue;
        }
        if edits.windows(2).any(|w| w[0].end > w[1].start || w[0].start == w[1].start) {
            patch.skip(file, "overlapping native fixes; the whole file was excluded");
            continue;
        }
        if edits.is_empty() {
            patch.skip(file, "the native fix made no change");
            continue;
        }
        patched.insert(file.clone(), apply(text, &edits).into_bytes());
        edits_by_file.insert(file.clone(), edits);
    }
    let mut csharp_source = None;
    while !patched.is_empty() {
        let change = ctx.change.patched(patched.clone());
        let temp = TempRoot::create()?;
        let check = Ctx { change: &change, temp: &temp, patch: false, ..clone_ctx(ctx) };
        let mut rejected = BTreeMap::new();
        let stacks: BTreeSet<_> = selected.values().flatten().filter(|f| patched.contains_key(&f.finding.file)).map(|f| f.finding.stack).collect();
        for stack in stacks {
            let files: Vec<_> = patched.keys().filter(|f| crate::stacks::stacks_of(f).contains(&stack)).cloned().collect();
            let mut report = crate::run_stack(&check, stack, &files);
            crate::to_git_lines(&change, &mut report.findings)?;
            crate::report::tidy(&mut report.findings);
            for file in &files {
                let applied_fixes: Vec<_> = selected[file].iter().filter(|f| f.finding.stack == stack).collect();
                if report.status != Status::Ok || report.unscanned.contains_key(file) {
                    let why = report.unscanned.get(file).cloned().unwrap_or_else(|| report.messages.join(" "));
                    rejected.insert(file.clone(), format!("patched copy could not be fully rechecked: {why}"));
                    continue;
                }
                let old = std::str::from_utf8(&originals[file]).map_err(|e| e.to_string())?;
                let new = std::str::from_utf8(&patched[file]).map_err(|e| e.to_string())?;
                for fix in &applied_fixes {
                    let f = &fix.finding;
                    let same_rule = |other: &&Finding| other.file == *file && other.rule == f.rule && other.source == f.source;
                    let count_before = before.iter().filter(same_rule).count();
                    let count_after = report.findings.iter().filter(same_rule).count();
                    let applied = applied_fixes.iter().filter(|other| other.finding.rule == f.rule && other.finding.source == f.source).count();
                    let line = moved_line(old, new, &edits_by_file[file], f.line);
                    if count_after > count_before.saturating_sub(applied)
                        || report.findings.iter().any(|other| other.file == *file && other.rule == f.rule && other.source == f.source && other.line == line)
                    {
                        rejected.insert(
                            file.clone(),
                            format!("{} still appears at the fixed location or did not decrease after rechecking; the whole file was excluded", f.rule),
                        );
                    }
                }
            }
            // The copy still holds a file rejected above, whose errors would fall
            // on the others: the next round compiles without it.
            if stack == "csharp" && !files.iter().any(|f| rejected.contains_key(f)) {
                match crate::stacks::csharp::broken(ctx, &check, &files, &mut csharp_source) {
                    Ok(broken) => rejected.extend(broken),
                    Err(e) => rejected.extend(files.into_iter().map(|f| (f, format!("the patched file could not be compiled to check it: {e}")))),
                }
            }
        }
        if rejected.is_empty() {
            break;
        }
        for (file, reason) in rejected {
            patched.remove(&file);
            patch.skip(&file, reason);
        }
    }
    let diff_root = ctx.temp.sub("patch-diff")?;
    for file in patched.keys().collect::<BTreeSet<_>>() {
        write_under(&diff_root.join("a"), file, &originals[file])?;
        write_under(&diff_root.join("b"), file, &patched[file])?;
        patch.diff.push_str(&diff(&diff_root, file, 3)?);
    }
    if !patch.diff.is_empty() {
        let out = git(&diff_root.join("a"))?.args(["apply", "--check", "--whitespace=nowarn", "-"]).stdin(patch.diff.as_bytes().to_vec()).run()?;
        if !out.ok() {
            return Err(format!("generated patch failed git apply --check: {}", out.tail(3)));
        }
    }
    patch.files = patched.len();
    patch.hunks = patch.diff.lines().filter(|l| l.starts_with("@@ ")).count();
    Ok(patch)
}

fn clone_ctx<'a>(ctx: &'a Ctx<'a>) -> Ctx<'a> {
    Ctx {
        change: ctx.change,
        temp: ctx.temp,
        home: ctx.home.clone(),
        tools: ctx.tools.clone(),
        timeout: ctx.timeout,
        classic_scripts: ctx.classic_scripts,
        type_info: ctx.type_info,
        patch: false,
        catalog_only: ctx.catalog_only,
    }
}

fn moved_line(old: &str, new: &str, edits: &[Edit], line: u32) -> u32 {
    let at = old.split_inclusive('\n').take(line.saturating_sub(1) as usize).map(str::len).sum::<usize>();
    let mut moved = at;
    for e in edits {
        if e.end <= at {
            moved = moved.saturating_add(e.text.len()).saturating_sub(e.end - e.start);
        } else if e.start <= at {
            moved = moved.saturating_sub(at - e.start);
            break;
        }
    }
    line_at(new, moved.min(new.len()))
}

fn git(cwd: &Path) -> Result<Cmd, String> {
    Ok(Cmd::new(crate::git_exe().ok_or("git not found: patch generation requires git")?)
        .args([
            "--no-optional-locks",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.quotepath=true",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
        ])
        .cwd(cwd)
        .env_remove("GIT_DIFF_OPTS")
        .env_remove("GIT_EXTERNAL_DIFF"))
}

pub fn write_under(root: &Path, file: &str, bytes: &[u8]) -> Result<(), String> {
    let path = crate::change::safe_join(root, file).ok_or_else(|| format!("invalid patch path: {file}"))?;
    fs::create_dir_all(path.parent().ok_or("patch path has no parent")?).and_then(|()| fs::write(&path, bytes)).map_err(|e| format!("{}: {e}", path.display()))
}

fn diff(root: &Path, file: &str, context: u32) -> Result<String, String> {
    let out = git(root)?
        .args([
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--text",
            "--no-relative",
            "--src-prefix=",
            "--dst-prefix=",
            "--inter-hunk-context=0",
        ])
        .arg(format!("--unified={context}"))
        .arg("--")
        .arg(format!("a/{file}"))
        .arg(format!("b/{file}"))
        .run()?;
    if out.timed_out || !matches!(out.code, Some(0 | 1)) {
        return Err(format!("patch diff failed: {}", out.tail(3)));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

/// `text` with the line ends of `original`: dotnet format writes new lines with
/// the platform's. A file that mixes both keeps what the formatter wrote.
fn with_line_ends_of(original: &str, text: &str) -> String {
    let crlf = original.matches("\r\n").count();
    if crlf == 0 {
        text.replace("\r\n", "\n")
    } else if crlf == original.matches('\n').count() {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

/// The replacements of whole lines that turn `old` into `new`.
fn line_edits(ctx: &Ctx, file: &str, old: &str, new: &str) -> Result<Vec<Edit>, String> {
    let root = ctx.temp.sub("format-diff")?;
    write_under(&root.join("a"), file, old.as_bytes())?;
    write_under(&root.join("b"), file, new.as_bytes())?;
    let text = diff(&root, file, 0)?;
    let offset = |lines: u32| old.split_inclusive('\n').take(lines as usize).map(str::len).sum::<usize>();
    let mut edits = Vec::new();
    // A hunk's text ends with its last line's end, which the next header's search must leave there.
    let starts: Vec<usize> = text.match_indices("\n@@ ").map(|(at, _)| at + 1).collect();
    for (i, start) in starts.iter().enumerate() {
        let hunk = &text[start + "@@ ".len()..starts.get(i + 1).copied().unwrap_or(text.len())];
        let Some((header, body)) = hunk.split_once('\n') else { continue };
        let span = header.split_whitespace().next().unwrap_or("").trim_start_matches('-');
        let mut parts = span.split(',');
        let first: u32 = parts.next().and_then(|s| s.parse().ok()).ok_or("invalid format diff hunk")?;
        let count: u32 = parts.next().map_or(Some(1), |s| s.parse().ok()).ok_or("invalid format diff count")?;
        // Without old lines, the hunk stands after line `first`.
        let before = if count == 0 { first } else { first.saturating_sub(1) };
        let mut replacement = String::new();
        for line in body.split_inclusive('\n') {
            if let Some(added) = line.strip_prefix('+') {
                replacement.push_str(added);
            } else if line.starts_with("\\ No newline") && replacement.ends_with('\n') {
                replacement.pop();
            }
        }
        edits.push(Edit { file: file.into(), start: offset(before), end: offset(before + count), text: replacement });
    }
    Ok(edits)
}

/// Ends the lines [`Rewrite::new`] adds, and tells them from the file's own.
const KEEP: &str = "// modern-tara keeps the next line's finding";

fn without_marks(text: &str) -> String {
    text.split_inclusive('\n').filter(|l| !l.contains(KEEP)).collect()
}

/// One C# file `dotnet format` rewrites in place, rule after rule. It fixes
/// every finding of a rule in a file and writes the whole file, so nothing in
/// its diff tells which change belongs to which finding, and a fix may change
/// places far from its finding (a closing bracket, a new member). A rule's
/// changes are therefore taken all together or not at all, and the findings
/// that are to stay are suppressed while it runs.
pub struct Rewrite<'a> {
    pub file: String,
    original: String,
    lines: &'a Lines,
    /// The findings that stay, waived or on unchanged lines: rule and line.
    kept: BTreeSet<(String, u32)>,
    /// The text so far, with the suppressions.
    pub text: String,
    edits: Vec<Edit>,
    fixed: Vec<Finding>,
}

impl<'a> Rewrite<'a> {
    pub fn new(ctx: &'a Ctx, file: &str, bytes: &[u8], before: &[Finding], active: &[&Finding]) -> Option<Rewrite<'a>> {
        let original = std::str::from_utf8(bytes).ok()?.to_string();
        let ours = |f: &Finding| f.file == file && f.source == "tool";
        let fixing: BTreeSet<_> = active.iter().filter(|f| ours(f)).map(|f| (f.rule.clone(), f.line)).collect();
        let kept: BTreeSet<_> = before.iter().filter(|f| ours(f)).map(|f| (f.rule.clone(), f.line)).filter(|k| !fixing.contains(k)).collect();
        let end = if original.contains("\r\n") { "\r\n" } else { "\n" };
        let (bom, body) = original.split_at(if original.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 });
        let mut text = bom.to_string();
        for (line, number) in body.split_inclusive('\n').zip(1u32..) {
            let rules = kept.iter().filter(|(_, l)| *l == number).map(|(rule, _)| rule.as_str()).collect::<Vec<_>>().join(", ");
            if rules.is_empty() || !line.ends_with('\n') {
                text.push_str(line);
            } else {
                let _ = write!(text, "#pragma warning disable {rules} {KEEP}{end}{line}#pragma warning restore {rules} {KEEP}{end}");
            }
        }
        Some(Rewrite { file: file.into(), lines: ctx.change.files.get(file)?, original, kept, text, edits: Vec::new(), fixed: Vec::new() })
    }

    /// Takes what the formatter made of [`Rewrite::text`] for one rule; the
    /// error says why its changes are left out.
    pub fn take(&mut self, ctx: &Ctx, findings: &[&Finding], bytes: &[u8]) -> Result<(), String> {
        let Some(first) = findings.first() else { return Ok(()) };
        let text = with_line_ends_of(&self.original, std::str::from_utf8(bytes).map_err(|e| e.to_string())?);
        let (old, new) = (without_marks(&self.text), without_marks(&text));
        if old == new {
            return Ok(());
        }
        let edits = line_edits(ctx, &self.file, &self.original, &new)?;
        if !edits.iter().filter_map(|e| e.trimmed(&self.original)).all(|e| allowed(&e, &self.original, self.lines)) {
            return Err("its fix also changes lines outside the change, and part of a fix may not compile".into());
        }
        let step: Vec<_> = line_edits(ctx, &self.file, &old, &new)?.iter().filter_map(|e| e.trimmed(&old)).collect();
        let changed = |line: u32| {
            let line = moved_line(&self.original, &old, &self.edits, line);
            step.iter().any(|e| (line_at(&old, e.start)..=line_at(&old, e.end.saturating_sub(usize::from(e.end > e.start)))).contains(&line))
        };
        if self.kept.iter().any(|(rule, line)| *rule == first.rule && changed(*line)) {
            return Err("its fix also changes a line whose finding is not to be fixed".into());
        }
        let fixed: Vec<_> = findings.iter().filter(|f| changed(f.line)).map(|f| (*f).clone()).collect();
        if fixed.is_empty() {
            return Err("its fix changes no line that has the finding".into());
        }
        self.fixed.extend(fixed);
        self.text = text;
        self.edits = edits;
        Ok(())
    }

    pub fn fixes(self) -> impl Iterator<Item = Fix> {
        self.fixed.into_iter().map(move |finding| Fix { finding, edits: self.edits.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::{Change, Source};
    use crate::report::{Confidence, Kind};

    fn finding(line: u32) -> Finding {
        Finding {
            stack: "python",
            file: "app.py".into(),
            line,
            column: 1,
            rule: "UP018".into(),
            message: String::new(),
            kind: Kind::Modern,
            confidence: Confidence::High,
            source: "tool",
            upgrade: None,
        }
    }

    fn context<'a>(change: &'a Change, temp: &'a TempRoot) -> Ctx<'a> {
        Ctx {
            change,
            temp,
            home: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            tools: crate::stacks::Tools::find(),
            timeout: None,
            classic_scripts: &[],
            type_info: true,
            patch: false,
            catalog_only: false,
        }
    }

    #[test]
    fn atomic_multispan_fix_cannot_touch_an_unchanged_line() {
        let temp = TempRoot::create().unwrap();
        let root = temp.sub("source").unwrap();
        let text = "a = str(\"a\")\nb = str(\"b\")\n";
        fs::write(root.join("app.py"), text).unwrap();
        let change = Change::new(root, Source::Dir, BTreeMap::from([("app.py".into(), Lines::Ranges(vec![(2, 2)]))]), json!({}));
        let f = finding(2);
        let mut report = StackReport::new("python", vec!["app.py".into()]);
        report
            .fixes
            .push(Fix { finding: f.clone(), edits: vec![Edit { file: f.file.clone(), start: 0, end: text.len(), text: "a = \"a\"\nb = \"b\"\n".into() }] });
        let patch = generate(&context(&change, &temp), std::slice::from_ref(&f), &[finding(1), f.clone()], &[report]).unwrap();
        assert_eq!(patch.files, 0);
        assert_eq!(patch.diff, "");
        assert!(patch.skipped.iter().any(|(_, why)| why.contains("unchanged lines")));
    }

    #[test]
    fn a_native_edit_that_leaves_the_same_rule_is_rejected() {
        let temp = TempRoot::create().unwrap();
        let root = temp.sub("source").unwrap();
        let text = "a = str(\"a\")\n";
        fs::write(root.join("app.py"), text).unwrap();
        let change = Change::new(root, Source::Dir, BTreeMap::from([("app.py".into(), Lines::All)]), json!({}));
        let ctx = context(&change, &temp);
        assert!(ctx.tools.ruff.is_some() && ctx.tools.ast_grep.is_some(), "native recheck tools required");
        let f = finding(1);
        let mut report = StackReport::new("python", vec!["app.py".into()]);
        report.fixes.push(Fix { finding: f.clone(), edits: vec![Edit { file: f.file.clone(), start: 0, end: text.len(), text: "a = str(\"b\")\n".into() }] });
        let patch = generate(&ctx, std::slice::from_ref(&f), std::slice::from_ref(&f), &[report]).unwrap();
        assert_eq!(patch.files, 0);
        assert_eq!(patch.diff, "");
        assert!(patch.skipped.iter().any(|(_, why)| why.contains("still appears")), "{:?}", patch.skipped);
    }

    /// Runs one rule's rewrite of `text` into `made`, with the findings on the `fix` lines active.
    fn rewritten(text: &str, lines: Lines, found: &[u32], fix: &[u32], made: impl Fn(&str) -> String) -> (String, Result<String, String>) {
        let temp = TempRoot::create().unwrap();
        let root = temp.sub("source").unwrap();
        let change = Change::new(root, Source::Dir, BTreeMap::from([("app.py".into(), lines)]), json!({}));
        let ctx = context(&change, &temp);
        let before: Vec<_> = found.iter().map(|l| finding(*l)).collect();
        let active: Vec<_> = before.iter().filter(|f| fix.contains(&f.line)).collect();
        let mut rewrite = Rewrite::new(&ctx, "app.py", text.as_bytes(), &before, &active).unwrap();
        let marked = rewrite.text.clone();
        let made = made(&marked);
        let taken = rewrite.take(&ctx, &active, made.as_bytes());
        (marked, taken.map(|()| rewrite.fixes().next().map_or(text.into(), |fix| apply(text, &fix.edits))))
    }

    #[test]
    fn a_formatter_fix_is_taken_whole_or_not_at_all() {
        let text = "old first\ngap\ngap\ngap\nold changed {\ngap\n}\n";
        let whole = |t: &str| t.replace("old changed {", "new changed [").replace("\n}\n", "\n]\nadded\n");
        let new = "old first\ngap\ngap\ngap\nnew changed [\ngap\n]\nadded\n";
        let (marked, taken) = rewritten(text, Lines::All, &[1, 5], &[5], whole);
        assert_eq!(taken.as_deref(), Ok(new));
        let rest = "gap\ngap\ngap\nold changed {\ngap\n}\n";
        assert_eq!(marked, format!("#pragma warning disable UP018 {KEEP}\nold first\n#pragma warning restore UP018 {KEEP}\n{rest}"));
        // The closing bracket's line is not part of the change: no half of the fix.
        let (_, taken) = rewritten(text, Lines::Ranges(vec![(5, 5)]), &[1, 5], &[5], whole);
        assert!(taken.unwrap_err().contains("outside the change"));
        // A suppression that did not hold.
        let (_, taken) = rewritten(text, Lines::All, &[1, 5], &[5], |t| whole(t).replace("old first", "new first"));
        assert!(taken.unwrap_err().contains("not to be fixed"));
        let (_, taken) = rewritten(text, Lines::All, &[5], &[5], |t| t.replacen("gap", "new gap", 1));
        assert!(taken.unwrap_err().contains("no line that has the finding"));
        let (_, taken) = rewritten(text, Lines::All, &[5], &[5], str::to_string);
        assert_eq!(taken.as_deref(), Ok(text));
    }

    #[test]
    fn every_formatter_hunk_keeps_its_line_ends_and_those_of_the_file() {
        // The formatter ends the lines it writes the platform's way, whatever the file does.
        for (end, written) in [("\n", "\r\n"), ("\r\n", "\n"), ("\n", "\n")] {
            for (bom, last) in [("", end), ("\u{feff}", "")] {
                let lines = |l: &[&str]| format!("{bom}{}{last}", l.join(end));
                let made =
                    |t: &str| t.replace(&format!("old 1{end}"), &format!("new 1{written}new 2{written}")).replace("old 4", "new 4").replace("old 6", "new 6");
                let (_, taken) = rewritten(&lines(&["old 1", "gap", "old 3", "old 4", "gap", "old 6"]), Lines::All, &[1, 3, 4, 6], &[1, 4, 6], made);
                assert_eq!(taken, Ok(lines(&["new 1", "new 2", "gap", "old 3", "new 4", "gap", "new 6"])));
            }
        }
    }

    #[test]
    fn offsets_and_ranges_keep_unicode_crlf_and_insertion_boundaries() {
        let text = "ç\r\na = \"ü\"\r\nb = 1\r\n";
        assert_eq!(ruff_offset(text, 2, 1), Some(4));
        let at = text.find('ü').unwrap();
        let edit = Edit { file: "app.py".into(), start: at, end: at + 'ü'.len_utf8(), text: "x".into() };
        assert!(allowed(&edit, text, &Lines::Ranges(vec![(2, 2)])));
        assert!(!allowed(&edit, text, &Lines::Ranges(vec![(1, 1)])));
        let insert = Edit { start: text.find("b =").unwrap(), end: text.find("b =").unwrap(), ..edit };
        assert!(!allowed(&insert, text, &Lines::Ranges(vec![(2, 2)])));
        let old = "ç = 1\n";
        let whole = Edit { file: "app.py".into(), start: 0, end: old.len(), text: "ç = 2\n".into() };
        let trimmed = whole.trimmed(old).unwrap();
        assert_eq!(&old[trimmed.start..trimmed.end], "1");
    }
}
