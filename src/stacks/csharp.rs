//! C#: `dotnet format style` and `dotnet format analyzers` with a fixed list
//! of modernizer diagnostics, on two copies of the touched projects (run in
//! parallel, restored in the copy). A tool-owned global config turns the rules
//! on at suggestion level and prefers the modern forms; tool-owned `MSBuild`
//! targets keep `NoWarn` and friends from switching the rules off and list
//! what each project compiles, so a file no project compiles, or a project
//! that did not restore, is unscanned instead of clean.

use super::{Ctx, astgrep};
use crate::change::{self, Change};
use crate::pins::{self, NEWEST_CSHARP, NEWEST_DOTNET, Tfm};
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Code-style rules (`dotnet format style`), with the construct and release.
pub const STYLE: [(&str, &str, &str); 27] = [
    ("IDE0019", "pattern matching instead of `as` + null check (C# 7)", "7"),
    ("IDE0020", "pattern matching instead of `is` + cast (C# 7)", "7"),
    ("IDE0028", "collection initializer or expression (C# 12)", "12"),
    ("IDE0038", "pattern matching instead of `is` + cast (C# 7)", "7"),
    ("IDE0041", "`is null` check (C# 7)", "7"),
    ("IDE0066", "switch expression (C# 8)", "8"),
    ("IDE0078", "pattern combinators `and`/`or`/`not` (C# 9)", "9"),
    ("IDE0083", "`is not` pattern (C# 9)", "9"),
    ("IDE0161", "file-scoped namespace (C# 10)", "10"),
    ("IDE0290", "primary constructor (C# 12)", "12"),
    ("IDE0300", "collection expression for an array (C# 12)", "12"),
    ("IDE0301", "collection expression for an empty collection (C# 12)", "12"),
    ("IDE0302", "collection expression for stackalloc (C# 12)", "12"),
    ("IDE0303", "collection expression for `Create()` (C# 12)", "12"),
    ("IDE0304", "collection expression for a builder (C# 12)", "12"),
    ("IDE0305", "collection expression for a fluent call (C# 12)", "12"),
    ("IDE0306", "collection expression for `new` (C# 12)", "12"),
    ("IDE0330", "`System.Threading.Lock` (C# 13 / .NET 9)", "13"),
    ("IDE0360", "simplified property accessor with `field` (C# 14)", "14"),
    ("IDE0090", "target-typed `new()` (C# 9)", "9"),
    ("IDE0057", "range operator `[a..b]` (C# 8)", "8"),
    ("IDE0056", "index operator `[^1]` (C# 8)", "8"),
    ("IDE0074", "coalesce compound assignment `??=` (C# 8)", "8"),
    ("IDE0031", "null propagation `?.` (C# 6)", "6"),
    ("IDE0029", "null coalescing `??` (C# 2)", "2"),
    ("IDE0030", "null coalescing `??` on a nullable value (C# 2)", "2"),
    ("IDE0270", "`?? throw` (C# 7)", "7"),
];

/// Findings that are `low`: the code fix is not behaviour-neutral. CA1866
/// swaps a culture-aware string comparison for an ordinal char one
/// (`"\u{ad}abc".StartsWith("a")` is true, `StartsWith('a')` false).
const LOW_CONFIDENCE: [&str; 1] = ["CA1866"];

/// Analyzer rules (`dotnet format analyzers`). `dotnet format` reports only
/// diagnostics that have a code fix, so CA1863 (`CompositeFormat`, no fix)
/// is not here: it never reported, on SDK 10 or 11.
pub const ANALYZERS: [(&str, &str); 18] = [
    ("CA1510", "`ArgumentNullException.ThrowIfNull` (.NET 6)"),
    ("CA1511", "`ArgumentException.ThrowIfNullOrEmpty` (.NET 7)"),
    ("CA1512", "`ArgumentOutOfRangeException.ThrowIf*` (.NET 8)"),
    ("CA1513", "`ObjectDisposedException.ThrowIf` (.NET 7)"),
    ("CA1839", "`Environment.ProcessPath` (.NET 6)"),
    ("CA1854", "`TryGetValue` instead of `ContainsKey` + indexer"),
    ("CA1860", "`Count`/`Length` instead of `Any()`"),
    ("CA1870", "cached `SearchValues` (.NET 8)"),
    ("CA1877", "`Path.Combine`/`Path.Join` overloads (.NET 9)"),
    ("CA2263", "generic overload instead of `Type` argument (.NET 5+)"),
    ("SYSLIB1045", "`[GeneratedRegex]` (.NET 7)"),
    ("SYSLIB1054", "`[LibraryImport]` (.NET 7)"),
    ("CA1829", "`Length`/`Count` property instead of `Count()`"),
    ("CA1865", "char overload for a single-character string argument (.NET Core 2.1+)"),
    ("CA1866", "char overload for a single-character string argument (.NET Core 2.1+)"),
    ("CA1847", "char literal for a single-character lookup (.NET Core 2.1+)"),
    ("CA1858", "`StartsWith` instead of `IndexOf` compared with 0"),
    ("CA1872", "`Convert.ToHexString` (.NET 5)"),
];

/// Style preferences that make the rules above fire. They go into the
/// tool-owned global config, so a nested `.editorconfig` with `root = true`
/// does not cut them off, while an option the repository's `.editorconfig`
/// sets still wins (Roslyn: editorconfig keys beat global config keys).
/// Collection expressions only where the types match exactly: on a looser
/// match (`IEnumerable<int> e = new List<int> { 1 }`) the expression builds
/// another runtime type.
const OPTIONS: &str = "\
csharp_style_namespace_declarations = file_scoped:suggestion
csharp_style_prefer_primary_constructors = true:suggestion
dotnet_style_prefer_collection_expression = when_types_exactly_match:suggestion
csharp_style_implicit_object_creation_when_type_is_apparent = true:suggestion
csharp_style_prefer_switch_expression = true:suggestion
csharp_style_prefer_pattern_matching = true:suggestion
csharp_style_prefer_not_pattern = true:suggestion
csharp_style_pattern_matching_over_as_with_null_check = true:suggestion
csharp_style_pattern_matching_over_is_with_cast_check = true:suggestion
csharp_style_prefer_range_operator = true:suggestion
csharp_style_prefer_index_operator = true:suggestion
csharp_prefer_system_threading_lock = true:suggestion
csharp_style_prefer_simple_property_accessors = true:suggestion
dotnet_style_prefer_is_null_check_over_reference_equality_method = true:suggestion
dotnet_style_collection_initializer = true:suggestion
dotnet_style_coalesce_expression = true:suggestion
dotnet_style_null_propagation = true:suggestion
dotnet_style_prefer_compound_assignment = true:suggestion
";

/// The tool's files in each copy, under [`TOOL_DIR`].
const TOOL_DIR: &str = ".modern-tara";
const GLOBALCONFIG: &str = "modern-tara.globalconfig";
const TARGETS: &str = "modern-tara.targets";
const CROSS_TARGETS: &str = "modern-tara.crosstargeting.targets";
const INVENTORY: &str = "modern-tara.inventory.proj";

/// What `dotnet format` prints for a project it skipped because its
/// references are missing (no `project.assets.json`), and exits 0.
const UNLOADED: &str = "Required references did not load for ";

const BUILD_FILES: [&str; 7] =
    ["directory.build.props", "directory.build.targets", "directory.packages.props", "global.json", "nuget.config", ".editorconfig", "directory.build.rsp"];

const COPY_EXTENSIONS: [&str; 17] = [
    "cs",
    "csproj",
    "props",
    "targets",
    "resx",
    "json",
    "xaml",
    "razor",
    "cshtml",
    "config",
    "editorconfig",
    "globalconfig",
    "xml",
    "txt",
    "settings",
    "manifest",
    "ico",
];

struct Project {
    path: String,
    props: BTreeMap<String, String>,
    tfm: Option<(String, Tfm)>,
}

/// The global.json the copy runs with.
struct GlobalPin {
    text: String,
    /// Whether an installed SDK satisfies it; otherwise it is left out.
    keep: bool,
}

