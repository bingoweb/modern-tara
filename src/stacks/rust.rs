//! Rust: clippy on a copy of the workspace, reporting only modern-idiom lints.
//! A second run on a copy with `rust-version` and `edition` raised finds what
//! the pins hold back (`needs-newer`). The target dir is a persistent cache
//! under the OS cache folder (`modern-tara/cache`), so only local crates rebuild.

use super::{Ctx, astgrep};
use crate::change::{self, Change};
use crate::pins::{self, NEWEST_EDITION, NEWEST_RUST};
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

/// Passed with `--force-warn` (like `MODERN_EXTRA`, `SHORTENING`, `RAISED_ONLY` and
/// `FORCE_GROUPS`), so an `#[allow]` in the code never hides them.
pub const WARN: [&str; 15] = [
    "manual_let_else",
    "uninlined_format_args",
    "unnecessary_map_or",
    "manual_split_once",
    "non_std_lazy_statics",
    "needless_range_loop",
    "manual_strip",
    "manual_div_ceil",
    "manual_abs_diff",
    "manual_is_multiple_of",
    "manual_midpoint",
    "manual_inspect",
    "manual_repeat_n",
    "duration_suboptimal_units",
    "allow_attributes",
];

/// Further lints (default or pedantic) that point at a newer std API or
/// language form. Every `manual_*` lint counts too.
pub const MODERN_EXTRA: [&str; 67] = [
    "map_unwrap_or",
    "option_map_or_none",
    "result_map_or_into_option",
    "legacy_numeric_constants",
    "io_other_error",
    "iter_kv_map",
    "match_like_matches_macro",
    "mem_replace_with_default",
    "option_as_ref_deref",
    "redundant_static_lifetimes",
    "implicit_saturating_sub",
    "implicit_saturating_add",
    "cast_abs_to_unsigned",
    "checked_conversions",
    "ref_as_ptr",
    "ptr_as_ptr",
    "ptr_cast_constness",
    "borrow_as_ptr",
    "zero_ptr",
    "cloned_instead_of_copied",
    "flat_map_option",
    "map_flatten",
    "filter_map_identity",
    "unnecessary_get_then_check",
    "get_first",
    "unwrap_or_default",
    "bool_to_int_with_if",
    "unnested_or_patterns",
    "question_mark",
    "redundant_pattern_matching",
    "chars_next_cmp",
    "chars_last_cmp",
    "byte_char_slices",
    "lines_filter_map_ok",
    "assigning_clones",
    "while_let_on_iterator",
    "obfuscated_if_else",
    "chunks_exact_to_as_chunks",
    "missing_const_for_thread_local",
    "needless_borrows_for_generic_args",
    "into_iter_on_ref",
    "elidable_lifetime_names",
    "needless_lifetimes",
    "mem_replace_option_with_none",
    "mem_replace_option_with_some",
    "unnecessary_sort_by",
    "drain_collect",
    "deprecated_cfg_attr",
    "from_str_radix_10",
    "seek_from_current",
    "seek_to_start_instead_of_rewind",
    "str_split_at_newline",
    "derivable_impls",
    "is_digit_ascii_radix",
    "bytes_nth",
    "option_filter_map",
    "result_filter_map",
    "iter_filter_is_ok",
    "iter_filter_is_some",
    "iter_cloned_collect",
    "needless_character_iteration",
    "explicit_write",
    "duration_subsec",
    "ptr_eq",
    "ptr_offset_with_cast",
    "same_item_push",
    "to_digit_is_some",
];

/// Lints (default or pedantic) that turn long code into a shorter construct.
/// Like every lint here, `high` only when clippy's suggestion is
/// `MachineApplicable` (see [`Hit::confidence`]). `manual_ok_or` and
/// `iter_kv_map` belong here too but are already kept (`manual_*`, `MODERN_EXTRA`).
/// `option_map_unit_fn` is left out: its fix is longer and clashes with `redundant_closure`.
pub const SHORTENING: [&str; 39] = [
    "filter_next",
    "map_clone",
    "explicit_counter_loop",
    "bool_comparison",
    "needless_bool",
    "unnecessary_fold",
    "iter_nth_zero",
    "len_zero",
    "single_char_pattern",
    "implicit_clone",
    "collapsible_else_if",
    "unnecessary_lazy_evaluations",
    "redundant_closure",
    "redundant_closure_for_method_calls",
    "needless_question_mark",
    "bind_instead_of_map",
    "map_identity",
    "flat_map_identity",
    "search_is_some",
    "iter_skip_next",
    "iter_next_slice",
    "needless_bool_assign",
    "single_element_loop",
    "redundant_field_names",
    "redundant_else",
    "useless_format",
    "trim_split_whitespace",
    "for_kv_map",
    "map_entry",
    "extend_with_drain",
    "explicit_auto_deref",
    "map_all_any_identity",
    "unnecessary_first_then_check",
    "unnecessary_min_or_max",
    "unnecessary_result_map_or_else",
    "unnecessary_option_map_or_else",
    "comparison_to_empty",
    "needless_splitn",
    "needless_late_init",
];

/// Style lints that are only modern when the raised run alone reports them:
/// `collapsible_if` on `if let` nesting fires only with edition 2024 and
/// Rust 1.88+ (let chains). Recorded in both runs, reported only as needs-newer.
pub const RAISED_ONLY: [&str; 1] = ["collapsible_if"];

/// Lint groups forced to warn as a whole: they hold the `manual_*` lints
/// (counted modern by name) and `incompatible_msrv`. Their other lints are
/// dropped by `is_modern_lint`.
pub const FORCE_GROUPS: [&str; 5] = ["pedantic", "style", "complexity", "perf", "suspicious"];

/// rustc's own `deprecated` lint: the item's note names its replacement.
const DEPRECATED: &str = "rustc::deprecated";

/// The lints the stack reports, as the `rules` of the JSON report.
pub fn rule_ids() -> Vec<String> {
    let clippy =
        WARN.iter().chain(&MODERN_EXTRA).chain(&SHORTENING).chain(&RAISED_ONLY).chain(&["manual_*", "incompatible_msrv"]).map(|l| format!("clippy::{l}"));
    clippy.chain([DEPRECATED.to_string()]).collect()
}

fn raised_only(name: &str) -> bool {
    RAISED_ONLY.contains(&name.trim_start_matches("clippy::"))
}

/// The Rust version `clippy::incompatible_msrv` names ("... stable since `1.80.0`").
pub fn msrv_needed(message: &str) -> Option<String> {
    let rest = &message[message.find("stable since `")? + "stable since `".len()..];
    let v = &rest[..rest.find('`')?];
    pins::rust_version(v).map(|(a, b)| format!("{a}.{b}"))
}

pub fn is_modern_lint(name: &str, message: &str) -> bool {
    let lint = name.trim_start_matches("clippy::");
    name == DEPRECATED
        || lint.starts_with("manual_")
        || WARN.contains(&lint)
        || MODERN_EXTRA.contains(&lint)
        || SHORTENING.contains(&lint)
        || ["stabilized", "stable since", "since Rust", "MSRV"].iter().any(|k| message.contains(k))
}

struct Workspace {
    /// Repo-relative root ("" = repo root).
    root: String,
    /// Changed files in it.
    files: Vec<String>,
    /// The oldest edition and `rust-version` of the touched crates: for the
    /// report only. A verdict always uses the pins of the finding's own crate
    /// (`crate_pins`).
    edition: Option<String>,
    rust_version: Option<String>,
    crates: BTreeMap<String, Value>,
    /// Pins of each touched crate.
    pins: Vec<CratePin>,
}

/// One crate's own pins.
#[derive(Clone)]
struct CratePin {
    /// Repo-relative folder of its `Cargo.toml` ("" = repo root).
    dir: String,
    name: Option<String>,
    edition: Option<String>,
    rust_version: Option<String>,
}

impl Workspace {
    /// The pins of the crate that holds `file` (repo-relative): the deepest
    /// touched crate folder above it; the workspace's oldest pins for a file
    /// no touched crate holds.
    fn crate_pins(&self, file: &str) -> CratePin {
        self.pins
            .iter()
            .filter(|c| c.dir.is_empty() || file.starts_with(&format!("{}/", c.dir)))
            .max_by_key(|c| c.dir.len())
            .cloned()
            .unwrap_or_else(|| CratePin { dir: String::new(), name: None, edition: self.edition.clone(), rust_version: self.rust_version.clone() })
    }
}

/// What the raised run changes for one crate.
struct Raise {
    edition: Option<String>,
    rust_version: Option<String>,
    edition_old: bool,
    /// Its `rust-version` is below the newest Rust.
    rv_old: bool,
    /// A `clippy.toml` `msrv` applies to it.
    msrv_file: bool,
}

/// Folders of the `clippy.toml` / `.clippy.toml` files among `sources`, each
/// with whether it sets `msrv`.
fn clippy_confs(copy: &Path, sources: &[String]) -> BTreeMap<String, bool> {
    let mut confs: BTreeMap<String, bool> = BTreeMap::new();
    for s in sources.iter().filter(|s| matches!(change::file_name(s), "clippy.toml" | ".clippy.toml")) {
        let msrv = fs::read_to_string(copy.join(s)).is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("msrv")));
        *confs.entry(change::parent(s).to_string()).or_default() |= msrv;
    }
    confs
}

impl Raise {
    /// The crate that holds `file`.
    fn of(ws: &Workspace, file: &str, confs: &BTreeMap<String, bool>, newest: &str) -> Raise {
        Raise::new(ws.crate_pins(file), confs, newest)
    }

    /// A crate's own pins; its clippy config is the nearest `clippy.toml` above it.
    fn new(own: CratePin, confs: &BTreeMap<String, bool>, newest: &str) -> Raise {
        let msrv_file = change::ancestors(&own.dir).iter().find_map(|d| confs.get(d)).copied().unwrap_or(false);
        let edition_old = own.edition.as_deref().unwrap_or("2015") < NEWEST_EDITION;
        let rv_old = own.rust_version.as_deref().and_then(pins::rust_version).is_some_and(|v| Some(v) < pins::rust_version(newest));
        Raise { edition: own.edition, rust_version: own.rust_version, edition_old, rv_old, msrv_file }
    }

    /// The raised run moves the Rust version for this crate.
    fn rust_old(&self) -> bool {
        self.rv_old || self.msrv_file
    }

    /// The Rust pin clippy compares against: a `clippy.toml` msrv wins over `rust-version`.
    fn rust_from(&self) -> String {
        if self.msrv_file { "clippy.toml msrv".into() } else { self.rust_version.clone().unwrap_or_else(|| "clippy.toml msrv".into()) }
    }

    fn edition_from(&self) -> String {
        self.edition.clone().unwrap_or_else(|| "2015".into())
    }
}

pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("rust", files.to_vec());
    report.newest("rust", NEWEST_RUST);
    report.newest("edition", NEWEST_EDITION);
    let (Some(cargo), Some(rustc)) = (ctx.tools.cargo.clone(), ctx.tools.rustc.clone()) else {
        report.skip("cargo/rustc not found: install Rust with rustup (stable toolchain, clippy component).");
        return report;
    };
    let verbose = Cmd::new(&rustc).arg("-vV").cwd(&std::env::temp_dir()).run().ok().filter(crate::proc::Output::ok).map_or_default(|o| o.stdout_text());
    let host = verbose.lines().find_map(|l| l.strip_prefix("host: ")).unwrap_or("").trim().to_string();
    let toolchain = verbose.lines().find_map(|l| l.strip_prefix("release: ")).unwrap_or("").trim().to_string();
    let clippy = super::version_line(&cargo, &["clippy", "--version"]);
    let Some(clippy) = clippy else {
        report.skip("cargo clippy not available: `rustup component add clippy`.");
        return report;
    };
    report.tool = format!("{clippy} (rustc {toolchain})");
    let newest = pins::rust_version(&toolchain).map_or_else(
        || NEWEST_RUST.to_string(),
        |(a, b)| {
            let n = pins::rust_version(NEWEST_RUST).unwrap_or((a, b));
            let v = n.max((a, b));
            format!("{}.{}", v.0, v.1)
        },
    );
    report.newest("rust", newest.clone());

    report.ran(rule_ids());
    let (workspaces, loose) = locate(ctx.change, files);
    if !loose.is_empty() {
        report.note(format!("no Cargo.toml above {} file(s); only catalogue rules ran there.", loose.len()));
    }
    for f in &loose {
        report.unscanned(f.clone(), "no Cargo.toml above it: clippy did not run (catalogue rules only)");
    }
    let mut pin_json = serde_json::Map::new();
    for ws in &workspaces {
        pin_json.insert(
            if ws.root.is_empty() { ".".into() } else { ws.root.clone() },
            json!({"edition": ws.edition, "rust-version": ws.rust_version, "crates": ws.crates}),
        );
    }
    report.pin("workspaces", Value::Object(pin_json));

    let clippy = Clippy { ctx, cargo: &cargo, rustc: &rustc, host: &host, nightly: toolchain.contains("nightly") || toolchain.contains("dev") };
    for (i, ws) in workspaces.iter().enumerate() {
        run_workspace(&clippy, &mut report, ws, i, &newest);
    }

    catalogue(ctx, &mut report, files, &workspaces, &newest);
    report
}

/// The catalogue rules over every changed .rs file, from one plain copy. They
/// are part of the scan: a missing tool or rules file, or a copy that cannot
/// be made, fails the stack instead of passing as clean.
fn catalogue(ctx: &Ctx, report: &mut StackReport, files: &[String], workspaces: &[Workspace], newest: &str) {
    let rule_ids = astgrep::rule_ids(&ctx.home, "rust-version");
    if !ctx.home.join("rules").join("rust.yml").is_file() || rule_ids.is_empty() {
        return report.fail(format!("{}: rules/rust.yml is missing or has no rust-version rule, so the catalogue rules cannot run.", ctx.home.display()));
    }
    let copy = match ctx.temp.sub("rust-catalogue") {
        Ok(d) => d,
        Err(e) => return report.fail(format!("catalogue rules: {e}")),
    };
    if let Err(e) = ctx.change.materialize(&copy, files) {
        return report.fail(format!("catalogue rules: {e}"));
    }
    match astgrep::scan(ctx, &copy, files) {
        Ok(Some(matches)) => {
            report.ran(rule_ids);
            for m in matches.into_iter().filter(|m| m.gate == "rust-version") {
                if ctx.patch {
                    astgrep::record_fix(report, &m);
                }
                // The pin of the crate that holds the file, not the workspace's oldest.
                let rv = workspaces.iter().find(|w| w.files.contains(&m.file)).and_then(|w| w.crate_pins(&m.file).rust_version);
                let below = matches!((rv.as_deref().and_then(pins::rust_version), pins::rust_version(&m.min)), (Some(have), Some(need)) if have < need);
                let note = format!("newest stable Rust is {newest}");
                report.findings.push(astgrep::to_finding("rust", m, rv.as_deref(), below, &note));
            }
        }
        Ok(None) => report.fail("ast-grep not found: the catalogue rules cannot run (install it with scripts/install-tools.ps1 or scripts/install-tools.sh)."),
        Err(e) => report.fail(e),
    }
}

#[expect(clippy::too_many_lines, reason = "one linear pipeline: copy, base run, extra passes, raised run")]
fn run_workspace(clippy: &Clippy, report: &mut StackReport, ws: &Workspace, index: usize, newest: &str) {
    let ctx = clippy.ctx;
    let label = if ws.root.is_empty() { "." } else { ws.root.as_str() };
    let sources = copy_set(ctx.change, &ws.root);
    let target_dir = super::cache_dir(&ctx.change.root, &format!("rust|{}", ws.root));
    let _ = fs::create_dir_all(&target_dir);
    // Held while the folder is in use, so the cache pruning leaves it alone
    // (a second scan of the same workspace goes on without it: cargo locks too).
    let in_use = crate::copy::lock_file(&target_dir.join(super::CACHE_LOCK)).ok();
    let _ = fs::write(target_dir.join(super::CACHE_SOURCE), format!("{}\n{}\n", ctx.change.root.display(), label));
    let started = SystemTime::now();

    let base_copy = match ctx.temp.sub(&format!("rust-{index}")) {
        Ok(d) => d,
        Err(e) => return report.fail(e),
    };
    if let Err(e) = ctx.change.materialize(&base_copy, &sources).and_then(|_| cap_configs_at_warn(&base_copy, &sources)) {
        return report.fail(e);
    }
    let names = package_names(&base_copy, &sources);
    let cwd = change::safe_join(&base_copy, &ws.root).unwrap_or_else(|| base_copy.clone());
    let mut pass = Pass { packages: narrow(&base_copy, &sources, ws), ..Pass::default() };
    let mut base = clippy.run(&base_copy, &cwd, &target_dir, false, &pass);
    if !pass.packages.is_empty() && base.as_ref().is_ok_and(|b| b.error.is_some()) {
        // A crate may build only with the features the rest of the workspace turns on.
        pass.packages.clear();
        base = clippy.run(&base_copy, &cwd, &target_dir, false, &pass);
    }
    if !pass.packages.is_empty() {
        report.note(format!("{label}: clippy checked only the touched crate(s) {}.", pass.packages.join(", ")));
    }
    let unscanned = |report: &mut StackReport, why: &str| {
        for f in &ws.files {
            report.unscanned(f.clone(), format!("clippy did not finish in {label}: {why}"));
        }
    };
    let mut base = match base {
        Ok(b) => b,
        Err(e) => {
            unscanned(report, &e);
            return report.fail(format!("{label}: {e}"));
        }
    };
    if let Some(err) = &base.error {
        unscanned(report, err);
        report.fail(format!("{label}: clippy did not finish: {err}"));
    }
    // Every pass with the files it is there for; the base run is for all of them.
    let mut passes: Vec<(Pass, Option<BTreeSet<String>>)> = vec![(pass.clone(), None)];
    if base.error.is_none() {
        let left = ws.files.iter().filter(|f| !base.compiled.contains(&path_key(f))).cloned().collect();
        passes.extend(extra_passes(clippy, report, ws, (&mut base, &pass.packages), left, (&base_copy, &cwd, &target_dir), &sources));
    }
    for mut fix in base.fixes {
        fix.finding.file = ctx.change.listed_name(change::join(&ws.root, &fix.finding.file));
        for edit in &mut fix.edits {
            edit.file = ctx.change.listed_name(change::join(&ws.root, &edit.file));
        }
        report.fixes.push(fix);
    }
    let mut seen: HashSet<(String, u32, String)> = HashSet::new();
    let confs = clippy_confs(&base_copy, &sources);
    for h in &base.hits {
        let file = ctx.change.listed_name(change::join(&ws.root, &h.file));
        seen.insert((file.clone(), h.line, h.rule.clone()));
        let own = Raise::of(ws, &file, &confs, newest);
        report.findings.extend(base_finding(h, file, &own));
    }

    // Each touched crate is judged on its own pins; the raised run happens when any of them is old.
    let crates: Vec<Raise> = ws.pins.iter().map(|c| Raise::new(c.clone(), &confs, newest)).collect();
    let edition_old = crates.iter().any(|c| c.edition_old);
    let rust_old = crates.iter().any(Raise::rust_old);
    if base.error.is_none() && (edition_old || rust_old) {
        let raised_copy = match ctx.temp.sub(&format!("rust-{index}-raised")) {
            Ok(d) => d,
            Err(e) => return report.fail(format!("{label}: raised copy: {e}")),
        };
        if let Err(e) = ctx.change.materialize(&raised_copy, &sources).and_then(|_| cap_configs_at_warn(&raised_copy, &sources)) {
            return report.fail(format!("{label}: raised copy: {e}"));
        }
        if let Err(e) = raise(&raised_copy, &sources, edition_old, rust_old, newest) {
            return report.fail(format!("{label}: raised copy: {e}"));
        }
        let cwd = change::safe_join(&raised_copy, &ws.root).unwrap_or_else(|| raised_copy.clone());
        let what = match (edition_old, rust_old) {
            (true, true) => format!("edition {NEWEST_EDITION}, rust-version {newest}"),
            (true, false) => format!("edition {NEWEST_EDITION}"),
            _ => format!("rust-version {newest}"),
        };
        for (pass, only) in &passes {
            let what = format!("{what}{}", pass.label());
            match clippy.run(&raised_copy, &cwd, &target_dir, true, pass) {
                Ok(raised) if raised.error.is_none() => {
                    let mut added = 0usize;
                    for h in &raised.hits {
                        let file = ctx.change.listed_name(change::join(&ws.root, &h.file));
                        if only.as_ref().is_some_and(|only| !only.contains(&file)) {
                            continue;
                        }
                        if seen.contains(&(file.clone(), h.line, h.rule.clone())) {
                            continue;
                        }
                        added += 1;
                        let c = Raise::of(ws, &file, &confs, newest);
                        let rust_upgrade = |note: String| Upgrade { pin: "rust-version".into(), from: c.rust_from(), to: newest.to_string(), note };
                        let edition_upgrade = |note: String| Upgrade { pin: "edition".into(), from: c.edition_from(), to: NEWEST_EDITION.into(), note };
                        let upgrade = if raised_only(&h.rule) {
                            if c.edition_old || !c.rust_old() {
                                edition_upgrade(format!(
                                    "let chains need edition 2024 and Rust 1.88+{}",
                                    if c.rv_old { format!("; also raise rust-version to 1.88+ (newest {newest})") } else { String::new() }
                                ))
                            } else {
                                rust_upgrade("let chains need Rust 1.88+".into())
                            }
                        } else if c.rust_old() {
                            rust_upgrade(if c.edition_old { format!("the raised run also used edition {NEWEST_EDITION}") } else { String::new() })
                        } else {
                            edition_upgrade(String::new())
                        };
                        report.findings.push(h.finding(file, Kind::NeedsNewer, Some(upgrade)));
                    }
                    report.note(format!("{label}: raised copy ({what}) compiled; {added} clippy finding(s) appear only there (needs-newer)."));
                }
                // The needs-newer check could not be made: a warning, not a note.
                Ok(raised) => {
                    report.warn(format!(
                        "rust: the raised copy ({what}) of {label} did not compile, so there are no needs-newer findings: {}",
                        raised.error.unwrap_or_default()
                    ));
                    report.note(format!("{label}: the raised copy ({what}) did not compile, so no needs-newer findings."));
                }
                Err(e) => report.fail(format!("{label}: raised run failed: {e}")),
            }
        }
    }
    // Another scan that holds the lock may still be reading older folders.
    if in_use.is_some() {
        prune(&target_dir, &names, started);
    }
}

