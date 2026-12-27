//! Go: the `go fix` modernizers (cmd/fix, Go 1.26+) through
//! `go vet -vettool=<GOTOOLDIR>/fix -json` on a copy of each module, over the
//! packages that hold changed files: first for the host GOOS, then linux,
//! windows and darwin for changed files the host build leaves out. A second
//! copy with the go.mod `go` line raised to the installed toolchain finds what
//! the pin holds back (`needs-newer`); the minors in between say which
//! version each finding needs. All go calls share one time budget.

use super::{Ctx, astgrep};
use crate::change::{self, Change};
use crate::pins::{self, GoVersion, NEWEST_GO};
use crate::proc::{Cmd, Output};
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::Value;
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The cmd/fix modernizers of go1.27.4; the catalogue
/// `~/.claude/agents/modern/go.md` documents each. An analyzer missing here
/// (a newer Go added it) gives low-confidence findings until it is catalogued.
pub const ANALYZERS: [&str; 24] = [
    "any",
    "atomictypes",
    "embedlit",
    "errorsastype",
    "forvar",
    "inline",
    "mapsloop",
    "minmax",
    "newexpr",
    "omitzero",
    "plusbuild",
    "rangeint",
    "reflecttypefor",
    "slicesbackward",
    "slicescontains",
    "slicessort",
    "stditerators",
    "stringsbuilder",
    "stringscut",
    "stringscutprefix",
    "stringsseq",
    "testingcontext",
    "unsafefuncs",
    "waitgroupgo",
];

/// Correctness checks in cmd/fix, not modernizers: off with `-NAME=false`.
pub const DISABLED: [&str; 2] = ["buildtag", "hostport"];

/// Modernizers whose fix changes behaviour: `omitzero` changes encoding/json output.
pub const LOW: [&str; 1] = ["omitzero"];

/// The first Go whose `go fix` runs the modernizers.
const MIN_GO: (u32, u32) = (1, 26);

/// GOOS passes after the host's, for changed files its build leaves out.
const OTHER_GOOS: [&str; 3] = ["linux", "windows", "darwin"];

/// GOARCH of the cross passes: every GOOS above has it.
const CROSS_GOARCH: &str = "amd64";

/// For a constraint that only negates (`!windows && !linux && !darwin`,
/// `!amd64 && !arm64`): the first of these it does not name. Pure-Go ports
/// with amd64, 386 and arm, so `go vet` cross-checks them with cgo off.
const FALLBACK_GOOS: [&str; 3] = ["freebsd", "netbsd", "openbsd"];
const FALLBACK_GOARCH: [&str; 2] = ["386", "arm"];

/// The valid GOOS/GOARCH pairs of the toolchain (`go tool dist list`): `GOARCH`s per `GOOS`.
type Pairs = BTreeMap<String, Vec<String>>;

/// The GOARCH of a pass that names none: the host's on the host GOOS, else
/// amd64 when the GOOS has it, else its first GOARCH (js and wasip1: wasm).
/// Without a pair table (`go tool dist list` failed): amd64.
fn default_arch(goos: &str, host: (&str, &str), pairs: Option<&Pairs>) -> String {
    if goos == host.0 {
        return host.1.to_string();
    }
    let archs = pairs.and_then(|p| p.get(goos));
    archs.filter(|a| !a.iter().any(|x| x == CROSS_GOARCH)).and_then(|a| a.first()).map_or_else(|| CROSS_GOARCH.to_string(), Clone::clone)
}

/// The first GOARCH of `goos` the constraint does not name, for a constraint
/// that negates: 386, then arm, then the others in the toolchain's order.
fn fallback_arch(goos: &str, named: &[&str], pairs: Option<&Pairs>) -> Option<String> {
    let valid: Vec<String> = pairs.and_then(|p| p.get(goos)).cloned().unwrap_or_else(|| FALLBACK_GOARCH.iter().map(ToString::to_string).collect());
    let preferred = FALLBACK_GOARCH.iter().map(ToString::to_string).filter(|a| valid.contains(a));
    let rest = valid.iter().filter(|a| !FALLBACK_GOARCH.contains(&a.as_str())).cloned();
    preferred.chain(rest).find(|a| !named.contains(&a.as_str()))
}

/// The upgrade pin of Go findings.
const PIN: &str = "go.mod go";

/// The stack's whole time budget unless `--timeout` sets one.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

/// On every go call: no toolchain download, module mode, and none of the
/// user's GOFLAGS (an empty GOFLAGS falls back to `go env -w GOFLAGS`, so a
/// flag that changes nothing for vet and list takes its place). GOWORK,
/// GOOS and GOARCH are set per call.
pub const GO_ENV: [(&str, &str); 4] = [("GOTOOLCHAIN", "local"), ("GOFLAGS", "-buildvcs=false"), ("GO111MODULE", "on"), ("NO_COLOR", "1")];

const TIMED_OUT: &str = "timed out";

type Key3 = (String, u32, String);
type Key5 = (String, u32, u32, String, String);

pub fn confidence(analyzer: &str) -> Confidence {
    if ANALYZERS.contains(&analyzer) && !LOW.contains(&analyzer) { Confidence::High } else { Confidence::Low }
}

/// One deadline for all go calls of the stack.
struct Budget {
    deadline: Instant,
    total: Duration,
    spent: Cell<bool>,
}

impl Budget {
    fn new(total: Duration) -> Budget {
        Budget { deadline: Instant::now() + total, total, spent: Cell::new(false) }
    }
    /// What is left; `None`, and spent from then on, once the deadline passed.
    fn left(&self) -> Option<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || self.spent.get() {
            self.spent.set(true);
            None
        } else {
            Some(left)
        }
    }
    fn spend(&self) {
        self.spent.set(true);
    }
    fn spent(&self) -> bool {
        self.spent.get()
    }
}

/// The installed toolchain.
struct Go {
    exe: PathBuf,
    fix: PathBuf,
    version: GoVersion,
    /// `go1.27.4`.
    version_text: String,
    host_os: String,
    host_arch: String,
    /// `-buildtag=false -hostport=false`, for the flags this fix tool has.
    off: Vec<String>,
    /// The modernizers this fix tool runs (its `-flags` list, [`DISABLED`] left out).
    analyzers: Vec<String>,
    budget: Budget,
    /// `go list std`, read once when first needed; `None` when it failed.
    std: OnceCell<Option<BTreeSet<String>>>,
    /// `go tool dist list`, read once when first needed; `None` when it failed.
    pairs: OnceCell<Option<Pairs>>,
}

/// Where the go calls of one copy run.
struct Site {
    copy: PathBuf,
    cwd: PathBuf,
    /// The copied go.work, when the module is in a workspace.
    gowork: Option<PathBuf>,
}

fn with_env(mut cmd: Cmd) -> Cmd {
    for (k, v) in GO_ENV {
        cmd = cmd.env(k, v);
    }
    cmd
}

impl Go {
    /// The GOARCH of a pass that names none: the host's on the host GOOS, else amd64.
    fn default_arch(&self, goos: &str) -> String {
        default_arch(goos, (&self.host_os, &self.host_arch), self.pairs())
    }
    /// The GOOS/GOARCH pairs this toolchain builds, from `go tool dist list -json`.
    fn pairs(&self) -> Option<&Pairs> {
        self.pairs
            .get_or_init(|| {
                let out = with_env(Cmd::new(&self.exe))
                    .env("GOWORK", "off")
                    .env_remove("GOOS")
                    .env_remove("GOARCH")
                    .args(["tool", "dist", "list", "-json"])
                    .cwd(&std::env::temp_dir())
                    .timeout(self.budget.left()?.min(Duration::from_secs(60)))
                    .run()
                    .ok()?;
                let list: Vec<Value> = out.ok().then(|| serde_json::from_slice(&out.stdout).ok()).flatten()?;
                let mut pairs = Pairs::new();
                for p in &list {
                    pairs.entry(p.get("GOOS")?.as_str()?.to_string()).or_default().push(p.get("GOARCH")?.as_str()?.to_string());
                }
                Some(pairs)
            })
            .as_ref()
    }
    /// A go call with GOOS, GOARCH (empty = the default one) and GOWORK pinned and the budget's rest as timeout.
    fn cmd(&self, site: &Site, goos: &str, arch: &str) -> Result<Cmd, String> {
        let left = self.budget.left().ok_or_else(|| TIMED_OUT.to_string())?;
        let arch = if arch.is_empty() { self.default_arch(goos) } else { arch.to_string() };
        let mut cmd = with_env(Cmd::new(&self.exe)).cwd(&site.cwd).env("GOOS", goos).env("GOARCH", &arch).timeout(left);
        cmd = match &site.gowork {
            Some(w) => cmd.env("GOWORK", w),
            None => cmd.env("GOWORK", "off"),
        };
        if goos != self.host_os || arch != self.host_arch.as_str() {
            // A cross build has no C compiler for the target.
            cmd = cmd.env("CGO_ENABLED", "0");
        }
        Ok(cmd)
    }
    fn run(&self, cmd: Cmd) -> Result<Output, String> {
        let out = cmd.run()?;
        if out.timed_out {
            self.budget.spend();
            return Err(TIMED_OUT.into());
        }
        Ok(out)
    }
    /// Whether `path` is a standard-library package: `go list std` for the
    /// host and for GOOS=linux together, once per scan; without either, a path
    /// whose first element has no dot.
    fn is_std(&self, path: &str) -> bool {
        let std = self.std.get_or_init(|| {
            let list = |goos: &str, arch: &str| -> Option<BTreeSet<String>> {
                let left = self.budget.left()?;
                let out = with_env(Cmd::new(&self.exe))
                    .env("GOWORK", "off")
                    .env("GOOS", goos)
                    .env("GOARCH", arch)
                    .env("CGO_ENABLED", "0")
                    .args(["list", "std"])
                    .cwd(&std::env::temp_dir())
                    .timeout(left.min(Duration::from_secs(60)))
                    .run()
                    .ok()?;
                out.ok().then(|| out.stdout_text().lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
            };
            let host = list(&self.host_os, &self.host_arch);
            let linux = if self.host_os == "linux" { None } else { list("linux", CROSS_GOARCH) };
            match (host, linux) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (a, b) => a.or(b),
            }
        });
        std.as_ref().map_or_else(|| dotless(path), |set| set.contains(path))
    }
}

/// `go1.27.4`, `go1.27.4 X:boringcrypto`, `devel go1.28-abcdef ...`.
fn installed_version(text: &str) -> Option<GoVersion> {
    let first = text.split_whitespace().next().unwrap_or("");
    pins::go_version(first).or_else(|| {
        let at = text.find("go1.")?;
        let v: String = text[at + 2..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        pins::go_version(v.trim_end_matches('.'))
    })
}

/// `GOTOOLDIR/fix` with the host's executable suffix: `go env GOEXE`
/// follows GOOS, so a user GOOS=linux would drop the `.exe`.
fn fix_path(tooldir: &str) -> PathBuf {
    Path::new(tooldir).join(format!("fix{}", std::env::consts::EXE_SUFFIX))
}

/// `-NAME=false` for each correctness check the fix tool lists.
fn disable_flags(names: &[String]) -> Vec<String> {
    DISABLED.iter().filter(|d| names.iter().any(|n| n == *d)).map(|d| format!("-{d}=false")).collect()
}

/// The analyzers of `fix -flags`: the flags whose usage is `enable "NAME"
/// analysis`, [`DISABLED`] left out; [`ANALYZERS`] first, in their order.
/// When no flag has that usage (another format), the catalogued names it lists.
fn listed_analyzers(flags: &Value) -> Vec<String> {
    let entries = flags.as_array().map_or(&[][..], Vec::as_slice);
    let name = |f: &Value| f.get("Name").and_then(Value::as_str).map(String::from);
    let mut listed: Vec<String> = entries
        .iter()
        .filter(|f| f.get("Usage").and_then(Value::as_str).is_some_and(|u| u.starts_with("enable \"") && u.ends_with("\" analysis")))
        .filter_map(name)
        .collect();
    if listed.is_empty() {
        listed = entries.iter().filter_map(name).filter(|n| ANALYZERS.contains(&n.as_str())).collect();
    }
    listed.retain(|n| !DISABLED.contains(&n.as_str()));
    listed.sort_by_key(|n| (ANALYZERS.iter().position(|a| a == n).unwrap_or(ANALYZERS.len()), n.clone()));
    listed.dedup();
    listed
}

/// The arguments of one `go vet` run.
fn vet_args(fix: &Path, off: &[String], mod_mod: bool, tags: &str, patterns: &[String]) -> Vec<String> {
    let mut args = vec!["vet".to_string()];
    if mod_mod {
        args.push("-mod=mod".into());
    }
    if !tags.is_empty() {
        args.push(format!("-tags={tags}"));
    }
    args.push(format!("-vettool={}", fix.display()));
    args.push("-json".into());
    args.extend(off.iter().cloned());
    args.extend(patterns.iter().cloned());
    args
}

/// The toolchain, or the reason to skip the stack.
fn probe(exe: &Path, budget: Budget) -> Result<Go, String> {
    let out = with_env(Cmd::new(exe))
        .env("GOWORK", "off")
        .env_remove("GOOS")
        .env_remove("GOARCH")
        .args(["env", "-json", "GOVERSION", "GOTOOLDIR", "GOHOSTOS", "GOHOSTARCH"])
        .cwd(&std::env::temp_dir())
        .timeout(Duration::from_secs(60))
        .run()?;
    if !out.ok() {
        return Err(format!("`go env` failed: {}", out.tail(2)));
    }
    let env: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("`go env -json`: {e}"))?;
    let text = |k: &str| env.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let version_text = text("GOVERSION");
    let version = installed_version(&version_text).ok_or_else(|| format!("unreadable Go version `{version_text}`"))?;
    if (version.major, version.minor) < MIN_GO {
        return Err(format!("{version_text} has no `go fix` modernizers: install Go {}.{} or newer.", MIN_GO.0, MIN_GO.1));
    }
    let fix = fix_path(&text("GOTOOLDIR"));
    if !fix.is_file() {
        return Err(format!("{version_text}: {} is missing.", fix.display()));
    }
    let flags = Cmd::new(&fix).arg("-flags").cwd(&std::env::temp_dir()).timeout(Duration::from_secs(60)).run()?;
    let flags: Value = serde_json::from_slice(&flags.stdout).unwrap_or_default();
    let names: Vec<String> = flags.as_array().into_iter().flatten().filter_map(|f| f.get("Name").and_then(Value::as_str).map(String::from)).collect();
    if !names.iter().any(|n| n == "json") {
        return Err(format!("{version_text}: `{} -flags` lists no -json flag.", fix.display()));
    }
    Ok(Go {
        exe: exe.to_path_buf(),
        fix,
        version,
        version_text,
        host_os: text("GOHOSTOS"),
        host_arch: text("GOHOSTARCH"),
        off: disable_flags(&names),
        analyzers: listed_analyzers(&flags),
        budget,
        std: OnceCell::new(),
        pairs: OnceCell::new(),
    })
}

/// A go.work that lists a module in `use`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Workspace {
    /// Repo-relative go.work.
    file: String,
    /// Repo-relative module folders of its `use` lines.
    uses: Vec<String>,
}

struct Module {
    /// Repo-relative folder of the go.mod ("" = root).
    root: String,
    go_mod: String,
    /// Changed .go files in it.
    files: Vec<String>,
    /// The changed files the go passes analyse: the ones `./...` lists (see
    /// [`skipped_by_go`]) and no `//go:build ignore` or `// +build ignore`.
    wanted: BTreeSet<String>,
    /// The other changed files.
    ignored: Vec<String>,
    /// The wanted files with a `// Code generated … DO NOT EDIT.` header:
    /// analysed, but their findings are dropped (go fix leaves them alone).
    generated: BTreeSet<String>,
    /// The build constraint of each wanted file that has one, as a `//go:build` expression.
    build: BTreeMap<String, String>,
    /// The `go` directive as written; `None` when the line is missing.
    go_text: Option<String>,
    /// `None` when the directive is unreadable.
    version: Option<GoVersion>,
    /// The go.mod exists but could not be read (too large, unreadable blob).
    unreadable: bool,
    workspace: Option<Workspace>,
}

impl Module {
    fn label(&self) -> &str {
        if self.root.is_empty() { "." } else { &self.root }
    }
    /// The `go` pin for `upgrade.from` and catalogue findings.
    fn pin_value(&self) -> String {
        self.go_text.clone().unwrap_or_else(|| "1.16 (no go line)".into())
    }
    fn pin_label(&self) -> String {
        match &self.go_text {
            None if self.unreadable => format!("unknown ({}: cannot read it)", self.go_mod),
            None => format!("1.16 ({}: no go line, which Go reads as 1.16)", self.go_mod),
            Some(t) if self.version.is_none() => format!("{t} ({}, unreadable)", self.go_mod),
            Some(t) => format!("{t} ({})", self.go_mod),
        }
    }
    /// The module path of `repo_dir` as a package pattern (`.`, `./board`).
    fn pattern(&self, repo_dir: &str) -> String {
        let rel = if self.root.is_empty() { repo_dir } else { repo_dir.strip_prefix(&format!("{}/", self.root)).unwrap_or("") };
        if rel.is_empty() { ".".into() } else { format!("./{rel}") }
    }
}

pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("go", files.to_vec());
    report.newest("go", NEWEST_GO);
    let Some(exe) = ctx.tools.go.clone() else {
        report.skip("go not found: install Go 1.26 or newer (cmd/fix ships with the toolchain).");
        return report;
    };
    let go = match probe(&exe, Budget::new(ctx.timeout_or(DEFAULT_TIMEOUT_SECS))) {
        Ok(g) => g,
        Err(e) => {
            report.skip(e);
            return report;
        }
    };
    report.tool = format!("{} cmd/fix", go.version_text);
    let newest_pin = pins::go_version(NEWEST_GO).unwrap_or(go.version);
    let newest = if (go.version.major, go.version.minor) > (newest_pin.major, newest_pin.minor) { go.version.minor_text() } else { NEWEST_GO.to_string() };
    report.newest("go", newest.clone());
    if (go.version.major, go.version.minor) < (newest_pin.major, newest_pin.minor) {
        report.note(format!("{} is older than the newest stable Go {NEWEST_GO}: findings that need a newer go line are not visible.", go.version_text));
    }

    let (modules, loose) = locate(ctx.change, files);
    let mut pin_json = serde_json::Map::new();
    for m in &modules {
        for f in &m.files {
            pin_json.insert(f.clone(), Value::String(m.pin_label()));
        }
    }
    for f in &loose {
        pin_json.insert(f.clone(), Value::String("no go.mod".into()));
    }
    report.pin("go", Value::Object(pin_json));
    if !loose.is_empty() {
        report.note(format!("no go.mod above {} file(s); not analysed.", loose.len()));
    }
    for f in &loose {
        report.unscanned(f.clone(), "no go.mod above it: not analysed");
    }
    report.ran(go.analyzers.iter().map(|a| format!("go/{a}")));
    let missing: Vec<&str> = ANALYZERS.iter().copied().filter(|a| !go.analyzers.iter().any(|l| l == a)).collect();
    if !missing.is_empty() {
        report.note(format!("{}: `go fix` has no {} analyzer(s), so they did not run.", go.version_text, missing.join(", ")));
    }

    let catalogue = catalogue(ctx, &mut report, &modules, &newest);
    let mut not_done: Vec<String> = Vec::new();
    for (i, m) in modules.iter().enumerate() {
        if go.budget.spent() {
            if !m.wanted.is_empty() {
                not_done.push(short_list(&m.wanted.iter().cloned().collect::<Vec<_>>()));
            }
            continue;
        }
        if let Some(what) = run_module(ctx, &mut report, &go, m, i, &newest, &catalogue) {
            not_done.push(what);
        }
    }
    if go.budget.spent() {
        report.fail(format!("timed out after {}s (raise --timeout); not analysed: {}", go.budget.total.as_secs(), not_done.join(", ")));
    }
    let unknown: BTreeSet<&str> = report.findings.iter().filter_map(|f| f.rule.strip_prefix("go/")).filter(|a| !ANALYZERS.contains(a)).collect();
    if !unknown.is_empty() {
        let names = unknown.into_iter().collect::<Vec<_>>().join(", ");
        report.note(format!("go fix analyzer(s) not catalogued yet, so low confidence: {names}"));
    }
    report
}

/// Catalogue rules for the std calls the inliner migrates but refuses below
/// the toolchain's go line, with the callees each covers as the inliner names
/// them (`Call of ioutil.ReadAll …`, `Constant reflect.Ptr …`): an `inline`
/// finding of one of those callees on a line the rule matched is dropped.
/// The middle field is the rule's `metadata.min` (a test keeps it equal to
/// rules/go.yml): the go line the std replacement needs, which a std inline
/// call the rule's pattern does not reach (`(ioutil.ReadAll)(r)`, an aliased
/// or dot import) is held to as well.
pub const INLINE_RULES: [(&str, &str, &[&str]); 4] = [
    ("go-ioutil-io-os", "1.16", &["ioutil.ReadAll", "ioutil.ReadFile", "ioutil.WriteFile", "ioutil.NopCloser", "ioutil.TempFile", "ioutil.TempDir"]),
    ("go-reflect-ptr-pointer", "1.18", &["reflect.Ptr", "reflect.PtrTo"]),
    ("go-importer-for", "1.12", &["importer.For"]),
    ("go-types-newsignature", "1.18", &["types.NewSignature"]),
];

/// The go line the std replacement of an inliner callee needs: the `min` of
/// the [`INLINE_RULES`] rule that covers it (`ioutil.ReadAll` → 1.16).
fn inline_min(callee: &str) -> Option<&'static str> {
    INLINE_RULES.iter().find(|(_, _, callees)| callees.contains(&callee)).map(|(_, min, _)| *min)
}

/// `(file, line, callee)` an `INLINE_RULES` rule covers.
type Catalogued = HashSet<(String, u32, String)>;

/// Catalogue rules (rules/go.yml) over the files the go passes analyse,
/// generated files and modules with an unreadable go.mod left out; returns
/// what the `INLINE_RULES` rules cover. Without the rules, ast-grep or a
/// copy of the files the stack fails: a gate must not pass what it did not check.
fn catalogue(ctx: &Ctx, report: &mut StackReport, modules: &[Module], newest: &str) -> Catalogued {
    let mut lines = HashSet::new();
    let files: Vec<String> = modules.iter().filter(|m| !m.unreadable).flat_map(|m| m.wanted.iter().filter(|f| !m.generated.contains(*f)).cloned()).collect();
    if files.is_empty() {
        return lines;
    }
    let rules = ctx.home.join("rules").join("go.yml");
    if !rules.is_file() {
        report.fail(format!("{} is missing: catalogue rules not run.", rules.display()));
        return lines;
    }
    let copy = match ctx.temp.sub("go-catalogue") {
        Ok(c) => c,
        Err(e) => {
            report.fail(format!("catalogue rules not run: {e}"));
            return lines;
        }
    };
    if let Err(e) = ctx.change.materialize(&copy, &files) {
        report.fail(format!("catalogue rules not run: {e}"));
        return lines;
    }
    for f in files.iter().filter(|f| change::safe_join(&copy, f).is_none_or(|p| !p.is_file())) {
        report.unscanned(f.clone(), "could not be read for the catalogue rules");
    }
    match astgrep::scan(ctx, &copy, &files) {
        Ok(Some(matches)) => {
            report.ran(astgrep::rule_ids(&ctx.home, "go"));
            for m in matches.into_iter().filter(|m| m.gate == "go") {
                if ctx.patch {
                    astgrep::record_fix(report, &m);
                }
                let module = modules.iter().find(|md| md.wanted.contains(&m.file));
                let have = module.and_then(|md| md.version).map(|v| (v.major, v.minor));
                let below = matches!((have, pins::go_version(&m.min)), (Some(h), Some(need)) if h < (need.major, need.minor));
                let note = format!("newest stable Go is {newest}");
                let pin = module.map(Module::pin_value);
                let mut f = astgrep::to_finding("go", m, pin.as_deref(), below, &note);
                if let Some(u) = &mut f.upgrade {
                    u.pin = PIN.into();
                }
                for (_, _, callees) in INLINE_RULES.iter().filter(|(id, ..)| *id == f.rule) {
                    lines.extend(callees.iter().map(|c| (f.file.clone(), f.line, (*c).to_string())));
                }
                report.findings.push(f);
            }
        }
        Ok(None) => report.fail("ast-grep not found: catalogue rules skipped."),
        Err(e) => report.fail(e),
    }
    lines
}

/// Modules (nearest go.mod) holding the changed files, and files with none above.
fn locate(change: &Change, files: &[String]) -> (Vec<Module>, Vec<String>) {
    let mut by_root: BTreeMap<String, Module> = BTreeMap::new();
    let mut loose = Vec::new();
    for f in files {
        let Some(go_mod) = change::ancestors(change::parent(f)).into_iter().map(|d| change::join(&d, "go.mod")).find(|m| change.exists(m)) else {
            loose.push(f.clone());
            continue;
        };
        let root = change::parent(&go_mod).to_string();
        let m = by_root.entry(root.clone()).or_insert_with(|| {
            let text = change.read_text(&go_mod);
            let parsed = pins::go_mod(text.as_deref().unwrap_or_default());
            let version = match &parsed.go {
                // An unreadable go.mod is not one without a go line.
                None if text.is_none() => None,
                None => Some(GoVersion::lang(pins::GO_MOD_DEFAULT.0, pins::GO_MOD_DEFAULT.1)),
                Some(t) => pins::go_version(t),
            };
            let workspace = workspace_for(change, &root);
            Module {
                root,
                go_mod,
                files: Vec::new(),
                wanted: BTreeSet::new(),
                ignored: Vec::new(),
                generated: BTreeSet::new(),
                build: BTreeMap::new(),
                go_text: parsed.go,
                version,
                unreadable: text.is_none(),
                workspace,
            }
        });
        m.files.push(f.clone());
    }
    let mut modules: Vec<Module> = by_root.into_values().collect();
    for m in &mut modules {
        let texts = change.read(&m.files).unwrap_or_default();
        for f in &m.files {
            let rel = if m.root.is_empty() { f.as_str() } else { f.trim_prefix(format!("{}/", m.root).as_str()) };
            let text = texts.get(f).map(|b| String::from_utf8_lossy(b));
            let tag = text.as_deref().and_then(pins::go_build_constraint);
            if skipped_by_go(rel) || tag.as_deref() == Some("ignore") {
                m.ignored.push(f.clone());
            } else {
                m.wanted.insert(f.clone());
                if text.as_deref().is_some_and(is_generated) {
                    m.generated.insert(f.clone());
                }
                if let Some(expr) = tag {
                    m.build.insert(f.clone(), expr);
                }
            }
        }
    }
    (modules, loose)
}

/// The nearest go.work at or above `root`, when its `use` lines list `root`
/// (as Go does: the nearest go.work decides).
fn workspace_for(change: &Change, root: &str) -> Option<Workspace> {
    for dir in change::ancestors(root) {
        let file = change::join(&dir, "go.work");
        if !change.exists(&file) {
            continue;
        }
        let text = change.read_text(&file).unwrap_or_default();
        let uses: Vec<String> = pins::go_work_uses(&text).iter().filter_map(|u| change::normalize(&change::join(&dir, u))).collect();
        return uses.iter().any(|u| u == root).then_some(Workspace { file, uses });
    }
    None
}

/// Every file the module's copy needs: its own set, and for a workspace the
/// go.work, go.work.sum and each `use` module (plus go.work `replace` folders).
fn sources(change: &Change, m: &Module) -> Vec<String> {
    let mut out: BTreeSet<String> = copy_set(change, &m.root).into_iter().collect();
    if let Some(ws) = &m.workspace {
        let dir = change::parent(&ws.file);
        out.insert(ws.file.clone());
        let sum = change::join(dir, "go.work.sum");
        if change.exists(&sum) {
            out.insert(sum);
        }
        let mut roots = ws.uses.clone();
        for target in pins::go_mod_replaces(&change.read_text(&ws.file).unwrap_or_default()) {
            if let Some(norm) = change::normalize(&change::join(dir, &target)) {
                roots.push(norm);
            }
        }
        for r in roots.iter().filter(|r| change.exists(&change::join(r, "go.mod"))) {
            out.extend(copy_set(change, r));
        }
    }
    out.into_iter().collect()
}

/// Files to copy for the module at `root`: go.mod, go.sum, `vendor/`, and
/// every file in a folder that holds a .go file or below such a folder
/// (`//go:embed` cannot reach upward). Nested modules stay out; folders of
/// local `replace` directives are added the same way.
fn copy_set(change: &Change, root: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    let mut done = BTreeSet::new();
    let mut queue = vec![root.to_string()];
    while let Some(dir) = queue.pop() {
        if !done.insert(dir.clone()) {
            continue;
        }
        out.extend(module_files(change, &dir));
        let go_mod = change::join(&dir, "go.mod");
        let text = change.read_text(&go_mod).unwrap_or_default();
        for target in pins::go_mod_replaces(&text) {
            if let Some(norm) = change::normalize(&change::join(&dir, &target))
                && change.exists(&change::join(&norm, "go.mod"))
            {
                queue.push(norm);
            }
        }
    }
    out.into_iter().collect()
}

fn module_files(change: &Change, root: &str) -> Vec<String> {
    let all = change.under(root, |_| true);
    let rel = |p: &str| -> String { if root.is_empty() { p.to_string() } else { p.trim_prefix(format!("{root}/").as_str()).to_string() } };
    let vendored = |p: &str| rel(p).starts_with("vendor/");
    let nested: Vec<String> = all
        .iter()
        .filter(|p| change::file_name(p) == "go.mod" && change::parent(p) != root && !vendored(p))
        .map(|p| format!("{}/", change::parent(p)))
        .collect();
    let in_nested = |p: &str| nested.iter().any(|d| p.starts_with(d.as_str()));
    let go_dirs: BTreeSet<&str> = all.iter().filter(|p| change::extension(p) == "go" && !in_nested(p)).map(|p| change::parent(p)).collect();
    all.iter()
        .filter(|p| !in_nested(p))
        .filter(|p| {
            let r = rel(p);
            r == "go.mod" || r == "go.sum" || r.starts_with("vendor/") || change::ancestors(change::parent(p)).iter().any(|d| go_dirs.contains(d.as_str()))
        })
        .cloned()
        .collect()
}

/// Whether the go tool leaves this module-relative file out of `./...`: its
/// walk skips folders named `testdata` or starting with `_` or `.`, and lists
/// a `vendor` folder's own package but not the folders below it, at any
/// depth; go/build ignores file names starting with `_` or `.`.
fn skipped_by_go(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let Some((name, dirs)) = parts.split_last() else { return false };
    name.starts_with(['_', '.'])
        || dirs.iter().enumerate().any(|(i, d)| d.starts_with(['_', '.']) || *d == "testdata" || (*d == "vendor" && i + 1 < dirs.len()))
}

/// Whether a Go file is generated, by go/ast's `IsGenerated` rule: a comment
/// before the package clause has a line `// Code generated <x> DO NOT EDIT.`
/// (go fix does not edit such files).
fn is_generated(text: &str) -> bool {
    let mut rest = text.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        let len = if let Some(line) = rest.strip_prefix("//") {
            line.find('\n').map_or(rest.len(), |i| i + 2)
        } else if let Some(block) = rest.strip_prefix("/*") {
            let Some(close) = block.find("*/") else { return false };
            close + 4
        } else {
            return false;
        };
        let comment = rest[..len].replace('\r', "");
        if comment.split('\n').any(|l| l.strip_prefix("// Code generated ").is_some_and(|r| r.ends_with(" DO NOT EDIT."))) {
            return true;
        }
        rest = &rest[len..];
    }
}

/// One finding of the fix tool, repo-relative.
#[derive(Debug, Clone)]
struct Hit {
    file: String,
    line: u32,
    column: u32,
    analyzer: String,
    message: String,
    /// The GOOS of the pass that found it.
    goos: String,
    /// Its GOARCH (empty for the default one).
    arch: String,
    /// Its build tags (`a,b`; empty for none).
    tags: String,
}

impl Hit {
    /// What a report keeps once per line and rule.
    fn key3(&self) -> Key3 {
        (self.file.clone(), self.line, self.analyzer.clone())
    }
    /// What tells a raised-only diagnostic from a base one.
    fn key5(&self) -> Key5 {
        (self.file.clone(), self.line, self.column, self.analyzer.clone(), self.message.clone())
    }
    fn finding(&self, kind: Kind, upgrade: Option<Upgrade>) -> Finding {
        Finding {
            stack: "go",
            file: self.file.clone(),
            line: self.line,
            column: self.column,
            rule: format!("go/{}", self.analyzer),
            message: self.message.clone(),
            kind,
            source: "tool",
            confidence: confidence(&self.analyzer),
            upgrade,
        }
    }
    /// An `inline` finding of a callee a catalogue rule already reports on
    /// its line (the std calls whose catalogue rule carries the real minimum Go).
    fn catalogued(&self, catalogue: &Catalogued) -> bool {
        self.analyzer == "inline" && inline_target(&self.message).is_some_and(|c| catalogue.contains(&(self.file.clone(), self.line, c.to_string())))
    }
}

/// The base pass's findings: once per file, line and rule, without
/// `inline` findings a catalogue rule covers and without generated files.
fn base_findings(hits: &[Hit], catalogue: &Catalogued, generated: &BTreeSet<String>) -> Vec<Finding> {
    let mut seen = HashSet::new();
    hits.iter().filter(|h| !h.catalogued(catalogue) && !generated.contains(&h.file) && seen.insert(h.key3())).map(|h| h.finding(Kind::Modern, None)).collect()
}

/// Raised-copy hits that the base did not show (compared by file, line,
/// column, analyzer and message), once per file, line and rule; `inline`
/// findings a catalogue rule covers and generated files are left out. Also
/// maps each raised diagnostic to its entry.
fn raised_only(
    base: &[Hit],
    raised: Vec<Hit>,
    wanted: &BTreeSet<String>,
    catalogue: &Catalogued,
    generated: &BTreeSet<String>,
) -> (BTreeMap<Key3, Hit>, HashMap<Key5, Key3>) {
    let base: HashSet<Key5> = base.iter().map(Hit::key5).collect();
    let mut extra = BTreeMap::new();
    let mut by_key = HashMap::new();
    for h in raised {
        if !wanted.contains(&h.file) || generated.contains(&h.file) || base.contains(&h.key5()) || h.catalogued(catalogue) {
            continue;
        }
        by_key.insert(h.key5(), h.key3());
        extra.entry(h.key3()).or_insert(h);
    }
    (extra, by_key)
}