#[expect(clippy::too_many_lines, reason = "one linear pipeline: pins, copy, run, parse")]
pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("csharp", files.to_vec());
    report.newest("dotnet", NEWEST_DOTNET);
    report.newest("csharp", NEWEST_CSHARP);
    let Some(dotnet) = ctx.tools.dotnet.clone() else {
        report.skip("dotnet not found: install the .NET SDK.");
        return report;
    };
    let sdks = Cmd::new(&dotnet)
        .arg("--list-sdks")
        .cwd(&std::env::temp_dir())
        .env("DOTNET_NOLOGO", "1")
        .run()
        .ok()
        .filter(crate::proc::Output::ok)
        .map_or_default(|o| o.stdout_text());
    let installed: Vec<String> = sdks.lines().filter_map(|l| l.split_whitespace().next()).map(String::from).collect();
    report.tool = format!("dotnet format (SDK {})", installed.last().map_or("?", String::as_str));
    report.newest("installed_sdk", installed.last().cloned().unwrap_or_default());

    let change = ctx.change;
    let (projects, loose) = owning_projects(change, files);
    if !loose.is_empty() {
        report.note(format!("no .csproj above {} file(s); only catalogue rules ran there.", loose.len()));
    }
    for f in &loose {
        report.unscanned(f.clone(), "no .csproj above it: dotnet format did not run (catalogue rules only)");
    }
    let mut proj_info: BTreeMap<String, Project> = BTreeMap::new();
    for p in projects.keys() {
        let props = effective_props(change, p);
        let tfm = pins::lowest_tfm(&props);
        proj_info.insert(p.clone(), Project { path: p.clone(), props, tfm });
    }
    // The SDK, not the project's TargetFramework, decides whether the C# 15 checks exist.
    if !sdk_at_least(&installed, NEWEST_DOTNET.parse().unwrap_or(u32::MAX)) {
        report.note(format!("C# {NEWEST_CSHARP} checks need the .NET {NEWEST_DOTNET} SDK (catalogue only until then)."));
    }
    let mut pin_json = serde_json::Map::new();
    for p in proj_info.values() {
        pin_json.insert(p.path.clone(), json!(p.props));
    }
    report.pin("projects", Value::Object(pin_json));
    let global = global_pin(change, projects.keys(), &installed, &mut report);

    let tool_files: Vec<String> = projects.values().flatten().cloned().collect();
    let mut copy_style = None;
    if !projects.is_empty() {
        let closure = reference_closure(change, projects.keys().cloned().collect());
        let closures: BTreeMap<&String, BTreeSet<String>> = projects.keys().map(|p| (p, reference_closure(change, vec![p.clone()]))).collect();
        let sources = copy_set(change, &closure, &tool_files);
        let mut copies = Vec::new();
        for name in ["csharp-style", "csharp-analyzers"] {
            match prepare_copy(ctx, name, &sources, projects.keys(), &closure, global.as_ref()) {
                Ok(dir) => copies.push(dir),
                Err(e) => {
                    report.fail(e);
                    return report;
                }
            }
        }
        // A file the copy does not hold was never analysed.
        for f in &tool_files {
            if copies.iter().any(|c| !change::safe_join(c, f).is_some_and(|p| p.is_file())) {
                report.unscanned(f.clone(), "it could not be copied to the temp folder: dotnet format did not analyse it");
            }
        }
        let style_ids: Vec<&str> = STYLE.iter().map(|(id, ..)| *id).collect();
        let analyzer_ids: Vec<&str> = ANALYZERS.iter().map(|(id, _)| *id).collect();
        let (style, analyzers) = std::thread::scope(|s| {
            let a = s.spawn(crate::proc::controlled(|| {
                let restore = restore(ctx, &dotnet, &copies[0]);
                let inventory = inventory(ctx, &dotnet, &copies[0], &closure);
                let pass = format_pass(ctx, &dotnet, &copies[0], "style", &style_ids, &tool_files);
                (restore, inventory, pass)
            }));
            let b = s.spawn(crate::proc::controlled(|| {
                let restore = restore(ctx, &dotnet, &copies[1]);
                (restore, format_pass(ctx, &dotnet, &copies[1], "analyzers", &analyzer_ids, &tool_files))
            }));
            let style = a.join().unwrap_or_else(|_| (Err("style pass panicked".into()), Err("style pass panicked".into()), Err("style pass panicked".into())));
            let analyzers = b.join().unwrap_or_else(|_| (Err("analyzer pass panicked".into()), Err("analyzer pass panicked".into())));
            (style, analyzers)
        });
        let (style_restore, inventory, style_pass) = style;
        let (analyzer_restore, analyzer_pass) = analyzers;
        // A file dotnet format reported on was in its workspace.
        let reported: BTreeSet<&str> =
            [&style_pass, &analyzer_pass].into_iter().flatten().flat_map(|p| p.findings.iter().map(|(f, _)| f.file.as_str())).collect();
        // What each project compiles: a changed file outside it was not analysed.
        match &inventory {
            Ok(inv) => {
                for (p, fs) in &projects {
                    let Some(compiled) = inv.compiled.get(&path_key(p)) else {
                        // dotnet format loads a project MSBuild cannot evaluate
                        // (a missing import); only its reported files are known.
                        let why = inv.failed.as_deref().unwrap_or("no result");
                        for f in fs.iter().filter(|f| !reported.contains(f.as_str())) {
                            report.unscanned(f.clone(), format!("MSBuild could not list what {p} compiles ({why}): dotnet format did not analyse it"));
                        }
                        continue;
                    };
                    for f in fs.iter().filter(|f| !compiled.contains(&path_key(f))) {
                        report.unscanned(
                            f.clone(),
                            format!("not compiled by {p} (a `Compile Remove` or a condition leaves it out): dotnet format did not analyse it"),
                        );
                    }
                }
            }
            Err(e) => {
                for f in &tool_files {
                    report.unscanned(f.clone(), format!("MSBuild could not list what the projects compile ({e}): dotnet format did not analyse it"));
                }
            }
        }
        let assets = inventory.as_ref().map_or_default(|inv| inv.assets.clone());
        // The target frameworks that compile a changed file in its project:
        // MSBuild's answer, else the project's properties.
        let owner: BTreeMap<&str, &String> = projects.iter().flat_map(|(p, fs)| fs.iter().map(move |f| (f.as_str(), p))).collect();
        let frameworks_of = |file: &str| -> Vec<String> {
            let Some(p) = owner.get(file) else { return Vec::new() };
            match inventory.as_ref().ok().and_then(|inv| inv.frameworks.get(&(path_key(p), path_key(file)))) {
                Some(set) => set.iter().cloned().collect(),
                None => proj_info.get(*p).map_or_default(|info| prop_frameworks(&info.props)),
            }
        };
        let mut conditional_low = 0usize;
        for (copy, restored, pass) in [(&copies[0], style_restore, style_pass), (&copies[1], analyzer_restore, analyzer_pass)] {
            match restored {
                Ok(None) => {}
                Ok(Some(tail)) => {
                    report.note(format!("restore failed in the copy, analysis ran without packages: {tail}"));
                    // No project.assets.json: dotnet format skips the project and still exits 0.
                    for (p, fs) in &projects {
                        let Some(missing) = closures[p].iter().find(|q| !assets_exist(copy, q, &assets)) else { continue };
                        for f in fs {
                            report.unscanned(
                                f.clone(),
                                format!("restore failed in the copy and {missing} has no project.assets.json, so dotnet format skipped {p}: {tail}"),
                            );
                        }
                    }
                }
                Err(e) => {
                    for f in &tool_files {
                        report.unscanned(f.clone(), "dotnet restore did not finish");
                    }
                    report.fail(e);
                }
            }
            match pass {
                Ok(pass) => {
                    for n in pass.notes {
                        report.note(n);
                    }
                    for name in &pass.unloaded {
                        for p in affected(&projects, &closures, |q| project_name(q).eq_ignore_ascii_case(name)) {
                            for f in &projects[p] {
                                report.unscanned(f.clone(), format!("dotnet format skipped {p}: required references did not load for {name} (restore it)"));
                            }
                        }
                    }
                    // A design-time build that failed can leave a project
                    // without references or documents: not a clean result.
                    for (printed, message) in &pass.load_failed {
                        let failed = super::rel_to(copy, printed).unwrap_or_else(|| printed.clone());
                        let key = path_key(&failed);
                        report.note(format!("MSBuild failed on {failed} while dotnet format loaded the projects: {message}"));
                        for p in affected(&projects, &closures, |q| path_key(q) == key) {
                            for f in &projects[p] {
                                report.unscanned(
                                    f.clone(),
                                    format!("MSBuild failed on {failed} while dotnet format loaded {p}, so its analysis may be incomplete: {message}"),
                                );
                            }
                        }
                    }
                    for (f, reported) in pass.findings {
                        let frameworks = frameworks_of(&f.file);
                        if reported == 0 || reported >= frameworks.len() {
                            report.findings.push(f);
                            continue;
                        }
                        // A line under `#if` may be compiled for some frameworks
                        // only, so a missing report says nothing (unreadable: the same).
                        let conditional = change.read_text(&f.file).is_none_or(|t| in_conditional(&t, f.line));
                        let lang = owner.get(f.file.as_str()).and_then(|p| proj_info.get(*p)).and_then(|info| info.props.get("LangVersion"));
                        if conditional {
                            conditional_low += 1;
                        }
                        report.findings.push(per_framework(f, reported, &frameworks, conditional, lang.map(String::as_str)));
                    }
                }
                Err(e) => {
                    for f in &tool_files {
                        report.unscanned(f.clone(), "dotnet format did not finish");
                    }
                    report.fail(e);
                }
            }
        }
        if conditional_low > 0 {
            report.note(format!(
                "{conditional_low} finding(s) under `#if` came from only some of the file's target frameworks; which frameworks compile those lines is not known, so they are low."
            ));
        }
        report.ran(style_ids.iter().chain(&analyzer_ids).copied());
        copy_style = copies.into_iter().next();
    }

    let catalogue_dir = match copy_style {
        Some(d) => d,
        None => match ctx.temp.sub("csharp-catalogue") {
            Ok(d) => d,
            Err(e) => {
                report.fail(e);
                return report;
            }
        },
    };
    if let Err(e) = change.materialize(&catalogue_dir, &loose) {
        report.fail(e);
        return report;
    }
    for f in files.iter().filter(|f| !change::safe_join(&catalogue_dir, f).is_some_and(|p| p.is_file())) {
        report.unscanned(f.clone(), "it could not be copied to the temp folder: no rule ran on it");
    }
    let catalogue = astgrep::rule_ids(&ctx.home, "TargetFramework");
    if catalogue.is_empty() {
        report.fail(format!("no C# catalogue rules (metadata.gate TargetFramework) in {}", ctx.home.join("rules").display()));
        drop_doubled_ide0090(&mut report.findings);
        return report;
    }
    match astgrep::scan(ctx, &catalogue_dir, files) {
        Ok(Some(matches)) => {
            report.ran(catalogue);
            for m in matches.into_iter().filter(|m| m.gate == "TargetFramework") {
                if ctx.patch {
                    astgrep::record_fix(&mut report, &m);
                }
                let project = projects.iter().find(|(_, fs)| fs.contains(&m.file)).map(|(p, _)| p.clone());
                let tfm = project.as_ref().and_then(|p| proj_info.get(p)).and_then(|p| p.tfm.clone());
                let need = pins::parse_tfm(&m.min);
                let below = matches!((&tfm, need), (Some((_, t)), Some(Tfm::Core(a, b)))  if !pins::tfm_at_least(*t, a, b));
                let from = tfm.as_ref().map(|(name, _)| name.clone());
                let note = format!("newest stable is .NET {NEWEST_DOTNET} / C# {NEWEST_CSHARP}");
                report.findings.push(astgrep::to_finding("csharp", m, from.as_deref(), below, &note));
            }
        }
        Ok(None) => {
            for f in files {
                report.unscanned(f.clone(), "ast-grep not found: the C# catalogue rules did not run");
            }
        }
        Err(e) => report.fail(e),
    }
    drop_doubled_ide0090(&mut report.findings);
    report
}