/// A base-run hit as a finding: `incompatible_msrv` is needs-newer (the
/// version it names, from the pin of the crate that uses the API); a
/// raised-only lint (`collapsible_if`) is `modern` only for a `let` chain in a
/// crate that can already use one.
fn base_finding(h: &Hit, file: String, own: &Raise) -> Option<Finding> {
    if h.rule == "clippy::incompatible_msrv"
        && let Some(to) = msrv_needed(&h.message)
    {
        let upgrade =
            Upgrade { pin: "rust-version".into(), from: own.rust_from(), to: to.clone(), note: format!("the code already uses an API stable since Rust {to}") };
        return Some(h.finding(file, Kind::NeedsNewer, Some(upgrade)));
    }
    if raised_only(&h.rule) {
        // `collapsible_if` fired in the base run: for a `let` chain that means
        // let chains (edition 2024, Rust 1.88) work in this crate now, so the
        // old nesting is `modern`. A plain nested `if` is only a style lint.
        let ready = !own.edition_old && own.rust_version.as_deref().and_then(pins::rust_version).is_none_or(|v| v >= (1, 88));
        return (h.let_chain && ready).then(|| h.finding(file, Kind::Modern, None));
    }
    Some(h.finding(file, Kind::Modern, None))
}

/// Whether a clippy message's suggestion (the `~` lines of the rendered
/// `collapse nested if block` help) writes a `let` chain: `if let x = y` /
/// `&& let`. A `let` statement inside the block shows only as context.
fn suggests_let_chain(message: &Value) -> bool {
    let rendered = message.get("rendered").and_then(Value::as_str).unwrap_or("");
    let Some((_, help)) = rendered.split_once("help: collapse nested if block") else { return false };
    help.lines().filter_map(|l| l.split_once(" ~ ")).any(|(_, text)| text.contains("if let ") || text.contains("&& let "))
}

struct Hit {
    /// Relative to the workspace root.
    file: String,
    line: u32,
    column: u32,
    rule: String,
    message: String,
    /// Clippy's suggestion came with it and all of it is `MachineApplicable`.
    machine_applicable: bool,
    /// A `RAISED_ONLY` lint whose suggestion writes a `let` chain.
    let_chain: bool,
}

impl Hit {
    fn finding(&self, file: String, kind: Kind, upgrade: Option<Upgrade>) -> Finding {
        Finding {
            stack: "rust",
            file,
            line: self.line,
            column: self.column,
            rule: self.rule.clone(),
            message: self.message.clone(),
            kind,
            source: "tool",
            confidence: self.confidence(),
            upgrade,
        }
    }

    /// `high` only when clippy's suggestion is `MachineApplicable` (what
    /// `cargo clippy --fix` applies on its own), for every lint; a lint with
    /// no suggestion, or one a human must check (`MaybeIncorrect`,
    /// `HasPlaceholders`), is `low`. `allow_attributes` is always `low`: its
    /// `#[allow]` → `#[expect]` fix breaks `-D warnings` wherever a `cfg`
    /// (another target or feature) hides the code the lint would fire on.
    /// `rustc::deprecated` is too: the replacement may need a newer Rust than
    /// the crate's `rust-version`, which rustc does not look at.
    fn confidence(&self) -> Confidence {
        let always_low = ["clippy::allow_attributes", DEPRECATED].contains(&self.rule.as_str());
        if self.machine_applicable && !always_low { Confidence::High } else { Confidence::Low }
    }
}

struct ClippyRun {
    hits: Vec<Hit>,
    fixes: Vec<crate::patch::Fix>,
    /// First compile error, if the build did not succeed.
    error: Option<String>,
    /// The files of the copy that went into a crate this run compiled
    /// ([`path_key`] of their repo-relative names), as rustc's dep-info lists them.
    compiled: HashSet<String>,
}

/// What one clippy run covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Pass {
    /// The packages to name with `-p`; empty for the whole workspace.
    packages: Vec<String>,
    all_features: bool,
    /// Another target than the host's (`--target`).
    target: Option<String>,
}

impl Pass {
    /// `, all features, target x`; empty for the base run.
    fn label(&self) -> String {
        let target = self.target.as_ref().map_or_default(|t| format!(", target {t}"));
        format!("{}{target}", if self.all_features { ", all features" } else { "" })
    }
}

/// The toolchain every run of the stack uses.
struct Clippy<'a> {
    ctx: &'a Ctx<'a>,
    cargo: &'a Path,
    rustc: &'a Path,
    host: &'a str,
    /// Whether the toolchain takes `-Z` flags.
    nightly: bool,
}

/// `path` as a key: letter case folded where file systems ignore it.
fn path_key(path: &str) -> String {
    if change::CASE_BLIND_PATHS { change::fold_case(path) } else { path.to_string() }
}

/// `cfg(..)` / `cfg_attr(..)` conditions, up to the end of their line.
static CFG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bcfg(?:_attr|_select)?\s*!?\s*[({][^\n]*(?:\n[^\n]*){0,3}").unwrap());

/// The OS families, in the order they are tried, with the words a `cfg` that
/// picks their code uses (`not(windows)` is code for the other two).
const FAMILIES: [(&str, &[&str]); 3] =
    [("linux", &["linux", "unix", "windows"]), ("darwin", &["macos", "darwin", "apple", "unix", "windows"]), ("windows", &["windows", "unix"])];

/// The OS families other than the host's that the `cfg`s in `text` speak of.
fn other_families(text: &str, host: &str) -> Vec<&'static str> {
    let conditions: Vec<&str> = CFG.find_iter(text).map(|m| m.as_str()).collect();
    let named = |words: &[&str]| conditions.iter().any(|c| words.iter().any(|w| c.contains(w)));
    FAMILIES.iter().filter(|(family, words)| !host.contains(family) && named(words)).map(|(family, _)| *family).collect()
}

/// The installed target to check `family`'s code for: the host's processor
/// first, then GNU before musl.
fn target_of<'a>(installed: &'a [String], family: &str, host: &str) -> Option<&'a String> {
    let arch = host.split('-').next().unwrap_or("");
    installed.iter().filter(|t| t.contains(family)).min_by_key(|t| (!t.starts_with(&format!("{arch}-")), t.contains("musl"), t.len()))
}

/// Whether some clippy run could compile `file`: cargo finds it by its place
/// (right in `tests/`, `examples/`, `benches/` or `src/bin/`, or a `main.rs`), or `text`, the [`path_key`] of all
/// sources and manifests, holds its module's name (`mod name`, `#[path]`, a macro's argument).
fn can_be_reached(file: &str, text: &str) -> bool {
    let name = change::file_name(file);
    let stem = name.trim_suffix(".rs");
    let module = if stem == "mod" { change::file_name(change::parent(file)) } else { stem };
    let placed = matches!(change::file_name(change::parent(file)), "tests" | "examples" | "benches" | "bin");
    let named = |word: &str| {
        let word = path_key(word);
        let word = word.as_str();
        text.match_indices(word).any(|(at, _)| {
            let part = |c: char| c.is_alphanumeric() || c == '_';
            !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part)
        })
    };
    placed || matches!(stem, "main" | "lib" | "build") || named(module)
}