/// A diagnostic as printed, before it is mapped into the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Diag {
    path: String,
    line: u32,
    column: u32,
    analyzer: String,
    message: String,
    has_fix: bool,
}

#[derive(Debug, Default)]
struct VetJson {
    diags: Vec<Diag>,
    fixes: Vec<(String, u32, u32, String, Value)>,
    /// `<package> <analyzer>: <error>` for analyzers that reported an error.
    errors: Vec<String>,
    /// Package ids with an entry, as [`package_id`] reads them: `pkg`, and
    /// `pkg_test` for its external test package.
    packages: BTreeSet<String>,
    /// Package ids with an analyzer that reported an error: not analysed.
    errored: BTreeSet<String>,
    /// `{}` objects: each is one package vet analysed without a finding, unnamed.
    clean: usize,
    /// Top-level JSON objects read (`{}` included).
    objects: usize,
    /// Why parsing stopped early, if it did.
    broken: Option<String>,
}

/// `path:line:col` (or `path.go:line`), read from the right so a Windows
/// drive colon stays in the path.
fn parse_posn(posn: &str) -> Option<(String, u32, u32)> {
    let num = |s: &str| s.parse::<u32>().ok();
    let (rest, last) = posn.rsplit_once(':')?;
    let last = num(last)?;
    if let Some((path, line)) = rest.rsplit_once(':')
        && let Some(line) = num(line)
        && !path.is_empty()
    {
        return Some((path.to_string(), line, last));
    }
    // Without a column only a .go path is believable (`C:\a.go:12`, not `a.go:x:1`).
    Path::new(rest).extension().is_some_and(|e| e == "go").then(|| (rest.to_string(), last, 0))
}

/// The package a JSON key or a `# ` header names: its first word as written
/// (`example.com/m/a_test [example.com/m/a.test]` is `example.com/m/a_test`;
/// go1.27's second header line `[example.com/m/a]` is `example.com/m/a`).
/// Never folded by a `_test` suffix: a folder `e2e_test` is a package of its own.
fn package_id(key: &str) -> String {
    let first = key.split_whitespace().next().unwrap_or(key);
    first.strip_prefix('[').and_then(|w| w.strip_suffix(']')).unwrap_or(first).to_string()
}

/// The concatenated JSON objects `go vet -json` prints: `{}` for a clean
/// package, else `{"<package>": {"<analyzer>": [diagnostics] | {"error": "..."}}}`.
/// Package keys may carry a test variant (`pkg [pkg.test]`); only `posn` counts.
fn parse_vet(stdout: &[u8]) -> VetJson {
    let mut out = VetJson::default();
    for item in serde_json::Deserializer::from_slice(stdout).into_iter::<Value>() {
        let v = match item {
            Ok(v) => v,
            Err(e) => {
                out.broken = Some(e.to_string());
                break;
            }
        };
        out.objects += 1;
        let Some(packages) = v.as_object() else { continue };
        out.clean += usize::from(packages.is_empty());
        for (package, analyzers) in packages {
            out.packages.insert(package_id(package));
            let Some(analyzers) = analyzers.as_object() else { continue };
            for (analyzer, result) in analyzers {
                if let Some(err) = result.get("error") {
                    let text = err.as_str().map_or_else(|| err.to_string(), String::from);
                    out.errors.push(format!("{package} {analyzer}: {}", text.chars().take(200).collect::<String>()));
                    out.errored.insert(package_id(package));
                    continue;
                }
                for d in result.as_array().into_iter().flatten() {
                    let Some((path, line, column)) = d.get("posn").and_then(Value::as_str).and_then(parse_posn) else { continue };
                    if let Some(fix) = d.pointer("/suggested_fixes/0") {
                        out.fixes.push((path.clone(), line, column, analyzer.clone(), fix.clone()));
                    }
                    out.diags.push(Diag {
                        path,
                        line,
                        column,
                        analyzer: analyzer.clone(),
                        message: d.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                        has_fix: d.get("suggested_fixes").and_then(Value::as_array).is_some_and(|f| !f.is_empty()),
                    });
                }
            }
        }
    }
    out
}

/// What vet did not analyse of a listed package: all of it (vet's unit `pkg`
/// holds its `GoFiles` and `TestGoFiles`, and the external tests need it), or
/// only its external test package (unit `pkg_test`, the `XTestGoFiles`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failed {
    Package,
    External,
}

/// The package ids of the `# <package>` failure headers on stderr.
fn failure_headers(stderr: &str) -> BTreeSet<String> {
    stderr.lines().filter_map(|l| l.strip_prefix("# ")).filter(|r| !r.trim().is_empty()).map(package_id).collect()
}

/// The units go vet analyses for a listed package: `ImportPath` (`GoFiles` and
/// `TestGoFiles`, when it has any) and `ImportPath + "_test"` (`XTestGoFiles`).
fn vet_units(p: &Pkg) -> Vec<(String, Failed)> {
    let mut out = Vec::new();
    if p.files.iter().any(|f| !p.xtests.contains(f)) {
        out.push((p.import_path.clone(), Failed::Package));
    }
    if !p.xtests.is_empty() {
        out.push((format!("{}_test", p.import_path), Failed::External));
    }
    out
}

/// The listed packages of one vet run that it did not analyse, by import
/// path. A unit failed when an analyzer reported an error for it or a
/// failure header names it exactly and it has no JSON entry. A failure that
/// names no listed unit (a dependency that does not compile) leaves its
/// dependents silent: when fewer `{}` objects came than units without an
/// entry, nothing says which of those vet analysed, so all of them failed.
/// A cut JSON stream fails every listed package.
fn failed_packages(headers: &BTreeSet<String>, vet: &VetJson, listed: &[&Pkg]) -> BTreeMap<String, Failed> {
    fn mark(out: &mut BTreeMap<String, Failed>, p: &Pkg, scope: Failed) {
        let entry = out.entry(p.import_path.clone()).or_insert(scope);
        if scope == Failed::Package {
            *entry = Failed::Package;
        }
    }
    let mut out = BTreeMap::new();
    if vet.broken.is_some() {
        for p in listed {
            mark(&mut out, p, Failed::Package);
        }
        return out;
    }
    let mut unnamed = Vec::new();
    for p in listed {
        for (id, scope) in vet_units(p) {
            let named = headers.contains(&id) && !vet.packages.contains(&id);
            if vet.errored.contains(&id) || named {
                mark(&mut out, p, scope);
                if named && scope == Failed::Package {
                    // It did not type-check, so its external tests printed nothing either.
                    break;
                }
            } else if !vet.packages.contains(&id) {
                unnamed.push((*p, scope));
            }
        }
    }
    if unnamed.len() > vet.clean {
        for (p, scope) in unnamed {
            mark(&mut out, p, scope);
        }
    }
    out
}

/// An inliner refusal on a changed line: `cannot inline call to <callee>
/// (declared using <declared>) into a file using goX`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    file: String,
    line: u32,
    column: u32,
    callee: String,
    declared: String,
}

impl Refusal {
    /// The std call as a `modern` `go/inline` finding; `why` says, as a
    /// clause a user reads, why the newer-Go check did not show the
    /// inliner's own finding for it.
    fn finding(&self, toolchain: &str, why: &str) -> Finding {
        Finding {
            stack: "go",
            file: self.file.clone(),
            line: self.line,
            column: self.column,
            rule: "go/inline".into(),
            message: format!(
                "Call of {} should be inlined (std replacement exists; go fix applies it once the go line reaches {toolchain}; {why}, so this comes from go fix's refusal alone)",
                self.callee
            ),
            kind: Kind::Modern,
            source: "tool",
            confidence: confidence("inline"),
            upgrade: None,
        }
    }
}

/// The module's go line, which a std inline call's replacement may need
/// raised (see [`inline_min`]).
struct GoLine<'a> {
    have: GoVersion,
    /// The go.mod `go` value, the upgrade's `from`.
    pin: String,
    newest: &'a str,
}

/// A std inline finding whose replacement needs a newer go line than the
/// module's (`io.ReadAll` at `go 1.13`): `needs-newer` to the rule's `min`,
/// like the catalogue rule would be.
fn hold_to_min(f: &mut Finding, callee: &str, line: &GoLine) {
    let Some(min) = inline_min(callee) else { return };
    let Some(need) = pins::go_version(min) else { return };
    if (line.have.major, line.have.minor) < (need.major, need.minor) {
        f.kind = Kind::NeedsNewer;
        f.upgrade = Some(Upgrade { pin: PIN.into(), from: line.pin.clone(), to: min.into(), note: format!("newest stable Go is {}", line.newest) });
    }
}

/// `(callee, declared)` of the inliner's refusal to inline a newer callee into an older file.
fn parse_refusal(message: &str) -> Option<(String, String)> {
    let rest = message.strip_prefix("cannot inline call to ")?;
    let (callee, rest) = rest.split_once(" (declared using ")?;
    let (declared, rest) = rest.split_once(')')?;
    rest.trim_start().starts_with("into a file using go").then(|| (callee.to_string(), declared.to_string()))
}

/// The callee of `Call of <callee> should be inlined`.
fn inline_callee(message: &str) -> Option<&str> {
    message.strip_prefix("Call of ")?.strip_suffix(" should be inlined")
}

/// The callee of a call, or the constant, an `inline` finding names.
fn inline_target(message: &str) -> Option<&str> {
    inline_callee(message).or_else(|| message.strip_prefix("Constant ")?.strip_suffix(" should be inlined"))
}

/// The package qualifier of `ioutil.ReadAll` or `(*bytes.Buffer).M`; `None` for a local `Old`.
fn qualifier(callee: &str) -> Option<&str> {
    let (q, _) = callee.trim_start_matches(['(', '*']).split_once('.')?;
    (!q.is_empty()).then_some(q)
}

/// One import of a Go file: the name the file uses (an alias, `.`, or the
/// package's own name), the package's own name and the path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Import {
    local: String,
    name: String,
    path: String,
}

/// The import path of the package a callee of the inliner (`ioutil.ReadAll`,
/// `(*archsimd.Int8x16).Merge`) belongs to, in the Go file `source`. The
/// inliner qualifies by the package's own name, so an aliased (`iu
/// "io/ioutil"`) or dot import of it counts; a blank import never does. When
/// two imports could be meant, the call on `line` decides (`iu.ReadAll`).
fn callee_import_path(source: &str, callee: &str, line: u32) -> Option<String> {
    let q = qualifier(callee)?;
    let (_, rest) = callee.trim_start_matches(['(', '*']).split_once('.')?;
    let member = rest.split(['.', ')']).next().unwrap_or(rest);
    let imports = imports_of(source);
    let mut candidates: Vec<&Import> = imports.iter().filter(|i| i.name == q || i.local == q).collect();
    candidates.dedup_by(|a, b| a.path == b.path);
    let paths: BTreeSet<&str> = candidates.iter().map(|i| i.path.as_str()).collect();
    if paths.len() <= 1 {
        return paths.first().map(|p| (*p).to_string());
    }
    let text = source.lines().nth(usize::try_from(line).ok()?.checked_sub(1)?)?;
    let on_line: BTreeSet<&str> = candidates.iter().filter(|i| i.local != "." && mentions(text, &i.local, member)).map(|i| i.path.as_str()).collect();
    (on_line.len() == 1).then(|| on_line.first().map(|p| (*p).to_string())).flatten()
}

/// Whether `text` has `local.member` with no identifier character before it.
fn mentions(text: &str, local: &str, member: &str) -> bool {
    let needle = format!("{local}.{member}");
    text.match_indices(&needle).any(|(at, _)| !text[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.'))
}

/// The imports of the Go file `source`, blank ones left out.
fn imports_of(source: &str) -> Vec<Import> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in source.lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let spec = if in_block {
            if code.starts_with(')') {
                in_block = false;
                continue;
            }
            code
        } else if let Some(rest) = code.strip_prefix("import").filter(|r| r.starts_with([' ', '\t', '(', '"'])) {
            let rest = rest.trim_start();
            match rest.strip_prefix('(') {
                Some(inner) => {
                    in_block = true;
                    inner.trim()
                }
                None => rest,
            }
        } else if ["func ", "var ", "type ", "const "].iter().any(|k| code.starts_with(k)) {
            break;
        } else {
            continue;
        };
        // `"io/ioutil"` or the raw string `` `io/ioutil` ``.
        let Some(open) = spec.find(['"', '`']) else { continue };
        let quote = spec[open..].chars().next().unwrap_or('"');
        let Some(len) = spec[open + 1..].find(quote) else { continue };
        let path = &spec[open + 1..open + 1 + len];
        let alias = spec[..open].trim();
        if alias == "_" {
            continue;
        }
        let mut parts: Vec<&str> = path.split('/').collect();
        if parts.len() > 1 && parts.last().is_some_and(|p| p.len() > 1 && p.starts_with('v') && p[1..].bytes().all(|b| b.is_ascii_digit())) {
            parts.pop();
        }
        let name = parts.last().copied().unwrap_or(path).to_string();
        let local = if alias.is_empty() { name.clone() } else { alias.to_string() };
        out.push(Import { local, name, path: path.to_string() });
    }
    out
}

/// The fallback std test when `go list std` failed: no dot in the first path element.
fn dotless(path: &str) -> bool {
    !path.split('/').next().unwrap_or("").contains('.')
}

/// The base pass's refusals that are only about the Go version: a std callee
/// declared with the toolchain's Go (every std file is), on a wanted,
/// hand-written file, and not a call a catalogue rule reports on its line.
/// Once per file, line and callee. These are `modern` (never stepped): the
/// raised copy only confirms that the inliner then offers the fix.
fn std_refusals(
    refusals: &[Refusal],
    toolchain: GoVersion,
    source: &dyn Fn(&str) -> Option<String>,
    is_std: &dyn Fn(&str) -> bool,
    wanted: &BTreeSet<String>,
    generated: &BTreeSet<String>,
    catalogue: &Catalogued,
) -> Vec<Refusal> {
    let mut seen = HashSet::new();
    refusals
        .iter()
        .filter(|r| wanted.contains(&r.file) && !generated.contains(&r.file))
        .filter(|r| !catalogue.contains(&(r.file.clone(), r.line, r.callee.clone())))
        .filter(|r| pins::go_version(&r.declared).is_some_and(|v| (v.major, v.minor) == (toolchain.major, toolchain.minor)))
        .filter(|r| source(&r.file).and_then(|s| callee_import_path(&s, &r.callee, r.line)).is_some_and(|p| is_std(&p)))
        .filter(|r| seen.insert((r.file.clone(), r.line, r.callee.clone())))
        .cloned()
        .collect()
}

/// Raised-only `inline` findings of the calls in `std` (see [`std_refusals`]):
/// taken out of `extra`, as the raised copy's own findings.
fn std_inlines(extra: &mut BTreeMap<Key3, Hit>, std: &[Refusal]) -> Vec<Hit> {
    let refused = |h: &Hit| inline_callee(&h.message).is_some_and(|callee| std.iter().any(|r| r.file == h.file && r.line == h.line && r.callee == callee));
    let keys: Vec<Key3> = extra.iter().filter(|(_, h)| h.analyzer == "inline" && refused(h)).map(|(k, _)| k.clone()).collect();
    keys.into_iter().filter_map(|k| extra.remove(&k)).collect()
}

/// The findings of the std calls in `std`: the raised copy's own finding
/// where it showed one; when the raised copy did not analyse every package
/// cleanly (`unconfirmed` says why, as a clause a user reads), the refusal
/// itself for each call it did not show, so the finding never goes missing
/// with the copy. `modern`, unless the replacement needs a newer go line
/// than the module's (`needs-newer`, see [`hold_to_min`]).
fn std_findings(std: &[Refusal], confirmed: &[Hit], toolchain: &str, unconfirmed: Option<&str>, line: &GoLine) -> Vec<Finding> {
    let mut out: Vec<Finding> = confirmed
        .iter()
        .map(|h| {
            let mut f = h.finding(Kind::Modern, None);
            f.message = format!("{} (std replacement exists; go fix applies it once the go line reaches {toolchain})", f.message);
            if let Some(callee) = inline_callee(&h.message) {
                hold_to_min(&mut f, callee, line);
            }
            f
        })
        .collect();
    if let Some(why) = unconfirmed {
        let shown = |r: &Refusal| confirmed.iter().any(|h| h.file == r.file && h.line == r.line && inline_callee(&h.message) == Some(r.callee.as_str()));
        out.extend(std.iter().filter(|r| !shown(r)).map(|r| {
            let mut f = r.finding(toolchain, why);
            hold_to_min(&mut f, &r.callee, line);
            f
        }));
    }
    out
}

