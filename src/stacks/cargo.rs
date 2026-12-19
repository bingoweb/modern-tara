//! Cargo: the build files themselves (`Cargo.toml`, `.cargo/config.toml`,
//! `rust-toolchain.toml`). They are parsed here, so nothing is built or
//! started and the hook and the MCP defaults run it as well.

use super::Ctx;
use crate::change::{self, Change};
use crate::patch::{Edit, Fix};
use crate::pins::{self, NEWEST_EDITION, NEWEST_RUST};
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::json;
use std::ops::Range;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

/// `(rule, what it says, the documentation page)`.
pub const RULES: [(&str, &str, &str); 10] = [
    ("cargo/edition", "Move the crate to the newest Rust edition (cargo fix --edition rewrites the code).", "https://doc.rust-lang.org/edition-guide/"),
    (
        "cargo/rust-version",
        "State the oldest supported Rust in rust-version, so cargo and clippy can judge the code and the dependencies against it.",
        "https://doc.rust-lang.org/cargo/reference/rust-version.html",
    ),
    (
        "cargo/resolver",
        "Use dependency resolver 3, which prefers dependency versions the crate's rust-version can build.",
        "https://doc.rust-lang.org/cargo/reference/resolver.html#resolver-versions",
    ),
    (
        "cargo/deprecated-key",
        "Replace a manifest key that edition 2024 no longer accepts with its current spelling.",
        "https://doc.rust-lang.org/edition-guide/rust-2024/cargo-table-key-names.html",
    ),
    (
        "cargo/replace-table",
        "Override dependencies in [patch] instead of the deprecated [replace].",
        "https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html",
    ),
    ("cargo/std-replaces-crate", "Drop a dependency whose job the standard library does now.", "https://doc.rust-lang.org/std/"),
    (
        "cargo/superseded-crate",
        "Replace a dependency its authors no longer develop with its successor.",
        "https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html",
    ),
    (
        "cargo/config-file-name",
        "Name cargo's configuration .cargo/config.toml; the name without .toml is deprecated.",
        "https://doc.rust-lang.org/cargo/reference/config.html",
    ),
    ("cargo/default-setting", "Remove a cargo or linker setting that only repeats today's default.", "https://doc.rust-lang.org/cargo/reference/config.html"),
    ("cargo/toolchain", "Pin a current toolchain in rust-toolchain.toml.", "https://rust-lang.github.io/rustup/overrides.html#the-toolchain-file"),
];

/// `(crate, the std item that does its job, the Rust that has it)`. Always
/// `low`: a crate may be used for the part std lacks.
const IN_STD: [(&str, &str, &str); 12] = [
    ("lazy_static", "`std::sync::LazyLock`", "1.80"),
    ("once_cell", "`std::sync::{LazyLock, OnceLock}` / `std::cell::{LazyCell, OnceCell}`", "1.80"),
    ("atty", "`std::io::IsTerminal`", "1.70"),
    ("is-terminal", "`std::io::IsTerminal`", "1.70"),
    ("num_cpus", "`std::thread::available_parallelism`", "1.59"),
    ("fs2", "`std::fs::File::{lock, try_lock, unlock}`", "1.89"),
    ("fs4", "`std::fs::File::{lock, try_lock, unlock}`", "1.89"),
    ("memoffset", "`std::mem::offset_of!`", "1.77"),
    ("matches", "`std::matches!`", "1.42"),
    ("static_assertions", "`const { assert!(..) }`", "1.79"),
    ("async-trait", "`async fn` in the trait (not for `dyn Trait`)", "1.75"),
    ("cfg-if", "`cfg_select!`", "1.95"),
];

/// `(crate, successor)`: crates whose own page or advisory says they are no
/// longer developed.
const SUPERSEDED: [(&str, &str); 6] = [
    ("tempdir", "`tempfile`"),
    ("failure", "`thiserror` or `anyhow`"),
    ("ansi_term", "`anstyle` or `nu-ansi-term`"),
    ("dotenv", "`dotenvy`"),
    ("structopt", "`clap` with its `derive` feature"),
    ("serde_yaml", "a maintained YAML crate such as `serde_yaml_ng`"),
];