/// The targets whose standard library the toolchain in `sysroot` holds.
fn installed_targets(sysroot: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(sysroot.join("lib").join("rustlib")) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().filter(|e| e.path().join("lib").is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    names
}

/// rustup's name of the toolchain in `sysroot` (`<rustup home>/toolchains/<name>`).
fn toolchain_name(sysroot: &Path) -> Option<&str> {
    let folder = sysroot.parent()?.file_name()?;
    if folder == "toolchains" { sysroot.file_name()?.to_str() } else { None }
}

/// The changed files the base run compiled into nothing (`left`): behind a
/// feature, another OS's `cfg`, or reached by no `mod`. More clippy runs with
/// all features, then for installed targets of the OS families the sources
/// speak of, check what they can; their findings on those files join `base`.
/// They cover what the base run covered (`packages`); while files are left, a
/// run that fails is tried once more over the touched crates or the whole workspace, the other
/// of the two. One that still fails is no error (its features may exclude each
/// other), and whatever no run compiled is unscanned with that reason, never
/// clean. Returns the runs that compiled a file, with those files.
fn extra_passes(
    clippy: &Clippy,
    report: &mut StackReport,
    ws: &Workspace,
    (base, packages): (&mut ClippyRun, &[String]),
    left: BTreeSet<String>,
    (copy, cwd, target_dir): (&Path, &Path, &Path),
    sources: &[String],
) -> Vec<(Pass, Option<BTreeSet<String>>)> {
    let mut done = Vec::new();
    if left.is_empty() {
        return done;
    }
    let touched: Vec<String> = ws.pins.iter().map(|c| c.name.clone()).collect::<Option<_>>().unwrap_or_default();
    let other = if packages.is_empty() { touched } else { Vec::new() };
    let read = |file: &String| fs::read_to_string(copy.join(file)).unwrap_or_default();
    let manifest = |c: &CratePin| read(&change::join(&c.dir, "Cargo.toml")).parse::<toml::Table>().ok();
    let featured = ws.pins.iter().filter_map(manifest).any(|t| t.contains_key("features") || has_optional(&t));
    let inside = |file: &str| ws.pins.iter().any(|c| c.dir.is_empty() || file.starts_with(&format!("{}/", c.dir)));
    let code: String = sources.iter().filter(|s| change::extension(s) == "rs" && inside(s)).map(|s| read(s) + "\n").collect();
    // A file nothing names cannot be reached by any run: no build for it.
    let all: String = sources.iter().filter(|s| matches!(change::extension(s).as_str(), "rs" | "toml")).map(|s| path_key(&read(s)) + "\n").collect();
    let (mut left, unnamed): (BTreeSet<String>, BTreeSet<String>) = left.into_iter().partition(|f| can_be_reached(f, &all));
    let families = if left.is_empty() { Vec::new() } else { other_families(&code, clippy.host) };
    let sysroot = if families.is_empty() { None } else { clippy.sysroot() };
    let installed = sysroot.as_deref().map_or_default(installed_targets);

    let pass = |all_features: bool, target: Option<&String>| Pass { packages: packages.to_vec(), all_features, target: target.cloned() };
    let mut passes = Vec::new();
    if featured {
        passes.push(pass(true, None));
    }
    for target in families.iter().filter_map(|f| target_of(&installed, f, clippy.host)) {
        passes.push(pass(false, Some(target)));
        if featured {
            passes.push(pass(true, Some(target)));
        }
    }
    let mut failed = String::new();
    let mut queue = VecDeque::from(passes);
    while let Some(pass) = queue.pop_front() {
        if left.is_empty() {
            break;
        }
        let run = clippy.run(copy, cwd, target_dir, false, &pass);
        if let Err(why) | Ok(ClippyRun { error: Some(why), .. }) = &run {
            let _ = write!(failed, "; the extra clippy run{} failed: {}", pass.label(), why.lines().next().unwrap_or_default());
            if pass.packages == packages && other != packages {
                queue.push_front(Pass { packages: other.clone(), ..pass.clone() });
            }
        }
        // A run that failed has still checked the crates that compiled.
        let Ok(run) = run else { continue };
        let found: BTreeSet<String> = left.iter().filter(|f| run.compiled.contains(&path_key(f))).cloned().collect();
        if found.is_empty() {
            continue;
        }
        left.retain(|f| !found.contains(f));
        let keep = |file: &str| found.contains(&clippy.ctx.change.listed_name(change::join(&ws.root, file)));
        base.hits.extend(run.hits.into_iter().filter(|h| keep(&h.file)));
        base.fixes.extend(run.fixes.into_iter().filter(|f| keep(&f.finding.file)));
        report.note(format!("{} file(s) the default build leaves out were checked by an extra clippy run{}.", found.len(), pass.label()));
        done.push((pass, Some(found)));
    }
    let absent: Vec<&str> = families.iter().copied().filter(|f| target_of(&installed, f, clippy.host).is_none()).collect();
    let hint = if absent.is_empty() {
        String::new()
    } else {
        // The scan's own toolchain, which a `rust-toolchain.toml` does not change.
        let toolchain = sysroot.as_deref().and_then(toolchain_name).map_or_default(|t| format!(" --toolchain {t}"));
        format!("; to check code for {}, install that target's standard library with `rustup target add{toolchain} <target>`", absent.join(" or "))
    };
    for f in unnamed {
        report.unscanned(f, "clippy did not compile it: nothing in the workspace names it, so no `mod` reaches it (catalogue rules only)");
    }
    for f in left {
        report.unscanned(
            f,
            format!("clippy did not compile it: no `mod` reaches it, or a feature, target or other `cfg` leaves it out (catalogue rules only){failed}{hint}"),
        );
    }
    done
}

/// `--cap-lints <level>` up to the level, as rustflags spell it: one item or
/// two of a list, part of one string, or parted by cargo's `\x1f`.
static CAP_LINTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(--cap-lints(?:=|\x1f|\s+|["']\s*,\s*["']))\w+"#).unwrap());

/// `flags` with every `--cap-lints` at `warn`, the level the scan itself uses.
fn cap_at_warn(flags: &str) -> String {
    CAP_LINTS.replace_all(flags, "${1}warn").into_owned()
}

/// Sets `--cap-lints` in the copy's cargo configs to `warn`: rustc obeys the
/// first one it gets, so `rustflags = ["--cap-lints", "allow"]` would turn every
/// finding off. Other flags stay (a `--cfg` can decide what compiles).
fn cap_configs_at_warn(copy: &Path, sources: &[String]) -> Result<(), String> {
    for s in sources.iter().filter(|s| s.starts_with(".cargo/config") || s.contains("/.cargo/config")) {
        let path = copy.join(s);
        let Ok(text) = fs::read_to_string(&path) else { continue };
        if CAP_LINTS.is_match(&text) {
            fs::write(&path, cap_at_warn(&text)).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// The sources ([`path_key`]) of one `compiler-artifact` message of cargo; none
/// for a registry crate, which holds no changed file.
fn compiled_sources(copy: &Path, cwd: &Path, artifact: &Value) -> HashSet<String> {
    if artifact.get("manifest_path").and_then(Value::as_str).and_then(|p| super::rel_to(copy, p)).is_none() {
        return HashSet::new();
    }
    let names = artifact.get("filenames").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let mut sources = HashSet::new();
    for info in names.flat_map(|f| dep_info(Path::new(f))) {
        let text = fs::read_to_string(&info).unwrap_or_default();
        // Relative to the workspace root, where cargo starts rustc.
        sources.extend(dep_info_sources(&text).filter_map(|s| super::rel_to(copy, &cwd.join(s).to_string_lossy())).map(|s| path_key(&s)));
    }
    sources
}

/// The dep-info files (`*.d`) rustc wrote for an artifact cargo names: next to
/// it under its own name, without the `lib` of a library. A build script's
/// program is renamed, so there every `.d` of its folder (its own) counts.
fn dep_info(artifact: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (artifact.parent(), artifact.file_stem().and_then(|s| s.to_str())) else { return Vec::new() };
    let named: Vec<PathBuf> =
        [Some(stem), stem.strip_prefix("lib")].into_iter().flatten().map(|s| dir.join(format!("{s}.d"))).filter(|p| p.is_file()).collect();
    if !named.is_empty() || !stem.starts_with("build") {
        return named;
    }
    fs::read_dir(dir).map_or_default(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "d")).collect())
}

/// The sources a dep-info file lists: it ends with one `<path>:` line for
/// each, a space in a path written as `\ `.
fn dep_info_sources(text: &str) -> impl Iterator<Item = String> {
    text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.strip_suffix(':')).map(|l| l.replace("\\ ", " "))
}

/// `#[path = ..]`, also inside a `cfg_attr` over several lines, and `include!`.
static FOREIGN_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)#\s*!?\s*\[\s*path\b|cfg_attr.{0,400}?\bpath\s*=|\binclude\s*!").unwrap());

/// The packages to name with `-p`: the touched crates, when the rest of a
/// workspace cannot change what clippy sees in them; empty for `--workspace`.
/// Every scan compiles the workspace's crates afresh (its copy is new), so
/// leaving out the untouched ones is most of a large workspace's time.
///
/// The whole workspace is checked when another member could turn code on in
/// a touched crate (it has `[features]` or an optional dependency) or compile
/// one of its files as its own (`#[path]`, `include!`, a target `path` in
/// another crate's folder, a crate inside another one's `src` or `examples`):
/// a file must never go unseen without a word.
fn narrow(copy: &Path, sources: &[String], ws: &Workspace) -> Vec<String> {
    let crates: HashSet<&str> = sources.iter().filter(|s| change::file_name(s) == "Cargo.toml").map(|s| change::parent(s)).collect();
    // A file is its nearest crate's, also where one crate lies inside another.
    let owner = |file: &str| change::ancestors(change::parent(file)).into_iter().find(|d| crates.contains(d.as_str()));
    let touched = |file: &str| owner(file).is_some_and(|d| ws.pins.iter().any(|c| c.dir == d));
    let others: Vec<&String> = sources.iter().filter(|s| !touched(s)).collect();
    if !others.iter().any(|s| change::file_name(s) == "Cargo.toml" && change::parent(s) != ws.root) {
        return Vec::new();
    }
    let read = |file: &str| fs::read_to_string(copy.join(file));
    let table = |file: &str| read(file).ok().and_then(|t| t.parse::<toml::Table>().ok());
    let own_code_only = ws.pins.iter().all(|c| table(&change::join(&c.dir, "Cargo.toml")).is_some_and(|t| !t.contains_key("features") && !has_optional(&t)));
    let reaches_in = |file: &str| match change::file_name(file) {
        "Cargo.toml" => table(file).is_none_or(|t| {
            let dir = change::parent(file);
            let auto = ["src", "examples", "tests", "benches"].map(|d| format!("{}/", change::join(dir, d)));
            ws.pins.iter().any(|c| auto.iter().any(|a| format!("{}/", c.dir).starts_with(a.as_str())))
                || target_paths(&t).into_iter().any(|p| {
                    let p = p.replace('\\', "/");
                    p.contains("..") || Path::new(&p).is_absolute() || owner(&change::join(dir, p.trim_start_matches("./"))).is_none_or(|d| d != dir)
                })
        }),
        name if change::extension(name) == "rs" => read(file).map_or(true, |t| FOREIGN_FILE.is_match(&t)),
        _ => false,
    };
    if !own_code_only || others.iter().any(|s| reaches_in(s)) {
        return Vec::new();
    }
    ws.pins.iter().map(|c| c.name.clone()).collect::<Option<Vec<_>>>().unwrap_or_default()
}

/// Whether a manifest has an optional dependency (a feature of its own name).
fn has_optional(manifest: &toml::Table) -> bool {
    let in_section = |section: &toml::Table| {
        ["dependencies", "build-dependencies", "build_dependencies"]
            .iter()
            .filter_map(|k| section.get(*k)?.as_table())
            .flat_map(toml::Table::values)
            .any(|d| d.get("optional").and_then(toml::Value::as_bool) == Some(true))
    };
    in_section(manifest) || manifest.get("target").and_then(toml::Value::as_table).is_some_and(|t| t.values().filter_map(toml::Value::as_table).any(in_section))
}

/// The files a manifest names for its targets and its build script.
fn target_paths(manifest: &toml::Table) -> Vec<&str> {
    let mut paths: Vec<&str> = manifest.get("package").and_then(|p| p.get("build")).and_then(toml::Value::as_str).into_iter().collect();
    for target in ["lib", "bin", "example", "test", "bench"].iter().filter_map(|k| manifest.get(*k)) {
        let one_or_more = target.as_array().map_or_else(|| std::slice::from_ref(target), Vec::as_slice);
        paths.extend(one_or_more.iter().filter_map(|t| t.get("path")?.as_str()));
    }
    paths
}

/// The arguments of `cargo clippy` for `pass`. The raised run passes `--ignore-rust-version`:
/// its manifests name the newest Rust, which cargo refuses ("requires rustc
/// 1.101") on an older toolchain. After `--`, `--force-warn` (stable) makes
/// every lint we report show whatever `#[allow]`/`#[expect]` or `deny` says,
/// and `--cap-lints warn` keeps a deny-by-default lint (clippy's `correctness`
/// group, which `FORCE_GROUPS` leaves out) from becoming a build error that
/// would leave the files unscanned. A real compile error stays an error.
fn clippy_args(ignore_rust_version: bool, pass: &Pass) -> Vec<String> {
    let mut args: Vec<String> = ["clippy", "--message-format=json", "--all-targets", "--keep-going", "--color", "never"].map(String::from).into();
    if pass.packages.is_empty() {
        args.push("--workspace".into());
    }
    for package in &pass.packages {
        args.extend(["-p".into(), package.clone()]);
    }
    if pass.all_features {
        args.push("--all-features".into());
    }
    if let Some(target) = &pass.target {
        args.extend(["--target".into(), target.clone()]);
    }
    if ignore_rust_version {
        args.push("--ignore-rust-version".into());
    }
    args.extend(["--", "--cap-lints", "warn"].map(String::from));
    for lint in FORCE_GROUPS.iter().chain(&WARN).chain(&MODERN_EXTRA).chain(&SHORTENING).chain(&RAISED_ONLY).chain(&["incompatible_msrv"]) {
        args.push("--force-warn".into());
        args.push(format!("clippy::{lint}"));
    }
    args.extend(["--force-warn", "deprecated"].map(String::from));
    args
}

/// The value a scan gives an environment variable that holds compiler flags
/// (`RUSTFLAGS` in its spellings), `None` for any other variable. The flags
/// stay, since a `--cfg` decides what compiles, but `--cap-lints allow` would turn
/// every lint off and `-D warnings` make an old construct a build error, so the
/// cap is always `warn`. `-Z` flags go unless the scan's own toolchain is a
/// `nightly`: they are for the one `rust-toolchain.toml` names.
fn compiler_flags(key: &str, value: &str, nightly: bool) -> Option<String> {
    let key = key.to_ascii_uppercase();
    let encoded = key == "CARGO_ENCODED_RUSTFLAGS";
    let plain = matches!(key.as_str(), "RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS") || (key.starts_with("CARGO_TARGET_") && key.ends_with("_RUSTFLAGS"));
    if !encoded && !plain {
        return None;
    }
    let mut items: Vec<&str> = if encoded { value.split('\x1f').collect() } else { value.split_whitespace().collect() };
    items.retain(|i| !i.is_empty());
    let mut flags = Vec::new();
    let mut rest = items.into_iter();
    while let Some(item) = rest.next() {
        if nightly || !item.starts_with("-Z") {
            flags.push(item);
        } else if item == "-Z" {
            rest.next();
        }
    }
    let separator = if encoded { "\x1f" } else { " " };
    let kept = cap_at_warn(&flags.join(separator));
    Some(if kept.is_empty() || CAP_LINTS.is_match(&kept) { kept } else { [&kept, "--cap-lints", "warn"].join(separator) })
}

/// Why a cargo run is no whole result, if it is not: cargo ends every build
/// with a `build-finished` message, and without it nothing says so.
fn unfinished(finished_ok: Option<bool>, exit_ok: bool, tail: String) -> Option<String> {
    match finished_ok {
        Some(true) => None,
        None if exit_ok => Some("cargo printed no build-finished message".into()),
        _ => Some(tail),
    }
}

impl Clippy<'_> {
    fn sysroot(&self) -> Option<PathBuf> {
        let out = Cmd::new(self.rustc).args(["--print", "sysroot"]).cwd(&std::env::temp_dir()).run().ok().filter(crate::proc::Output::ok)?;
        Some(PathBuf::from(out.stdout_text().trim()))
    }

    /// One `cargo clippy` run of `pass` in `cwd`, the workspace root in `copy`.
    fn run(&self, copy: &Path, cwd: &Path, target_dir: &Path, ignore_rust_version: bool, pass: &Pass) -> Result<ClippyRun, String> {
        let ctx = self.ctx;
        let mut cmd = Cmd::new(self.cargo)
            .args(clippy_args(ignore_rust_version, pass))
            .cwd(cwd)
            .env("CARGO_TARGET_DIR", target_dir)
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_TERM_COLOR", "never")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .timeout(ctx.timeout_or(900));
        // Flags from the caller's environment could turn lints off, and so could another clippy.toml.
        cmd = cmd.env_remove("CLIPPY_CONF_DIR");
        for (key, value) in std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))) {
            if let Some(flags) = compiler_flags(&key, &value, self.nightly) {
                cmd = cmd.env(&key, flags);
            }
        }
        if self.host.ends_with("-msvc") {
            // A user-wide CC (MinGW gcc) breaks MSVC links of crates with C code.
            cmd = cmd.env_remove("CC").env_remove("CXX");
        }
        let out = cmd.run()?;
        if out.timed_out {
            return Err(format!("cargo clippy timed out after {}s (raise --timeout)", out.ms / 1000));
        }
        let mut hits = Vec::new();
        let mut fixes = Vec::new();
        let mut error: Option<String> = None;
        let mut finished_ok = None;
        let mut compiled = HashSet::new();
        for line in out.stdout_text().lines().filter(|l| l.starts_with('{')) {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            match v.get("reason").and_then(Value::as_str) {
                Some("build-finished") => finished_ok = v.get("success").and_then(Value::as_bool),
                Some("compiler-artifact") => compiled.extend(compiled_sources(copy, cwd, &v)),
                Some("compiler-message") => {
                    let Some(msg) = v.get("message") else { continue };
                    let level = msg.get("level").and_then(Value::as_str).unwrap_or("");
                    let code = msg.pointer("/code/code").and_then(Value::as_str).unwrap_or("");
                    let text = msg.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                    let span =
                        msg.get("spans").and_then(Value::as_array).and_then(|s| s.iter().find(|x| x.get("is_primary").and_then(Value::as_bool) == Some(true)));
                    let place = span.and_then(|s| {
                        let file = super::rel_to(cwd, s.get("file_name")?.as_str()?)?;
                        let n = |k: &str| s.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
                        Some((file, n("line_start")?, n("column_start")?))
                    });
                    if level == "error" && !code.starts_with("clippy::") {
                        if error.is_none() {
                            let at = place.as_ref().map_or_default(|(f, l, _)| format!(" at {f}:{l}"));
                            error = Some(format!("{text}{at}"));
                        }
                        continue;
                    }
                    let code = if code == "deprecated" { DEPRECATED } else { code };
                    if !(code.starts_with("clippy::") || code == DEPRECATED) || !(is_modern_lint(code, &text) || raised_only(code)) {
                        continue;
                    }
                    if span.is_some_and(|s| !in_the_source(code, s)) {
                        continue;
                    }
                    if let Some((file, line, column)) = place {
                        let machine_applicable = machine_applicable(msg);
                        let let_chain = raised_only(code) && suggests_let_chain(msg);
                        let hit = Hit { file, line, column, rule: code.to_string(), message: text, machine_applicable, let_chain };
                        if ctx.patch && hit.confidence() == Confidence::High {
                            let spans =
                                msg.get("children").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("spans")?.as_array()).flatten();
                            let edits: Option<Vec<_>> = spans
                                .filter(|s| s.get("suggested_replacement").is_some_and(|v| !v.is_null()))
                                .map(|s| {
                                    if s.get("suggestion_applicability")?.as_str()? != "MachineApplicable" {
                                        return None;
                                    }
                                    Some(crate::patch::Edit {
                                        file: super::rel_to(cwd, s.get("file_name")?.as_str()?)?,
                                        start: usize::try_from(s.get("byte_start")?.as_u64()?).ok()?,
                                        end: usize::try_from(s.get("byte_end")?.as_u64()?).ok()?,
                                        text: s.get("suggested_replacement")?.as_str()?.into(),
                                    })
                                })
                                .collect();
                            if let Some(edits) = edits.filter(|e| !e.is_empty()) {
                                fixes.push(crate::patch::Fix { finding: hit.finding(hit.file.clone(), Kind::Modern, None), edits });
                            }
                        }
                        hits.push(hit);
                    }
                }
                _ => {}
            }
        }
        if error.is_none() || finished_ok.is_none() {
            error = unfinished(finished_ok, out.ok(), out.tail(3)).or(error);
        }
        Ok(ClippyRun { hits, fixes, error, compiled })
    }
}