/// A "what to do" for go's common load failures.
fn hint(stderr: &str) -> Option<&'static str> {
    let has = |s: &str| stderr.contains(s);
    if has("no matching files found") || has("cannot embed") {
        Some("a //go:embed pattern points at files git does not track; build them before the scan")
    } else if has("updates to go.mod needed") || has("missing go.sum entry") {
        Some("go.mod or go.sum is not tidy; run `go mod tidy` in the repository")
    } else if has("no required module provides package") {
        Some("an import is in no module of go.mod or the go.work `use` list; run `go mod tidy` in the repository")
    } else if has("dial tcp") || has("no such host") || has("connection refused") {
        Some("a module download failed; check the network or GOPROXY, or run `go mod download` once online")
    } else {
        None
    }
}

fn with_hint(tail: &str, stderr: &str) -> String {
    hint(stderr).map_or_else(|| tail.to_string(), |h| format!("({h}) {tail}"))
}

/// One package of `go list -json`.
#[derive(Debug, Clone)]
struct Pkg {
    import_path: String,
    /// Repo-relative folder.
    dir: String,
    /// Repo-relative files the build (tests included) compiles.
    files: Vec<String>,
    /// The external test files (`package <name>_test`, vet's unit `<ImportPath>_test`) among them.
    xtests: BTreeSet<String>,
    /// Why go cannot load it (`Error`, else the first `DepsErrors`), `pos: err`.
    error: Option<String>,
}

/// The `go list -json` fields read. The embed fields make go list resolve
/// `//go:embed` patterns, so their errors show in `Error` and `DepsErrors`.
const LIST_FIELDS: &str = "-json=ImportPath,Dir,GoFiles,CgoFiles,TestGoFiles,XTestGoFiles,EmbedFiles,TestEmbedFiles,XTestEmbedFiles,Error,DepsErrors";

fn parse_list(stdout: &[u8], copy: &Path) -> Vec<Pkg> {
    let err_of = |e: &Value| -> Option<String> {
        let text = e.get("Err").and_then(Value::as_str)?;
        let pos = e.get("Pos").and_then(Value::as_str).unwrap_or("");
        Some(if pos.is_empty() { text.to_string() } else { format!("{pos}: {text}") })
    };
    let mut out = Vec::new();
    for v in serde_json::Deserializer::from_slice(stdout).into_iter::<Value>().map_while(Result::ok) {
        let error = v.get("Error").and_then(err_of).or_else(|| v.get("DepsErrors").and_then(Value::as_array).and_then(|a| a.iter().find_map(err_of)));
        let Some(dir) = v.get("Dir").and_then(Value::as_str).and_then(|d| super::rel_to(copy, d)) else { continue };
        let mut files = Vec::new();
        let mut xtests = BTreeSet::new();
        for key in ["GoFiles", "CgoFiles", "TestGoFiles", "XTestGoFiles"] {
            for name in v.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                let f = change::join(&dir, name);
                if key == "XTestGoFiles" {
                    xtests.insert(f.clone());
                }
                files.push(f);
            }
        }
        out.push(Pkg { import_path: v.get("ImportPath").and_then(Value::as_str).unwrap_or("").to_string(), dir, files, xtests, error });
    }
    out
}

/// One `go vet` pass: the GOOS, the GOARCH, the build tags (`a,b`; empty for none) and the package patterns.
#[derive(Debug, Clone)]
struct Pass {
    goos: String,
    /// Empty for the default GOARCH of the GOOS.
    arch: String,
    tags: String,
    patterns: Vec<String>,
}

impl Pass {
    fn label(&self) -> String {
        pass_label(&self.goos, &self.arch, &self.tags)
    }
}

/// `GOOS=linux`, `GOOS=linux GOARCH=arm64`, or `GOOS=linux -tags a,b`.
fn pass_label(goos: &str, arch: &str, tags: &str) -> String {
    let arch = if arch.is_empty() { String::new() } else { format!(" GOARCH={arch}") };
    if tags.is_empty() { format!("GOOS={goos}{arch}") } else { format!("GOOS={goos}{arch} -tags {tags}") }
}

#[derive(Default)]
struct VetRun {
    hits: Vec<Hit>,
    fixes: Vec<crate::patch::Fix>,
    /// "cannot inline … into a file using goX" diagnostics.
    blocked: Vec<Refusal>,
    notes: Vec<String>,
    failed: BTreeMap<String, Failed>,
    /// The error lines of a failed run.
    errors: Vec<String>,
}

/// One vet run. `Err` when it failed without JSON and without naming the
/// packages that failed (`# pkg` headers), or timed out. `listed` maps the
/// pass's patterns to their packages; those vet did not analyse are in
/// `failed`, so a later GOOS can retry them (empty `listed`: not tracked).
fn vet(go: &Go, site: &Site, pass: &Pass, mod_mod: bool, listed: &BTreeMap<String, &Pkg>) -> Result<VetRun, String> {
    let mut run = VetRun::default();
    // Chunks keep the command line under the Windows limit.
    let fixed = go.cmd(site, &pass.goos, &pass.arch)?.args(vet_args(&go.fix, &go.off, mod_mod, &pass.tags, &[])).line_len();
    for chunk in crate::proc::chunks(fixed, &pass.patterns) {
        let out = go.run(go.cmd(site, &pass.goos, &pass.arch)?.args(vet_args(&go.fix, &go.off, mod_mod, &pass.tags, chunk)))?;
        let parsed = parse_vet(&out.stdout);
        let stderr = out.stderr_text();
        let headers = failure_headers(&stderr);
        if !out.ok() && parsed.objects == 0 {
            if stderr.contains("no packages to vet") {
                continue;
            }
            if headers.is_empty() {
                return Err(with_hint(&out.tail(4), &stderr));
            }
        }
        if !out.ok() {
            let error = with_hint(&out.tail(3), &stderr);
            run.notes.push(format!("go vet ({}) reported errors: {error}", pass.label()));
            run.errors.push(format!("{}: {error}", pass.label()));
        }
        let in_chunk: Vec<&Pkg> = chunk.iter().filter_map(|p| listed.get(p).copied()).collect();
        run.failed.extend(failed_packages(&headers, &parsed, &in_chunk));
        if let Some(e) = parsed.broken {
            run.notes.push(format!("go vet JSON ({}) stopped early: {e}", pass.label()));
            run.errors.push(format!("{}: go vet JSON stopped early: {e}", pass.label()));
        }
        run.errors.extend(parsed.errors.iter().map(|e| format!("{}: go fix analyzer error: {e}", pass.label())));
        run.notes.extend(parsed.errors.into_iter().map(|e| format!("go fix analyzer error: {e}")));
        for (path, line, column, analyzer, fix) in parsed.fixes {
            let Some(file) = super::rel_to(&site.copy, &path) else { continue };
            let edits: Option<Vec<_>> = fix.get("edits").and_then(Value::as_array).map_or_default(|edits| {
                edits
                    .iter()
                    .map(|e| {
                        Some(crate::patch::Edit {
                            file: super::rel_to(&site.copy, e.get("filename")?.as_str()?)?,
                            start: usize::try_from(e.get("start")?.as_u64()?).ok()?,
                            end: usize::try_from(e.get("end")?.as_u64()?).ok()?,
                            text: e.get("new")?.as_str()?.into(),
                        })
                    })
                    .collect()
            });
            if let Some(edits) = edits.filter(|e| !e.is_empty()) {
                let finding = Finding {
                    stack: "go",
                    file,
                    line,
                    column,
                    rule: format!("go/{analyzer}"),
                    message: String::new(),
                    kind: Kind::Modern,
                    confidence: confidence(&analyzer),
                    source: "tool",
                    upgrade: None,
                };
                run.fixes.push(crate::patch::Fix { finding, edits });
            }
        }
        for d in parsed.diags {
            // An inline diagnostic without a fix is the inliner giving up, not a finding.
            if d.analyzer == "inline" && !d.has_fix {
                if let Some((callee, declared)) = parse_refusal(&d.message)
                    && let Some(file) = super::rel_to(&site.copy, &d.path)
                {
                    run.blocked.push(Refusal { file, line: d.line, column: d.column, callee, declared });
                }
                continue;
            }
            let Some(file) = super::rel_to(&site.copy, &d.path) else { continue };
            run.hits.push(Hit {
                file,
                line: d.line,
                column: d.column,
                analyzer: d.analyzer,
                message: d.message,
                goos: pass.goos.clone(),
                arch: pass.arch.clone(),
                tags: pass.tags.clone(),
            });
        }
    }
    Ok(run)
}

fn list(go: &Go, site: &Site, (goos, arch, tags): (&str, &str, &str), patterns: &[String]) -> Result<Vec<Pkg>, String> {
    let mut pkgs = Vec::new();
    let mut head = vec!["list".to_string(), "-e".into(), LIST_FIELDS.into()];
    if !tags.is_empty() {
        head.push(format!("-tags={tags}"));
    }
    let fixed = go.cmd(site, goos, arch)?.args(&head).line_len();
    for chunk in crate::proc::chunks(fixed, patterns) {
        let cmd = go.cmd(site, goos, arch)?.args(&head).args(chunk);
        let out = go.run(cmd)?;
        if !out.ok() {
            return Err(with_hint(&out.tail(4), &out.stderr_text()));
        }
        pkgs.extend(parse_list(&out.stdout, &site.copy));
    }
    Ok(pkgs)
}

/// What the base copy showed.
struct Base {
    hits: Vec<Hit>,
    fixes: Vec<crate::patch::Fix>,
    passes: Vec<Pass>,
    blocked: Vec<Refusal>,
    uncovered: BTreeSet<String>,
    /// Changed files of packages go cannot load, with the reason.
    unloadable: BTreeMap<String, String>,
    /// Changed files no pass can compile (constraints no pass meets, or beyond
    /// the cap on extra passes), with the reason.
    unreachable: BTreeMap<String, String>,
    /// Files beyond the cap on extra passes, with the reason: `unreachable` once
    /// every pass has run and they are still uncovered.
    over_cap: BTreeMap<String, String>,
    timed_out: bool,
}

/// Extra (GOOS, tags) passes per module, for files only a build tag or a GOOS
/// outside the standard passes includes.
const MAX_EXTRA_PASSES: usize = 3;

/// One planned go list and vet round: `only` limits it to those files.
struct Round {
    goos: String,
    arch: String,
    tags: String,
    only: Option<BTreeSet<String>>,
}

const KNOWN_GOOS: [&str; 18] = [
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "zos",
];

const KNOWN_GOARCH: [&str; 24] = [
    "386",
    "amd64",
    "amd64p32",
    "arm",
    "armbe",
    "arm64",
    "arm64be",
    "loong64",
    "mips",
    "mipsle",
    "mips64",
    "mips64le",
    "mips64p32",
    "mips64p32le",
    "ppc",
    "ppc64",
    "ppc64le",
    "riscv",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "wasm",
];

const UNIX_GOOS: [&str; 12] = ["aix", "android", "darwin", "dragonfly", "freebsd", "hurd", "illumos", "ios", "linux", "netbsd", "openbsd", "solaris"];

/// Whether build tag `tag` holds for `goos`/`arch`: the GOOS (with the ones it
/// implies), the GOARCH, `unix`, `gc`, `go1.N`; `cgo` and `gccgo` never hold
/// (cross passes have no C compiler). `None` for a custom tag.
fn builtin_tag(tag: &str, goos: &str, arch: &str) -> Option<bool> {
    let implied = match goos {
        "android" => Some("linux"),
        "illumos" => Some("solaris"),
        "ios" => Some("darwin"),
        _ => None,
    };
    Some(match tag {
        t if KNOWN_GOOS.contains(&t) => t == goos || implied == Some(t),
        t if KNOWN_GOARCH.contains(&t) => t == arch,
        "unix" => UNIX_GOOS.contains(&goos),
        "gc" => true,
        "cgo" | "gccgo" => false,
        t if t.strip_prefix("go1.").is_some_and(|n| n.parse::<u32>().is_ok()) => true,
        _ => return None,
    })
}

const CONSTRAINT_OPS: &str = "()!&|";

/// `a && (b || !c)` split into operators and words.
fn constraint_tokens(expr: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut word = None;
    for (i, c) in expr.char_indices() {
        let op = CONSTRAINT_OPS.contains(c);
        if let Some(start) = word.filter(|_| op || c.is_whitespace()) {
            out.push(&expr[start..i]);
            word = None;
        }
        if op {
            out.push(&expr[i..=i]);
        } else if word.is_none() && !c.is_whitespace() {
            word = Some(i);
        }
    }
    out.extend(word.map(|s| &expr[s..]));
    out
}

/// Evaluates a `//go:build` expression; `tag` says whether a word holds.
struct Constraint<'a> {
    tokens: Vec<&'a str>,
    at: usize,
    tag: &'a dyn Fn(&str) -> bool,
}

impl Constraint<'_> {
    fn eat(&mut self, op: &str) -> bool {
        let hit = self.tokens.get(self.at) == Some(&op);
        self.at += usize::from(hit);
        hit
    }
    fn or(&mut self) -> bool {
        let mut v = self.and();
        while self.eat("|") {
            self.eat("|");
            v |= self.and();
        }
        v
    }
    fn and(&mut self) -> bool {
        let mut v = self.not();
        while self.eat("&") {
            self.eat("&");
            v &= self.not();
        }
        v
    }
    fn not(&mut self) -> bool {
        if self.eat("!") {
            return !self.not();
        }
        if self.eat("(") {
            let v = self.or();
            self.eat(")");
            return v;
        }
        let word = self.tokens.get(self.at).copied();
        self.at += 1;
        word.is_some_and(self.tag)
    }
}

