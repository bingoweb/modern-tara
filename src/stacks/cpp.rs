//! C and C++: clang-tidy modernizers, on a copy, with exported native fixes.
//! Fixed allowlists keep a new LLVM from silently adding style checks.

use super::Ctx;
use crate::change::{self, Change};
use crate::patch::{Edit, Fix};
use crate::pins;
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// (check, first ISO standard year). Only these modernize-* checks run.
/// Allocation, iteration, signatures and library migrations stay low even
/// with fixes: user types, overloads, allocators and runtime behaviour matter.
const CPP_CHECKS: &[(&str, u16)] = &[
    ("modernize-avoid-bind", 2011),
    ("modernize-concat-nested-namespaces", 2017),
    ("modernize-deprecated-headers", 1998),
    ("modernize-loop-convert", 2011),
    ("modernize-make-shared", 2011),
    ("modernize-make-unique", 2014),
    ("modernize-pass-by-value", 2011),
    ("modernize-raw-string-literal", 2011),
    ("modernize-replace-auto-ptr", 2011),
    ("modernize-replace-random-shuffle", 2011),
    ("modernize-return-braced-init-list", 2011),
    ("modernize-shrink-to-fit", 2011),
    ("modernize-unary-static-assert", 2017),
    ("modernize-use-emplace", 2011),
    ("modernize-use-equals-default", 2011),
    ("modernize-use-equals-delete", 2011),
    ("modernize-use-noexcept", 2011),
    ("modernize-use-nullptr", 2011),
    ("modernize-use-override", 2011),
    ("modernize-use-ranges", 2020),
    ("modernize-use-starts-ends-with", 2020),
    ("modernize-use-std-print", 2023),
    ("modernize-use-transparent-functors", 2014),
    ("modernize-use-uncaught-exceptions", 2017),
    ("modernize-use-using", 2011),
];

/// LLVM 23's use-nullptr also supports C23; no C++ migration runs as C.
const C_CHECKS: &[(&str, u16)] = &[("modernize-use-nullptr", 2023)];

/// Compiler-checked pointer constants and overrides only. A fix must still
/// exist in export-fixes, fit the copied files, and have compilation context.
const SAFE: &[&str] = &["modernize-use-nullptr", "modernize-use-override"];

/// Explicitly excluded noisy/style checks, with their reason. Everything
/// outside `CPP_CHECKS`/`C_CHECKS` is disabled too; no wildcard is enabled.
const EXCLUDED: &[(&str, &str)] = &[
    ("modernize-use-trailing-return-type", "return spelling is a style choice"),
    ("modernize-use-auto", "type spelling is a style choice"),
    ("modernize-use-nodiscard", "API policy belongs to the project"),
    ("modernize-use-bool-literals", "literal spelling is noisy"),
    ("modernize-avoid-c-arrays", "array layout and public APIs need design"),
    ("modernize-use-default-member-init", "initialization policy is project-specific"),
    ("modernize-redundant-void-arg", "parameter spelling is a style choice"),
    ("modernize-use-designated-initializers", "aggregate spelling is a style choice"),
];

#[derive(Debug, Clone)]
struct Compilation {
    source: String,
    directory: String,
    arguments: Vec<String>,
}

#[derive(Debug)]
struct Pin {
    cpp: bool,
    year: u16,
    key: String,
    spec: String,
    source: String,
    found: bool,
}

impl Pin {
    fn flag(&self, year: u16) -> String {
        let prefix = match (self.cpp, self.spec.starts_with("gnu")) {
            (true, true) => "gnu++",
            (true, false) => "c++",
            (false, true) => "gnu",
            (false, false) => "c",
        };
        let number = if year == 2003 { "03".into() } else { (year % 100).to_string() };
        format!("{prefix}{number}")
    }

    fn upgrade(&self, year: u16) -> Upgrade {
        let number = if year == 2003 { "03".into() } else { (year % 100).to_string() };
        let to = match self.key.as_str() {
            "CMAKE_CXX_STANDARD" | "CMAKE_C_STANDARD" => number,
            "target_compile_features cxx_std_" => format!("cxx_std_{number}"),
            "target_compile_features c_std_" => format!("c_std_{number}"),
            _ => self.flag(year),
        };
        Upgrade {
            pin: self.key.clone(),
            from: self.spec.clone(),
            to,
            note: format!("{} requires {}; language support alone does not guarantee library availability", self.source, self.flag(year)),
        }
    }
}

/// clang-tidy prints a banner before the version; the generic first-line
/// probe would report "LLVM ..." without a version on official builds.
pub fn version(exe: Option<&Path>) -> String {
    let Some(exe) = exe else { return "not found".into() };
    Cmd::new(exe)
        .arg("--version")
        .cwd(&std::env::temp_dir())
        .timeout(Duration::from_secs(30))
        .run()
        .ok()
        .filter(crate::proc::Output::ok)
        .and_then(|o| o.stdout_text().lines().find(|l| l.contains("version") && crate::toolset::version_in(l).is_some()).map(|l| l.trim().to_string()))
        .unwrap_or_else(|| "failed".into())
}

pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("cpp", files.to_vec());
    report.newest("c++", "c++23");
    report.newest("c", "c23");
    let compilations = match compilations(ctx.change) {
        Ok(c) => c,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    let mut jobs = Vec::new();
    let mut pins_json = serde_json::Map::new();
    for file in files {
        let entries = compilations.get(file).map_or(&[][..], Vec::as_slice);
        if entries.len() > 1 {
            report.note(format!("{file}: multiple compile commands; the oldest readable -std= is used and confidence is low"));
        }
        let command = entries.iter().min_by_key(|c| standard_arg(&c.arguments).and_then(|s| pins::c_standard(s, s.contains("++"))).unwrap_or(2017));
        match pin_for(ctx.change, file, command) {
            Ok(pin) => {
                pins_json.insert(
                    file.clone(),
                    json!({
                        "standard": pin.flag(pin.year), "pin": pin.key, "value": pin.spec,
                        "source": pin.source, "found": pin.found,
                        "compilation_database": command.map(|c| &c.source),
                    }),
                );
                if !pin.found {
                    report.note(format!("{file}: pin not found; assuming {}", pin.flag(pin.year)));
                }
                jobs.push((file, pin, command, entries.len() == 1));
            }
            Err(e) => report.unscanned(file, e),
        }
    }
    report.pin("files", Value::Object(pins_json));
    let Some(exe) = &ctx.tools.clang_tidy else {
        report.skip("clang-tidy not found on PATH; see docs/USAGE.md (C/C++).");
        return report;
    };
    report.tool = version(ctx.tools.clang_tidy.as_deref());
    let config = json!({"Checks": format!("-*,{}", CPP_CHECKS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(","))});
    let probe = Cmd::new(exe).args(["--list-checks"]).arg(format!("--config={config}")).cwd(&std::env::temp_dir()).timeout(ctx.timeout_or(30)).run();
    match probe {
        Ok(output) if output.ok() => {
            let available: BTreeSet<_> = output.stdout_text().lines().map(|l| l.trim().to_string()).collect();
            let missing: Vec<_> = CPP_CHECKS.iter().filter(|(n, _)| !available.contains(*n)).map(|(n, _)| *n).collect();
            if !missing.is_empty() {
                report.skip(format!("clang-tidy lacks required checks: {}; install the LLVM version in tools.toml", missing.join(", ")));
                return report;
            }
        }
        _ => {
            report.fail("clang-tidy could not list its enabled checks");
            return report;
        }
    }
    report.note(format!("Style checks excluded: {}", EXCLUDED.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")));
    if jobs.iter().any(|(_, _, command, _)| command.is_none()) {
        report.note("No matching compile command: run with -- -x <language> -std=<pin>; findings are low-confidence and cannot produce patches.");
    }
    let result = scan_jobs(ctx, exe, &jobs, &mut report);
    if let Err(e) = result {
        report.fail(e);
    }
    report
}

type Job<'a> = (&'a String, Pin, Option<&'a Compilation>, bool);

fn scan_jobs(ctx: &Ctx, exe: &Path, jobs: &[Job<'_>], report: &mut StackReport) -> Result<(), String> {
    let copy = ctx.temp.sub("cpp")?;
    let listing = ctx.change.listing()?;
    ctx.change.materialize(&copy, listing)?;
    // NOLINT is not a waiver; byte-preserving masking keeps export offsets
    // and the caller's original source positions identical.
    for file in listing.iter().filter(|f| super::stacks_of(f).contains(&"cpp")) {
        let path = copy.join(file);
        if let Ok(text) = fs::read_to_string(&path) {
            fs::write(&path, without_nolint(&text)).map_err(|e| format!("{file}: {e}"))?;
        }
    }
    let deadline = Instant::now().checked_add(ctx.timeout_or(300)).ok_or("cpp: timeout is too large")?;
    // Every file at its own standard first: the budget may cost the newer ones, not a file.
    let mut scanned = Vec::new();
    for (index, (file, pin, command, unique)) in jobs.iter().enumerate() {
        if !copy.join(file).is_file() {
            report.unscanned(*file, "could not copy the source");
            continue;
        }
        let work = copy.join(".modern-tara-cpp").join(index.to_string());
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        if let Some(command) = command {
            write_database(ctx.change, &copy, &work, file, command)?;
        }
        let rules = if pin.cpp { CPP_CHECKS } else { C_CHECKS };
        // LLVM decides language support per check and per match. A check such
        // as avoid-bind can offer a C++11 lambda as well as a C++14 one.
        let base: Vec<_> = rules.iter().map(|(n, _)| *n).collect();
        let mut seen = BTreeSet::new();
        if !base.is_empty() {
            report.ran(base.iter().copied());
            match tidy(exe, &copy, &work, file, pin, command.is_some(), pin.year, &base, deadline) {
                Ok(hits) => {
                    seen.extend(hits.iter().map(hit_key));
                    record(report, hits, pin, None, command.is_some() && *unique, ctx.patch);
                }
                Err(e) => {
                    report.unscanned(*file, e);
                    continue;
                }
            }
        }
        scanned.push((*file, pin, command.is_some(), *unique, work, rules, seen));
    }
    let mut late = Vec::new();
    for (file, pin, command, unique, work, rules, mut seen) in scanned {
        let years: BTreeSet<_> = rules.iter().filter(|(_, y)| *y > pin.year).map(|(_, y)| *y).collect();
        for year in years {
            if Instant::now() >= deadline {
                late.push(file.clone());
                break;
            }
            let checks: Vec<_> = rules.iter().map(|(n, _)| *n).collect();
            report.ran(checks.iter().copied());
            match tidy(exe, &copy, &work, file, pin, command, year, &checks, deadline) {
                Ok(hits) => {
                    let extra = hits.into_iter().filter(|hit| seen.insert(hit_key(hit))).collect();
                    record(report, extra, pin, Some(year), command && unique, false);
                }
                Err(_) if Instant::now() >= deadline => {
                    late.push(file.clone());
                    break;
                }
                Err(e) => report.warn(format!("cpp: {file}: needs-newer pass at {} failed: {e}", pin.flag(year))),
            }
        }
    }
    if !late.is_empty() {
        report.warn(format!(
            "cpp: the time budget (--timeout) ran out: {} file(s) were not checked, or not fully, for newer standards (needs-newer): {}",
            late.len(),
            super::go::short_list(&late)
        ));
        report.partial.extend(late);
    }
    Ok(())
}

/// Why clang-tidy failed: the compiler's first error, which it prints to
/// stdout (stderr only names the file), with the repository's path.
fn failure(copy: &Path, output: &crate::proc::Output) -> String {
    let stdout = output.stdout_text();
    let errors: Vec<_> = stdout.lines().filter(|l| l.contains(": error: ") || l.starts_with("error: ")).collect();
    let Some(first) = errors.iter().find(|l| !l.contains("too many errors")).or(errors.first()) else { return output.tail(5) };
    let root = copy.to_string_lossy();
    let first = first.trim();
    first
        .strip_prefix(root.as_ref())
        .or_else(|| first.strip_prefix(root.replace('\\', "/").as_str()))
        .map_or(first, |l| l.trim_start_matches(['/', '\\']))
        .to_string()
}

fn hit_key(hit: &Fix) -> (String, u32, u32, String) {
    let f = &hit.finding;
    (f.file.clone(), f.line, f.column, f.rule.clone())
}

fn record(report: &mut StackReport, hits: Vec<Fix>, pin: &Pin, raised: Option<u16>, context: bool, patch: bool) {
    for mut hit in hits {
        if !context {
            hit.finding.confidence = Confidence::Low;
        }
        if let Some(year) = raised {
            hit.finding.kind = Kind::NeedsNewer;
            hit.finding.upgrade = Some(pin.upgrade(year));
        }
        if patch && hit.finding.stops_gate() && !hit.edits.is_empty() {
            report.fixes.push(hit.clone());
        }
        report.findings.push(hit.finding);
    }
}

#[expect(clippy::too_many_arguments, reason = "one native clang-tidy invocation with explicit context")]
fn tidy(
    exe: &Path,
    copy: &Path,
    work: &Path,
    file: &str,
    pin: &Pin,
    database: bool,
    year: u16,
    checks: &[&str],
    deadline: Instant,
) -> Result<Vec<Fix>, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("clang-tidy timed out (shared stack budget)".into());
    }
    let yaml = work.join(format!("{year}.yaml"));
    let config = json!({"Checks": format!("-*,{}", checks.join(",")), "WarningsAsErrors": "", "HeaderFilterRegex": ".*",
        "CheckOptions": {"modernize-loop-convert.MinConfidence": "safe", "modernize-use-std-print.StrictMode": "true"}});
    let mut cmd = Cmd::new(exe)
        .arg(copy.join(file))
        .arg(format!("--config={config}"))
        .arg("--quiet")
        .arg(format!("--export-fixes={}", yaml.display()))
        .cwd(copy)
        .timeout(left);
    if database {
        cmd = cmd
            .arg("-p")
            .arg(work)
            .arg(format!("--extra-arg-before=-x{}", if pin.cpp { "c++" } else { "c" }))
            .arg(format!("--extra-arg=-std={}", pin.flag(year)));
    } else {
        cmd = cmd.args(["--", "-x", if pin.cpp { "c++" } else { "c" }]).arg(format!("-std={}", pin.flag(year)));
    }
    let output = cmd.run()?;
    if output.timed_out {
        return Err("clang-tidy timed out".into());
    }
    if !output.ok() {
        return Err(format!("clang-tidy could not analyse it: {}", failure(copy, &output)));
    }
    match fs::read_to_string(&yaml) {
        Ok(text) => exported_fixes(copy, &text, checks),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", yaml.display())),
    }
}

/// Native byte offsets: reject the entire atomic fix if any replacement is
/// external, unreadable, out of bounds, or a note offers alternative edits.
fn exported_fixes(copy: &Path, text: &str, checks: &[&str]) -> Result<Vec<Fix>, String> {
    let doc: Value = serde_yaml_ng::from_str(text).map_err(|e| format!("clang-tidy export-fixes: {e}"))?;
    let diagnostics = doc.get("Diagnostics").and_then(Value::as_array).ok_or("clang-tidy export-fixes lacks Diagnostics")?;
    let mut out = Vec::new();
    for diagnostic in diagnostics {
        let name = diagnostic.get("DiagnosticName").and_then(Value::as_str).ok_or("diagnostic lacks DiagnosticName")?;
        if !checks.contains(&name) {
            continue;
        }
        let message = diagnostic.get("DiagnosticMessage").ok_or("diagnostic lacks DiagnosticMessage")?;
        let Some(file) = message.get("FilePath").and_then(Value::as_str).and_then(|p| diagnostic_path(copy, diagnostic, p)) else { continue };
        let source = fs::read_to_string(copy.join(&file)).map_err(|e| format!("{file}: {e}"))?;
        let at = message.get("FileOffset").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or("diagnostic lacks FileOffset")?;
        let before = source.get(..at).ok_or("diagnostic FileOffset is outside UTF-8 source")?;
        let line = u32::try_from(before.bytes().filter(|b| *b == b'\n').count() + 1).map_err(|e| e.to_string())?;
        let column = u32::try_from(before.rsplit('\n').next().unwrap_or("").len() + 1).map_err(|e| e.to_string())?;
        let edits = message
            .get("Replacements")
            .and_then(Value::as_array)
            .and_then(|replacements| {
                replacements
                    .iter()
                    .map(|r| {
                        let file = r.get("FilePath")?.as_str().and_then(|p| diagnostic_path(copy, diagnostic, p))?;
                        let start = usize::try_from(r.get("Offset")?.as_u64()?).ok()?;
                        let end = start.checked_add(usize::try_from(r.get("Length")?.as_u64()?).ok()?)?;
                        let text = r.get("ReplacementText")?.as_str()?.to_string();
                        fs::read_to_string(copy.join(&file)).ok()?.get(start..end)?;
                        Some(Edit { file, start, end, text })
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        let alternatives = diagnostic
            .get("Notes")
            .and_then(Value::as_array)
            .is_some_and(|notes| notes.iter().any(|n| n.get("Replacements").and_then(Value::as_array).is_some_and(|r| !r.is_empty())));
        let high = SAFE.contains(&name) && !edits.is_empty() && !alternatives;
        out.push(Fix {
            finding: Finding {
                stack: "cpp",
                file,
                line,
                column,
                rule: name.into(),
                message: message.get("Message").and_then(Value::as_str).unwrap_or(name).into(),
                kind: Kind::Modern,
                confidence: if high { Confidence::High } else { Confidence::Low },
                source: "tool",
                upgrade: None,
            },
            edits,
        });
    }
    Ok(out)
}

fn standard_arg(args: &[String]) -> Option<&str> {
    args.iter().rev().find_map(|a| a.strip_prefix("-std="))
}

fn language(file: &str, command: Option<&Compilation>) -> bool {
    if let Some(command) = command {
        let mut explicit = None;
        for (i, arg) in command.arguments.iter().enumerate() {
            let lang = if arg == "-x" { command.arguments.get(i + 1).map(String::as_str) } else { arg.strip_prefix("-x").filter(|s| !s.is_empty()) };
            if let Some(lang) = lang.filter(|s| matches!(*s, "c" | "c-header" | "c++" | "c++-header")) {
                explicit = Some(lang.contains("++"));
            }
        }
        if let Some(cpp) = explicit {
            return cpp;
        }
        if let Some(standard) = standard_arg(&command.arguments) {
            return standard.contains("++");
        }
    }
    !matches!(change::extension(file).as_str(), "c" | "h")
}

fn pin_for(change: &Change, file: &str, command: Option<&Compilation>) -> Result<Pin, String> {
    let cpp = language(file, command);
    if let Some(command) = command
        && let Some(spec) = standard_arg(&command.arguments)
    {
        let year = pins::c_standard(spec, cpp).ok_or_else(|| format!("unsupported -std={spec}; no standard was guessed"))?;
        return Ok(Pin { cpp, year, key: "-std".into(), spec: spec.into(), source: command.source.clone(), found: true });
    }
    let dirs = change::ancestors(change::parent(file));
    // The complete CMake chain precedes Meson, as the pin precedence states.
    for name in ["CMakeLists.txt", "meson.build"] {
        for dir in &dirs {
            let path = change::join(dir, name);
            if let Some(text) = change.read_text(&path)
                && let Some((key, spec)) = if name == "CMakeLists.txt" { pins::cmake_standard(&text, cpp) } else { pins::meson_standard(&text, cpp) }
                && let Some(year) = pins::c_standard(&spec, cpp)
            {
                return Ok(Pin { cpp, year, key, spec, source: path, found: true });
            }
        }
    }
    Ok(Pin { cpp, year: 2017, key: "-std".into(), spec: "unknown".into(), source: "pin not found".into(), found: false })
}

/// Listed databases plus root/build conventional paths. `read_text` uses the
/// selected revision/index in snapshot scans, never a live build database.
fn compilations(change: &Change) -> Result<BTreeMap<String, Vec<Compilation>>, String> {
    let mut paths: BTreeSet<String> = change.listing()?.iter().filter(|p| change::file_name(p) == "compile_commands.json").cloned().collect();
    paths.extend(["compile_commands.json".into(), "build/compile_commands.json".into()]);
    let mut out: BTreeMap<String, Vec<Compilation>> = BTreeMap::new();
    for path in paths {
        let Some(text) = change.read_text(&path) else { continue };
        let entries: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
        for entry in entries {
            let directory = entry.get("directory").and_then(Value::as_str).ok_or_else(|| format!("{path}: directory missing"))?;
            let Some(directory) = relative_path(change, change::parent(&path), directory) else { continue };
            let file = entry.get("file").and_then(Value::as_str).ok_or_else(|| format!("{path}: file missing"))?;
            let Some(file) = relative_path(change, &directory, file) else { continue };
            let arguments = if let Some(args) = entry.get("arguments").and_then(Value::as_array) {
                args.iter().map(|a| a.as_str().map(str::to_string).ok_or_else(|| format!("{path}: non-string argument"))).collect::<Result<Vec<_>, _>>()?
            } else {
                split_command(entry.get("command").and_then(Value::as_str).ok_or_else(|| format!("{path}: arguments/command missing"))?)?
            };
            if arguments.is_empty() {
                return Err(format!("{path}: empty compiler command"));
            }
            out.entry(file).or_default().push(Compilation { source: path.clone(), directory, arguments });
        }
    }
    Ok(out)
}

fn relative_path(change: &Change, directory: &str, path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if Path::new(&path).is_absolute() || path.contains(':') {
        let root = change.root.to_string_lossy();
        let relative = change::strip_dir(&path, &root)?;
        change::normalize(&relative)
    } else {
        change::normalize(&change::join(directory, &path))
    }
}

/// Tokenize, never evaluate a command. Windows backslashes before ordinary
/// letters stay literal; shell substitutions are never executed.
fn split_command(command: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(c),
            '\\' if quote != Some('\'') && chars.peek().is_some_and(|n| *n == '"' || *n == '\\' || (quote.is_none() && n.is_whitespace())) => {
                word.push(chars.next().expect("peeked"));
            }
            c if c.is_whitespace() && quote.is_none() => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if quote.is_some() {
        return Err("compile command has an unterminated quote".into());
    }
    if !word.is_empty() {
        out.push(word);
    }
    Ok(out)
}

fn write_database(change: &Change, copy: &Path, work: &Path, file: &str, command: &Compilation) -> Result<(), String> {
    // Response files may hold absolute original paths or more response files;
    // refusing them is safer than silently analysing the original repository.
    if command.arguments.iter().any(|a| a.starts_with('@')) {
        return Err(format!("{file}: response-file compile commands are not supported"));
    }
    let args: Vec<_> = command.arguments.iter().map(|a| rebase_argument(a, &change.root, copy)).collect();
    let directory = if command.directory.is_empty() { copy.to_path_buf() } else { copy.join(&command.directory) };
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let database = json!([{"directory": directory, "file": copy.join(file), "arguments": args}]);
    fs::write(work.join("compile_commands.json"), database.to_string()).map_err(|e| e.to_string())
}

/// Mask suppression tokens only inside comments, retaining all byte offsets.
/// Raw strings are skipped as a whole, including arbitrary delimiters.
fn without_nolint(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"R\"")
            && let Some(open) = text[i + 2..].find('(').map(|n| i + 2 + n)
        {
            let end = format!("){}\"", &text[i + 2..open]);
            if let Some(close) = text[open + 1..].find(&end) {
                i = open + 1 + close + end.len();
                continue;
            }
        }
        // Apostrophes in pp-numbers are digit separators, not character
        // literals; u8'N' still starts with a letter and takes the quote path.
        if bytes[i] == b'\''
            && bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric)
            && bytes[..i].rsplit(|b| !b.is_ascii_alphanumeric() && *b != b'_').next().and_then(|token| token.first()).is_some_and(u8::is_ascii_digit)
        {
            i += 1;
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        let end = if bytes[i..].starts_with(b"//") {
            let mut from = i;
            loop {
                let end = text[from..].find(['\r', '\n']).map_or(bytes.len(), |n| from + n);
                if end == bytes.len() || end == 0 || bytes[end - 1] != b'\\' {
                    break Some(end);
                }
                from = end + if bytes[end..].starts_with(b"\r\n") { 2 } else { 1 };
                if from == bytes.len() {
                    break Some(from);
                }
            }
        } else if bytes[i..].starts_with(b"/*") {
            Some(text[i + 2..].find("*/").map_or(bytes.len(), |n| i + 2 + n + 2))
        } else {
            None
        };
        if let Some(end) = end {
            while i < end {
                if bytes[i..end].starts_with(b"NOLINT") {
                    bytes[i..i + 6].fill(b' ');
                    i += 6;
                } else {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    bytes
}

/// Resolve export-fixes paths against the diagnostic's compilation directory.
fn diagnostic_path(copy: &Path, diagnostic: &Value, printed: &str) -> Option<String> {
    if Path::new(printed).is_absolute() || printed.contains(':') {
        return super::rel_to(copy, printed);
    }
    let directory = diagnostic.get("BuildDirectory").and_then(Value::as_str).map_or_else(|| copy.to_path_buf(), |p| Path::new(p).to_path_buf());
    super::rel_to(copy, &directory.join(printed).to_string_lossy())
}

/// Rebase absolute repository paths inside include/define arguments, without
/// changing escaping, unrelated paths, or a sibling with the same prefix.
fn rebase_argument(arg: &str, root: &Path, copy: &Path) -> String {
    let pattern = root.to_string_lossy().split(['/', '\\']).map(regex::escape).collect::<Vec<_>>().join(r"[/\\]");
    let regex = regex::RegexBuilder::new(&format!(r"{pattern}([/\\]|$)")).case_insensitive(cfg!(windows)).build().expect("escaped path regex");
    regex.replace_all(arg, |c: &regex::Captures<'_>| format!("{}{}", copy.to_string_lossy(), &c[1])).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::Source;
    use crate::copy::TempRoot;

    fn source(files: &[(&str, &str)]) -> (TempRoot, Change) {
        let temp = TempRoot::create().unwrap();
        let root = temp.sub("source").unwrap();
        for (file, text) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let change = Change::new(root, Source::Dir, BTreeMap::new(), Value::Null);
        (temp, change)
    }

    fn command(args: &[&str]) -> Compilation {
        Compilation { source: "compile_commands.json".into(), directory: String::new(), arguments: args.iter().map(|s| (*s).into()).collect() }
    }

    #[test]
    fn standard_precedence_and_header_language_are_per_file() {
        let (_temp, change) =
            source(&[("CMakeLists.txt", "set(CMAKE_CXX_STANDARD 20)\nset(CMAKE_C_STANDARD 99)"), ("meson.build", "cpp_std: 'c++23'"), ("src/x.cpp", "")]);
        let command = command(&["clang++", "-std=c++11", "-std=gnu++17"]);
        let pin = pin_for(&change, "src/x.cpp", Some(&command)).unwrap();
        assert_eq!((pin.year, pin.key.as_str(), pin.flag(pin.year)), (2017, "-std", "gnu++17".into()));
        assert_eq!(pin_for(&change, "src/x.cpp", None).unwrap().year, 2020);
        assert_eq!(pin_for(&change, "src/x.h", None).unwrap().year, 1999);
        assert!(!pin_for(&change, "src/x.h", None).unwrap().cpp);
        assert!(pin_for(&change, "src/x.hpp", None).unwrap().cpp);
        assert!(pin_for(&change, "src/x.h", Some(&command)).unwrap().cpp);
        let c = self::command(&["clang", "-x", "c", "-std=c17"]);
        assert!(!pin_for(&change, "src/x.hpp", Some(&c)).unwrap().cpp);
        let unsupported = self::command(&["clang++", "-std=c++26"]);
        assert!(pin_for(&change, "src/x.cpp", Some(&unsupported)).is_err());
    }

    /// Two files and a clang-tidy that hangs from its third run on: both files
    /// had their own standard's checks first, and only the newer ones are missing.
    #[test]
    fn a_spent_budget_costs_the_newer_standards_not_a_file() {
        let (temp, change) = source(&[("a.cc", ""), ("b.cc", "")]);
        let (name, script) = if cfg!(windows) {
            ("tidy.cmd", "@if not exist one (echo.>one) else if not exist two (echo.>two) else ping -n 30 127.0.0.1 >nul\r\n")
        } else {
            ("tidy.sh", "#!/bin/sh\nif [ ! -e one ]; then : >one; elif [ ! -e two ]; then : >two; else sleep 30; fi\n")
        };
        let exe = temp.path().join(name);
        fs::write(&exe, script).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let ctx = Ctx {
            change: &change,
            temp: &temp,
            home: std::path::PathBuf::new(),
            tools: super::super::Tools::default(),
            timeout: Some(std::time::Duration::from_secs(6)),
            classic_scripts: &[],
            type_info: true,
            patch: false,
            catalog_only: false,
        };
        let files = ["a.cc".to_string(), "b.cc".to_string()];
        let jobs: Vec<Job<'_>> = files.iter().map(|f| (f, pin_for(&change, f, None).unwrap(), None, true)).collect();
        let mut report = StackReport::new("cpp", files.to_vec());
        scan_jobs(&ctx, &exe, &jobs, &mut report).unwrap();
        assert_eq!(report.unscanned, std::collections::BTreeMap::new());
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("2 file(s)") && report.warnings[0].contains("a.cc, b.cc"), "{:?}", report.warnings);
    }

    #[test]
    fn missing_pin_is_explicit_and_meson_is_used_without_cmake() {
        let (_temp, change) = source(&[("meson.build", "project('x', 'cpp', default_options: ['cpp_std=c++14'])")]);
        let pin = pin_for(&change, "a.cc", None).unwrap();
        assert_eq!((pin.year, pin.key.as_str()), (2014, "cpp_std"));
        let (_temp, bare) = source(&[("a.c", "")]);
        let pin = pin_for(&bare, "a.c", None).unwrap();
        assert!(!pin.found);
        assert_eq!(pin.flag(pin.year), "c17");
    }

    #[test]
    fn databases_resolve_relative_paths_and_both_command_forms() {
        let (temp, change) = source(&[
            (
                "build/compile_commands.json",
                r#"[{"directory":"..","file":"src/a.cc","command":"clang++ -I\"a b\" -std=c++20 -c src/a.cc"},{"directory":"..","file":"b.h","arguments":["clang","-std=c23","b.h"]}]"#,
            ),
            ("src/a.cc", ""),
            ("b.h", ""),
        ]);
        let map = compilations(&change).unwrap();
        assert_eq!(map["src/a.cc"][0].arguments[1], "-Ia b");
        assert_eq!(pin_for(&change, "src/a.cc", Some(&map["src/a.cc"][0])).unwrap().year, 2020);
        let work = temp.sub("database-copy").unwrap();
        write_database(&change, &work, &work, "src/a.cc", &map["src/a.cc"][0]).unwrap();
        let written: Value = serde_json::from_slice(&fs::read(work.join("compile_commands.json")).unwrap()).unwrap();
        assert_eq!(written[0]["directory"], json!(work));
        assert_eq!(written[0]["file"], json!(work.join("src/a.cc")));
    }

    #[test]
    fn rebasing_preserves_macro_escapes_and_sibling_paths() {
        let root = Path::new("/source/repo");
        let copy = Path::new("/scratch/cpp");
        assert_eq!(rebase_argument("-I/source/repo/include", root, copy), "-I/scratch/cpp/include");
        assert_eq!(rebase_argument("-I/source/repository/include", root, copy), "-I/source/repository/include");
        assert_eq!(rebase_argument(r#"-DSTRING=\"value\""#, root, copy), r#"-DSTRING=\"value\""#);
        assert_eq!(
            split_command(r#"clang++ "src/a b.cpp" -DNAME=\"x\" -IC:\SDK\include"#).unwrap(),
            ["clang++", "src/a b.cpp", "-DNAME=\"x\"", r"-IC:\SDK\include"]
        );
        assert!(split_command("clang 'unterminated").is_err());
    }

    fn diagnostic(file: &Path, rule: &str, replacements: &Value) -> Value {
        json!({"DiagnosticName":rule, "DiagnosticMessage":{"Message":"use a modern construct","FilePath":file,"FileOffset":0,"Replacements":replacements}})
    }

    #[test]
    fn only_a_safe_complete_native_fix_with_context_is_high() {
        let (temp, change) = source(&[("a.cpp", "int *p = 0;\n")]);
        let path = change.root.join("a.cpp");
        let edit = json!([{"FilePath":path,"Offset":9,"Length":1,"ReplacementText":"nullptr"}]);
        let checks = ["modernize-use-nullptr", "modernize-use-std-print"];
        let yaml = serde_yaml_ng::to_string(&json!({"Diagnostics":[
            diagnostic(&path, checks[0], &edit),
            diagnostic(&path, checks[0], &json!([])),
            diagnostic(&path, checks[1], &edit),
            diagnostic(&path, checks[0], &json!([{"FilePath":temp.path().join("external.cpp"),"Offset":0,"Length":1,"ReplacementText":"x"}])),
        ]}))
        .unwrap();
        let hits = exported_fixes(&change.root, &yaml, &checks).unwrap();
        assert_eq!(hits.iter().map(|f| f.finding.confidence).collect::<Vec<_>>(), [Confidence::High, Confidence::Low, Confidence::Low, Confidence::Low]);
        let mut report = StackReport::new("cpp", vec!["a.cpp".into()]);
        let pin = pin_for(&change, "a.cpp", None).unwrap();
        record(&mut report, hits.clone(), &pin, None, false, true);
        assert!(report.fixes.is_empty());
        assert!(report.findings.iter().all(|f| f.confidence == Confidence::Low));
        let mut report = StackReport::new("cpp", vec![]);
        record(&mut report, hits, &pin, None, true, true);
        assert_eq!(report.fixes.len(), 1);
        assert_eq!(report.fixes[0].edits[0].text, "nullptr");
        assert!(exported_fixes(&change.root, "broken: [", &checks).is_err());
    }

    #[test]
    fn diagnostic_build_directory_and_newer_standard_drive_reports() {
        let (_temp, change) = source(&[("sub/a.cpp", "int *p = 0;\n")]);
        let mut diag = diagnostic(Path::new("a.cpp"), "modernize-use-ranges", &json!([]));
        diag["BuildDirectory"] = json!(change.root.join("sub"));
        let yaml = serde_yaml_ng::to_string(&json!({"Diagnostics":[diag]})).unwrap();
        let hits = exported_fixes(&change.root, &yaml, &["modernize-use-ranges"]).unwrap();
        assert_eq!(hits[0].finding.file, "sub/a.cpp");
        let pin = pin_for(&change, "sub/a.cpp", None).unwrap();
        let mut report = StackReport::new("cpp", vec![]);
        record(&mut report, hits, &pin, Some(2020), false, true);
        assert_eq!(report.findings[0].kind, Kind::NeedsNewer);
        let upgrade = report.findings[0].upgrade.as_ref().unwrap();
        assert_eq!((upgrade.pin.as_str(), upgrade.from.as_str(), upgrade.to.as_str()), ("-std", "unknown", "c++20"));
        assert!(report.fixes.is_empty());
        assert_eq!(CPP_CHECKS.iter().find(|(n, _)| *n == "modernize-use-std-print").unwrap().1, 2023);
        assert_eq!(C_CHECKS, &[("modernize-use-nullptr", 2023)]);
        assert!(EXCLUDED.iter().all(|(name, reason)| !reason.is_empty() && !CPP_CHECKS.iter().any(|(n, _)| name == n)));
    }

    #[test]
    fn a_missing_tool_is_skipped_but_still_records_the_default_pin() {
        let (temp, change) = source(&[("a.cpp", "int *p = 0;")]);
        let ctx = Ctx {
            change: &change,
            temp: &temp,
            home: Path::new(env!("CARGO_MANIFEST_DIR")).into(),
            tools: super::super::Tools::default(),
            timeout: None,
            classic_scripts: &[],
            type_info: false,
            patch: false,
            catalog_only: false,
        };
        let report = run(&ctx, &["a.cpp".into()]);
        assert_eq!(report.status, crate::report::Status::Skipped);
        assert!(report.incomplete());
        assert_eq!(report.pins["files"]["a.cpp"]["found"], false);
        assert_eq!(report.unscanned.len(), 1);
    }

    #[test]
    fn digit_separators_and_continued_comments_do_not_hide_nolint() {
        let text = "auto count = 1'000;\nauto ch = u8'N';\nint *p = 0; // continued \\\n NOLINT(modernize-use-nullptr)\n";
        let masked = String::from_utf8(without_nolint(text)).unwrap();
        assert!(masked.starts_with("auto count = 1'000;\nauto ch = u8'N';\n"));
        assert!(!masked.contains("NOLINT"), "{masked}");
        assert_eq!(masked.len(), text.len());
    }

    #[test]
    fn nolint_is_masked_in_comments_without_moving_bytes_or_changing_strings() {
        let text =
            "const char *s = \"NOLINT\"; // NOLINTNEXTLINE\n/* NOLINTBEGIN */\nint *p = 0; /* NOLINT */\nconst char *raw = R\"tag(NOLINT // string)tag\";\n";
        let masked = String::from_utf8(without_nolint(text)).unwrap();
        assert_eq!(masked.len(), text.len());
        assert!(masked.contains("\"NOLINT\""));
        assert!(masked.contains("R\"tag(NOLINT // string)tag\""));
        assert!(!masked.contains("// NOLINT"));
        assert_eq!(masked.find("int *p"), text.find("int *p"));
    }
}