/// Lints whose construct always holds this character. `--force-warn` also
/// reports them in code a derive or attribute macro generated under its own
/// `#[allow]`, at the place of the type or name the macro was given.
const HOLDS: [(&str, char); 3] = [("redundant_closure", '|'), ("redundant_closure_for_method_calls", '|'), ("needless_question_mark", '?')];

/// Whether the source a message points at (a `spans[]` entry) can hold the
/// lint's construct; if not, a macro wrote it and there is nothing to change.
fn in_the_source(lint: &str, span: &Value) -> bool {
    let Some((_, needed)) = HOLDS.iter().find(|(name, _)| *name == lint.trim_start_matches("clippy::")) else { return true };
    let Some(lines) = span.get("text").and_then(Value::as_array).filter(|l| !l.is_empty()) else { return true };
    lines.iter().any(|l| {
        let column = |key: &str| l.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(1).saturating_sub(1);
        let (from, to) = (column("highlight_start"), column("highlight_end"));
        l.get("text").and_then(Value::as_str).unwrap_or("").chars().skip(from).take(to.saturating_sub(from)).any(|c| c == *needed)
    })
}

/// Whether a clippy message carries a suggestion and every part of it is
/// `MachineApplicable` (`children[].spans[].suggestion_applicability`): one
/// `MaybeIncorrect` part makes the fix one a human must check.
fn machine_applicable(message: &Value) -> bool {
    let spans = message.get("children").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("spans")?.as_array()).flatten();
    let mut applicability = spans.filter_map(|s| s.get("suggestion_applicability")?.as_str()).peekable();
    applicability.peek().is_some() && applicability.all(|a| a == "MachineApplicable")
}

/// Workspaces holding the changed files, and files with no manifest above.
fn locate(change: &Change, files: &[String]) -> (Vec<Workspace>, Vec<String>) {
    let mut by_root: BTreeMap<String, Workspace> = BTreeMap::new();
    let mut loose = Vec::new();
    for f in files {
        let Some(manifest) = change::ancestors(change::parent(f)).into_iter().map(|d| change::join(&d, "Cargo.toml")).find(|m| change.exists(m)) else {
            loose.push(f.clone());
            continue;
        };
        let crate_dir = change::parent(&manifest).to_string();
        let text = change.read_text(&manifest).unwrap_or_default();
        let own = pins::cargo_pins(&text, None).unwrap_or_default();
        let mut root = crate_dir.clone();
        let mut root_text: Option<String> = None;
        if !own.is_workspace {
            for dir in change::ancestors(&crate_dir).into_iter().skip(1) {
                let candidate = change::join(&dir, "Cargo.toml");
                if !change.exists(&candidate) {
                    continue;
                }
                let t = change.read_text(&candidate).unwrap_or_default();
                if let Ok(p) = pins::cargo_pins(&t, None)
                    && p.is_workspace
                {
                    let rel = crate_dir.trim_prefix(format!("{dir}/").as_str());
                    let rel = if dir.is_empty() { crate_dir.as_str() } else { rel };
                    if pins::is_member(&p, rel) {
                        root = dir;
                        root_text = Some(t);
                    }
                    break;
                }
            }
        }
        let pins = pins::cargo_pins(&text, root_text.as_deref()).unwrap_or_default();
        let ws = by_root.entry(root.clone()).or_insert_with(|| Workspace {
            root: root.clone(),
            files: Vec::new(),
            edition: None,
            rust_version: None,
            crates: BTreeMap::new(),
            pins: Vec::new(),
        });
        ws.files.push(f.clone());
        let crate_name = pins.name.clone().unwrap_or_else(|| crate_dir.clone());
        ws.crates.insert(crate_name, json!({"manifest": manifest, "edition": pins.edition, "rust-version": pins.rust_version}));
        if !ws.pins.iter().any(|c| c.dir == crate_dir) {
            ws.pins.push(CratePin { dir: crate_dir.clone(), name: pins.name.clone(), edition: pins.edition.clone(), rust_version: pins.rust_version.clone() });
        }
        // The oldest pins of the touched crates, for the report only.
        let edition = pins.edition.clone().unwrap_or_else(|| "2015".into());
        if ws.edition.as_ref().is_none_or(|e| edition < *e) {
            ws.edition = Some(edition);
        }
        if let Some(rv) = pins.rust_version
            && ws.rust_version.as_deref().and_then(pins::rust_version).is_none_or(|have| pins::rust_version(&rv).is_some_and(|v| v < have))
        {
            ws.rust_version = Some(rv);
        }
    }
    (by_root.into_values().collect(), loose)
}