const DEPENDENCIES: [&str; 5] = ["dependencies", "dev-dependencies", "dev_dependencies", "build-dependencies", "build_dependencies"];

/// What a path is to this stack.
#[derive(Clone, Copy, PartialEq, Eq)]
enum File {
    Manifest,
    /// `.cargo/config.toml`, or (`old`) `.cargo/config`.
    Config {
        old: bool,
    },
    /// `rust-toolchain.toml`, or (`old`) `rust-toolchain`.
    Toolchain {
        old: bool,
    },
}

fn file_of(path: &str) -> Option<File> {
    let in_cargo_dir = change::file_name(change::parent(path)) == ".cargo";
    match change::file_name(path) {
        "Cargo.toml" => Some(File::Manifest),
        "config.toml" if in_cargo_dir => Some(File::Config { old: false }),
        "config" if in_cargo_dir => Some(File::Config { old: true }),
        "rust-toolchain.toml" => Some(File::Toolchain { old: false }),
        "rust-toolchain" => Some(File::Toolchain { old: true }),
        _ => None,
    }
}

/// Whether `path` (with `/`) is one of cargo's or rustup's own files.
pub fn takes(path: &str) -> bool {
    file_of(path).is_some()
}

pub fn run(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("cargo", files.to_vec());
    report.tool = "built in".into();
    report.newest("rust", NEWEST_RUST);
    report.newest("edition", NEWEST_EDITION);
    report.ran(RULES.map(|(id, ..)| id));
    for path in files {
        let Some(kind) = file_of(path) else { continue };
        let Some(text) = ctx.change.read_text(path) else {
            report.unscanned(path.clone(), "cannot be read");
            continue;
        };
        // A plain `rust-toolchain` holds one channel name, no TOML.
        let plain = matches!(kind, File::Toolchain { old: true }) && !text.contains('=');
        let parsed = DeTable::parse(if plain { "" } else { &text });
        let table = match &parsed {
            Ok(t) => t.get_ref(),
            Err(e) => {
                report.unscanned(path.clone(), format!("not valid TOML: {}", e.message()));
                continue;
            }
        };
        let mut scan = Scan { path, text: &text, rust: None, findings: Vec::new(), fixes: Vec::new() };
        match kind {
            File::Manifest => {
                let (edition, rust) = effective_pins(ctx.change, path, &text);
                report.pin(path, json!({"edition": edition, "rust-version": rust}));
                scan.rust = rust;
                scan.manifest(table);
            }
            File::Config { old } => {
                let above = change::parent(change::parent(path));
                scan.rust = ctx.change.nearest(above, "Cargo.toml").and_then(|m| effective_pins(ctx.change, &m, &ctx.change.read_text(&m)?).1);
                scan.config(table, old);
            }
            File::Toolchain { old } => scan.toolchain(table, old, plain),
        }
        report.findings.append(&mut scan.findings);
        if ctx.patch {
            report.fixes.append(&mut scan.fixes);
        }
    }
    report
}

/// A manifest's own `(edition, rust-version)`, inherited keys resolved.
fn effective_pins(change: &Change, path: &str, text: &str) -> (Option<String>, Option<String>) {
    let dir = change::parent(path);
    let root = change::ancestors(dir).into_iter().find_map(|d| {
        let t = change.read_text(&change::join(&d, "Cargo.toml"))?;
        pins::cargo_pins(&t, None).ok()?.is_workspace.then_some(t)
    });
    pins::cargo_pins(text, root.as_deref()).map_or_default(|p| (p.edition, p.rust_version))
}

fn table<'t, 'i>(value: &'t Spanned<DeValue<'i>>) -> Option<&'t DeTable<'i>> {
    value.get_ref().as_table()
}

fn string<'t>(value: &'t Spanned<DeValue<'_>>) -> Option<&'t str> {
    value.get_ref().as_str()
}