/// The (GOOS, GOARCH, tags) pass that compiles `name` (a file name): the GOOS and
/// GOARCH its name asks for, and the fewest custom build tags that satisfy
/// its `//go:build` expression. The GOARCH is empty when it is the default one
/// of the GOOS (the host's, else amd64). `Err` says why no pass can (cgo is off).
fn needs(name: &str, expr: Option<&str>, host: (&str, &str), pairs: Option<&Pairs>) -> Result<(String, String, String), String> {
    let stem = name.trim_suffix(".go");
    let parts: Vec<&str> = stem.trim_suffix("_test").split('_').collect();
    let (mut name_os, mut name_arch) = (None, None);
    if let [.., prev, last] = parts.as_slice() {
        if KNOWN_GOARCH.contains(last) {
            name_arch = Some(*last);
            name_os = (parts.len() >= 3 && KNOWN_GOOS.contains(prev)).then_some(*prev);
        } else if KNOWN_GOOS.contains(last) {
            name_os = Some(*last);
        }
    }
    let words: Vec<&str> = expr.map_or_else(Vec::new, constraint_tokens).into_iter().filter(|t| !t.contains(|c| CONSTRAINT_OPS.contains(c))).collect();
    let custom: BTreeSet<&str> = words.iter().copied().filter(|w| builtin_tag(w, "", "").is_none()).collect();
    if custom.len() > 6 {
        return Err(format!("its build constraint names {} custom tags: too many to combine", custom.len()));
    }
    let custom: Vec<&str> = custom.into_iter().collect();
    let mut masks: Vec<u32> = (0..1 << custom.len()).collect();
    masks.sort_by_key(|m| m.count_ones());
    let unix = words.contains(&"unix").then_some("linux");
    // An expression that negates (`!amd64 && !arm64`) is met by a name it does not mention.
    let negates = expr.is_some_and(|e| e.contains('!'));
    let unnamed = |pool: &[&'static str], fits: &dyn Fn(&str) -> bool| negates.then(|| pool.iter().copied().find(|p| !words.contains(p) && fits(p))).flatten();
    let goos_list: Vec<&str> = name_os.map_or_else(
        || {
            std::iter::once(host.0)
                .chain(words.iter().copied().filter(|w| KNOWN_GOOS.contains(w)))
                .chain(unix)
                .chain(unnamed(&FALLBACK_GOOS, &|_| true))
                .collect()
        },
        |os| vec![os],
    );
    let mut why = String::new();
    for goos in goos_list {
        let default = default_arch(goos, host, pairs);
        let valid = |a: &str| pairs.is_none_or(|p| p.get(goos).is_some_and(|l| l.iter().any(|x| x == a)));
        let archs: Vec<String> = name_arch.map_or_else(
            || {
                let named: Vec<&str> = words.iter().copied().filter(|w| KNOWN_GOARCH.contains(w)).collect();
                let fallback = if negates { fallback_arch(goos, &named, pairs) } else { None };
                std::iter::once(default.clone()).chain(named.into_iter().map(String::from)).chain(fallback).collect()
            },
            |a| vec![a.to_string()],
        );
        for arch in archs.iter().filter(|a| valid(a)) {
            for mask in &masks {
                let on: Vec<&str> = custom.iter().enumerate().filter(|(i, _)| (mask >> i) & 1 == 1).map(|(_, t)| *t).collect();
                let tag = |t: &str| builtin_tag(t, goos, arch).unwrap_or_else(|| on.contains(&t));
                if expr.is_none_or(|e| Constraint { tokens: constraint_tokens(e), at: 0, tag: &tag }.or()) {
                    return Ok((goos.to_string(), if *arch == default { String::new() } else { arch.clone() }, on.join(",")));
                }
            }
        }
        why = format!("its build constraint `{}` is not met under GOOS={goos} (any GOARCH it names) without cgo", expr.unwrap_or_default());
    }
    Err(why)
}

/// The extra rounds for the files no standard pass compiled: one per
/// (GOOS, GOARCH, tags) combination, at most `MAX_EXTRA_PASSES`; files no pass can
/// compile move to `base.unreachable`; those beyond the cap are in `base.over_cap`.
fn plan_extras(go: &Go, m: &Module, base: &mut Base) -> Vec<Round> {
    let mut groups: BTreeMap<(String, String, String), BTreeSet<String>> = BTreeMap::new();
    for f in base.uncovered.clone() {
        match needs(change::file_name(&f), m.build.get(&f).map(String::as_str), (&go.host_os, &go.host_arch), go.pairs()) {
            // The standard passes already tried it.
            Ok((goos, arch, tags)) if arch.is_empty() && tags.is_empty() && (goos == go.host_os || OTHER_GOOS.contains(&goos.as_str())) => {}
            Ok(combo) => {
                groups.entry(combo).or_default().insert(f);
            }
            Err(why) => {
                base.uncovered.remove(&f);
                base.unreachable.insert(f, why);
            }
        }
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(key, files)| (std::cmp::Reverse(files.len()), key.clone()));
    // Files beyond the cap stay uncovered: a pass that runs may still compile them.
    let beyond = groups.split_off(groups.len().min(MAX_EXTRA_PASSES));
    for ((goos, arch, tags), files) in beyond {
        let why = format!("more than {MAX_EXTRA_PASSES} extra (GOOS, GOARCH, tags) passes needed: this one needs {}", pass_label(&goos, &arch, &tags));
        base.over_cap.extend(files.into_iter().map(|f| (f, why.clone())));
    }
    groups.into_iter().map(|((goos, arch, tags), files)| Round { goos, arch, tags, only: Some(files) }).collect()
}

/// `go list` over `./...` for the host GOOS, then over the folders of the
/// changed files no earlier pass compiled for linux, windows and darwin, then
/// one pass per (GOOS, tags) combination the rest need (`-tags`, another
/// GOOS; at most `MAX_EXTRA_PASSES`); each pass vets only the packages that
/// hold changed files. `Err` only for a host pass that could not run, or when
/// no GOOS analysed any changed file and some failed (a package that
/// type-checks only on Linux is retried there).
#[expect(clippy::too_many_lines, reason = "one linear pipeline: rounds, list, vet, bookkeeping")]
fn base_passes(go: &Go, m: &Module, site: &Site, notes: &mut Vec<String>) -> Result<Base, String> {
    let mut base = Base {
        hits: Vec::new(),
        fixes: Vec::new(),
        passes: Vec::new(),
        blocked: Vec::new(),
        uncovered: m.wanted.clone(),
        unloadable: BTreeMap::new(),
        unreachable: BTreeMap::new(),
        over_cap: BTreeMap::new(),
        timed_out: false,
    };
    let mut errors: Vec<String> = Vec::new();
    let mut analysed_any = false;
    let mut load_errors: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    let standard = std::iter::once(go.host_os.as_str()).chain(OTHER_GOOS.iter().copied().filter(|g| *g != go.host_os));
    let mut rounds: VecDeque<Round> = standard.map(|g| Round { goos: g.into(), arch: String::new(), tags: String::new(), only: None }).collect();
    let mut planned = false;
    let mut i = 0usize;
    loop {
        if rounds.is_empty() && !planned {
            planned = true;
            rounds.extend(plan_extras(go, m, &mut base));
        }
        let Some(Round { goos, arch, tags, only }) = rounds.pop_front() else { break };
        if base.uncovered.is_empty() {
            break;
        }
        let first = i == 0;
        i += 1;
        let label = pass_label(&goos, &arch, &tags);
        let patterns: Vec<String> = if first {
            vec!["./...".into()]
        } else {
            let files = base.uncovered.iter().filter(|f| only.as_ref().is_none_or(|o| o.contains(*f)));
            files.map(|f| m.pattern(change::parent(f))).collect::<BTreeSet<_>>().into_iter().collect()
        };
        if patterns.is_empty() {
            continue;
        }
        let pkgs = match list(go, site, (&goos, &arch, &tags), &patterns) {
            Ok(p) => p,
            Err(_) if go.budget.spent() => {
                base.timed_out = true;
                break;
            }
            Err(e) if first => return Err(format!("go list failed: {e}")),
            Err(e) => {
                notes.push(format!("{}: {label} go list failed: {e}", m.label()));
                continue;
            }
        };
        let (broken, holding): (Vec<&Pkg>, Vec<&Pkg>) =
            pkgs.iter().filter(|p| p.files.iter().any(|f| base.uncovered.contains(f))).partition(|p| p.error.is_some());
        // A package go cannot load would fail the whole vet run: it is left
        // out of this pass and retried under the next GOOS (a Linux-only
        // import loads there); an error every GOOS repeats ends as a note.
        for p in &broken {
            let e = p.error.clone().unwrap_or_default();
            errors.push(format!("{label}: go cannot load {}: {}", p.import_path, with_hint(&e, &e)));
            load_errors.entry(p.import_path.clone()).or_insert_with(|| (e, p.files.clone()));
        }
        if holding.is_empty() {
            continue;
        }
        let listed: BTreeMap<String, &Pkg> = holding.iter().map(|p| (m.pattern(&p.dir), *p)).collect();
        let pass = Pass { goos, arch, tags, patterns: listed.keys().cloned().collect() };
        let run = match vet(go, site, &pass, false, &listed) {
            Ok(r) => r,
            Err(_) if go.budget.spent() => {
                base.timed_out = true;
                break;
            }
            Err(e) if first => return Err(format!("go vet failed: {e}")),
            Err(e) => {
                notes.push(format!("{}: {label} go vet failed: {e}", m.label()));
                errors.push(format!("{label}: {e}"));
                continue;
            }
        };
        notes.extend(run.notes.iter().map(|n| format!("{}: {n}", m.label())));
        errors.extend(run.errors.iter().cloned());
        let mut newly = 0usize;
        let mut analysed: BTreeSet<String> = BTreeSet::new();
        for p in &holding {
            let failed = run.failed.get(&p.import_path).copied();
            if failed != Some(Failed::Package) {
                analysed.insert(m.pattern(&p.dir));
            }
            for f in &p.files {
                if failed == Some(Failed::Package) || (failed == Some(Failed::External) && p.xtests.contains(f)) {
                    continue;
                }
                newly += usize::from(base.uncovered.remove(f));
            }
        }
        analysed_any |= newly > 0;
        if !first && newly > 0 {
            notes.push(format!("{}: {label} pass analysed {newly} file(s) the host build leaves out.", m.label()));
        }
        base.fixes.extend(run.fixes);
        base.blocked.extend(run.blocked);
        base.hits.extend(run.hits.into_iter().filter(|h| m.wanted.contains(&h.file)));
        // The raised copy reruns only the packages this pass analysed.
        if !analysed.is_empty() {
            base.passes.push(Pass { goos: pass.goos, arch: pass.arch, tags: pass.tags, patterns: analysed.into_iter().collect() });
        }
    }
    if !base.timed_out {
        for (f, why) in std::mem::take(&mut base.over_cap) {
            if base.uncovered.remove(&f) {
                base.unreachable.insert(f, why);
            }
        }
    }
    if !base.timed_out && !analysed_any && !errors.is_empty() {
        return Err(format!("no GOOS analysed a changed file: {}", errors.join(" || ")));
    }
    for (pkg, (e, files)) in &load_errors {
        if files.iter().any(|f| base.uncovered.contains(f)) {
            notes.push(format!("{}: {pkg} not analysed, go cannot load it: {}", m.label(), with_hint(e, e)));
            for f in files {
                if base.uncovered.remove(f) {
                    base.unloadable.insert(f.clone(), format!("go cannot load its package {pkg}"));
                }
            }
        }
    }
    Ok(base)
}

/// Copies a module and runs its passes. `Some` names what was not analysed
/// when the time budget ran out.
fn run_module(ctx: &Ctx, report: &mut StackReport, go: &Go, m: &Module, index: usize, newest: &str, catalogue: &Catalogued) -> Option<String> {
    let label = m.label().to_string();
    if m.unreadable {
        report.fail(format!("{label}: cannot read {}", m.go_mod));
        return None;
    }
    let Some(version) = m.version else {
        report.fail(format!("{label}: unreadable go line `{}` in {}", m.pin_value(), m.go_mod));
        return None;
    };
    if version > go.version {
        report.fail(format!(
            "{label}: {} needs go {}, newer than the installed {}; modern-tara never downloads a toolchain (GOTOOLCHAIN=local).",
            m.go_mod,
            m.pin_value(),
            go.version_text
        ));
        return None;
    }
    if !m.ignored.is_empty() {
        report.note(format!("{label}: the go tool never builds {} (testdata, vendor, _ or . names, //go:build ignore); not analysed.", short_list(&m.ignored)));
    }
    if !m.generated.is_empty() {
        report.note(format!(
            "{label}: {} generated file(s) skipped (`// Code generated … DO NOT EDIT.`; go fix does not edit them): {}",
            m.generated.len(),
            short_list(&m.generated.iter().cloned().collect::<Vec<_>>())
        ));
    }
    if m.wanted.is_empty() {
        return None;
    }
    let sources = sources(ctx.change, m);
    let site = match make_site(ctx, m, &format!("go-{index}"), &sources) {
        Ok(s) => s,
        Err(e) => {
            report.fail(e);
            return None;
        }
    };
    if let Some(ws) = &m.workspace {
        report.note(format!("{label}: in the workspace {} (copied, GOWORK set to the copy).", ws.file));
    }
    let mut notes = Vec::new();
    let base = base_passes(go, m, &site, &mut notes);
    for n in notes {
        report.note(n);
    }
    let base = match base {
        Ok(b) => b,
        Err(e) => {
            report.fail(format!("{label}: {e}"));
            return None;
        }
    };
    if ctx.patch {
        report.fixes.extend(base.fixes.iter().cloned());
    }
    report.findings.extend(base_findings(&base.hits, catalogue, &m.generated));
    for (f, why) in &base.unloadable {
        report.unscanned(f.clone(), why.clone());
    }
    for (f, why) in &base.unreachable {
        report.unscanned(f.clone(), why.clone());
    }
    for f in &base.uncovered {
        report.unscanned(f.clone(), if base.timed_out { "time ran out before go vet analysed it" } else { "no GOOS pass compiled it" });
    }
    if base.timed_out {
        return Some(short_list(&base.uncovered.iter().cloned().collect::<Vec<_>>()));
    }
    if !base.uncovered.is_empty() {
        report.note(format!("{label}: not analysed under any GOOS: {}", short_list(&base.uncovered.iter().cloned().collect::<Vec<_>>())));
    }
    let source = |f: &str| fs::read_to_string(site.copy.join(f)).ok();
    let is_std = |p: &str| go.is_std(p);
    let std = std_refusals(&base.blocked, go.version, &source, &is_std, &m.wanted, &m.generated, catalogue);
    let raise = (version.major, version.minor) < (go.version.major, go.version.minor);
    if !raise || base.passes.is_empty() {
        if !base.blocked.is_empty() {
            report.note(format!("{label}: {} call(s) the inline analyzer cannot inline into a file with an older Go version.", base.blocked.len()));
        }
        let line = GoLine { have: version, pin: m.pin_value(), newest };
        report.findings.extend(std_findings(&std, &[], &go.version.minor_text(), Some("the newer-Go check did not run"), &line));
        return None;
    }
    raised_passes(ctx, report, go, m, version, &sources, &base, &std, index, newest, catalogue).then(|| format!("the needs-newer check of {label}"))
}

/// A fresh copy of `sources` and where go runs in it.
fn make_site(ctx: &Ctx, m: &Module, name: &str, sources: &[String]) -> Result<Site, String> {
    let copy = ctx.temp.sub(name)?;
    ctx.change.materialize(&copy, sources)?;
    let cwd = if m.root.is_empty() { copy.clone() } else { change::safe_join(&copy, &m.root).unwrap_or_else(|| copy.clone()) };
    let gowork = m.workspace.as_ref().and_then(|w| change::safe_join(&copy, &w.file));
    Ok(Site { copy, cwd, gowork })
}

/// The raised copy (`go` line = the toolchain), and the minors in between
/// for the findings only it shows. `true` when the time budget ran out.
/// The std inline calls in `std` are reported whatever happens to the copy.
#[expect(clippy::too_many_arguments, reason = "one module's state, passed down once")]
#[expect(clippy::too_many_lines, reason = "one linear pipeline: copy, raise, vet, step minors")]
fn raised_passes(
    ctx: &Ctx,
    report: &mut StackReport,
    go: &Go,
    m: &Module,
    version: GoVersion,
    sources: &[String],
    base: &Base,
    std: &[Refusal],
    index: usize,
    newest: &str,
    catalogue: &Catalogued,
) -> bool {
    let label = m.label();
    let toolchain = go.version.minor_text();
    let full = go.version_text.strip_prefix("go").filter(|v| pins::go_version(v).is_some()).map_or_else(|| toolchain.clone(), String::from);
    // Without the raised copy's verdict, each std call stands on its refusal.
    let line = GoLine { have: version, pin: m.pin_value(), newest };
    let unconfirmed = |report: &mut StackReport, why: &str| report.findings.extend(std_findings(std, &[], &toolchain, Some(why), &line));
    let site = match make_site(ctx, m, &format!("go-{index}-raised"), sources) {
        Ok(s) => s,
        Err(e) => {
            report.note(format!("{label}: the raised copy could not be made, so no needs-newer findings: {e}"));
            unconfirmed(report, "the newer-Go check could not run: its copy could not be made");
            return false;
        }
    };
    let go_mod = site.cwd.join("go.mod");
    let Ok(text) = fs::read_to_string(&go_mod) else {
        report.note(format!("{label}: raised copy has no go.mod"));
        unconfirmed(report, "the newer-Go check could not run: its copy has no go.mod");
        return false;
    };
    let set_go = |v: &str| fs::write(&go_mod, pins::raise_go_mod(&text, v)).map_err(|e| format!("{}: {e}", go_mod.display()));
    // A workspace's go line must be at least each module's.
    let work_raised = site.gowork.as_ref().is_none_or(|w| fs::read_to_string(w).and_then(|t| fs::write(w, pins::raise_go_mod(&t, &full))).is_ok());
    if let Err(e) = set_go(&full).and_then(|()| if work_raised { Ok(()) } else { Err("go.work could not be raised".into()) }) {
        report.note(format!("{label}: the raised copy's go line could not be set, so no needs-newer findings: {e}"));
        unconfirmed(report, "the newer-Go check could not run: its go line could not be set");
        return false;
    }
    // A raised go line can need more go.mod lines (module graph pruning); the
    // copy may change them, except in a vendored module or a workspace.
    let mod_mod = m.workspace.is_none() && !site.cwd.join("vendor").join("modules.txt").is_file();
    let mut raised = Vec::new();
    let mut partial = false;
    for pass in &base.passes {
        match vet(go, &site, pass, mod_mod, &BTreeMap::new()) {
            Ok(run) => {
                for n in &run.notes {
                    report.note(format!("{label}: raised copy (go {full}): {n}"));
                }
                partial |= !run.errors.is_empty();
                raised.extend(run.hits);
            }
            Err(_) if go.budget.spent() => {
                unconfirmed(report, "the newer-Go check ran out of time");
                return true;
            }
            Err(e) => {
                report.note(format!("{label}: the raised copy (go {full}) did not load, so no needs-newer findings: {e}"));
                unconfirmed(report, "the newer-Go check could not run: its copy did not load");
                return false;
            }
        }
    }
    let (mut extra, by_key) = raised_only(&base.hits, raised, &m.wanted, catalogue, &m.generated);
    let confirmed = std_inlines(&mut extra, std);
    let std_now = std_findings(std, &confirmed, &toolchain, partial.then_some("the newer-Go check reported errors"), &line);
    let std_count = std_now.iter().filter(|f| f.kind == Kind::Modern).count();
    report.findings.extend(std_now);
    report.note(format!(
        "{label}: raised copy (go {full}) analysed{}; {} finding(s) appear only there (needs-newer){}.",
        if partial { " with errors" } else { "" },
        extra.len(),
        if std_count == 0 { String::new() } else { format!(", {std_count} std inline call(s) reported as modern") }
    ));
    if extra.is_empty() {
        return false;
    }

    // The first minor that shows each one: only its package folders, per GOOS.
    let mut first_seen: HashMap<Key3, u32> = HashMap::new();
    let mut steps: BTreeMap<(String, String, String), BTreeSet<String>> = BTreeMap::new();
    for h in extra.values() {
        steps.entry((h.goos.clone(), h.arch.clone(), h.tags.clone())).or_default().insert(m.pattern(change::parent(&h.file)));
    }
    let mut timed_out = false;
    if version.major == go.version.major {
        'steps: for minor in version.minor + 1..go.version.minor {
            if first_seen.len() == extra.len() {
                break;
            }
            if set_go(&format!("{}.{minor}", version.major)).is_err() {
                break;
            }
            for ((goos, arch, tags), patterns) in &steps {
                let pass = Pass { goos: goos.clone(), arch: arch.clone(), tags: tags.clone(), patterns: patterns.iter().cloned().collect() };
                match vet(go, &site, &pass, mod_mod, &BTreeMap::new()) {
                    Ok(run) => {
                        for h in run.hits {
                            if let Some(k) = by_key.get(&h.key5()).filter(|k| extra.contains_key(*k)) {
                                first_seen.entry(k.clone()).or_insert(minor);
                            }
                        }
                    }
                    Err(_) if go.budget.spent() => {
                        timed_out = true;
                        break 'steps;
                    }
                    Err(_) => {}
                }
            }
        }
    }
    let unplaced = extra.len() - first_seen.len();
    for (key, h) in &extra {
        let to = first_seen.get(key).map_or_else(|| toolchain.clone(), |n| format!("{}.{n}", version.major));
        let upgrade =
            Upgrade { pin: PIN.into(), from: m.pin_value(), to: to.clone(), note: format!("go fix reports it from go {to}; newest stable Go is {newest}") };
        report.findings.push(h.finding(Kind::NeedsNewer, Some(upgrade)));
    }
    if timed_out && unplaced > 0 {
        report.note(format!("{label}: time ran out while stepping minors; {unplaced} needs-newer finding(s) keep `to` {toolchain}, the toolchain's."));
    }
    timed_out
}