/// Files to copy for a workspace: everything under its root, plus path
/// dependencies outside it. Toolchain pins stay out (no rustup installs).
fn copy_set(change: &Change, root: &str) -> Vec<String> {
    let mut dirs: BTreeSet<String> = BTreeSet::from([root.to_string()]);
    let mut queue = vec![root.to_string()];
    while let Some(dir) = queue.pop() {
        for manifest in change.under(&dir, |p| change::file_name(p) == "Cargo.toml") {
            let Some(text) = change.read_text(&manifest) else { continue };
            for dep in path_dependencies(&text) {
                let joined = change::join(change::parent(&manifest), &dep);
                if let Some(norm) = change::normalize(&joined)
                    && !dirs.iter().any(|d| d.is_empty() || norm == *d || norm.starts_with(&format!("{d}/")))
                {
                    dirs.insert(norm.clone());
                    queue.push(norm);
                }
            }
        }
    }
    let mut out: Vec<String> =
        dirs.iter().flat_map(|d| change.under(d, |p| !matches!(change::file_name(p), "rust-toolchain" | "rust-toolchain.toml"))).collect();
    // clippy reads the nearest clippy.toml up the tree and cargo every config, also above a sub-workspace root.
    for dir in change::ancestors(root).into_iter().skip(1) {
        out.extend(
            ["clippy.toml", ".clippy.toml", ".cargo/config.toml", ".cargo/config"]
                .map(|name| change::join(&dir, name))
                .into_iter()
                .filter(|p| change.exists(p)),
        );
    }
    out.sort();
    out.dedup();
    out
}

fn path_dependencies(text: &str) -> Vec<String> {
    // The underscore names are the old spelling, valid before edition 2024.
    const SECTIONS: [&str; 5] = ["dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies", "build_dependencies"];
    let Ok(table) = text.parse::<toml::Table>() else { return Vec::new() };
    let mut out = Vec::new();
    let mut visit = |deps: Option<&toml::Value>| {
        if let Some(t) = deps.and_then(toml::Value::as_table) {
            out.extend(t.values().filter_map(|d| d.get("path").and_then(toml::Value::as_str).map(String::from)));
        }
    };
    for key in SECTIONS {
        visit(table.get(key));
        visit(table.get("workspace").and_then(|w| w.get(key)));
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for t in targets.values() {
            for key in SECTIONS {
                visit(t.get(key));
            }
        }
    }
    // `[patch.<registry>]` tables (crate = { path = ... }) and the old `[replace]`.
    for registry in table.get("patch").and_then(toml::Value::as_table).into_iter().flat_map(toml::Table::values) {
        visit(Some(registry));
    }
    visit(table.get("replace"));
    out
}

fn package_names(copy: &Path, sources: &[String]) -> Vec<String> {
    let mut names = BTreeSet::new();
    for s in sources.iter().filter(|s| change::file_name(s) == "Cargo.toml") {
        if let Ok(text) = fs::read_to_string(copy.join(s))
            && let Ok(p) = pins::cargo_pins(&text, None)
            && let Some(n) = p.name
        {
            names.insert(n.replace('-', "_"));
            names.insert(n);
        }
    }
    names.into_iter().collect()
}

/// Rewrites manifests (and clippy msrv) in the raised copy. A file it cannot
/// rewrite is an error: the raised run would silently run on the old pins.
fn raise(copy: &Path, sources: &[String], edition: bool, rust_version: bool, newest: &str) -> Result<(), String> {
    let rewrite = |path: &Path, new: &dyn Fn(&str) -> String| -> Result<(), String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        fs::write(path, new(&text)).map_err(|e| format!("{}: {e}", path.display()))
    };
    for s in sources {
        let path = copy.join(s);
        match change::file_name(s) {
            "Cargo.toml" => rewrite(&path, &|text| raise_manifest(text, edition, rust_version, newest))?,
            "clippy.toml" | ".clippy.toml" if rust_version => {
                rewrite(&path, &|text| text.lines().filter(|l| !l.trim_start().starts_with("msrv")).collect::<Vec<_>>().join("\n"))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `edition` → 2024 (added when missing) and `rust-version` → `newest` in
/// `[package]` and `[workspace.package]`; inherited keys are left alone.
pub fn raise_manifest(text: &str, edition: bool, rust_version: bool, newest: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut section = String::new();
    let mut package_has_edition = false;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let close_package = |section: &str, has: &mut bool, out: &mut String| {
        if section == "package" && edition && !*has {
            let _ = write!(out, "edition = \"{NEWEST_EDITION}\"{eol}");
            *has = true;
        }
    };
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            close_package(&section, &mut package_has_edition, &mut out);
            section = trimmed.trim_start_matches('[').split(']').next().unwrap_or("").trim().to_string();
            out.push_str(line);
            continue;
        }
        if section == "package" || section == "workspace.package" {
            let key = trimmed.split(['=', ' ', '.', '\t']).next().unwrap_or("");
            // In the value or a dotted key, not in a comment after it.
            let inherited = trimmed.split('#').next().is_some_and(|l| l.contains("workspace"));
            if key == "edition" {
                if section == "package" {
                    package_has_edition = true;
                }
                if edition && !inherited {
                    let _ = write!(out, "edition = \"{NEWEST_EDITION}\"{eol}");
                    continue;
                }
            }
            if key == "rust-version" && rust_version && !inherited {
                let _ = write!(out, "rust-version = \"{newest}\"{eol}");
                continue;
            }
        }
        out.push_str(line);
    }
    if section == "package" && edition && !package_has_edition {
        if !out.ends_with('\n') {
            out.push_str(eol);
        }
        let _ = write!(out, "edition = \"{NEWEST_EDITION}\"{eol}");
    }
    out
}

/// Removes this repo's local-crate artifacts older than `since` from the
/// cache. The copy path changes every run, so each run leaves a new hash
/// behind; registry dependencies are kept. Cargo's newer layout keeps all of
/// one unit in `build/<package>/<16 hex>`, the older one spreads it over
/// folders by kind with the hash in each name.
fn prune(target: &Path, names: &[String], since: SystemTime) {
    if names.is_empty() {
        return;
    }
    let mut profiles: Vec<PathBuf> = vec![target.join("debug")];
    if let Ok(entries) = fs::read_dir(target) {
        profiles.extend(entries.flatten().map(|e| e.path().join("debug")).filter(|p| p.is_dir()));
    }
    let stale = |entry: &fs::DirEntry| entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < since);
    for profile in profiles {
        for name in names {
            let Ok(units) = fs::read_dir(profile.join("build").join(name)) else { continue };
            for unit in units.flatten().filter(|u| is_unit_hash(&u.file_name().to_string_lossy()) && stale(u)) {
                let _ = fs::remove_dir_all(unit.path());
            }
        }
        for sub in [".fingerprint", "build", "deps", "examples", "incremental"] {
            let Ok(entries) = fs::read_dir(profile.join(sub)) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !artifact_of(&name, names) {
                    continue;
                }
                if stale(&entry) {
                    let p = entry.path();
                    let _ = if p.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
                }
            }
        }
    }
}