/// The global.json the SDK takes for the touched projects: the nearest at or
/// above each project's folder. When they differ the shallowest decides,
/// with a note. Kept when an installed SDK satisfies its
/// `rollForward` (by default `latestPatch`), else left out of the copy.
fn global_pin<'a>(change: &Change, projects: impl Iterator<Item = &'a String>, installed: &[String], report: &mut StackReport) -> Option<GlobalPin> {
    let found: BTreeSet<String> = projects.filter_map(|p| change.nearest(change::parent(p), "global.json")).collect();
    // Shallowest first: a repository-wide pin before a nested one.
    let mut all: Vec<String> = found.into_iter().collect();
    all.sort_by_key(|p| (p.matches('/').count(), p.clone()));
    let path = all.first()?.clone();
    if all.len() > 1 {
        report.note(format!("the touched projects take different global.json files ({}); the copy runs with {path}.", all.join(", ")));
    }
    let text = change.read_text(&path)?;
    let pin = pins::global_json(&text);
    if !pin.is_empty() {
        report.pin("global.json", json!(pin));
    }
    let keep = pin.get("sdk.version").is_none_or(|v| pins::sdk_pin_satisfied(v, pin.get("sdk.rollForward").map(String::as_str), installed));
    if !keep {
        report.note(format!(
            "global.json pins SDK {} which is not installed; the copy runs on the installed SDK.",
            pin.get("sdk.version").map_or("", String::as_str)
        ));
    }
    Some(GlobalPin { text, keep })
}

/// A global.json without its `sdk` section, everything else (`msbuild-sdks`,
/// `test`) kept; comments go with the rewrite. `None` when it is not a JSON
/// object even with comments allowed (as the .NET host reads it).
fn without_sdk_pin(text: &str) -> Option<String> {
    let text = text.trim_prefix('\u{feff}');
    let mut v: serde_json::Map<String, Value> = serde_json::from_slice(&pins::without_json_comments(text.as_bytes())).ok()?;
    v.retain(|k, _| !k.eq_ignore_ascii_case("sdk"));
    serde_json::to_string_pretty(&v).ok().map(|s| s + "\n")
}

/// Changed files grouped by their nearest `.csproj`; files with none apart.
fn owning_projects(change: &Change, files: &[String]) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    let mut by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in change.listing().unwrap_or_default().iter().filter(|p| change::extension(p) == "csproj") {
        by_dir.entry(change::parent(p).to_string()).or_default().push(p.clone());
    }
    let mut projects: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut loose = Vec::new();
    for f in files {
        match change::ancestors(change::parent(f)).iter().find_map(|d| by_dir.get(d).and_then(|v| v.first())) {
            Some(p) => projects.entry(p.clone()).or_default().push(f.clone()),
            None => loose.push(f.clone()),
        }
    }
    (projects, loose)
}

/// Nearest Directory.Build.props (and the ones it imports above), then the project.
pub(super) fn effective_props(change: &Change, project: &str) -> BTreeMap<String, String> {
    let mut layers = Vec::new();
    let mut dir = change::parent(project).to_string();
    while let Some(props) = change.nearest(&dir, "Directory.Build.props") {
        let text = change.read_text(&props).unwrap_or_default();
        layers.push(pins::msbuild_props(&text));
        let props_dir = change::parent(&props).to_string();
        if props_dir.is_empty() || !pins::imports_parent_props(&text) {
            break;
        }
        dir = change::parent(&props_dir).to_string();
    }
    layers.reverse();
    layers.push(pins::msbuild_props(&change.read_text(project).unwrap_or_default()));
    pins::merge_props(&layers)
}

/// The projects and every project they reference, transitively.
fn reference_closure(change: &Change, start: Vec<String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue = start;
    while let Some(p) = queue.pop() {
        if !seen.insert(p.clone()) {
            continue;
        }
        let text = change.read_text(&p).unwrap_or_default();
        for include in pins::project_references(&text) {
            let joined = change::join(change::parent(&p), &include.replace('\\', "/"));
            if let Some(n) = change::normalize(&joined)
                && change.exists(&n)
            {
                queue.push(n);
            }
        }
    }
    seen
}

fn copy_set(change: &Change, projects: &BTreeSet<String>, changed: &[String]) -> Vec<String> {
    let mut out: BTreeSet<String> = changed.iter().cloned().collect();
    let listing = change.listing().unwrap_or_default();
    for p in projects {
        let dir = change::parent(p);
        out.extend(change.under(dir, |f| COPY_EXTENSIONS.contains(&change::extension(f).as_str())));
        for anc in change::ancestors(dir) {
            let prefix = if anc.is_empty() { String::new() } else { format!("{anc}/") };
            for f in listing.iter().filter(|f| f.starts_with(&prefix) && !f[prefix.len()..].contains('/')) {
                let name = change::file_name(f).to_ascii_lowercase();
                if BUILD_FILES.contains(&name.as_str()) || name.ends_with(".globalconfig") {
                    out.insert(f.clone());
                }
            }
        }
    }
    out.into_iter().collect()
}

fn prepare_copy<'a>(
    ctx: &Ctx,
    name: &str,
    sources: &[String],
    projects: impl Iterator<Item = &'a String>,
    closure: &BTreeSet<String>,
    global: Option<&GlobalPin>,
) -> Result<PathBuf, String> {
    let dir = ctx.temp.sub(name)?;
    ctx.change.materialize(&dir, sources)?;
    let write = |path: &Path, text: &str| fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()));
    // The SDK reads the global.json above its working folder, the copy's root;
    // the MSBuild SDK resolver the one nearest each project. A pin no
    // installed SDK satisfies goes, wherever it was copied: only the `sdk`
    // section, as `msbuild-sdks` (MSTest.Sdk, Traversal) still pins the
    // project SDKs the copy must resolve.
    match global {
        Some(g) if g.keep => write(&dir.join("global.json"), &g.text)?,
        Some(_) => {
            let copied = sources.iter().filter(|s| change::file_name(s).eq_ignore_ascii_case("global.json")).filter_map(|s| change::safe_join(&dir, s));
            for path in copied.chain([dir.join("global.json")]) {
                if !path.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                match without_sdk_pin(&text) {
                    Some(kept) => write(&path, &kept)?,
                    None => fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?,
                }
            }
        }
        None => {}
    }
    // A tracked assets file would pass for a restore that failed.
    for p in closure {
        if let Some(stale) = change::safe_join(&dir, &change::join(change::parent(p), "obj/project.assets.json")) {
            let _ = fs::remove_file(stale);
        }
    }
    let tool = dir.join(TOOL_DIR);
    fs::create_dir_all(&tool).map_err(|e| format!("{}: {e}", tool.display()))?;
    write(&tool.join(GLOBALCONFIG), &globalconfig())?;
    write(&tool.join(TARGETS), &targets(std::env::var_os("CustomAfterMicrosoftCommonTargets")))?;
    write(&tool.join(CROSS_TARGETS), &cross_targets(std::env::var_os("CustomAfterMicrosoftCommonCrossTargetingTargets")))?;
    // A severity in any `.editorconfig` beats the global config, so each one
    // ends with the tool's severities (a closer one would otherwise win).
    for ec in sources.iter().filter(|s| change::file_name(s).eq_ignore_ascii_case(".editorconfig")) {
        let Some(path) = change::safe_join(&dir, ec) else { continue };
        let mut text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        text.push_str("\n# --- modern-tara (temp copy only) ---\n[*.cs]\n");
        text.push_str(&severities());
        write(&path, &text)?;
    }
    let mut slnx = String::from("<Solution>\n");
    for p in projects {
        let _ = writeln!(slnx, "  <Project Path=\"{}\" />", xml_escape(p));
    }
    slnx.push_str("</Solution>\n");
    write(&dir.join("modern-tara.slnx"), &slnx)?;
    Ok(dir)
}