/// `a.go, b.go, c.go +4 more`.
pub(super) fn short_list(files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(8).map(String::as_str).collect();
    let more = files.len().saturating_sub(shown.len());
    if more > 0 { format!("{} +{more} more", shown.join(", ")) } else { shown.join(", ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::Source;

    fn hit(file: &str, line: u32, column: u32, analyzer: &str, message: &str) -> Hit {
        Hit {
            file: file.into(),
            line,
            column,
            analyzer: analyzer.into(),
            message: message.into(),
            goos: "linux".into(),
            arch: String::new(),
            tags: String::new(),
        }
    }

    #[test]
    fn posn_from_the_right() {
        assert_eq!(parse_posn(r"C:\Users\x\AppData\Local\Temp\mt\config.go:170:23"), Some((r"C:\Users\x\AppData\Local\Temp\mt\config.go".into(), 170, 23)));
        assert_eq!(parse_posn("C:/T/mt-ş/işçi/aşk.go:7:1"), Some(("C:/T/mt-ş/işçi/aşk.go".into(), 7, 1)));
        assert_eq!(parse_posn("/tmp/mt/a.go:3:9"), Some(("/tmp/mt/a.go".into(), 3, 9)));
        assert_eq!(parse_posn(r"C:\t\a.go:12"), Some((r"C:\t\a.go".into(), 12, 0)), "no column");
        assert_eq!(parse_posn("a.go:x:1"), None);
        assert_eq!(parse_posn("a.go"), None);
        assert_eq!(parse_posn(":1:2"), None);
        assert_eq!(parse_posn("-"), None);
    }

    #[test]
    fn vet_stream_with_clean_packages_errors_and_variants() {
        let stream = r#"{}
{
	"example.com/m": {
		"any": [
			{"posn": "C:\\T\\m\\main.go:10:17", "end": "C:\\T\\m\\main.go:10:28", "message": "interface{} can be replaced by any",
			 "category": "x", "related": [], "suggested_fixes": [{"message": "Replace", "edits": []}]}
		],
		"inline": [
			{"posn": "C:\\T\\m\\main.go:23:25", "end": "C:\\T\\m\\main.go:23:25", "message": "cannot inline call to ioutil.ReadFile (declared using go1.27.4) into a file using go1.21"}
		],
		"stringsseq": {"error": "analysis failed"}
	}
}
{"example.com/m_test [example.com/m.test]": {"any": [{"posn": "C:\\T\\m\\m_test.go:4:8", "message": "interface{} can be replaced by any", "suggested_fixes": [{}]}]}}
{"#;
        let v = parse_vet(stream.as_bytes());
        assert_eq!(v.objects, 3);
        assert!(v.broken.is_some(), "a cut object stops the stream");
        assert_eq!(v.errors, vec!["example.com/m stringsseq: analysis failed"]);
        assert_eq!(v.errored.iter().collect::<Vec<_>>(), vec!["example.com/m"]);
        assert_eq!(v.packages.iter().collect::<Vec<_>>(), vec!["example.com/m", "example.com/m_test"], "the external test package is its own id");
        assert_eq!(v.clean, 1);
        assert_eq!(v.diags.len(), 3);
        assert_eq!((v.diags[0].analyzer.as_str(), v.diags[0].line, v.diags[0].column, v.diags[0].has_fix), ("any", 10, 17, true));
        assert!(!v.diags[1].has_fix && parse_refusal(&v.diags[1].message).is_some());
        assert!(parse_refusal("cannot inline call to f: body refers to unexported g").is_none(), "only the go-version refusal counts");
        assert_eq!(v.diags[2].path, r"C:\T\m\m_test.go");
        let empty = parse_vet(b"");
        assert_eq!((empty.objects, empty.diags.len(), empty.broken.is_none()), (0, 0, true));
        assert_eq!(parse_vet(b"{}\n{}\n").objects, 2);
    }

    #[test]
    fn classification() {
        assert_eq!(confidence("any"), Confidence::High);
        assert_eq!(confidence("inline"), Confidence::High);
        assert_eq!(confidence("waitgroupgo"), Confidence::High);
        assert_eq!(confidence("omitzero"), Confidence::Low, "changes encoding/json output");
        assert_eq!(confidence("futuremodernizer"), Confidence::Low, "not catalogued yet");
        assert!(DISABLED.iter().all(|d| !ANALYZERS.contains(d)));
        let f = hit("a.go", 3, 1, "rangeint", "m").finding(Kind::Modern, None);
        assert_eq!((f.rule.as_str(), f.stack, f.source, f.confidence), ("go/rangeint", "go", "tool", Confidence::High));
        assert!(f.stops_gate());
        let low = hit("a.go", 4, 1, "omitzero", "m").finding(Kind::Modern, None);
        assert_eq!(low.confidence, Confidence::Low);
        assert!(!low.stops_gate());
    }

    /// A listed package `example.com/m/<dir>` with `files` and the external tests among them.
    fn pkg(dir: &str, files: &[&str], xtests: &[&str]) -> Pkg {
        let join = |n: &&str| change::join(dir, n);
        Pkg {
            import_path: format!("example.com/m/{dir}"),
            dir: dir.into(),
            files: files.iter().chain(xtests).map(join).collect(),
            xtests: xtests.iter().map(join).collect(),
            error: None,
        }
    }

    fn vet_json(packages: &[&str], clean: usize) -> VetJson {
        VetJson { packages: packages.iter().map(|p| format!("example.com/m/{p}")).collect(), clean, ..VetJson::default() }
    }

    fn failed(stderr: &str, vet: &VetJson, listed: &[&Pkg]) -> Vec<(String, Failed)> {
        failed_packages(&failure_headers(stderr), vet, listed).into_iter().map(|(k, v)| (k.trim_prefix("example.com/m/").to_string(), v)).collect()
    }

    /// go1.27.4 on Windows for an external test package that type-checks
    /// only on Linux, while `a` itself printed its entry: only the
    /// `XTestGoFiles` failed, by the exact id `example.com/m/a_test`.
    #[test]
    fn a_failing_external_test_package_is_not_masked_by_its_package() {
        let a = pkg("a", &["a.go"], &["x_test.go"]);
        let stderr = "# example.com/m/a_test\n# [example.com/m/a_test]\nfix.exe: a\\x_test.go:5:33: undefined: syscall.Kill\n";
        assert_eq!(failed(stderr, &vet_json(&["a"], 0), &[&a]), vec![("a".into(), Failed::External)]);
        // The old header form names the variant in brackets: the same scope.
        assert_eq!(failed("# example.com/m/a_test [example.com/m/a.test]\n", &vet_json(&["a"], 0), &[&a]), vec![("a".into(), Failed::External)]);
        // Its in-package tests share vet's unit `a` with the package files.
        let b = pkg("b", &["b.go", "in_test.go"], &[]);
        assert_eq!(failed("# example.com/m/b\n# [example.com/m/b]\n", &vet_json(&[], 0), &[&b]), vec![("b".into(), Failed::Package)]);
        assert_eq!(failed("# example.com/m/b [example.com/m/b.test]\n", &vet_json(&[], 0), &[&b]), vec![("b".into(), Failed::Package)]);
        // A header for a unit that also printed its entry: analysed.
        assert_eq!(failed("# example.com/m/b\n", &vet_json(&["b"], 0), &[&b]), vec![]);
    }

    /// A folder `e2e_test` holds package `example.com/m/e2e_test`: a failure
    /// naming it fails that package, whatever `example.com/m/e2e` printed.
    #[test]
    fn a_folder_ending_in_test_is_its_own_package() {
        let e2e = pkg("e2e", &["e.go"], &[]);
        let suite = pkg("e2e_test", &["run.go"], &[]);
        let stderr = "# example.com/m/e2e_test\nfix.exe: e2e_test\\run.go:5:33: undefined: syscall.Kill\n";
        assert_eq!(failed(stderr, &vet_json(&["e2e"], 0), &[&e2e, &suite]), vec![("e2e_test".into(), Failed::Package)]);
        assert_eq!(package_id("[example.com/m/e2e_test]"), "example.com/m/e2e_test");
        assert_eq!(package_id("example.com/m/e2e_test [example.com/m/e2e.test]"), "example.com/m/e2e_test");
    }

    /// A dependency that does not compile is named, its dependents print
    /// nothing: units without an entry beyond the `{}` count all failed.
    #[test]
    fn silent_units_beyond_the_clean_objects_fail() {
        let svc = pkg("svc", &["svc.go"], &[]);
        let c = pkg("c", &["c.go"], &[]);
        let d = pkg("d", &["d.go"], &["d_test.go"]);
        let stderr = "# example.com/m/b\nb\\b.go:5:20: undefined: syscall.Kill\n";
        // c, d and d_test printed `{}`; svc did not.
        assert_eq!(
            failed(stderr, &vet_json(&[], 3), &[&svc, &c, &d]),
            vec![("c".into(), Failed::Package), ("d".into(), Failed::Package), ("svc".into(), Failed::Package)]
        );
        assert_eq!(failed(stderr, &vet_json(&[], 4), &[&svc, &c, &d]), vec![], "every unit accounted for");
        assert_eq!(failed("# example.com/m/svc\n", &vet_json(&[], 3), &[&svc, &c, &d]), vec![("svc".into(), Failed::Package)], "the header names it");
        assert_eq!(failed("", &vet_json(&["d_test"], 3), &[&svc, &c, &d]), vec![]);
        // A package that does not type-check takes its external tests down
        // silently: that silence is explained and fails no other package.
        let b = pkg("b", &["b.go"], &["b_test.go"]);
        assert_eq!(failed("# example.com/m/b\n# [example.com/m/b]\n", &vet_json(&[], 1), &[&b, &c]), vec![("b".into(), Failed::Package)]);
    }

    /// An analyzer error or a cut JSON stream: those packages were not analysed.
    #[test]
    fn analyzer_errors_and_cut_streams_fail_their_packages() {
        let m = pkg("m", &["m.go"], &["m_test.go"]);
        let other = pkg("o", &["o.go"], &[]);
        let v = parse_vet(br#"{"example.com/m/m_test": {"stringsseq": {"error": "analysis failed"}}} {} {}"#);
        assert_eq!(failed("", &v, &[&m, &other]), vec![("m".into(), Failed::External)]);
        let v = parse_vet(br#"{"example.com/m/m": {"any": {"error": "x"}}} {} {}"#);
        assert_eq!(failed("", &v, &[&m, &other]), vec![("m".into(), Failed::Package)], "an analyzer error fails the whole unit");
        let v = parse_vet(br#"{} {} {"example.com/m/o": {"any": [{"posn": "o.go:1:1""#);
        assert!(v.broken.is_some());
        assert_eq!(failed("", &v, &[&m, &other]), vec![("m".into(), Failed::Package), ("o".into(), Failed::Package)]);
    }

    #[test]
    fn installed_versions() {
        assert_eq!(installed_version("go1.27.4"), pins::go_version("1.27.4"));
        assert_eq!(installed_version("go1.27.4 X:boringcrypto"), pins::go_version("1.27.4"));
        assert_eq!(installed_version("devel go1.28-abcdef Mon Nov 2 2026"), pins::go_version("1.28"));
        assert_eq!(installed_version("unknown"), None);
    }

    #[test]
    fn raised_only_compares_column_and_message_and_skips_catalogued_inline() {
        let base = vec![hit("a.go", 10, 5, "any", "interface{} can be replaced by any")];
        let wanted = BTreeSet::from(["a.go".to_string(), "gen.go".to_string()]);
        let catalogue: Catalogued = HashSet::from([("a.go".to_string(), 20, "ioutil.ReadAll".to_string())]);
        let generated = BTreeSet::from(["gen.go".to_string()]);
        let raised = vec![
            hit("a.go", 10, 5, "any", "interface{} can be replaced by any"),
            hit("a.go", 10, 30, "any", "interface{} can be replaced by any"),
            hit("a.go", 20, 10, "inline", "Call of ioutil.ReadAll should be inlined"),
            hit("a.go", 21, 10, "inline", "Call of lib.Old should be inlined"),
            hit("b.go", 1, 1, "rangeint", "m"),
            hit("gen.go", 1, 1, "rangeint", "m"),
        ];
        let (extra, by_key) = raised_only(&base, raised, &wanted, &catalogue, &generated);
        assert_eq!(extra.keys().cloned().collect::<Vec<_>>(), vec![("a.go".into(), 10, "any".into()), ("a.go".into(), 21, "inline".into())]);
        assert_eq!(by_key.len(), 2);
        let hits = [
            hit("a.go", 20, 10, "inline", "Call of ioutil.ReadAll should be inlined"),
            hit("a.go", 3, 1, "any", "m"),
            hit("a.go", 3, 9, "any", "m"),
            hit("gen.go", 5, 10, "any", "m"),
        ];
        let found = base_findings(&hits, &catalogue, &generated);
        assert_eq!(found.len(), 1, "one per line and rule, none for a catalogued inline or a generated file");
    }

    /// A catalogue rule's line hides only the inline findings of its own
    /// callees: another `//go:fix inline` callee on that line stays.
    #[test]
    fn catalogued_inline_findings_match_the_callee() {
        let mut catalogue = Catalogued::new();
        for (id, _, callees) in INLINE_RULES {
            if id == "go-ioutil-io-os" || id == "go-reflect-ptr-pointer" {
                catalogue.extend(callees.iter().map(|c| ("a.go".to_string(), 7, (*c).to_string())));
            }
        }
        let on7 = |message: &str| hit("a.go", 7, 3, "inline", message).catalogued(&catalogue);
        assert!(
            on7("Call of ioutil.ReadAll should be inlined") && on7("Constant reflect.Ptr should be inlined") && on7("Call of reflect.PtrTo should be inlined")
        );
        assert!(!on7("Call of lib.Old should be inlined"), "another callee on the same line");
        assert!(!on7("Call of types.NewSignature should be inlined"), "a rule that did not match this line");
        assert!(!hit("a.go", 8, 3, "inline", "Call of ioutil.ReadAll should be inlined").catalogued(&catalogue));
        assert!(!hit("a.go", 7, 3, "any", "Call of ioutil.ReadAll should be inlined").catalogued(&catalogue));
        assert!(INLINE_RULES.iter().all(|(id, ..)| *id != "go-ioutil-readdir"), "a low rule never drops an inline finding");
    }

    /// go/ast's `IsGenerated`: a `// Code generated … DO NOT EDIT.` line in a
    /// comment before the package clause.
    #[test]
    fn generated_files_follow_go_ast() {
        assert!(is_generated("// Code generated by protoc-gen-go. DO NOT EDIT.\n\npackage pb\n"));
        assert!(is_generated("\u{feff}// Copyright 2026\r\n\r\n// Code generated by x; DO NOT EDIT.\r\n//go:build linux\r\npackage a\r\n"));
        assert!(is_generated("/*\n// Code generated by y. DO NOT EDIT.\n*/\npackage a\n"), "a line of a block comment");
        assert!(is_generated("// Code generated  DO NOT EDIT.\npackage a\n"), "an empty generator name");
        assert!(!is_generated("package a\n\n// Code generated by x. DO NOT EDIT.\n"), "after the package clause");
        assert!(!is_generated("// Code generated DO NOT EDIT.\npackage a\n"));
        assert!(!is_generated("// code generated by x. DO NOT EDIT.\npackage a\n"));
        assert!(!is_generated("// Code generated by x. DO NOT EDIT\npackage a\n"));
        assert!(!is_generated("//  Code generated by x. DO NOT EDIT.\npackage a\n"));
        assert!(!is_generated("/* Code generated by x. DO NOT EDIT. */\npackage a\n"), "the line must start with //");
        assert!(!is_generated("/* never closed\n// Code generated by x. DO NOT EDIT.\n"));
    }

    #[test]
    fn call_shape_env_flags_and_budget() {
        assert!(GO_ENV.contains(&("GOTOOLCHAIN", "local")) && GO_ENV.contains(&("GO111MODULE", "on")) && GO_ENV.contains(&("GOFLAGS", "-buildvcs=false")));
        let names: Vec<String> = ["json", "any", "buildtag", "hostport"].iter().map(|s| (*s).to_string()).collect();
        let off = disable_flags(&names);
        assert_eq!(off, vec!["-buildtag=false", "-hostport=false"]);
        assert_eq!(disable_flags(&["json".to_string()]), Vec::<String>::new(), "only flags the tool has");
        let fix = Path::new("/go/pkg/tool/x/fix");
        let args = vet_args(fix, &off, true, "", &["./board".to_string()]);
        assert_eq!(args, vec!["vet", "-mod=mod", &format!("-vettool={}", fix.display()), "-json", "-buildtag=false", "-hostport=false", "./board"]);
        assert!(!vet_args(fix, &off, false, "", &[]).contains(&"-mod=mod".to_string()));
        assert!(vet_args(fix, &off, false, "a,b", &[]).contains(&"-tags=a,b".to_string()));
        assert_eq!(fix_path("/t").file_name().unwrap().to_string_lossy(), format!("fix{}", std::env::consts::EXE_SUFFIX));
        let budget = Budget::new(Duration::ZERO);
        assert!(budget.left().is_none() && budget.spent());
        let budget = Budget::new(Duration::from_secs(60));
        assert!(budget.left().is_some() && !budget.spent());
        budget.spend();
        assert!(budget.left().is_none());
    }

    #[test]
    fn load_failure_hints() {
        assert!(hint("web\\web.go:7:12: pattern dist: no matching files found").unwrap().contains("//go:embed"));
        assert!(hint("go: updates to go.mod needed; to update it:\n\tgo mod tidy").unwrap().contains("go mod tidy"));
        assert!(hint("main.go:3:8: no required module provides package example.com/lib; to add it:").unwrap().contains("go.work"));
        assert!(hint("dial tcp: lookup proxy.golang.org: no such host").unwrap().contains("GOPROXY"));
        assert_eq!(hint("type error"), None);
        assert_eq!(with_hint("x", "y"), "x");
        assert!(hint("pattern dist: no matching files found").unwrap().ends_with("build them before the scan"));
    }

    #[test]
    fn list_reads_load_errors() {
        let copy = Path::new("/t/c");
        let out = br#"{"ImportPath": "e/web", "Dir": "/t/c/web", "GoFiles": ["web.go"], "Error": {"Pos": "web/web.go:5:12", "Err": "pattern dist: no matching files found"}}
{"ImportPath": "e/uses", "Dir": "/t/c/uses", "GoFiles": ["u.go"], "DepsErrors": [{"Err": "pattern dist: no matching files found"}]}
{"ImportPath": "e/api", "Dir": "/t/c/api", "GoFiles": ["api.go"]}"#;
        let pkgs = parse_list(out, copy);
        assert_eq!(pkgs[0].error.as_deref(), Some("web/web.go:5:12: pattern dist: no matching files found"));
        assert_eq!(pkgs[1].error.as_deref(), Some("pattern dist: no matching files found"));
        assert_eq!(pkgs[2].error, None);
        assert!(LIST_FIELDS.contains("EmbedFiles") && LIST_FIELDS.contains("Error") && LIST_FIELDS.contains("DepsErrors"));
    }

    #[test]
    fn std_inline_refusals_become_modern_only_for_std_callees() {
        let msg = "cannot inline call to ioutil.ReadFile (declared using go1.27.4) into a file using go1.21";
        assert_eq!(parse_refusal(msg), Some(("ioutil.ReadFile".into(), "go1.27.4".into())));
        assert_eq!(parse_refusal("cannot inline call to f: body refers to g"), None);
        assert_eq!(inline_callee("Call of (*archsimd.Int8x16).Merge should be inlined"), Some("(*archsimd.Int8x16).Merge"));
        assert_eq!(qualifier("(*archsimd.Int8x16).Merge"), Some("archsimd"));
        assert_eq!(qualifier("ioutil.ReadFile"), Some("ioutil"));
        assert_eq!(qualifier("Old"), None);
        let src =
            "package p\n\nimport (\n\t\"io/ioutil\"\n\tr2 \"math/rand/v2\"\n\t\"example.com/x/lib\"\n\t_ \"embed\"\n)\n\nimport \"go/types\"\n\nfunc F() {}\n";
        let path = |src: &str, callee: &str| callee_import_path(src, callee, 1);
        assert_eq!(path(src, "ioutil.ReadFile").as_deref(), Some("io/ioutil"));
        assert_eq!(path(src, "r2.N").as_deref(), Some("math/rand/v2"));
        assert_eq!(path(src, "rand.N").as_deref(), Some("math/rand/v2"), "the package's own name, as the inliner prints it");
        assert_eq!(path(src, "types.NewSignature").as_deref(), Some("go/types"));
        assert_eq!(path(src, "lib.Old").as_deref(), Some("example.com/x/lib"));
        assert_eq!((path(src, "main.F"), path(src, "embed.FS"), path(src, "Old")), (None, None, None), "a blank import is never the callee's");
        assert_eq!(path("package p\nimport \"math/rand/v2\"\n", "rand.N").as_deref(), Some("math/rand/v2"), "a /vN element is not the name");
        assert!(dotless("io/ioutil") && !dotless("example.com/x/lib"));

        let toolchain = pins::go_version("1.27.4").unwrap();
        let refused =
            |callee: &str, line: u32, declared: &str| Refusal { file: "a.go".into(), line, column: 9, callee: callee.into(), declared: declared.into() };
        let refusals = vec![
            refused("ioutil.ReadFile", 3, "go1.27.4"),
            refused("ioutil.ReadFile", 3, "go1.27.4"),
            refused("lib.Old", 4, "go1.27.4"),
            refused("types.NewSignature", 5, "go1.24"),
        ];
        let mut extra: BTreeMap<Key3, Hit> = BTreeMap::new();
        for (line, callee) in [(3, "ioutil.ReadFile"), (4, "lib.Old"), (5, "types.NewSignature")] {
            let h = hit("a.go", line, 2, "inline", &format!("Call of {callee} should be inlined"));
            extra.insert(h.key3(), h);
        }
        let source = |_: &str| Some(src.to_string());
        let std_list: BTreeSet<&str> = ["io/ioutil", "go/types", "math/rand/v2"].into();
        let is_std = |p: &str| std_list.contains(p);
        let wanted: BTreeSet<String> = ["a.go".to_string()].into();
        let none = BTreeSet::new();
        let no_catalogue = Catalogued::new();
        let std = std_refusals(&refusals, toolchain, &source, &is_std, &wanted, &none, &no_catalogue);
        assert_eq!(std.iter().map(|r| r.line).collect::<Vec<_>>(), vec![3], "std, declared with the toolchain's Go, once per call");
        let mut kept = extra.clone();
        let moved = std_inlines(&mut extra, &std);
        assert_eq!(moved.iter().map(|h| h.line).collect::<Vec<_>>(), vec![3]);
        assert_eq!(extra.len(), 2, "a non-std callee and an older declaration stay needs-newer");
        // A dot-less main module (`module myapp`) is not std when `go list std` says so.
        let app = "package p\n\nimport \"myapp/ioutil\"\n";
        let mine = |_: &str| Some(app.to_string());
        assert_eq!(std_refusals(&refusals, toolchain, &mine, &is_std, &wanted, &none, &no_catalogue), vec![]);
        let dot_rule = std_refusals(&refusals, toolchain, &mine, &|p: &str| dotless(p), &wanted, &none, &no_catalogue);
        assert_eq!(std_inlines(&mut kept, &dot_rule).len(), 1, "the dot rule is only the fallback");
        // A call a catalogue rule reports, a generated file and a file no pass wants are not reported.
        let catalogued: Catalogued = [("a.go".to_string(), 3, "ioutil.ReadFile".to_string())].into();
        let generated: BTreeSet<String> = ["a.go".to_string()].into();
        assert_eq!(std_refusals(&refusals, toolchain, &source, &is_std, &wanted, &none, &catalogued), vec![]);
        assert_eq!(std_refusals(&refusals, toolchain, &source, &is_std, &wanted, &generated, &no_catalogue), vec![]);
        assert_eq!(std_refusals(&refusals, toolchain, &source, &is_std, &none, &none, &no_catalogue), vec![]);
        assert!(INLINE_RULES.iter().any(|(id, ..)| *id == "go-ioutil-io-os"));
    }

    /// The inliner names a callee by its package's own name (`ioutil.ReadAll`
    /// for `iu.ReadAll`): an aliased, dot or raw-string import of the std
    /// package resolves to it, a blank import never does, and when a module
    /// package of the same name is imported too, the call's line decides.
    #[test]
    fn aliased_and_dot_imports_resolve_the_callee_package() {
        let file = |imports: &str, call: &str| format!("package p\n\nimport (\n{imports}\n)\n\nfunc R(r io.Reader) {{ {call} }}\n");
        let at = |src: &str| {
            let line = (1..).zip(src.lines()).find(|(_, l)| l.starts_with("func R")).map(|(n, _)| n).unwrap();
            callee_import_path(src, "ioutil.ReadAll", line)
        };
        assert_eq!(at(&file("\tiu \"io/ioutil\"", "iu.ReadAll(r)")).as_deref(), Some("io/ioutil"));
        assert_eq!(at(&file("\t. \"io/ioutil\"", "ReadAll(r)")).as_deref(), Some("io/ioutil"));
        assert_eq!(at(&file("\tiu `io/ioutil`", "iu.ReadAll(r)")).as_deref(), Some("io/ioutil"));
        assert_eq!(at(&file("\t_ \"io/ioutil\"", "x.ReadAll(r)")), None, "a blank import cannot be called");
        assert_eq!(at(&file("\tioutil \"example.com/m/myio\"", "ioutil.ReadAll(r)")).as_deref(), Some("example.com/m/myio"));
        // Two imports could be meant: the call on the line decides.
        let both = "\tiu \"io/ioutil\"\n\t\"example.com/m/internal/ioutil\"";
        assert_eq!(at(&file(both, "iu.ReadAll(r)")).as_deref(), Some("io/ioutil"));
        assert_eq!(at(&file(both, "ioutil.ReadAll(r)")).as_deref(), Some("example.com/m/internal/ioutil"));
        assert_eq!(at(&file(both, "xiu.ReadAll(r)")), None, "an identifier that only ends in the alias is not it");
        assert_eq!(at(&file("\t. \"io/ioutil\"\n\t\"example.com/m/internal/ioutil\"", "ReadAll(r)")), None, "a dot import cannot be told apart");
    }

    /// A std inline call stands on the base pass's refusal when the raised
    /// copy did not analyse cleanly: never dropped with the copy.
    #[test]
    fn std_inline_calls_survive_a_raised_copy_that_did_not_load() {
        let refusal = |line: u32| Refusal { file: "a.go".into(), line, column: 30, callee: "ioutil.ReadAll".into(), declared: "go1.27.4".into() };
        let std = vec![refusal(8), refusal(9)];
        let shown = hit("a.go", 8, 30, "inline", "Call of ioutil.ReadAll should be inlined");
        let rules = |v: &[Finding]| v.iter().map(|f| (f.line, f.kind, f.confidence, f.upgrade.is_none())).collect::<Vec<_>>();
        let high = (Kind::Modern, Confidence::High, true);
        let line = GoLine { have: pins::go_version("1.21").unwrap(), pin: "1.21".into(), newest: "1.27" };
        // The raised copy did not load, or time ran out: every call from its refusal.
        let lost = std_findings(&std, &[], "1.27", Some("the newer-Go check could not run: its copy did not load"), &line);
        assert_eq!(rules(&lost), vec![(8, high.0, high.1, high.2), (9, high.0, high.1, high.2)]);
        let alone = "the newer-Go check could not run: its copy did not load, so this comes from go fix's refusal alone)";
        assert!(lost.iter().all(|f| f.rule == "go/inline" && f.column == 30 && f.message.ends_with(alone)), "{lost:?}");
        assert!(
            lost[0].message.starts_with("Call of ioutil.ReadAll should be inlined (std replacement exists; go fix applies it once the go line reaches 1.27")
        );
        // It analysed cleanly: only what it showed (the inliner may still refuse line 9).
        let clean = std_findings(&std, std::slice::from_ref(&shown), "1.27", None, &line);
        assert_eq!(rules(&clean), vec![(8, high.0, high.1, high.2)]);
        assert!(!clean[0].message.contains("refusal alone"), "{clean:?}");
        // It analysed with errors: what it showed, and the rest from the refusals.
        let partial = std_findings(&std, &[shown], "1.27", Some("the newer-Go check reported errors"), &line);
        assert_eq!(rules(&partial), vec![(8, high.0, high.1, high.2), (9, high.0, high.1, high.2)]);
        assert!(!partial[0].message.contains("refusal alone") && partial[1].message.contains("the newer-Go check reported errors"), "{partial:?}");
    }

    /// A std inline call whose replacement needs a newer go line than the
    /// module's (`io.ReadAll` is Go 1.16) is `needs-newer` to the catalogue
    /// rule's `min`, from the base refusal and from the raised copy alike;
    /// one the go line already has (`importer.ForCompiler`, 1.12) or a callee
    /// no rule covers stays `modern`.
    #[test]
    fn std_inline_calls_keep_the_replacements_minimum_go() {
        let refused = |line: u32, callee: &str| Refusal { file: "a.go".into(), line, column: 30, callee: callee.into(), declared: "go1.27.4".into() };
        let std = vec![refused(8, "ioutil.ReadAll"), refused(9, "importer.For"), refused(10, "maps.Old")];
        let old = GoLine { have: pins::go_version("1.13").unwrap(), pin: "1.13".into(), newest: "1.27" };
        let lost = std_findings(&std, &[], "1.27", Some("the newer-Go check could not run: its copy did not load"), &old);
        let verdicts: Vec<(u32, Kind, Option<String>)> =
            lost.iter().map(|f| (f.line, f.kind, f.upgrade.as_ref().map(|u| format!("{}: {} -> {}", u.pin, u.from, u.to)))).collect();
        assert_eq!(verdicts, vec![(8, Kind::NeedsNewer, Some("go.mod go: 1.13 -> 1.16".to_string())), (9, Kind::Modern, None), (10, Kind::Modern, None)]);
        let shown = hit("a.go", 8, 30, "inline", "Call of ioutil.ReadAll should be inlined");
        let clean = std_findings(&std[..1], std::slice::from_ref(&shown), "1.27", None, &old);
        assert_eq!(clean.iter().map(|f| (f.kind, f.upgrade.as_ref().map(|u| u.to.as_str()))).collect::<Vec<_>>(), vec![(Kind::NeedsNewer, Some("1.16"))]);
        let at_min = GoLine { have: pins::go_version("1.16").unwrap(), pin: "1.16".into(), newest: "1.27" };
        assert_eq!(std_findings(&std[..1], &[shown], "1.27", None, &at_min)[0].kind, Kind::Modern);
        assert_eq!((inline_min("reflect.PtrTo"), inline_min("types.NewSignature"), inline_min("lib.Old")), (Some("1.18"), Some("1.18"), None));
    }

    /// Each [`INLINE_RULES`] `min` is its rule's `metadata.min` in rules/go.yml.
    #[test]
    fn inline_rule_minimums_match_the_catalogue() {
        let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("rules").join("go.yml")).unwrap();
        for (id, min, _) in INLINE_RULES {
            let doc = text
                .split("\n---")
                .find(|d| d.lines().any(|l| l.strip_prefix("id:").is_some_and(|v| v.trim() == id)))
                .unwrap_or_else(|| panic!("{id} not in rules/go.yml"));
            let yml = doc.lines().find_map(|l| l.trim().strip_prefix("min:")).map(|v| v.trim().trim_matches('"'));
            assert_eq!(yml, Some(min), "{id}");
        }
    }

    #[test]
    fn analyzers_come_from_the_fix_tool_flags() {
        let flags = serde_json::json!([
            {"Name": "V", "Bool": true, "Usage": "print version and exit"},
            {"Name": "any", "Bool": true, "Usage": "enable \"any\" analysis"},
            {"Name": "buildtag", "Bool": true, "Usage": "enable \"buildtag\" analysis"},
            {"Name": "inline", "Bool": true, "Usage": "enable \"inline\" analysis"},
            {"Name": "inline.allow_binding_decl", "Bool": true, "Usage": "permit inlinings that require a 'var params = args' declaration"},
            {"Name": "zzznew", "Bool": true, "Usage": "enable \"zzznew\" analysis"},
            {"Name": "json", "Bool": true, "Usage": "emit JSON output"}
        ]);
        assert_eq!(listed_analyzers(&flags), vec!["any", "inline", "zzznew"], "catalogued first, a correctness check left out");
        let other_format = serde_json::json!([{"Name": "rangeint"}, {"Name": "json"}, {"Name": "hostport"}, {"Name": "any"}]);
        assert_eq!(listed_analyzers(&other_format), vec!["any", "rangeint"]);
        assert_eq!(listed_analyzers(&Value::Null), Vec::<String>::new());
    }

    #[test]
    fn go_tool_skips() {
        assert!(skipped_by_go("testdata/a.go") && skipped_by_go("x/testdata/y/a.go") && skipped_by_go("_old/a.go") && skipped_by_go(".x/a.go"));
        assert!(skipped_by_go("_a.go") && skipped_by_go("vendor/x/a.go"));
        assert!(!skipped_by_go("board/board.go") && !skipped_by_go("testdata.go") && !skipped_by_go("x/vendor_a.go"));
        // `./...` lists a `vendor` folder's own package but walks no folder below one, at any depth.
        assert!(skipped_by_go("tools/vendor/example.com/dep/dep.go") && skipped_by_go("a/b/vendor/c/d.go"));
        assert!(!skipped_by_go("vendor/v.go") && !skipped_by_go("tools/vendor/v.go") && !skipped_by_go("x/vendors/a/b.go"));
        assert!(skipped_by_go("a/_b/c.go") && skipped_by_go("a/b/.c.go") && !skipped_by_go("a/b/c_.go"));
    }

    #[test]
    fn list_files_are_repo_relative() {
        let copy = Path::new(r"C:\T\mt-1-0\go-0");
        let out =
            br#"{"ImportPath": "example.com/m/board", "Dir": "C:\\T\\mt-1-0\\go-0\\svc\\board", "GoFiles": ["board.go"], "XTestGoFiles": ["board_test.go"]}
{"ImportPath": "fmt", "Dir": "C:\\Program Files\\Go\\src\\fmt", "GoFiles": ["print.go"]}"#;
        let pkgs = parse_list(out, copy);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].dir, "svc/board");
        assert_eq!(pkgs[0].files, vec!["svc/board/board.go", "svc/board/board_test.go"]);
        assert_eq!(pkgs[0].xtests.iter().collect::<Vec<_>>(), vec!["svc/board/board_test.go"]);
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        let _ = fs::remove_dir_all(root);
        for (p, body) in files {
            let f = root.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
    }

    #[test]
    fn copy_set_keeps_go_folders_and_leaves_nested_modules_out() {
        let root = std::env::temp_dir().join(format!("mt-go-copy-{}", std::process::id()));
        write_tree(
            &root,
            &[
                ("svc/go.mod", "module example.com/svc\n\ngo 1.21\n\nreplace example.com/lib => ../lib\n"),
                ("svc/go.sum", ""),
                ("svc/main.go", "package main"),
                ("svc/web/index.html", "<p>"),
                ("svc/vendor/modules.txt", "# x"),
                ("svc/vendor/example.com/dep/dep.go", "package dep"),
                ("svc/tools/go.mod", "module example.com/tools\n"),
                ("svc/tools/t.go", "package tools"),
                ("svc/gen.go", "//go:build ignore\n\npackage main"),
                ("lib/go.mod", "module example.com/lib\n"),
                ("lib/lib.go", "package lib"),
                ("docs/readme.md", "x"),
                ("README.md", "x"),
            ],
        );
        let change = Change::new(root.clone(), Source::Dir, BTreeMap::new(), serde_json::json!({}));
        let set = copy_set(&change, "svc");
        assert_eq!(
            set,
            vec![
                "lib/go.mod",
                "lib/lib.go",
                "svc/gen.go",
                "svc/go.mod",
                "svc/go.sum",
                "svc/main.go",
                "svc/vendor/example.com/dep/dep.go",
                "svc/vendor/modules.txt",
                "svc/web/index.html"
            ]
        );
        let changed: Vec<String> =
            ["svc/main.go", "svc/gen.go", "svc/vendor/example.com/dep/dep.go", "svc/tools/t.go", "docs/x.go"].iter().map(|s| (*s).to_string()).collect();
        let (modules, loose) = locate(&change, &changed);
        assert_eq!(loose, vec!["docs/x.go"]);
        assert_eq!(modules.len(), 2);
        assert_eq!((modules[0].root.as_str(), modules[0].go_text.as_deref()), ("svc", Some("1.21")));
        assert_eq!(modules[0].wanted.iter().collect::<Vec<_>>(), vec!["svc/main.go"], "vendor and //go:build ignore are never analysed");
        assert_eq!(modules[0].ignored, vec!["svc/gen.go", "svc/vendor/example.com/dep/dep.go"]);
        assert_eq!(modules[1].version, Some(GoVersion::lang(1, 16)), "a missing go line means 1.16");
        assert!(modules[1].pin_label().contains("no go line"), "{}", modules[1].pin_label());
        assert_eq!(modules[0].pattern("svc"), ".");
        assert_eq!(modules[0].pattern("svc/web/x"), "./web/x");
        assert_eq!(modules[0].workspace, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_modules_copy_the_go_work_and_every_use() {
        let root = std::env::temp_dir().join(format!("mt-go-work-{}", std::process::id()));
        write_tree(
            &root,
            &[
                ("go.work", "go 1.22\n\nuse (\n\t./app\n\t./lib\n)\n"),
                ("go.work.sum", ""),
                ("app/go.mod", "module example.com/app\n\ngo 1.22\n"),
                ("app/main.go", "package main"),
                ("lib/go.mod", "module example.com/lib\n\ngo 1.16\n"),
                ("lib/lib.go", "package lib"),
                ("other/go.mod", "module example.com/other\n"),
                ("other/o.go", "package other"),
            ],
        );
        let change = Change::new(root.clone(), Source::Dir, BTreeMap::new(), serde_json::json!({}));
        let (modules, _) = locate(&change, &["app/main.go".into(), "other/o.go".into()]);
        let ws = modules[0].workspace.clone().unwrap();
        assert_eq!((ws.file.as_str(), ws.uses.clone()), ("go.work", vec!["app".to_string(), "lib".to_string()]));
        assert_eq!(sources(&change, &modules[0]), vec!["app/go.mod", "app/main.go", "go.work", "go.work.sum", "lib/go.mod", "lib/lib.go"]);
        assert_eq!(modules[1].workspace, None, "a module the go.work does not use runs with GOWORK=off");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_constraints_pick_the_pass_that_compiles_the_file() {
        let linux = ("linux", "amd64");
        let t = table();
        let ok = |name: &str, expr: Option<&str>, host| needs(name, expr, host, Some(&t));
        let want = |goos: &str, arch: &str, tags: &str| Ok((goos.to_string(), arch.to_string(), tags.to_string()));
        assert_eq!(ok("a.go", None, linux), want("linux", "", ""));
        assert_eq!(ok("it.go", Some("integration"), linux), want("linux", "", "integration"));
        assert_eq!(ok("tools.go", Some("tools"), ("windows", "arm64")), want("windows", "", "tools"));
        assert_eq!(ok("x_freebsd.go", None, linux), want("freebsd", "", ""));
        assert_eq!(ok("x_freebsd_amd64_test.go", None, linux), want("freebsd", "", ""), "only the GOOS and GOARCH suffixes count");
        assert_eq!(ok("generic.go", Some("!amd64 && !arm64"), ("windows", "amd64")), want("windows", "386", ""), "windows has no arm or riscv64");
        assert_eq!(ok("generic.go", Some("!amd64 && !arm64 && !386"), ("windows", "amd64")), want("freebsd", "arm", ""));
        assert_eq!(ok("a.go", Some("windows && integration"), linux), want("windows", "", "integration"));
        assert_eq!(ok("a.go", Some("(e2e || smoke) && !windows"), linux), want("linux", "", "e2e"), "the fewest tags");
        assert_eq!(ok("a.go", Some("!integration"), linux), want("linux", "", ""));
        assert_eq!(ok("a.go", Some("unix && go1.21 && gc && smoke"), ("windows", "amd64")), want("linux", "", "smoke"), "unix needs a unix GOOS");
        assert_eq!(ok("linux.go", None, ("windows", "amd64")), want("windows", "", ""), "the first name element is no suffix");
        assert_eq!(ok("x_arm64.go", None, linux), want("linux", "arm64", ""), "the CPU type is part of the pass");
        assert_eq!(ok("x_arm64.go", None, ("windows", "arm64")), want("windows", "", ""), "the host's own GOARCH is the default");
        assert_eq!(ok("x_linux_arm64.go", None, ("windows", "amd64")), want("linux", "arm64", ""));
        assert_eq!(ok("a.go", Some("linux && arm64 && smoke"), ("windows", "amd64")), want("linux", "arm64", "smoke"));
        // Negation only: a GOOS or GOARCH the expression does not name meets it.
        assert_eq!(ok("generic.go", Some("!amd64 && !arm64"), linux), want("linux", "386", ""));
        assert_eq!(ok("other.go", Some("!windows && !linux && !darwin"), ("windows", "amd64")), want("freebsd", "", ""));
        assert_eq!(ok("x.go", Some("!freebsd && !linux && !riscv64 && !amd64"), linux), want("netbsd", "386", ""), "the next unnamed one");
        assert!(ok("a.go", Some("cgo"), linux).unwrap_err().contains("without cgo"));
        assert!(ok("a.go", Some("a && b && c && d && e && f && g"), linux).unwrap_err().contains("too many"));
    }

    fn table() -> Pairs {
        let t = [
            ("aix", vec!["ppc64"]),
            ("freebsd", vec!["386", "amd64", "arm", "arm64", "riscv64"]),
            ("js", vec!["wasm"]),
            ("linux", vec!["386", "amd64", "arm", "arm64", "riscv64"]),
            ("wasip1", vec!["wasm"]),
            ("windows", vec!["386", "amd64", "arm64"]),
            ("darwin", vec!["amd64", "arm64"]),
            ("netbsd", vec!["386", "amd64", "arm", "arm64"]),
            ("openbsd", vec!["386", "amd64", "arm", "arm64", "riscv64"]),
        ];
        t.into_iter().map(|(os, archs)| (os.to_string(), archs.into_iter().map(String::from).collect())).collect()
    }

    #[test]
    fn default_arch_follows_the_pair_table() {
        let host = ("windows", "arm64");
        let t = table();
        assert_eq!(default_arch("windows", host, Some(&t)), "arm64", "the host's own");
        assert_eq!(default_arch("linux", host, Some(&t)), "amd64");
        assert_eq!(default_arch("js", host, Some(&t)), "wasm");
        assert_eq!(default_arch("wasip1", host, Some(&t)), "wasm");
        assert_eq!(default_arch("aix", host, Some(&t)), "ppc64");
        assert_eq!(default_arch("js", host, None), "amd64", "no table: today's behaviour");
        assert_eq!(default_arch("nacl", host, Some(&t)), "amd64", "unknown GOOS");
    }

    #[test]
    fn negated_constraints_take_the_first_valid_unnamed_arch() {
        let t = table();
        assert_eq!(fallback_arch("freebsd", &["amd64", "arm64"], Some(&t)).as_deref(), Some("386"));
        assert_eq!(fallback_arch("freebsd", &["386"], Some(&t)).as_deref(), Some("arm"));
        assert_eq!(fallback_arch("freebsd", &["386", "arm"], Some(&t)).as_deref(), Some("amd64"), "then the rest in table order");
        assert_eq!(fallback_arch("js", &["386"], Some(&t)).as_deref(), Some("wasm"));
        assert_eq!(fallback_arch("freebsd", &["386"], None).as_deref(), Some("arm"));
        let want = |goos: &str, arch: &str| Ok((goos.to_string(), arch.to_string(), String::new()));
        assert_eq!(needs("a.go", Some("!windows && !linux"), ("windows", "amd64"), Some(&t)), want("freebsd", ""));
        assert_eq!(needs("w.go", None, ("windows", "amd64"), Some(&t)), want("windows", ""));
        assert_eq!(needs("z_wasip1.go", None, ("windows", "amd64"), Some(&t)), want("wasip1", ""), "wasm is its default");
        assert_eq!(
            needs("x_js_arm64.go", None, ("windows", "amd64"), Some(&t)).map(|_| ()),
            Err("its build constraint `` is not met under GOOS=js (any GOARCH it names) without cgo".to_string())
        );
    }

    /// `(rule, 1-based line)` of the repository's Go catalogue on one file; `None` without ast-grep.
    fn catalogue_matches(code: &str) -> Option<Vec<(String, usize)>> {
        let exe =
            crate::proc::which("ast-grep", &[std::env::home_dir()?.join(".cargo").join("bin").join(format!("ast-grep{}", std::env::consts::EXE_SUFFIX))])?;
        let dir = std::env::temp_dir().join(format!("mt-sg-go-{}-{}", std::process::id(), code.len()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.go"), code).unwrap();
        let home = Path::new(env!("CARGO_MANIFEST_DIR"));
        let out = Cmd::new(exe).arg("scan").arg("--config").arg(home.join("sgconfig.yml")).args(["--json=stream", "a.go"]).cwd(&dir).run().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(out.ok(), "{}", out.tail(4));
        let mut found: Vec<(String, usize)> = out
            .stdout_text()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|v| (v["ruleId"].as_str().unwrap().to_string(), usize::try_from(v["range"]["start"]["line"].as_u64().unwrap()).unwrap() + 1))
            .collect();
        found.sort();
        Some(found)
    }

    /// The text-matching rules fire only in a file that imports the std
    /// package under its own name: not for a module package of that name, an
    /// alias, a dot or a blank import.
    #[test]
    fn catalogue_rules_need_the_std_import_under_its_name() {
        let body = "func F() {\n\tioutil.ReadAll(nil)\n\t_ = ioutil.Discard\n\tioutil.ReadDir(\".\")\n\tsort.Strings(nil)\n\ttypes.NewSignature(nil, nil, nil, false)\n\timporter.For(\"gc\", nil)\n\t_ = reflect.Ptr\n\treflect.PtrTo(nil)\n}\n";
        let lines = |found: &[(String, usize)], id: &str| -> Vec<usize> { found.iter().filter(|(r, _)| r == id).map(|(_, l)| *l).collect() };
        let rules = [
            ("go-ioutil-io-os", 2),
            ("go-ioutil-discard", 3),
            ("go-ioutil-readdir", 4),
            ("go-sort-basic-slices-sort", 5),
            ("go-types-newsignature", 6),
            ("go-importer-for", 7),
            ("go-reflect-ptr-pointer", 8),
        ];
        // Five imports, so line k of `body` is line 10 + k of the file.
        let file = |imports: [&str; 5]| format!("package p\n\nimport (\n{}\n)\n\n{body}", imports.map(|i| format!("\t{i}")).join("\n"));
        let std = file(["\"io/ioutil\"", "\"sort\"", "\"go/types\"", "\"go/importer\"", "reflect \"reflect\""]);
        let Some(found) = catalogue_matches(&std) else { return };
        for (id, line) in rules {
            let want = if id == "go-reflect-ptr-pointer" { vec![line + 10, line + 11] } else { vec![line + 10] };
            assert_eq!(lines(&found, id), want, "{id}: {found:?}");
        }
        let raw = file(["`io/ioutil`", "`sort`", "`go/types`", "`go/importer`", "`reflect`"]);
        assert_eq!(catalogue_matches(&raw).unwrap().len(), 8, "a raw-string import path is the same import");
        for imports in [
            [
                "\"example.com/m/internal/ioutil\"",
                "\"example.com/m/internal/sort\"",
                "\"example.com/m/internal/types\"",
                "\"example.com/m/importer\"",
                "\"example.com/m/reflect\"",
            ],
            ["iu \"io/ioutil\"", "srt \"sort\"", "gt \"go/types\"", "imp \"go/importer\"", "rf \"reflect\""],
            [". \"io/ioutil\"", ". \"sort\"", ". \"go/types\"", ". \"go/importer\"", ". \"reflect\""],
            ["_ \"io/ioutil\"", "_ \"sort\"", "_ \"go/types\"", "_ \"go/importer\"", "_ \"reflect\""],
            ["\"io/ioutil/x\"", "\"sort/v2\"", "\"x/go/types\"", "\"go/importer2\"", "\"reflectx\""],
        ] {
            let found = catalogue_matches(&file(imports)).unwrap();
            for (id, _) in rules {
                assert!(lines(&found, id).is_empty(), "{id} with {imports:?}: {found:?}");
            }
        }
    }

    /// `math/rand` is the same import as a raw string; `math/rand/v2` is not it.
    #[test]
    fn math_rand_rule_takes_both_import_forms() {
        let file = |path: &str| format!("package p\n\nimport (\n\t{path}\n\t\"fmt\"\n)\n\nvar _ = fmt.Sprint\n");
        let rand = |found: Vec<(String, usize)>| found.into_iter().filter(|(r, _)| r == "go-math-rand-v2").map(|(_, l)| l).collect::<Vec<_>>();
        let Some(quoted) = catalogue_matches(&file("\"math/rand\"")) else { return };
        assert_eq!(rand(quoted), vec![4]);
        assert_eq!(rand(catalogue_matches(&file("`math/rand`")).unwrap()), vec![4], "a raw-string import path is the same import");
        assert_eq!(rand(catalogue_matches(&file("\"math/rand/v2\"")).unwrap()), Vec::<usize>::new());
    }

    #[test]
    fn constraint_expressions_evaluate() {
        let on = |t: &str| ["a", "b"].contains(&t);
        let eval = |e: &str| Constraint { tokens: constraint_tokens(e), at: 0, tag: &on }.or();
        assert!(eval("a && b") && eval("a||c") && eval("!c") && eval("(a || c) && !(c && d)") && eval("!!a"));
        assert!(!eval("a && c") && !eval("c || d") && !eval("!(a)") && !eval(""));
        assert_eq!(constraint_tokens("a&&(b||!c)"), vec!["a", "&", "&", "(", "b", "|", "|", "!", "c", ")"]);
    }
}