fn is_unit_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `lib<name>-<16 hex>.rmeta`, `<name>-<16 hex>` and the like.
fn artifact_of(file: &str, names: &[String]) -> bool {
    let stem = file.split('.').next().unwrap_or(file);
    let Some((name, hash)) = stem.rsplit_once('-') else { return false };
    if !is_unit_hash(hash) {
        return false;
    }
    let name = name.strip_prefix("lib").filter(|n| names.iter().any(|x| x == n)).unwrap_or(name);
    names.iter().any(|x| x == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raise_edition_and_rust_version() {
        let m = "[package]\r\nname = \"a\"\r\nedition = \"2021\"\r\nrust-version = \"1.70\"\r\n\r\n[dependencies]\r\nx = { path = \"../x\" }\r\n";
        let r = raise_manifest(m, true, true, "1.100");
        assert!(r.contains("edition = \"2024\"\r\n"));
        assert!(r.contains("rust-version = \"1.100\"\r\n"));
        assert!(r.contains("x = { path"));
    }

    #[test]
    fn raise_adds_missing_edition_and_keeps_inherited() {
        let r = raise_manifest("[package]\nname = \"a\"\n[lib]\n", true, false, "1.100");
        assert!(r.starts_with("[package]\nname = \"a\"\nedition = \"2024\"\n[lib]"));
        let r = raise_manifest("[package]\nname = \"a\"\nedition.workspace = true\n", true, true, "1.100");
        assert!(r.contains("edition.workspace = true") && !r.contains("2024"));
        let r = raise_manifest("[workspace.package]\nedition = \"2021\"\nrust-version = \"1.80\"\n", true, true, "1.100");
        assert!(r.contains("edition = \"2024\"") && r.contains("rust-version = \"1.100\""));
    }

    /// Every lint named here is one the installed clippy knows, and named once.
    #[test]
    fn named_lints_exist_once() {
        let out = crate::proc::which("clippy-driver", &[]).and_then(|driver| Cmd::new(&driver).args(["-W", "help"]).run().ok()).filter(crate::proc::Output::ok);
        let Some(out) = out.map(|o| o.stdout_text()) else {
            // The macOS jobs of ci.yml install the toolchain without clippy.
            assert!(std::env::var_os("CI").is_none() || cfg!(target_os = "macos"), "clippy-driver does not run in CI");
            return;
        };
        let known: HashSet<String> =
            out.lines().filter_map(|l| l.trim().strip_prefix("clippy::")?.split_whitespace().next()).map(|l| l.replace('-', "_")).collect();
        assert!(known.len() > 500, "{}", known.len());
        let named: Vec<&str> = WARN.iter().chain(&MODERN_EXTRA).chain(&SHORTENING).chain(&RAISED_ONLY).copied().collect();
        let unknown: Vec<&&str> = named.iter().filter(|l| !known.contains(**l)).collect();
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(named.iter().collect::<HashSet<_>>().len(), named.len(), "a lint is named twice");
    }

    /// `narrow` on a copy with these files, `touched` the touched crates' folders.
    fn narrowed(name: &str, files: &[(&str, &str)], touched: &[&str]) -> Vec<String> {
        let copy = std::env::temp_dir().join(format!("mt-narrow-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&copy);
        for (path, text) in files {
            let path = copy.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let sources: Vec<String> = files.iter().map(|(p, _)| (*p).to_string()).collect();
        let pins = touched.iter().map(|d| CratePin { dir: (*d).into(), name: Some(change::file_name(d).into()), edition: None, rust_version: None });
        let ws = Workspace { root: String::new(), files: Vec::new(), edition: None, rust_version: None, crates: BTreeMap::new(), pins: pins.collect() };
        let out = narrow(&copy, &sources, &ws);
        let _ = fs::remove_dir_all(&copy);
        out
    }

    /// Only the touched crates are checked, unless another member could turn
    /// on code in one or compile one of its files.
    #[test]
    fn the_scan_narrows_to_touched_crates_only_when_it_misses_nothing() {
        const NONE: [&str; 0] = [];
        let root = ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n");
        let (a, b) = (("a/Cargo.toml", "[package]\nname = \"a\"\n"), ("b/Cargo.toml", "[package]\nname = \"b\"\n"));
        let plain = ("b/src/lib.rs", "pub fn f() { let path = 1; drop(path); }\n");
        assert_eq!(narrowed("plain", &[root, a, b, plain], &["a"]), ["a"]);
        assert_eq!(narrowed("all", &[root, a, b, plain], &["a", "b"]), NONE, "every member is touched");
        let feature = ("a/Cargo.toml", "[package]\nname = \"a\"\n[features]\nx = []\n");
        assert_eq!(narrowed("feature", &[root, feature, b, plain], &["a"]), NONE);
        let optional = ("a/Cargo.toml", "[package]\nname = \"a\"\n[target.'cfg(unix)'.dependencies]\nx = { version = \"1\", optional = true }\n");
        assert_eq!(narrowed("optional", &[root, optional, b, plain], &["a"]), NONE);
        for (i, code) in [
            "#[path = \"../../a/src/x.rs\"]\nmod x;\n",
            "#[cfg_attr(\n    unix,\n    path = \"../../a/src/x.rs\"\n)]\nmod x;\n",
            "include!(\"../../a/src/x.rs\");\n",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(narrowed(&format!("code{i}"), &[root, a, b, ("b/src/lib.rs", code)], &["a"]), NONE, "{code}");
        }
        let target = ("b/Cargo.toml", "[package]\nname = \"b\"\n[[bin]]\nname = \"x\"\npath = \"../a/src/x.rs\"\n");
        assert_eq!(narrowed("target", &[root, a, target, plain], &["a"]), NONE);
        // A root package's target in a member's folder, with no `..` in its path.
        let demo = ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n[package]\nname = \"r\"\n[[example]]\nname = \"d\"\npath = \"a/demo/main.rs\"\n");
        assert_eq!(narrowed("demo", &[demo, a, b, plain], &["a"]), NONE);
        let own = ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n[package]\nname = \"r\"\n[lib]\npath = \"./lib/r.rs\"\n");
        assert_eq!(narrowed("own", &[own, a, b, plain], &["a"]), ["a"]);
        // `examples/<name>/main.rs` is a target of the package around it, too.
        let inside = ("examples/e/Cargo.toml", "[package]\nname = \"e\"\n");
        assert_eq!(narrowed("inside", &[own, inside, b, plain], &["examples/e"]), NONE);
        // A member inside the touched crate is still another crate.
        let nested = ("a/in/Cargo.toml", "[package]\nname = \"in\"\n");
        assert_eq!(narrowed("nested", &[root, a, nested, ("a/in/src/lib.rs", "#[path = \"../../src/x.rs\"]\nmod x;\n")], &["a"]), NONE);
    }

    #[test]
    fn artifacts_matched_by_name() {
        let names = vec!["demo-tool".to_string(), "demo_tool".to_string()];
        assert!(artifact_of("libdemo_tool-0123456789abcdef.rmeta", &names));
        assert!(artifact_of("demo_tool-0123456789abcdef.d", &names));
        assert!(artifact_of("demo-tool-0123456789abcdef", &names));
        assert!(!artifact_of("serde-0123456789abcdef", &names));
        assert!(!artifact_of("demo_tool-xyz.d", &names));
    }

    #[test]
    fn modern_lint_list() {
        assert!(is_modern_lint("clippy::manual_let_else", ""));
        assert!(is_modern_lint("clippy::manual_ok_err", ""));
        assert!(is_modern_lint("clippy::io_other_error", ""));
        assert!(!is_modern_lint("clippy::doc_markdown", "item in documentation is missing backticks"));
        assert!(!is_modern_lint("clippy::must_use_candidate", ""));
        assert!(!is_modern_lint("clippy::collapsible_if", "") && raised_only("clippy::collapsible_if"));
        let m = "current MSRV (Minimum Supported Rust Version) is `1.70.0` but this item is stable since `1.80.0`";
        assert!(is_modern_lint("clippy::incompatible_msrv", m));
        assert_eq!(msrv_needed(m).as_deref(), Some("1.80"));
        assert_eq!(msrv_needed("no version here"), None);
    }

    #[test]
    fn shortening_lints_are_kept_and_listed() {
        for lint in SHORTENING {
            assert!(is_modern_lint(&format!("clippy::{lint}"), ""), "{lint}");
            assert!(rule_ids().contains(&format!("clippy::{lint}")), "{lint}");
        }
        assert!(!is_modern_lint("clippy::needless_return", ""));
        assert!(!is_modern_lint("clippy::option_map_unit_fn", ""));
    }

    #[test]
    fn shortening_lints_are_high_only_when_machine_applicable() {
        let hit = |rule: &str, machine_applicable| Hit {
            file: "a.rs".into(),
            line: 1,
            column: 1,
            rule: rule.into(),
            message: String::new(),
            machine_applicable,
            let_chain: false,
        };
        assert_eq!(hit("clippy::filter_next", true).confidence(), Confidence::High);
        assert_eq!(hit("clippy::explicit_counter_loop", false).confidence(), Confidence::Low);
        // Every lint: without a machine-applicable suggestion there is nothing mechanical to apply.
        assert_eq!(hit("clippy::manual_let_else", true).confidence(), Confidence::High);
        assert_eq!(hit("clippy::manual_let_else", false).confidence(), Confidence::Low);
        assert_eq!(hit("clippy::iter_kv_map", false).confidence(), Confidence::Low);
        assert_eq!(hit("clippy::needless_range_loop", false).confidence(), Confidence::Low);
        // `#[allow]` → `#[expect]` breaks `-D warnings` where cfg hides the lint's code.
        assert_eq!(hit("clippy::allow_attributes", true).confidence(), Confidence::Low);
    }

    #[test]
    fn a_lint_in_code_a_macro_wrote_is_no_finding() {
        // clap's and zbus's macros give their closures and `?` the span of the field's or method's type.
        let span = |lines: &[(&str, u32, u32)]| json!({"text": lines.iter().map(|(t, a, b)| json!({"text": t, "highlight_start": a, "highlight_end": b})).collect::<Vec<_>>()});
        let ty = span(&[("        command: Vec<String>,", 18, 21)]);
        let closure = span(&[("    ç.map(|x| x.len())", 11, 22)]);
        let long = span(&[("    Ok(read(", 5, 13), ("        path,", 1, 14), ("    )?)", 1, 8)]);
        for lint in ["clippy::redundant_closure", "clippy::redundant_closure_for_method_calls", "clippy::needless_question_mark"] {
            assert!(!in_the_source(lint, &ty), "{lint}");
        }
        assert!(in_the_source("clippy::redundant_closure_for_method_calls", &closure) && !in_the_source("clippy::needless_question_mark", &closure));
        assert!(in_the_source("clippy::needless_question_mark", &long) && in_the_source("clippy::legacy_numeric_constants", &ty));
        assert!(in_the_source("clippy::redundant_closure", &json!({})));
    }

    #[test]
    fn machine_applicability_is_read_from_the_children() {
        let m = |a: &str| json!({"children": [{"spans": []}, {"spans": [{"suggestion_applicability": a}]}]});
        assert!(machine_applicable(&m("MachineApplicable")));
        assert!(!machine_applicable(&m("MaybeIncorrect")));
        assert!(!machine_applicable(&json!({"spans": [{"suggestion_applicability": "MachineApplicable"}]})));
        // One part of the fix a human must check makes the whole fix not mechanical.
        let mixed = json!({"children": [
            {"spans": [{"suggestion_applicability": "MachineApplicable"}]},
            {"spans": [{"suggestion_applicability": "MaybeIncorrect"}, {"suggestion_applicability": null}]}
        ]});
        assert!(!machine_applicable(&mixed));
        assert!(!machine_applicable(&json!({"children": [{"spans": [{"suggestion_applicability": null}]}]})));
    }

    #[test]
    fn a_let_chain_is_read_from_the_suggested_lines_only() {
        let rendered =
            |diff: &str| json!({"rendered": format!("warning: this `if` statement can be collapsed\n  |\nhelp: collapse nested if block\n  |\n{diff}")});
        assert!(suggests_let_chain(&rendered("2 ~     if let Some(x) = a\n3 ~         && b {\n4 |             return x;\n")));
        assert!(suggests_let_chain(&rendered("2 ~     if a\n3 ~         && let Some(x) = b {\n")));
        // A plain nesting whose block holds a `let` statement (a context line).
        assert!(!suggests_let_chain(&rendered("2 ~     if a\n3 ~         && b {\n4 |             let y = 1;\n")));
        assert!(!suggests_let_chain(&json!({"rendered": "warning: something else"})));
    }

    #[test]
    fn path_deps() {
        let d = path_dependencies("[dependencies]\na = { path = \"../a\" }\nb = \"1\"\n[target.'cfg(windows)'.dependencies]\nc = { path = \"c\" }\n");
        assert_eq!(d, vec!["../a", "c"]);
    }

    #[test]
    fn patch_and_replace_paths_are_path_dependencies() {
        let d = path_dependencies(
            "[dependencies]\na = \"1\"\n[patch.crates-io]\na = { path = \"../patched/a\" }\n[patch.\"https://example.invalid/x\"]\nb = { path = \"../b\" }\nc = { git = \"https://example.invalid/c\" }\n[replace]\n\"d:1.0.0\" = { path = \"../d\" }\n",
        );
        assert_eq!(d, vec!["../patched/a", "../b", "../d"]);
    }

    #[test]
    fn deny_by_default_lints_are_capped_and_only_the_raised_run_ignores_the_rust_version() {
        let base = clippy_args(false, &Pass::default());
        let raised = clippy_args(true, &Pass { packages: vec!["a".to_string()], ..Pass::default() });
        let after_dashes = |args: &[String]| args.iter().skip_while(|a| *a != "--").skip(1).take(2).cloned().collect::<Vec<_>>();
        assert_eq!(after_dashes(&base), ["--cap-lints", "warn"]);
        assert_eq!(after_dashes(&raised), ["--cap-lints", "warn"]);
        assert!(!base.contains(&"--ignore-rust-version".to_string()));
        let flag = raised.iter().position(|a| a == "--ignore-rust-version").expect("raised run ignores the rust-version");
        assert!(flag < raised.iter().position(|a| a == "--").unwrap(), "a cargo flag, before the lint flags");
        assert!(raised.windows(2).any(|w| w == ["--force-warn", "clippy::incompatible_msrv"]));
    }

    fn crate_pin(dir: &str, edition: &str, rust_version: Option<&str>) -> CratePin {
        CratePin { dir: dir.into(), name: None, edition: Some(edition.into()), rust_version: rust_version.map(String::from) }
    }

    fn workspace(pins: Vec<CratePin>) -> Workspace {
        Workspace { root: String::new(), files: Vec::new(), edition: Some("2021".into()), rust_version: Some("1.85".into()), crates: BTreeMap::new(), pins }
    }

    #[test]
    fn a_file_takes_the_pins_of_the_deepest_crate_above_it() {
        let ws = workspace(vec![crate_pin("", "2021", Some("1.80")), crate_pin("a", "2021", Some("1.85")), crate_pin("a/inner", "2024", Some("1.95"))]);
        assert_eq!(ws.crate_pins("a/src/lib.rs").rust_version.as_deref(), Some("1.85"));
        assert_eq!(ws.crate_pins("a/inner/src/lib.rs").rust_version.as_deref(), Some("1.95"));
        assert_eq!(ws.crate_pins("ab/src/lib.rs").rust_version.as_deref(), Some("1.80"), "a folder that only starts with the name is not inside it");
        assert_eq!(ws.crate_pins("src/main.rs").rust_version.as_deref(), Some("1.80"));
    }

    #[test]
    fn raising_is_judged_per_crate() {
        let ws = workspace(vec![crate_pin("a", "2021", Some("1.100")), crate_pin("b", "2024", Some("1.85")), crate_pin("c", "2024", Some("1.100"))]);
        let confs = BTreeMap::from([("c".to_string(), true)]);
        let of = |file: &str| Raise::of(&ws, file, &confs, "1.100");
        let a = of("a/src/lib.rs");
        assert!(a.edition_old && !a.rust_old(), "a lacks only edition 2024");
        let b = of("b/src/lib.rs");
        assert!(!b.edition_old && b.rv_old, "b lacks only the Rust version");
        assert_eq!(b.rust_from(), "1.85");
        let c = of("c/src/lib.rs");
        assert!(!c.edition_old && !c.rv_old && c.msrv_file && c.rust_old(), "c's clippy.toml msrv applies");
        assert_eq!(c.rust_from(), "clippy.toml msrv");
    }

    #[test]
    fn clippy_config_msrv_is_read_per_folder() {
        let dir = std::env::temp_dir().join(format!("usta-mt-rustpy-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("clippy.toml"), "msrv = \"1.70\"\n").unwrap();
        fs::write(dir.join("sub").join(".clippy.toml"), "too-many-lines-threshold = 10\n").unwrap();
        let sources = ["clippy.toml".to_string(), "sub/.clippy.toml".to_string(), "sub/Cargo.toml".to_string()];
        let confs = clippy_confs(&dir, &sources);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(confs, BTreeMap::from([(String::new(), true), ("sub".to_string(), false)]));
        // The nearest config decides: sub/ has one without msrv.
        let ws = workspace(vec![crate_pin("sub", "2024", Some("1.100"))]);
        assert!(!Raise::of(&ws, "sub/src/lib.rs", &confs, "1.100").msrv_file);
    }

    #[test]
    fn raise_ignores_the_word_workspace_in_a_comment() {
        let r = raise_manifest("[package]\nedition = \"2021\" # as the workspace\nrust-version = \"1.70\" # workspace\n", true, true, "1.100");
        assert!(r.contains("edition = \"2024\"") && r.contains("rust-version = \"1.100\""), "{r}");
    }

    #[test]
    fn old_dependency_section_names_are_path_dependencies() {
        let d = path_dependencies("[dev_dependencies]\na = { path = \"../a\" }\n[target.x.build_dependencies]\nb = { path = \"../b\" }\n");
        assert_eq!(d, vec!["../a", "../b"]);
    }

    /// Cargo 1.100 keeps a unit in `build/<package>/<hash>`; those folders
    /// were never pruned and the cache grew with every scan.
    #[test]
    fn prune_removes_stale_units_of_both_cargo_layouts() {
        let target = std::env::temp_dir().join(format!("mt-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&target);
        let (own, dep) = (target.join("debug/build/demo-tool/0123456789abcdef"), target.join("debug/build/serde/0123456789abcdef"));
        let cross = target.join("x86_64-unknown-linux-gnu/debug/build/demo-tool/00000000000000aa");
        let old = target.join("debug/deps/libdemo_tool-0123456789abcdef.rmeta");
        for dir in [&own, &dep, &cross, &target.join("debug/deps")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(&old, "").unwrap();
        let names = ["demo-tool".to_string(), "demo_tool".to_string()];
        prune(&target, &names, SystemTime::now() - std::time::Duration::from_secs(3600));
        assert!(own.is_dir() && cross.is_dir() && old.is_file(), "this run's units stay");
        prune(&target, &names, SystemTime::now() + std::time::Duration::from_secs(3600));
        assert!(!own.exists() && !cross.exists() && !old.exists(), "stale local units go");
        assert!(dep.is_dir(), "registry crates stay");
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn dep_info_lists_its_sources() {
        let text = "/t/out/a-1.d: src\\lib.rs src/my\\ file.rs\n\n/t/out/liba-1.rmeta: src\\lib.rs\n\nsrc\\lib.rs:\nsrc/my\\ file.rs:\n\n# env-dep:X=a:\n";
        assert_eq!(dep_info_sources(text).collect::<Vec<_>>(), vec!["src\\lib.rs", "src/my file.rs"]);
    }

    #[test]
    fn other_families_come_from_the_cfgs() {
        let (win, linux) = ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu");
        assert_eq!(other_families("#[cfg(unix)]\nmod nix;", win), vec!["linux", "darwin"]);
        assert_eq!(other_families("#[cfg(not(windows))]\nmod nix;", win), vec!["linux", "darwin"]);
        assert_eq!(other_families("#[cfg(\n    target_os = \"macos\"\n)]\nmod mac;", linux), vec!["darwin"]);
        assert_eq!(other_families("#[cfg(windows)]\nmod win;", linux), vec!["darwin", "windows"]);
        assert_eq!(other_families("// linux\n#[cfg(test)]\nmod tests;", win), Vec::<&str>::new());
        let installed = ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"].map(String::from);
        assert_eq!(target_of(&installed, "linux", win).map(String::as_str), Some(linux));
        assert_eq!(target_of(&installed, "darwin", win), None);
    }

    #[test]
    fn cap_lints_go_and_other_flags_stay() {
        for (config, capped) in [
            (r#"rustflags = ["--cap-lints", "allow", "--cfg", "a"]"#, r#"rustflags = ["--cap-lints", "warn", "--cfg", "a"]"#),
            ("rustflags = ['--cfg', 'a',\n  '--cap-lints', 'allow']", "rustflags = ['--cfg', 'a',\n  '--cap-lints', 'warn']"),
            (r#"rustflags = ["--cap-lints=allow"]"#, r#"rustflags = ["--cap-lints=warn"]"#),
            ("rustflags = \"--cap-lints=allow\"\n[net]\n", "rustflags = \"--cap-lints=warn\"\n[net]\n"),
            (r#"rustflags = "--cfg a --cap-lints allow -Dx""#, r#"rustflags = "--cfg a --cap-lints warn -Dx""#),
        ] {
            assert_eq!(cap_at_warn(config), capped);
        }
        for key in ["RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS"] {
            assert_eq!(compiler_flags(key, "--cap-lints allow --cfg a", false).as_deref(), Some("--cap-lints warn --cfg a"), "{key}");
            assert_eq!(compiler_flags(key, "-D warnings -Zthreads=8 -Z x", false).as_deref(), Some("-D warnings --cap-lints warn"), "{key}");
            assert_eq!(compiler_flags(key, "", false).as_deref(), Some(""), "{key}");
            assert_eq!(compiler_flags(key, "-Zthreads=8 -Z x", true).as_deref(), Some("-Zthreads=8 -Z x --cap-lints warn"), "{key}");
        }
        let encoded = |flags: &str| compiler_flags("CARGO_ENCODED_RUSTFLAGS", flags, false);
        assert_eq!(encoded("--cap-lints\u{1f}allow").as_deref(), Some("--cap-lints\u{1f}warn"));
        assert_eq!(encoded("--cfg\u{1f}a").as_deref(), Some("--cfg\u{1f}a\u{1f}--cap-lints\u{1f}warn"));
        assert_eq!((compiler_flags("CARGO_TARGET_DIR", "x", false), compiler_flags("RUSTC_WRAPPER", "x", false)), (None, None));
    }

    #[test]
    fn a_run_without_its_last_message_is_no_result() {
        assert_eq!(unfinished(Some(true), true, "t".into()), None);
        assert_eq!(unfinished(Some(false), false, "t".into()).as_deref(), Some("t"));
        assert_eq!(unfinished(None, false, "t".into()).as_deref(), Some("t"));
        assert!(unfinished(None, true, "t".into()).is_some_and(|e| e.contains("build-finished")));
    }

    #[test]
    fn dep_info_is_found_in_every_cargo_layout() {
        let dir = std::env::temp_dir().join(format!("modern-tara-depinfo-{}", std::process::id()));
        let write = |file: &str| {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        };
        let (old, build, new) =
            ("debug/deps/a-0123456789abcdef.d", "debug/build/a-0123456789abcdef/build_script_build-0123.d", "debug/build/a/0123456789abcdef/out/a-0123.d");
        for file in [old, build, new, "debug/deps/b-0123456789abcdef.d"] {
            write(file);
        }
        for (artifact, info) in [
            ("debug/deps/liba-0123456789abcdef.rmeta", old),
            ("debug/build/a-0123456789abcdef/build-script-build", build),
            ("debug/build/a/0123456789abcdef/out/liba-0123.rmeta", new),
        ] {
            assert_eq!(dep_info(&dir.join(artifact)), vec![dir.join(info)], "{artifact}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_nothing_names_cannot_be_reached() {
        let text = "#[cfg(unix)]\nmod nix;\nos_mods!(win);\nmod foo_bar;";
        for file in ["src/nix.rs", "src/nix/mod.rs", "src/win.rs", "tests/it.rs", "a/src/bin/y.rs", "a/src/bin/x/main.rs", "src/main.rs"] {
            assert!(can_be_reached(file, &path_key(text)), "{file}");
        }
        for file in ["src/foo.rs", "src/orphan.rs", "src/old/mod.rs", "tests/ui/case.rs"] {
            assert!(!can_be_reached(file, &path_key(text)), "{file}");
        }
        let home = Path::new("/home/x/.rustup/toolchains/stable-x86_64-unknown-linux-gnu");
        assert_eq!((toolchain_name(home), toolchain_name(Path::new("/usr"))), (Some("stable-x86_64-unknown-linux-gnu"), None));
    }
}