/// `dotnet_diagnostic.<id>.severity = suggestion` for every reported rule.
fn severities() -> String {
    constructs().fold(String::new(), |mut out, (id, _)| {
        let _ = writeln!(out, "dotnet_diagnostic.{id}.severity = suggestion");
        out
    })
}

/// The tool's global config: the style options and the severities. Its
/// `global_level` is above the 100 of a repository's own `.globalconfig`
/// and the SDK's negative levels, so on a conflict the tool's value wins.
fn globalconfig() -> String {
    format!("# modern-tara (temp copy only)\nis_global = true\nglobal_level = 1000000\n{OPTIONS}{}", severities())
}

/// `MSBuild` escaping for an item or import path (`%XX` for the characters
/// `MSBuild` treats as syntax), then XML escaping.
fn msbuild_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '%' | ';' | '*' | '?' | '@' | '$' | '\'' => {
                let _ = write!(out, "%{:02X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    xml_escape(&out)
}

/// An `<Import>` of a `CustomAfter*` file the caller's environment already
/// names, so the tool's file does not take its place.
fn chained(original: Option<std::ffi::OsString>) -> String {
    original.filter(|v| !v.is_empty()).map_or_default(|v| {
        let p = msbuild_path(&v.to_string_lossy());
        format!("  <Import Project=\"{p}\" Condition=\"Exists('{p}')\" />\n")
    })
}

/// Imported into every project of the copy after its own files (through
/// `CustomAfterMicrosoftCommonTargets`, so no Directory.Build.targets of the
/// repository is replaced): the reported rules cannot be switched off by
/// `NoWarn`, `EnableNETAnalyzers`, `RunAnalyzers`, `WarningLevel` 0 or a
/// ruleset, the tool's global config joins the compilation, and
/// `ModernTaraInventory` lists the compiled files and the assets file.
fn targets(original: Option<std::ffi::OsString>) -> String {
    let ids: Vec<&str> = constructs().map(|(id, _)| id).collect();
    let pattern = format!("(?i)(^|[;,])\\s*({})\\s*(?=[;,]|$)", ids.join("|"));
    let filter = "$([System.Text.RegularExpressions.Regex]::Replace('$(NoWarn)', '$(_ModernTaraIds)', '$1'))";
    format!(
        "<Project>
  <!-- modern-tara (temp copy only) -->
  <PropertyGroup>
    <_ModernTaraIds>{pattern}</_ModernTaraIds>
    <EnableNETAnalyzers>true</EnableNETAnalyzers>
    <RunAnalyzers>true</RunAnalyzers>
    <CodeAnalysisRuleSet></CodeAnalysisRuleSet>
    <WarningLevel Condition=\"'$(WarningLevel)' == '0'\">4</WarningLevel>
    <NoWarn>{filter}</NoWarn>
  </PropertyGroup>
  <ItemGroup>
    <EditorConfigFiles Include=\"$(MSBuildThisFileDirectory){GLOBALCONFIG}\" />
  </ItemGroup>
  <Target Name=\"_ModernTaraEnforce\" BeforeTargets=\"CoreCompile\">
    <PropertyGroup>
      <NoWarn>{filter}</NoWarn>
      <ResolvedCodeAnalysisRuleSet></ResolvedCodeAnalysisRuleSet>
      <WarningLevel Condition=\"'$(WarningLevel)' == '0'\">4</WarningLevel>
    </PropertyGroup>
  </Target>
  <Target Name=\"ModernTaraInventory\" Returns=\"@(_ModernTaraItem)\">
    <ItemGroup>
      <_ModernTaraItem Include=\"@(Compile->'%(FullPath)')\" ModernTaraKind=\"compile\" ModernTaraFramework=\"$(TargetFramework)\" />
      <_ModernTaraItem Include=\"$(ProjectAssetsFile)\" ModernTaraKind=\"assets\" Condition=\"'$(ProjectAssetsFile)' != ''\" />
    </ItemGroup>
  </Target>
{}</Project>
",
        chained(original)
    )
}

/// The outer build of a multi-targeting project: each framework's inventory.
fn cross_targets(original: Option<std::ffi::OsString>) -> String {
    format!(
        "<Project>
  <!-- modern-tara (temp copy only) -->
  <Target Name=\"ModernTaraInventory\" Returns=\"@(_ModernTaraItem)\">
    <ItemGroup>
      <_ModernTaraFramework Include=\"$(TargetFrameworks)\" />
    </ItemGroup>
    <MSBuild Projects=\"$(MSBuildProjectFullPath)\" Targets=\"ModernTaraInventory\" Properties=\"TargetFramework=%(_ModernTaraFramework.Identity)\">
      <Output TaskParameter=\"TargetOutputs\" ItemName=\"_ModernTaraItem\" />
    </MSBuild>
  </Target>
{}</Project>
",
        chained(original)
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A repo-relative path as a map key: Windows paths ignore case.
fn path_key(p: &str) -> String {
    if cfg!(windows) { p.to_lowercase() } else { p.to_string() }
}

/// `src/App/App.csproj` → `App`, the name `dotnet format` prints.
fn project_name(p: &str) -> &str {
    let name = change::file_name(p);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// Whether project `p` has its `project.assets.json` in `copy`: where its
/// inventory said, else at the default `obj/`.
fn assets_exist(copy: &Path, p: &str, assets: &BTreeMap<String, Vec<PathBuf>>) -> bool {
    match assets.get(&path_key(p)) {
        Some(list) if !list.is_empty() => list.iter().any(|a| copy.join(a).is_file()),
        _ => change::safe_join(copy, &change::join(change::parent(p), "obj/project.assets.json")).is_some_and(|a| a.is_file()),
    }
}

struct Pass {
    /// Each finding once, with the number of workspace projects (one per
    /// project and target framework) that reported it.
    findings: Vec<(Finding, usize)>,
    notes: Vec<String>,
    /// Projects `dotnet format` skipped for missing references, as it names them.
    unloaded: Vec<String>,
    /// `(project file as printed, message)` of each project whose design-time
    /// build failed while the workspace loaded.
    load_failed: Vec<(String, String)>,
}

/// What `dotnet format -v diag` prints for a project whose design-time build
/// failed (Roslyn's `MSBuildWorkspace`); the project may load without its
/// references or documents, and `dotnet format` still exits 0.
const LOAD_FAILED: &str = "Msbuild failed when processing the file '";

/// What `MSBuild` says the projects of a copy compile.
#[derive(Debug, Default)]
struct Inventory {
    /// Project key → keys of the repo-relative files it compiles.
    compiled: BTreeMap<String, BTreeSet<String>>,
    /// (project key, file key) → the target frameworks that compile the file.
    frameworks: BTreeMap<(String, String), BTreeSet<String>>,
    /// Project key → its assets file (relative to the copy, or absolute outside it).
    assets: BTreeMap<String, Vec<PathBuf>>,
    /// The `MSBuild` error lines when a project gave no inventory.
    failed: Option<String>,
}

fn dotnet_cmd(dotnet: &Path, cwd: &Path) -> Cmd {
    let tool = cwd.join(TOOL_DIR);
    Cmd::new(dotnet)
        .cwd(cwd)
        // English messages: dotnet format follows the OS culture and ignores
        // DOTNET_CLI_UI_LANGUAGE, and the lines parsed below are English. In
        // this mode MSBuild cannot tell `Strings.tr.resx` is culture-specific
        // and embeds it as a neutral resource; the build still succeeds and
        // what the projects compile and analyse does not change.
        .env("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT", "1")
        // In that mode every package satellite culture (`cs`, `de`, ...) is
        // "not recognized by .NET" and the design-time build reports it as a
        // load failure (the file would be unscanned). As an MSBuild property
        // this keeps only English satellites, so no culture is resolved; it
        // changes nothing that is compiled or analysed. A project's own
        // `SatelliteResourceLanguages` still wins over the environment.
        .env("SatelliteResourceLanguages", "en")
        .env("DOTNET_CLI_UI_LANGUAGE", "en-US")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
        .env("DOTNET_CLI_USE_MSBUILD_SERVER", "0")
        .env("MSBUILDDISABLENODEREUSE", "1")
        .env("UseSharedCompilation", "false")
        // Environment variables are MSBuild properties: the tool's targets
        // join every project of the copy, also in dotnet format's build host.
        .env("CustomAfterMicrosoftCommonTargets", tool.join(TARGETS))
        .env("CustomAfterMicrosoftCommonCrossTargetingTargets", tool.join(CROSS_TARGETS))
}

/// `dotnet restore` of the copy's solution: `Ok(None)` when it worked,
/// `Ok(Some(tail))` when it failed.
fn restore(ctx: &Ctx, dotnet: &Path, copy: &Path) -> Result<Option<String>, String> {
    let out = dotnet_cmd(dotnet, copy).args(["restore", "modern-tara.slnx", "-nodeReuse:false", "--verbosity", "quiet"]).timeout(ctx.timeout_or(300)).run()?;
    if out.timed_out {
        return Err(format!("dotnet restore timed out after {}s (raise --timeout)", out.ms / 1000));
    }
    Ok((!out.ok()).then(|| out.tail(2)))
}

/// Lists, through `ModernTaraInventory`, the files each project of the copy
/// compiles and where its assets file is. A project `MSBuild` could not
/// evaluate has no entry (its error is in `failed`).
fn inventory(ctx: &Ctx, dotnet: &Path, copy: &Path, projects: &BTreeSet<String>) -> Result<Inventory, String> {
    let mut proj = String::from("<Project>\n  <ItemGroup>\n");
    for p in projects {
        let Some(abs) = change::safe_join(copy, p) else { continue };
        let _ = writeln!(proj, "    <_ModernTaraProject Include=\"{}\" />", msbuild_path(&abs.to_string_lossy()));
    }
    proj.push_str(
        "  </ItemGroup>
  <Target Name=\"ModernTaraInventoryAll\">
    <MSBuild Projects=\"@(_ModernTaraProject)\" Targets=\"ModernTaraInventory\" ContinueOnError=\"true\">
      <Output TaskParameter=\"TargetOutputs\" ItemName=\"ModernTaraItem\" />
    </MSBuild>
  </Target>
</Project>
",
    );
    let file = copy.join(TOOL_DIR).join(INVENTORY);
    fs::write(&file, proj).map_err(|e| format!("{}: {e}", file.display()))?;
    let out = dotnet_cmd(dotnet, copy)
        .arg("msbuild")
        .arg(&file)
        .args(["-t:ModernTaraInventoryAll", "-getItem:ModernTaraItem", "-nodeReuse:false", "-nologo"])
        .timeout(ctx.timeout_or(300))
        .run()?;
    if out.timed_out {
        return Err(format!("timed out after {}s", out.ms / 1000));
    }
    let stdout = out.stdout_text();
    let parsed = stdout.find('{').and_then(|at| serde_json::from_str::<Value>(&stdout[at..]).ok());
    let Some(v) = parsed else { return Err(out.tail(2)) };
    let mut inv = parse_inventory(copy, &v);
    let stderr = out.stderr_text();
    let mut errors: Vec<&str> = stdout.lines().chain(stderr.lines()).map(str::trim).filter(|l| l.contains(": error ") || l.contains(": warning MSB")).collect();
    errors.dedup();
    if !errors.is_empty() {
        inv.failed = Some(errors.into_iter().take(2).collect::<Vec<_>>().join(" | "));
    }
    Ok(inv)
}

/// The `-getItem:ModernTaraItem` JSON as an [`Inventory`].
fn parse_inventory(copy: &Path, v: &Value) -> Inventory {
    let mut inv = Inventory::default();
    for item in v.pointer("/Items/ModernTaraItem").and_then(Value::as_array).into_iter().flatten() {
        let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
        let Some(project) = super::rel_to(copy, text("MSBuildSourceProjectFile")) else { continue };
        let key = path_key(&project);
        let identity = text("Identity");
        match text("ModernTaraKind") {
            "compile" => {
                let compiled = inv.compiled.entry(key.clone()).or_default();
                if let Some(file) = super::rel_to(copy, identity) {
                    compiled.insert(path_key(&file));
                    inv.frameworks.entry((key, path_key(&file))).or_default().insert(text("ModernTaraFramework").to_string());
                }
            }
            "assets" => {
                let path = super::rel_to(copy, identity).map_or_else(|| PathBuf::from(identity), PathBuf::from);
                inv.compiled.entry(key.clone()).or_default();
                inv.assets.entry(key).or_default().push(path);
            }
            _ => {}
        }
    }
    inv
}

/// Project names from `dotnet format`'s "Required references did not load
/// for <name> or referenced project" lines, without a `(net8.0)` suffix.
fn unloaded_projects(output: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in output.lines() {
        let Some((_, rest)) = line.split_once(UNLOADED) else { continue };
        let name = rest.split_once(" or referenced project").map_or(rest, |(n, _)| n).trim();
        let name = name.strip_suffix(')').and_then(|n| n.rsplit_once('(')).map_or(name, |(base, _)| base).trim();
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// `(project file, message)` of each "Msbuild failed when processing the
/// file '<path>' with message: <text>" line, once per file.
fn load_failures(output: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let Some((_, rest)) = line.split_once(LOAD_FAILED) else { continue };
        let (path, message) = rest.split_once("' with message: ").unwrap_or((rest.trim_end().trim_end_matches('\''), ""));
        if !path.is_empty() && !out.iter().any(|(p, _)| p == path) {
            out.push((path.to_string(), message.trim().chars().take(300).collect()));
        }
    }
    out
}

/// `dotnet format`'s exit code: 0 = clean, 2 = `--verify-no-changes` found
/// something; anything else (or none: killed) is a failed run.
fn format_exit(sub: &str, code: Option<i32>, tail: &str) -> Result<(), String> {
    if matches!(code, Some(0 | 2)) { Ok(()) } else { Err(format!("dotnet format {sub} failed (exit {code:?}): {tail}")) }
}

/// The touched projects whose reference closure holds a project `named`
/// matches; every touched project when none does (the name is not one of
/// theirs, so nothing tells which project it held back).
fn affected<'a>(projects: &'a BTreeMap<String, Vec<String>>, closures: &BTreeMap<&String, BTreeSet<String>>, named: impl Fn(&str) -> bool) -> Vec<&'a String> {
    let hit: Vec<&String> = projects.keys().filter(|p| closures.get(p).is_some_and(|c| c.iter().any(|q| named(q)))).collect();
    if hit.is_empty() { projects.keys().collect() } else { hit }
}

/// The target frameworks of `props` (`TargetFrameworks`, else `TargetFramework`),
/// without the ones only a property expansion names.
fn prop_frameworks(props: &BTreeMap<String, String>) -> Vec<String> {
    let list = props.get("TargetFrameworks").or_else(|| props.get("TargetFramework")).map_or("", String::as_str);
    list.split(';').map(str::trim).filter(|s| !s.is_empty() && !s.contains('$')).map(String::from).collect()
}

/// Whether 1-based `line` of a C# file lies inside an `#if` … `#endif` block.
fn in_conditional(text: &str, line: u32) -> bool {
    let mut depth = 0usize;
    for (n, l) in (1..).zip(text.lines()) {
        if n >= line {
            return depth > 0;
        }
        let Some(directive) = l.trim_start().strip_prefix('#') else { continue };
        let word = directive.trim_start().split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
        match word {
            "if" => depth += 1,
            "endif" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0
}

/// Style rules whose fix needs an API as well as a language version: the
/// index and range operators (`System.Index`, `System.Range`),
/// `System.Threading.Lock`, and the collection expressions that build through
/// `[CollectionBuilder]` (`Create()`, a builder). Raising `LangVersion` alone
/// does not bring those in.
const STYLE_NEEDS_API: [&str; 5] = ["IDE0056", "IDE0057", "IDE0330", "IDE0303", "IDE0304"];

/// The C# version a target framework compiles with when the project sets no
/// `LangVersion` (Microsoft's "C# language versioning" table: .NET 5+ is
/// C# major + 4, .NET Core 3.x and .NET Standard 2.1 C# 8, the rest 7.3).
fn default_lang_version(tfm: Tfm) -> String {
    match tfm {
        Tfm::Core(major, _) if major >= 5 => (major + 4).to_string(),
        Tfm::Core(3, _) | Tfm::Standard(2, 1..) => "8.0".into(),
        _ => "7.3".into(),
    }
}

/// The C# version a style rule's construct needs (its [`STYLE`] row).
fn style_csharp(rule: &str) -> Option<&'static str> {
    STYLE.iter().find(|(id, ..)| *id == rule).map(|(.., csharp)| *csharp)
}

/// Every reported rule id with its construct: [`STYLE`], then [`ANALYZERS`].
fn constructs() -> impl Iterator<Item = (&'static str, &'static str)> {
    STYLE.iter().map(|&(id, construct, _)| (id, construct)).chain(ANALYZERS.iter().copied())
}

/// A tool finding that fewer of the file's target frameworks reported than
/// compile it. On a line under `#if` (`conditional`) the others may not
/// compile it at all, so the finding stays as reported but `low`. Elsewhere
/// the fix needs what the lowest framework lacks, so it is `needs-newer`,
/// never `modern`: a pure syntax rule (IDE, no API) misses there only by the
/// framework's default C# version when the project sets no `LangVersion`
/// (`lang`), so the pin is `LangVersion`; anything else (CA1510's
/// `ArgumentNullException.ThrowIfNull` is not in netstandard2.0) pins
/// `TargetFramework`.
fn per_framework(mut f: Finding, reported: usize, frameworks: &[String], conditional: bool, lang: Option<&str>) -> Finding {
    if reported == 0 || reported >= frameworks.len() {
        return f;
    }
    if conditional {
        f.confidence = Confidence::Low;
        return f;
    }
    let mut known: Vec<(Tfm, &String)> = frameworks.iter().filter_map(|t| pins::parse_tfm(t).map(|v| (v, t))).collect();
    known.sort();
    let pick = |end: Option<&(Tfm, &String)>, fallback: Option<&String>| end.map(|(_, t)| *t).or(fallback).cloned().unwrap_or_default();
    let (lowest, highest) = (pick(known.first(), frameworks.first()), pick(known.last(), frameworks.last()));
    let counted = format!("reported for {reported} of the {} target frameworks ({})", frameworks.len(), frameworks.join(";"));
    let newest = format!("Newest stable is .NET {NEWEST_DOTNET} / C# {NEWEST_CSHARP}");
    f.kind = Kind::NeedsNewer;
    let syntax = f.rule.starts_with("IDE") && !STYLE_NEEDS_API.contains(&f.rule.as_str());
    // Only when that default is really below what the rule needs.
    let lowest_default = known.first().map(|(t, _)| default_lang_version(*t));
    let need = style_csharp(&f.rule).filter(|need| lowest_default.as_deref().and_then(pins::major_minor) < pins::major_minor(need));
    if let (true, None, Some(default), Some(need)) = (syntax, lang, lowest_default, need) {
        f.upgrade = Some(Upgrade {
            pin: "LangVersion".into(),
            from: format!("default ({default} for {lowest})"),
            to: need.into(),
            note: format!(
                "{counted}; the fix needs C# {need}, newer than the C# {default} that {lowest} compiles with by default: set <LangVersion> in the project. {newest}"
            ),
        });
    } else {
        f.upgrade = Some(Upgrade {
            pin: "TargetFramework".into(),
            from: lowest.clone(),
            to: highest,
            note: format!("{counted}; the fix needs an API or language version that {lowest} lacks. {newest}"),
        });
    }
    f
}

fn format_pass(ctx: &Ctx, dotnet: &Path, copy: &Path, sub: &str, ids: &[&str], files: &[String]) -> Result<Pass, String> {
    let mut notes = Vec::new();
    let report_dir = copy.join(format!(".modern-tara-report-{sub}"));
    // `diag` prints each workspace load failure with its project (the
    // default prints only that there were warnings).
    let mut cmd = dotnet_cmd(dotnet, copy)
        .args(["format", sub, "modern-tara.slnx", "--verify-no-changes", "--no-restore", "--verbosity", "diag", "--severity", "info", "--diagnostics"])
        .args(ids)
        .arg("--report")
        .arg(&report_dir)
        .timeout(ctx.timeout_or(600));
    // A list too long for one command line: the whole solution is formatted
    // instead (one workspace load; findings are cut to the changed lines later).
    let include_len: usize = files.iter().map(|f| crate::proc::arg_len(f.as_ref())).sum();
    let with_include = cmd.line_len() + include_len + 12 < crate::proc::MAX_LINE;
    if with_include {
        cmd = cmd.arg("--include").args(files);
    } else {
        notes.push(format!("dotnet format {sub}: the {} changed files do not fit on one command line, so it ran on the whole solution.", files.len()));
    }
    let out = cmd.run()?;
    if out.timed_out {
        return Err(format!("dotnet format {sub} timed out after {}s (raise --timeout)", out.ms / 1000));
    }
    format_exit(sub, out.code, &out.tail(3))?;
    let report_file = report_dir.join("format-report.json");
    let text = fs::read_to_string(&report_file).map_err(|e| format!("dotnet format {sub}: no report ({e}): {}", out.tail(2)))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("dotnet format {sub} report: {e}"))?;
    let findings = parse_report(copy, &v);
    let printed = format!("{}\n{}", out.stdout_text(), out.stderr_text());
    if printed.contains("Warnings were encountered while loading the workspace") {
        notes.push(format!("dotnet format {sub}: MSBuild reported warnings while loading the projects."));
    }
    Ok(Pass { findings, notes, unloaded: unloaded_projects(&printed), load_failed: load_failures(&printed) })
}

/// A finding's place and rule in a `format-report.json`: file, line, column, rule.
type ReportKey = (String, u32, u32, String);

/// The findings of a `format-report.json`, each once with the number of
/// workspace projects that reported it (a project per target framework: a
/// file of a `netstandard2.0;net10.0` project is analysed twice).
fn parse_report(copy: &Path, v: &Value) -> Vec<(Finding, usize)> {
    let table: BTreeMap<&str, &str> = constructs().collect();
    // (file, line, column, rule) → the finding and the workspace project ids that reported it.
    let mut found: BTreeMap<ReportKey, (Finding, BTreeSet<String>)> = BTreeMap::new();
    for doc in v.as_array().into_iter().flatten() {
        let Some(file) = doc.get("FilePath").and_then(Value::as_str).and_then(|p| super::rel_to(copy, p)) else { continue };
        let project = doc.pointer("/DocumentId/ProjectId/Id").and_then(Value::as_str).unwrap_or("").to_string();
        for c in doc.get("FileChanges").and_then(Value::as_array).into_iter().flatten() {
            let id = c.get("DiagnosticId").and_then(Value::as_str).unwrap_or("");
            let Some(construct) = table.get(id) else { continue };
            let num = |k: &str| c.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
            let (line, column) = (num("LineNumber"), num("CharNumber"));
            let entry = found.entry((file.clone(), line, column, id.to_string())).or_insert_with(|| {
                let raw = c.get("FormatDescription").and_then(Value::as_str).unwrap_or("");
                let text = raw.split_once(&format!("{id}: ")).map_or(raw, |(_, t)| t).trim();
                let finding = Finding {
                    stack: "csharp",
                    file: file.clone(),
                    line,
                    column,
                    rule: id.to_string(),
                    message: format!("{text} — {construct}"),
                    kind: Kind::Modern,
                    source: "tool",
                    confidence: if LOW_CONFIDENCE.contains(&id) { Confidence::Low } else { Confidence::High },
                    upgrade: None,
                };
                (finding, BTreeSet::new())
            });
            entry.1.insert(project.clone());
        }
    }
    found.into_values().map(|(f, projects)| (f, projects.len())).collect()
}

/// Apply one definite diagnostic at a time in its already-restored scratch
/// solution. Formatting unrelated lines is separated by the patch hunk filter.
pub fn patch_fixes(ctx: &Ctx, active: &[&Finding], before: &[Finding], patch: &mut crate::patch::Patch) -> Result<Vec<crate::patch::Fix>, String> {
    let mut fixes = Vec::new();
    let Some(dotnet) = &ctx.tools.dotnet else { return Ok(fixes) };
    let mut groups = BTreeMap::new();
    for f in active.iter().filter(|f| f.stack == "csharp" && f.source == "tool") {
        groups.entry((f.file.clone(), f.rule.clone())).or_insert_with(Vec::new).push(*f);
    }
    for ((file, rule), findings) in groups {
        let sub = if STYLE.iter().any(|(id, ..)| *id == rule) { "style" } else { "analyzers" };
        let copy = ctx.temp.path().join(format!("csharp-{sub}"));
        if !copy.join("modern-tara.slnx").is_file() {
            continue;
        }
        let original = ctx.change.read(std::slice::from_ref(&file))?.remove(&file).ok_or("cannot read C# patch source")?;
        crate::patch::write_under(&copy, &file, &original)?;
        let out = dotnet_cmd(dotnet, &copy)
            .args(["format", sub, "modern-tara.slnx", "--no-restore", "--verbosity", "quiet", "--severity", "info", "--diagnostics"])
            .arg(&rule)
            .arg("--include")
            .arg(&file)
            .timeout(ctx.timeout_or(600))
            .run();
        let bytes = fs::read(copy.join(&file));
        crate::patch::write_under(&copy, &file, &original)?;
        match out {
            Ok(out) if out.ok() && !out.timed_out => {
                if let Ok(bytes) = bytes {
                    for f in findings {
                        let edits = crate::patch::formatted(ctx, f, before, active, &bytes, patch)?;
                        if !edits.is_empty() {
                            fixes.push(crate::patch::Fix { finding: f.clone(), edits });
                        }
                    }
                }
            }
            _ => patch.skip(&file, format!("{rule}: dotnet format fix failed or timed out")),
        }
    }
    Ok(fixes)
}

/// Whether `dotnet --list-sdks` names an SDK of this major version or newer.
pub fn sdk_at_least(installed: &[String], major: u32) -> bool {
    installed.iter().any(|v| v.split('.').next().and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| m >= major))
}

/// Drops each IDE0090 (target-typed `new()`) finding on a file and line
/// another finding already reports at least as strongly (a low-confidence
/// one never takes a gate stop away).
fn drop_doubled_ide0090(findings: &mut Vec<Finding>) {
    let others: BTreeSet<(String, u32, bool)> = findings.iter().filter(|f| f.rule != "IDE0090").map(|f| (f.file.clone(), f.line, f.stops_gate())).collect();
    let covered = |f: &Finding, stops: bool| others.contains(&(f.file.clone(), f.line, stops));
    findings.retain(|f| f.rule != "IDE0090" || !(covered(f, true) || !f.stops_gate() && covered(f, false)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Confidence;

    fn finding(rule: &str, line: u32, source: &'static str) -> Finding {
        Finding {
            stack: "csharp",
            file: "A.cs".into(),
            line,
            column: 5,
            rule: rule.into(),
            message: String::new(),
            kind: Kind::Modern,
            confidence: Confidence::High,
            source,
            upgrade: None,
        }
    }

    #[test]
    fn only_ca1866_is_low() {
        assert_eq!(LOW_CONFIDENCE, ["CA1866"]);
        assert!(ANALYZERS.iter().any(|(id, _)| *id == "CA1866") && !LOW_CONFIDENCE.contains(&"CA1865") && !LOW_CONFIDENCE.contains(&"CA1847"));
    }

    #[test]
    fn installed_sdk_decides_the_csharp_15_note() {
        let list = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(sdk_at_least(&list(&["10.0.404", "11.0.100"]), 11));
        assert!(sdk_at_least(&list(&["12.0.100-preview.1.26101.1"]), 11));
        assert!(!sdk_at_least(&list(&["8.0.400", "10.0.404"]), 11));
        assert!(!sdk_at_least(&[], 11));
    }

    #[test]
    fn ide0090_is_dropped_where_another_finding_reports_the_line() {
        let mut v = vec![
            finding("IDE0090", 3, "tool"),
            finding("IDE0028", 3, "tool"),
            finding("IDE0090", 4, "tool"),
            finding("csharp-new-random", 4, "ast-grep"),
            finding("IDE0090", 7, "tool"),
            finding("IDE0090", 7, "tool"),
            // A low-confidence finding must not take the gate stop away.
            finding("IDE0090", 9, "tool"),
            Finding { confidence: Confidence::Low, ..finding("csharp-new-random", 9, "ast-grep") },
        ];
        drop_doubled_ide0090(&mut v);
        let left: Vec<(&str, u32)> = v.iter().map(|f| (f.rule.as_str(), f.line)).collect();
        assert_eq!(left, vec![("IDE0028", 3), ("csharp-new-random", 4), ("IDE0090", 7), ("IDE0090", 7), ("IDE0090", 9), ("csharp-new-random", 9)]);
    }

    /// `dotnet format` has no code fix for CA1863, so it never reports it
    /// (checked on SDK 10.0.404 and 11.0.100): the rule is not listed as run.
    #[test]
    fn rules_without_a_code_fix_are_not_listed() {
        assert!(!ANALYZERS.iter().any(|(id, _)| *id == "CA1863"));
    }

    #[test]
    fn unloaded_project_names() {
        let out = "  Required references did not load for App or referenced project. Run `dotnet restore` prior to formatting.\n\
                   Required references did not load for Lib(net8.0) or referenced project. Run `dotnet restore` prior to formatting.\n\
                   Required references did not load for App or referenced project.\nFormatted 0 of 3 files.\n";
        assert_eq!(unloaded_projects(out), vec!["App", "Lib"]);
        assert_eq!(unloaded_projects("Formatted 0 of 3 files.\n"), Vec::<String>::new());
        assert_eq!(project_name("src/My.App/My.App.csproj"), "My.App");
    }

    /// The tool's targets strip only the reported ids from `NoWarn` (any
    /// case, `;` or `,` lists) and chain a `CustomAfter*` file already set.
    #[test]
    fn targets_strip_reported_ids_and_chain_the_original() {
        let t = targets(Some("C:/ci/after;x.targets".into()));
        assert!(t.contains("<EnableNETAnalyzers>true</EnableNETAnalyzers>") && t.contains("<RunAnalyzers>true</RunAnalyzers>"), "{t}");
        assert!(t.contains("|CA1510|") && t.contains("(?i)") && !t.contains("CA1863"), "{t}");
        assert!(t.contains("<Import Project=\"C:/ci/after%3Bx.targets\" Condition=\"Exists('C:/ci/after%3Bx.targets')\" />"), "{t}");
        assert!(!targets(None).contains("<Import"));
        assert!(cross_targets(None).contains("Properties=\"TargetFramework=%(_ModernTaraFramework.Identity)\""));
        let g = globalconfig();
        assert!(g.contains("is_global = true\n") && g.contains("csharp_style_namespace_declarations = file_scoped:suggestion\n"), "{g}");
        assert!(g.contains("dotnet_diagnostic.IDE0161.severity = suggestion\n") && g.contains("dotnet_diagnostic.CA1510.severity = suggestion\n"), "{g}");
        assert_eq!(msbuild_path("C:\\a b\\$x@y%'*?.csproj"), "C:\\a b\\%24x%40y%25%27%2A%3F.csproj");
    }

    /// A report entry per workspace project: one finding, counted per project.
    #[test]
    fn report_entries_are_grouped_per_project() {
        let copy = Path::new("C:/T/c");
        let doc = |project: &str, line: u32, id: &str| {
            json!({"DocumentId": {"ProjectId": {"Id": project}, "Id": "d"}, "FilePath": "C:\\T\\c\\Old.cs", "FileChanges": [
                {"LineNumber": line, "CharNumber": 13, "DiagnosticId": id, "FormatDescription": format!("info {id}: text")},
                {"LineNumber": 1, "CharNumber": 1, "DiagnosticId": "CA9999", "FormatDescription": "info CA9999: not ours"}
            ]})
        };
        let v = json!([doc("p1", 7, "CA1510"), doc("p1", 1, "IDE0161"), doc("p2", 1, "IDE0161"), doc("p1", 9, "CA1866")]);
        let got: Vec<(String, u32, usize, Confidence)> = parse_report(copy, &v).into_iter().map(|(f, n)| (f.rule, f.line, n, f.confidence)).collect();
        assert_eq!(got, vec![("IDE0161".into(), 1, 2, Confidence::High), ("CA1510".into(), 7, 1, Confidence::High), ("CA1866".into(), 9, 1, Confidence::Low)]);
    }

    #[test]
    fn a_finding_some_target_frameworks_lack_needs_newer() {
        let two = ["netstandard2.0".to_string(), "net10.0".to_string()];
        let f = per_framework(finding("CA1510", 7, "tool"), 1, &two, false, None);
        assert_eq!((f.kind, f.confidence), (Kind::NeedsNewer, Confidence::High));
        let up = f.upgrade.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("TargetFramework", "netstandard2.0", "net10.0"));
        assert!(up.note.contains("1 of the 2 target frameworks (netstandard2.0;net10.0)"), "{}", up.note);
        assert!(up.note.contains("the fix needs an API or language version that netstandard2.0 lacks"), "{}", up.note);
        // Reported for every framework, or a single one: unchanged.
        assert_eq!(per_framework(finding("IDE0161", 1, "tool"), 2, &two, false, None).kind, Kind::Modern);
        assert_eq!(per_framework(finding("CA1510", 7, "tool"), 1, &two[1..], false, None).kind, Kind::Modern);
        let three = ["net10.0".to_string(), "net472".to_string(), "net8.0".to_string()];
        let up = per_framework(finding("CA1877", 3, "tool"), 1, &three, false, None).upgrade.unwrap();
        assert_eq!((up.from.as_str(), up.to.as_str()), ("net472", "net10.0"));
        let props: BTreeMap<String, String> = [("TargetFrameworks".to_string(), " netstandard2.0; net10.0 ;$(Extra)".to_string())].into();
        assert_eq!(prop_frameworks(&props), vec!["netstandard2.0", "net10.0"]);
    }

    /// A syntax-only style rule a framework misses by its default C# version
    /// pins `LangVersion` (when the project sets none); one that needs an API,
    /// a project with its own `LangVersion`, or a default already new enough
    /// pins `TargetFramework`.
    #[test]
    fn a_syntax_rule_missed_by_the_default_csharp_pins_lang_version() {
        let two = ["netstandard2.0".to_string(), "net10.0".to_string()];
        let up = per_framework(finding("IDE0161", 1, "tool"), 1, &two, false, None).upgrade.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("LangVersion", "default (7.3 for netstandard2.0)", "10"));
        assert!(up.note.contains("set <LangVersion> in the project"), "{}", up.note);
        let pin =
            |rule: &str, frameworks: &[String], lang: Option<&str>| per_framework(finding(rule, 1, "tool"), 1, frameworks, false, lang).upgrade.unwrap().pin;
        assert_eq!(pin("IDE0290", &two, None), "LangVersion");
        assert_eq!(pin("IDE0057", &two, None), "TargetFramework", "the range operator needs System.Range");
        assert_eq!(pin("IDE0330", &two, None), "TargetFramework", "System.Threading.Lock is .NET 9");
        assert_eq!(pin("IDE0161", &two, Some("latest")), "TargetFramework", "the project's own LangVersion holds for every framework");
        let modern = ["net8.0".to_string(), "net10.0".to_string()];
        assert_eq!(pin("IDE0161", &modern, None), "TargetFramework", "net8.0 already compiles C# 12");
        assert_eq!(pin("IDE0360", &modern, None), "LangVersion", "the `field` keyword is C# 14");
        let defaults: Vec<String> = ["net472", "netstandard2.0", "netstandard2.1", "netcoreapp3.1", "net5.0", "net8.0", "net10.0", "net11.0"]
            .iter()
            .map(|t| default_lang_version(pins::parse_tfm(t).unwrap()))
            .collect();
        assert_eq!(defaults, ["7.3", "7.3", "8.0", "8.0", "9", "12", "14", "15"]);
        // The version column is the one the pin uses; the construct text says the same to the reader.
        for (id, construct, csharp) in STYLE {
            assert!(!csharp.is_empty() && csharp.bytes().all(|b| b.is_ascii_digit()), "{id}: {csharp:?}");
            assert_eq!(style_csharp(id), Some(csharp), "{id}");
            assert!(construct.contains(&format!("(C# {csharp})")) || construct.contains(&format!("(C# {csharp} ")), "{id}: {construct}");
        }
        assert_eq!(style_csharp("CA1510"), None, "an analyzer rule has no C# version row");
    }

    /// A line under `#if` that fewer frameworks reported than compile the
    /// file: maybe the others do not compile it, so it is `low`, not stepped.
    #[test]
    fn a_conditional_line_some_frameworks_lack_is_low() {
        let two = ["netstandard2.0".to_string(), "net10.0".to_string()];
        let f = per_framework(finding("CA1510", 12, "tool"), 1, &two, true, None);
        assert_eq!((f.kind, f.confidence, f.upgrade.is_none()), (Kind::Modern, Confidence::Low, true));
        let all = per_framework(finding("CA1510", 12, "tool"), 2, &two, true, None);
        assert_eq!((all.kind, all.confidence), (Kind::Modern, Confidence::High), "every framework reported it");
    }

    /// A pinned SDK that is not installed: only the `sdk` section goes,
    /// `msbuild-sdks` stays (comments allowed, as the .NET host reads them).
    #[test]
    fn a_missing_sdk_pin_keeps_the_msbuild_sdks() {
        let text = "\u{feff}{\n  // pinned\n  \"sdk\": { \"version\": \"9.0.100\", \"rollForward\": \"disable\" },\n  /* project SDKs */ \"msbuild-sdks\": { \"MSTest.Sdk\": \"4.4.0\", \"x\": \"a//b\" }\n}\n";
        let kept: Value = serde_json::from_str(&without_sdk_pin(text).unwrap()).unwrap();
        assert_eq!(kept, json!({"msbuild-sdks": {"MSTest.Sdk": "4.4.0", "x": "a//b"}}));
        assert_eq!(without_sdk_pin("{ \"SDK\": { \"version\": \"9.0.100\" } }").as_deref(), Some("{}\n"));
        assert_eq!(without_sdk_pin("{ \"sdk\": { \"version\": \"9.0.100\", }, }"), None, "a trailing comma: not JSON");
    }

    #[test]
    fn lines_under_if_are_conditional() {
        let text = "class A {\n#if NET8_0_OR_GREATER\n  void M() {}\n  #  if DEBUG\n  void D() {}\n  #endif\n#else\n  void O() {}\n#endif\n  void Z() {}\n}\n";
        let inside: Vec<u32> = (1..=11).filter(|l| in_conditional(text, *l)).collect();
        assert_eq!(inside, vec![3, 4, 5, 6, 7, 8, 9]);
        assert!(!in_conditional("#region R\nx\n#endregion\n", 2));
    }

    #[test]
    fn workspace_load_failures_name_their_project() {
        let out = "Loading workspace.\n\
                   Msbuild failed when processing the file 'C:\\T\\c\\src\\App\\App.csproj' with message: boom in design-time build\n\
                   Msbuild failed when processing the file 'C:\\T\\c\\src\\App\\App.csproj' with message: again\n\
                   Msbuild failed when processing the file '/t/c/Lib/Lib.csproj'\n";
        assert_eq!(
            load_failures(out),
            vec![("C:\\T\\c\\src\\App\\App.csproj".to_string(), "boom in design-time build".to_string()), ("/t/c/Lib/Lib.csproj".to_string(), String::new())]
        );
        assert_eq!(load_failures("Warnings were encountered while loading the workspace.\n"), Vec::<(String, String)>::new());
    }

    #[test]
    fn only_exit_0_and_2_are_a_finished_format_run() {
        assert_eq!(format_exit("style", Some(0), ""), Ok(()));
        assert_eq!(format_exit("style", Some(2), ""), Ok(()));
        for code in [Some(1), Some(3), Some(-1), None] {
            let e = format_exit("analyzers", code, "tail").unwrap_err();
            assert!(e.starts_with("dotnet format analyzers failed (exit ") && e.ends_with("): tail"), "{e}");
        }
    }

    /// A project name or path no touched project's references hold says
    /// nothing about which one it held back: every touched project is affected.
    #[test]
    fn an_unknown_project_affects_every_touched_project() {
        let (app, tool) = ("src/App/App.csproj".to_string(), "tools/T/T.csproj".to_string());
        let projects: BTreeMap<String, Vec<String>> =
            [(app.clone(), vec!["src/App/A.cs".to_string()]), (tool.clone(), vec!["tools/T/T.cs".to_string()])].into();
        let closures: BTreeMap<&String, BTreeSet<String>> =
            [(&app, [app.clone(), "src/Lib/Lib.csproj".to_string()].into()), (&tool, [tool.clone()].into())].into();
        let named = |name: &str| affected(&projects, &closures, |q| project_name(q).eq_ignore_ascii_case(name)).into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(named("lib"), vec![app.clone()], "a referenced project holds back its dependents only");
        assert_eq!(named("T"), vec![tool.clone()]);
        assert_eq!(named("Elsewhere"), vec![app, tool], "the fallback");
    }

    /// Collection expressions only where the types match exactly (a looser
    /// match changes the runtime type).
    #[test]
    fn collection_expressions_need_an_exact_type_match() {
        assert!(OPTIONS.contains("dotnet_style_prefer_collection_expression = when_types_exactly_match:suggestion\n"));
        assert!(!OPTIONS.contains("loosely"));
    }

    #[test]
    fn inventory_json_by_project() {
        let copy = Path::new("C:/T/modern-tara-1-0/csharp-style");
        let v = json!({"Items": {"ModernTaraItem": [
            {"Identity": "C:\\T\\modern-tara-1-0\\csharp-style\\src\\A\\Old.cs", "ModernTaraKind": "compile", "ModernTaraFramework": "net8.0", "MSBuildSourceProjectFile": "C:\\T\\modern-tara-1-0\\csharp-style\\src\\A\\A.csproj"},
            {"Identity": "C:\\T\\modern-tara-1-0\\csharp-style\\src\\A\\obj\\project.assets.json", "ModernTaraKind": "assets", "MSBuildSourceProjectFile": "C:\\T\\modern-tara-1-0\\csharp-style\\src\\A\\A.csproj"},
            {"Identity": "D:\\build\\B\\project.assets.json", "ModernTaraKind": "assets", "MSBuildSourceProjectFile": "C:\\T\\modern-tara-1-0\\csharp-style\\B\\B.csproj"}
        ]}});
        let inv = parse_inventory(copy, &v);
        assert_eq!(inv.compiled.get(&path_key("src/A/A.csproj")).map(|s| s.iter().cloned().collect::<Vec<_>>()), Some(vec![path_key("src/A/Old.cs")]));
        assert_eq!(inv.assets.get(&path_key("src/A/A.csproj")), Some(&vec![PathBuf::from("src/A/obj/project.assets.json")]));
        assert_eq!(inv.assets.get(&path_key("B/B.csproj")), Some(&vec![PathBuf::from("D:\\build\\B\\project.assets.json")]));
        assert!(inv.compiled.contains_key(&path_key("B/B.csproj")), "a project with no compile items still answered");
        let frameworks = inv.frameworks.get(&(path_key("src/A/A.csproj"), path_key("src/A/Old.cs")));
        assert_eq!(frameworks.map(|s| s.iter().cloned().collect::<Vec<_>>()), Some(vec!["net8.0".to_string()]));
    }
}