fn subtable<'t, 'i>(parent: &'t DeTable<'i>, key: &str) -> Option<&'t DeTable<'i>> {
    table(parent.get(key)?)
}

struct Scan<'a> {
    path: &'a str,
    text: &'a str,
    /// The `rust-version` that decides what the file may use.
    rust: Option<String>,
    findings: Vec<Finding>,
    fixes: Vec<Fix>,
}

impl Scan<'_> {
    /// A `low` finding at `at` (bytes of the file); with `min`, `needs-newer`
    /// when the pin is older than that Rust.
    fn low(&mut self, rule: &str, at: &Range<usize>, message: String, min: Option<&str>) {
        let below =
            min.filter(|m| matches!((self.rust.as_deref().and_then(pins::rust_version), pins::rust_version(m)), (Some(have), Some(need)) if have < need));
        let upgrade = below.map(|to| Upgrade {
            pin: "rust-version".into(),
            from: self.rust.clone().unwrap_or_default(),
            to: to.into(),
            note: format!("newest stable Rust is {NEWEST_RUST}"),
        });
        self.push(rule, at, message, Confidence::Low, upgrade);
    }

    fn push(&mut self, rule: &str, at: &Range<usize>, message: String, confidence: Confidence, upgrade: Option<Upgrade>) {
        let before = self.text.get(..at.start).unwrap_or(self.text);
        let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
        self.findings.push(Finding {
            stack: "cargo",
            file: self.path.into(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            column: u32::try_from(column).unwrap_or(u32::MAX),
            rule: rule.into(),
            message,
            kind: if upgrade.is_some() { Kind::NeedsNewer } else { Kind::Modern },
            confidence,
            source: "tool",
            upgrade,
        });
    }

    fn manifest(&mut self, root: &DeTable) {
        self.renamed(root, "project", "package");
        let workspace = subtable(root, "workspace");
        if let Some((key, value)) = root.get_key_value("package").or_else(|| root.get_key_value("project"))
            && let Some(package) = table(value)
        {
            self.edition(package, Some(key.span()));
            if package.get("rust-version").is_none() {
                self.low(
                    "cargo/rust-version",
                    &key.span(),
                    format!(
                        "no `rust-version`: cargo's resolver and clippy cannot tell which Rust the crate supports; state it (newest stable is {NEWEST_RUST})."
                    ),
                    None,
                );
            }
            self.resolver(package);
        }
        if let Some(ws) = workspace {
            if let Some(shared) = subtable(ws, "package") {
                self.edition(shared, None);
            }
            self.resolver(ws);
            // A virtual workspace takes no resolver from an edition: it stays on 1.
            if root.get("package").is_none()
                && ws.get("resolver").is_none()
                && let Some((key, _)) = root.get_key_value("workspace")
            {
                self.low(
                    "cargo/resolver",
                    &key.span(),
                    "a virtual workspace without `resolver` uses resolver 1: set `resolver = \"3\"` (Rust 1.84).".into(),
                    Some("1.84"),
                );
            }
            self.dependencies(ws);
        }
        self.dependencies(root);
        for (_, target) in subtable(root, "target").into_iter().flatten() {
            if let Some(t) = table(target) {
                self.dependencies(t);
            }
        }
        for section in ["lib", "bin", "example", "test", "bench"] {
            let targets: Vec<&DeTable> = match root.get_key_value(section).map(|(_, v)| v.get_ref()) {
                Some(DeValue::Table(t)) => vec![t],
                Some(DeValue::Array(a)) => a.iter().filter_map(table).collect(),
                _ => Vec::new(),
            };
            for t in targets {
                self.renamed(t, "crate_type", "crate-type");
                self.renamed(t, "proc_macro", "proc-macro");
            }
        }
        if let Some((key, _)) = root.get_key_value("replace") {
            self.low("cargo/replace-table", &key.span(), "`[replace]` is deprecated: use `[patch.<registry>]`.".into(), None);
        }
    }

    /// `header`: where a missing edition is reported (a `[package]`).
    fn edition(&mut self, package: &DeTable, header: Option<Range<usize>>) {
        let (at, from) = match (package.get_key_value("edition"), header) {
            (Some((_, value)), _) => match string(value) {
                Some(e) if e < NEWEST_EDITION => (value.span(), e.to_string()),
                _ => return,
            },
            (None, Some(header)) => (header, "2015".into()),
            (None, None) => return,
        };
        let message = format!("edition {from}: the newest is {NEWEST_EDITION} (`cargo fix --edition` prepares the code).");
        let upgrade = Upgrade { pin: "edition".into(), from, to: NEWEST_EDITION.into(), note: "edition 2024 needs rust-version 1.85 or newer".into() };
        self.push("cargo/edition", &at, message, Confidence::Low, Some(upgrade));
    }

    fn resolver(&mut self, section: &DeTable) {
        if let Some((_, value)) = section.get_key_value("resolver")
            && let Some(old @ ("1" | "2")) = string(value)
        {
            self.low(
                "cargo/resolver",
                &value.span(),
                format!("resolver {old}: use `resolver = \"3\"` (Rust 1.84), which picks dependency versions the crate's `rust-version` can build."),
                Some("1.84"),
            );
        }
    }

    /// The dependency tables of `section` (the manifest, `[workspace]` or a `[target.*]`).
    fn dependencies(&mut self, section: &DeTable) {
        self.renamed(section, "dev_dependencies", "dev-dependencies");
        self.renamed(section, "build_dependencies", "build-dependencies");
        for (key, dependency) in DEPENDENCIES.iter().filter_map(|k| subtable(section, k)).flatten() {
            let detail = table(dependency);
            if let Some(d) = detail {
                self.renamed(d, "default_features", "default-features");
                // Named and judged in `[workspace.dependencies]`.
                if d.get("workspace").is_some() {
                    continue;
                }
            }
            let name = detail.and_then(|d| string(d.get("package")?)).unwrap_or(key.get_ref());
            let same = |known: &str| known.replace('-', "_") == name.replace('-', "_");
            if let Some((_, instead, min)) = IN_STD.iter().find(|(known, ..)| same(known)) {
                self.low("cargo/std-replaces-crate", &key.span(), format!("`{name}`: the standard library has {instead} (Rust {min})."), Some(min));
            } else if let Some((_, instead)) = SUPERSEDED.iter().find(|(known, _)| same(known)) {
                self.low("cargo/superseded-crate", &key.span(), format!("`{name}` is no longer developed: use {instead}."), None);
            }
        }
    }

    /// A key whose old spelling edition 2024 refuses: an exact rename, so
    /// `high`, unless the table has both spellings (cargo then ignores one).
    fn renamed(&mut self, section: &DeTable, old: &str, new: &str) {
        let Some((key, _)) = section.get_key_value(old) else { return };
        let both = section.get(new).is_some();
        let span = key.span();
        let message = format!("`{old}` is deprecated and refused in edition 2024: write `{new}`.");
        self.push("cargo/deprecated-key", &span, message, if both { Confidence::Low } else { Confidence::High }, None);
        // A table's name may stand in a second header (`[dev_dependencies.a]`,
        // `[dev_dependencies.b]`), and renaming one alone would split the table.
        let is_table = matches!(old, "project" | "dev_dependencies" | "build_dependencies");
        let mentions = || self.text.lines().filter(|l| !l.trim_start().starts_with('#')).map(|l| l.matches(old).count()).sum::<usize>();
        if !both
            && self.text.get(span.clone()) == Some(old)
            && (!is_table || mentions() == 1)
            && let Some(finding) = self.findings.last()
        {
            let edits = vec![Edit { file: self.path.into(), start: span.start, end: span.end, text: new.into() }];
            self.fixes.push(Fix { finding: finding.clone(), edits });
        }
    }

    fn config(&mut self, root: &DeTable, old: bool) {
        if old {
            self.low("cargo/config-file-name", &(0..0), "`.cargo/config` is deprecated: rename it to `.cargo/config.toml`.".into(), None);
        }
        if let Some((key, _)) = subtable(root, "registries").and_then(|r| subtable(r, "crates-io")).and_then(|c| c.get_key_value("protocol")) {
            self.low(
                "cargo/default-setting",
                &key.span(),
                "`registries.crates-io.protocol`: the sparse protocol is the default since Rust 1.70; remove the line.".into(),
                Some("1.70"),
            );
        }
        if let Some((key, flags)) = subtable(root, "target").and_then(|t| subtable(t, "x86_64-unknown-linux-gnu")).and_then(|t| t.get_key_value("rustflags")) {
            let lld = |v: &Spanned<DeValue>| string(v).is_some_and(|s| s.contains("-fuse-ld=lld"));
            if lld(flags) || matches!(flags.get_ref(), DeValue::Array(a) if a.iter().any(lld)) {
                self.low(
                    "cargo/default-setting",
                    &key.span(),
                    "`-fuse-ld=lld`: rustc links x86_64-unknown-linux-gnu with its own lld by default since Rust 1.90; remove the flag.".into(),
                    Some("1.90"),
                );
            }
        }
    }

    fn toolchain(&mut self, root: &DeTable, old: bool, plain: bool) {
        if old {
            self.low(
                "cargo/toolchain",
                &(0..0),
                "`rust-toolchain` is the old file name: use `rust-toolchain.toml` with `[toolchain] channel = \"..\"`.".into(),
                None,
            );
        }
        let (at, channel) = if plain {
            let start = self.text.len() - self.text.trim_start().len();
            (start..start, self.text.trim())
        } else {
            let Some((_, value)) = subtable(root, "toolchain").and_then(|t| t.get_key_value("channel")) else { return };
            (value.span(), string(value).unwrap_or_default())
        };
        if channel.starts_with(|c: char| c.is_ascii_digit()) && pins::rust_version(channel) < pins::rust_version(NEWEST_RUST) {
            let upgrade = Upgrade { pin: "toolchain".into(), from: channel.into(), to: NEWEST_RUST.into(), note: String::new() };
            self.push("cargo/toolchain", &at, format!("toolchain {channel}: the newest stable Rust is {NEWEST_RUST}."), Confidence::Low, Some(upgrade));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_as(path: &str, text: &str, rust: Option<&str>) -> Scan<'static> {
        let (path, text): (&'static str, &'static str) = (path.to_string().leak(), text.to_string().leak());
        let kind = file_of(path).unwrap();
        let plain = matches!(kind, File::Toolchain { old: true }) && !text.contains('=');
        let parsed = DeTable::parse(if plain { "" } else { text }).unwrap();
        let mut scan = Scan { path, text, rust: rust.map(String::from), findings: Vec::new(), fixes: Vec::new() };
        match kind {
            File::Manifest => scan.manifest(parsed.get_ref()),
            File::Config { old } => scan.config(parsed.get_ref(), old),
            File::Toolchain { old } => scan.toolchain(parsed.get_ref(), old, plain),
        }
        scan
    }

    /// `(rule, line, kind, confidence)` of each finding, by line.
    fn found(path: &str, text: &str, rust: Option<&str>) -> Vec<(String, u32, &'static str, &'static str)> {
        let mut out: Vec<_> = scan_as(path, text, rust).findings.into_iter().map(|f| (f.rule, f.line, f.kind.as_str(), f.confidence.as_str())).collect();
        out.sort_by_key(|(rule, line, ..)| (*line, rule.clone()));
        out
    }

    fn row(rule: &str, line: u32, kind: &'static str, confidence: &'static str) -> (String, u32, &'static str, &'static str) {
        (format!("cargo/{rule}"), line, kind, confidence)
    }

    #[test]
    fn only_cargo_and_rustup_files_are_taken() {
        for path in ["Cargo.toml", "a/b/Cargo.toml", ".cargo/config.toml", "a/.cargo/config", "rust-toolchain", "a/rust-toolchain.toml"] {
            assert!(takes(path), "{path}");
        }
        for path in ["Cargo.lock", "config.toml", "a/config", "my.cargo/config.toml", "clippy.toml", "src/Cargo.toml.bak", "pyproject.toml"] {
            assert!(!takes(path), "{path}");
        }
    }

    #[test]
    fn a_current_manifest_is_clean() {
        let package = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version = \"1.100\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\nserde = { version = \"1\", default-features = false }\n";
        assert_eq!(found("Cargo.toml", package, Some("1.100")), []);
        let workspace = "[workspace]\nresolver = \"3\"\nmembers = [\"a\"]\n[workspace.package]\nedition = \"2024\"\n";
        assert_eq!(found("Cargo.toml", workspace, Some("1.100")), []);
        let inherits = "[package]\nname = \"a\"\nedition.workspace = true\nrust-version.workspace = true\n[dependencies]\nonce_cell.workspace = true\n";
        assert_eq!(found("a/Cargo.toml", inherits, Some("1.100")), [], "judged where the workspace states them");
    }

    /// Every old key gets its own edit; only a table named in two headers gets none.
    #[test]
    fn each_old_key_is_renamed_where_that_is_safe() {
        let edits = |text: &str| scan_as("Cargo.toml", text, None).fixes.len();
        assert_eq!(
            edits("# default_features\n[dependencies]\na = { version = \"1\", default_features = false }\nb = { version = \"1\", default_features = false }\n"),
            2
        );
        assert_eq!(edits("# dev_dependencies\n[dev_dependencies]\na = \"1\"\n"), 1);
        assert_eq!(edits("[dev_dependencies.a]\nversion = \"1\"\n[dev_dependencies.b]\nversion = \"1\"\n"), 0);
    }

    #[test]
    fn old_edition_resolver_and_missing_pins_are_named() {
        let text = "[package]\nname = \"a\"\nedition = \"2021\"\nresolver = \"2\"\n";
        assert_eq!(
            found("Cargo.toml", text, None),
            [row("rust-version", 1, "modern", "low"), row("edition", 3, "needs-newer", "low"), row("resolver", 4, "modern", "low")]
        );
        let no_edition = scan_as("Cargo.toml", "# top\n[package]\nname = \"a\"\nrust-version = \"1.70\"\n", Some("1.70"));
        let upgrade = no_edition.findings[0].upgrade.as_ref().unwrap();
        assert_eq!((no_edition.findings[0].line, upgrade.from.as_str(), upgrade.to.as_str()), (2, "2015", NEWEST_EDITION));
        assert_eq!(found("Cargo.toml", "[workspace]\nmembers = []\n", None), [row("resolver", 1, "modern", "low")], "a virtual workspace defaults to 1");
        assert_eq!(found("Cargo.toml", "[workspace]\nresolver = \"2\"\n", Some("1.80")), [row("resolver", 2, "needs-newer", "low")]);
        // A root package's edition decides the resolver.
        assert_eq!(found("Cargo.toml", "[package]\nedition = \"2024\"\nrust-version = \"1.85\"\n[workspace]\n", Some("1.85")), []);
    }

    /// Every dependency table counts, a renamed dependency by its package; the
    /// crate's `rust-version` decides between `modern` and `needs-newer`.
    #[test]
    fn crates_std_replaced_follow_the_rust_version() {
        let text = "[dependencies]\nonce_cell = \"1\"\nlazy = { package = \"lazy_static\", version = \"1\" }\nmatches = { path = \"m\", package = \"mine\" }\n\
                    [dev-dependencies]\ntempdir = \"0.3\"\n[target.'cfg(unix)'.dependencies.cfg-if]\nversion = \"1\"\n[workspace.dependencies]\nis_terminal = \"0.4\"\n";
        let text = format!("{text}[workspace]\nresolver = \"3\"\n");
        assert_eq!(
            found("Cargo.toml", &text, Some("1.85")),
            [
                row("std-replaces-crate", 2, "modern", "low"),
                row("std-replaces-crate", 3, "modern", "low"),
                row("superseded-crate", 6, "modern", "low"),
                row("std-replaces-crate", 7, "needs-newer", "low"),
                row("std-replaces-crate", 10, "modern", "low"),
            ]
        );
    }

    #[test]
    fn deprecated_keys_are_high_and_carry_an_exact_fix() {
        let text = "[package]\nname = \"a\"\nedition = \"2024\"\nrust-version = \"1.85\"\n[lib]\ncrate_type = [\"cdylib\"]\n[dev_dependencies]\nx = { version = \"1\", default_features = false }\n";
        let scan = scan_as("Cargo.toml", text, Some("1.85"));
        let lines: Vec<_> = scan.findings.iter().map(|f| (f.line, f.stops_gate())).collect();
        assert_eq!(lines, [(7, true), (8, true), (6, true)]);
        let mut fixed = text.to_string();
        let mut edits: Vec<_> = scan.fixes.iter().flat_map(|f| f.edits.clone()).collect();
        edits.sort_by_key(|e| std::cmp::Reverse(e.start));
        for e in edits {
            fixed.replace_range(e.start..e.end, &e.text);
        }
        assert_eq!(fixed, text.replace("crate_type", "crate-type").replace("dev_dep", "dev-dep").replace("default_f", "default-f"));
        assert_eq!(found("Cargo.toml", &fixed, Some("1.85")), []);
    }

    /// A table written under two headers, or under both spellings, is no one-place rename.
    #[test]
    fn a_split_or_doubled_table_gets_no_fix() {
        let split = scan_as("Cargo.toml", "[dev_dependencies.a]\nversion = \"1\"\n[dev_dependencies.b]\nversion = \"1\"\n", None);
        assert!(split.findings[0].stops_gate() && split.fixes.is_empty());
        let both = scan_as("Cargo.toml", "[dev_dependencies]\na = \"1\"\n[dev-dependencies]\nb = \"1\"\n", None);
        assert!(!both.findings[0].stops_gate() && both.fixes.is_empty());
    }

    #[test]
    fn cargo_config_and_toolchain_files() {
        let config = "[registries.crates-io]\nprotocol = \"sparse\"\n[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-C\", \"link-arg=-fuse-ld=lld\"]\n";
        assert_eq!(
            found(".cargo/config.toml", config, Some("1.85")),
            [row("default-setting", 2, "modern", "low"), row("default-setting", 4, "needs-newer", "low")]
        );
        assert_eq!(found(".cargo/config.toml", &config.replace("lld", "mold").replace("protocol", "index"), None), []);
        assert_eq!(found(".cargo/config", "[build]\njobs = 2\n", None), [row("config-file-name", 1, "modern", "low")]);
        assert_eq!(found("rust-toolchain.toml", "[toolchain]\nchannel = \"1.80.1\"\n", None), [row("toolchain", 2, "needs-newer", "low")]);
        for channel in ["stable", "nightly-2026-01-01", NEWEST_RUST, "1.999"] {
            assert_eq!(found("rust-toolchain.toml", &format!("[toolchain]\nchannel = \"{channel}\"\n"), None), [], "{channel}");
        }
        assert_eq!(found("rust-toolchain", "stable\n", None), [row("toolchain", 1, "modern", "low")]);
        assert_eq!(found("rust-toolchain", "1.70\n", None).len(), 2);
    }

    /// A byte order mark or CRLF line ends do not move a finding.
    #[test]
    fn positions_survive_a_bom_and_crlf() {
        let text = "\u{feff}[package]\r\nname = \"ş\"\r\nedition = \"2021\"\r\nrust-version = \"1.85\"\r\n";
        assert_eq!(found("Cargo.toml", text, Some("1.85")), [row("edition", 3, "needs-newer", "low")]);
        let scan = scan_as("Cargo.toml", &text.replace("[package]", "[project]"), Some("1.85"));
        assert_eq!(&scan.text[scan.fixes[0].edits[0].start..scan.fixes[0].edits[0].end], "project");
    }
}
