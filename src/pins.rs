//! Version pins read from project files. Pure text functions, so each one is
//! unit-tested without a repository.

use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// Newest stable releases (STS included) as of this build. C# and .NET come
/// from this table because only SDK 10 is installed.
pub const NEWEST_DOTNET: &str = "11";
pub const NEWEST_CSHARP: &str = "15";
pub const NEWEST_RUST: &str = "1.100";
pub const NEWEST_EDITION: &str = "2024";
pub const NEWEST_PYTHON: (u32, u32) = (3, 15);
pub const NEWEST_NODE: &str = "26";
pub const NEWEST_ECMASCRIPT: &str = "2026";
pub const NEWEST_PWSH: &str = "7.7";
pub const NEWEST_GO: &str = "1.27";

// ---------- MSBuild ----------

/// Not a pin: whether a project compiles unsafe code, which a suggested patch may need.
pub const ALLOW_UNSAFE: &str = "AllowUnsafeBlocks";

/// Properties that matter, from one project or props file. Comments are no
/// definitions; the last unconditioned definition wins, as in `MSBuild`. A
/// definition with a `Condition`, or inside a conditioned `PropertyGroup`
/// or a `When`/`Otherwise`, only fills a gap (the first such one).
pub fn msbuild_props(text: &str) -> BTreeMap<String, String> {
    const NAMES: [&str; 6] = ["TargetFramework", "TargetFrameworks", "LangVersion", "AnalysisLevel", "EnableNETAnalyzers", ALLOW_UNSAFE];
    let text = strip_xml_comments(text);
    let mut out = BTreeMap::new();
    let mut conditioned = BTreeMap::new();
    // One flag per open `PropertyGroup`: whether it has a Condition.
    let mut groups: Vec<bool> = Vec::new();
    let mut branches = 0usize;
    let mut rest = text.as_str();
    while let Some(at) = rest.find('<') {
        let after = &rest[at + 1..];
        let Some(close) = after.find('>') else { break };
        let tag = &after[..close];
        let name_len = tag.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(tag.len());
        let (name, attrs) = tag.split_at(name_len);
        let self_closing = attrs.ends_with('/');
        rest = &after[close + 1..];
        match name {
            "PropertyGroup" if !self_closing => groups.push(attrs.contains("Condition")),
            "/PropertyGroup" => {
                groups.pop();
            }
            "When" | "Otherwise" if !self_closing => branches += 1,
            "/When" | "/Otherwise" => branches = branches.saturating_sub(1),
            _ if NAMES.contains(&name) => {
                // `<TargetFramework />` sets the property to empty.
                let value = if self_closing {
                    String::new()
                } else {
                    let Some(end) = rest.find(&format!("</{name}>")) else { break };
                    let value = rest[..end].trim().to_string();
                    rest = &rest[end..];
                    value
                };
                if attrs.contains("Condition") || branches > 0 || groups.iter().any(|c| *c) {
                    conditioned.entry(name.to_string()).or_insert(value);
                } else {
                    out.insert(name.to_string(), value);
                }
            }
            _ => {}
        }
    }
    for (k, v) in conditioned {
        out.entry(k).or_insert(v);
    }
    out
}

/// The text without `<!-- ... -->` comments (an unterminated one runs to the end).
fn strip_xml_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<!--") {
        out.push_str(&rest[..at]);
        rest = rest[at + 4..].split_once("-->").map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}

/// Includes of `<ProjectReference Include="...">`, as written.
pub fn project_references(text: &str) -> Vec<String> {
    let text = strip_xml_comments(text);
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("<ProjectReference") {
        let after = &rest[at..];
        let end = after.find('>').unwrap_or(after.len());
        let tag = &after[..end];
        if let Some(i) = tag.find("Include=") {
            let quoted = &tag[i + 8..];
            if let Some(q) = quoted.chars().next().filter(|c| *c == '"' || *c == '\'')
                && let Some(close) = quoted[1..].find(q)
            {
                out.push(quoted[1..=close].to_string());
            }
        }
        rest = &after[end.min(after.len())..];
        if end == 0 {
            break;
        }
    }
    out
}

/// Whether a Directory.Build.props pulls in the one above it.
pub fn imports_parent_props(text: &str) -> bool {
    text.contains("GetPathOfFileAbove") && text.contains("Directory.Build.props")
}

/// Effective properties: farthest props first, nearest last, project last.
pub fn merge_props(chain_far_to_near: &[BTreeMap<String, String>]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for layer in chain_far_to_near {
        for (k, v) in layer {
            out.insert(k.clone(), v.clone());
        }
    }
    // An empty value is how MSBuild unsets a property.
    out.retain(|_, v| !v.is_empty());
    if out.contains_key("TargetFramework") {
        // MSBuild cross-targets only when `TargetFramework` is empty; a set
        // one is the single framework the project builds.
        out.remove("TargetFrameworks");
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tfm {
    Framework(u32, u32),
    Standard(u32, u32),
    /// .NET Core 1-3 and .NET 5+.
    Core(u32, u32),
}

pub fn parse_tfm(tfm: &str) -> Option<Tfm> {
    let t = tfm.trim().to_ascii_lowercase();
    let base = t.split('-').next()?;
    if let Some(v) = base.strip_prefix("netstandard") {
        let (a, b) = major_minor(v)?;
        return Some(Tfm::Standard(a, b));
    }
    if let Some(v) = base.strip_prefix("netcoreapp") {
        let (a, b) = major_minor(v)?;
        return Some(Tfm::Core(a, b));
    }
    let v = base.strip_prefix("net")?;
    if v.contains('.') {
        let (a, b) = major_minor(v)?;
        return Some(Tfm::Core(a, b));
    }
    // net48, net472: .NET Framework.
    let digits: Vec<u32> = v.chars().map(|c| c.to_digit(10)).collect::<Option<_>>()?;
    match digits.as_slice() {
        [a, b, ..] => Some(Tfm::Framework(*a, *b)),
        _ => None,
    }
}

/// The oldest framework of `TargetFramework(s)`, the one that gates APIs.
pub fn lowest_tfm(props: &BTreeMap<String, String>) -> Option<(String, Tfm)> {
    let list = props.get("TargetFrameworks").or_else(|| props.get("TargetFramework"))?;
    list.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('$'))
        .filter_map(|s| parse_tfm(s).map(|t| (s.to_string(), t)))
        .min_by_key(|(_, t)| *t)
}

/// Whether `tfm` has an API that shipped in .NET `major.minor`.
pub fn tfm_at_least(tfm: Tfm, major: u32, minor: u32) -> bool {
    match tfm {
        Tfm::Core(a, b) => (a, b) >= (major, minor),
        Tfm::Framework(..) | Tfm::Standard(..) => false,
    }
}

/// Whether an installed SDK satisfies a global.json `sdk.version` under its
/// `rollForward` policy, as the .NET host resolves it. Without a policy a
/// pinned version means `latestPatch`: the same feature band (`10.0.4xx`) with
/// a patch at least as high. An unknown policy resolves nothing.
pub fn sdk_pin_satisfied(version: &str, roll_forward: Option<&str>, installed: &[String]) -> bool {
    // `10.0.404` → (10, 0, 404); a prerelease suffix is ignored for ordering.
    let parse = |v: &str| -> Option<(u32, u32, u32)> {
        let mut parts = v.trim().split(['-', '+']).next()?.split('.').map(|p| p.parse::<u32>().ok());
        let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some((major, minor, patch))
    };
    let Some(want) = parse(version) else { return false };
    let policy = roll_forward.unwrap_or("latestPatch").to_ascii_lowercase();
    installed.iter().any(|i| {
        let Some(have) = parse(i) else { return false };
        match policy.as_str() {
            "disable" => i.trim() == version.trim(),
            "patch" | "latestpatch" => have.0 == want.0 && have.1 == want.1 && have.2 / 100 == want.2 / 100 && have.2 >= want.2,
            "feature" | "latestfeature" => have.0 == want.0 && have.1 == want.1 && have.2 >= want.2,
            "minor" | "latestminor" => have.0 == want.0 && (have.1, have.2) >= (want.1, want.2),
            "major" | "latestmajor" => have >= want,
            _ => false,
        }
    })
}

/// `global.json` → `sdk.version`, `sdk.rollForward`, read as the .NET host
/// reads it: comments are allowed, but a trailing comma makes the file
/// invalid, and `dotnet --info` says "Invalid global.json is ignored for SDK
/// resolution" (SDK 10.0.404 and 11.0.100). Such a file pins nothing.
pub fn global_json(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let no_comments = String::from_utf8_lossy(&without_json_comments(text.trim_start_matches('\u{feff}').as_bytes())).into_owned();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&no_comments) {
        for key in ["version", "rollForward"] {
            if let Some(s) = v.pointer(&format!("/sdk/{key}")).and_then(|x| x.as_str()) {
                out.insert(format!("sdk.{key}"), s.to_string());
            }
        }
    }
    out
}

// ---------- Cargo ----------

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CargoPins {
    pub name: Option<String>,
    pub edition: Option<String>,
    pub rust_version: Option<String>,
    pub is_workspace: bool,
    pub members: Vec<String>,
    pub exclude: Vec<String>,
    pub has_package: bool,
}

/// `[package]` and `[workspace]` of one manifest; `workspace = true` keys are
/// resolved against `workspace_root` (the root manifest's text).
pub fn cargo_pins(text: &str, workspace_root: Option<&str>) -> Result<CargoPins, String> {
    let table: toml::Table = text.parse().map_err(|e| format!("Cargo.toml: {e}"))?;
    let root: Option<toml::Table> = workspace_root.and_then(|t| t.parse().ok());
    let mut pins = CargoPins::default();
    if let Some(pkg) = table.get("package").and_then(|p| p.as_table()) {
        pins.has_package = true;
        pins.name = pkg.get("name").and_then(|v| v.as_str()).map(String::from);
        let inherited = |key: &str| -> Option<String> {
            let v = pkg.get(key)?;
            if let Some(s) = v.as_str() {
                return Some(s.to_string());
            }
            let wants = v.as_table()?.get("workspace")?.as_bool()?;
            if !wants {
                return None;
            }
            let ws = root.as_ref().or(Some(&table))?;
            ws.get("workspace")?.get("package")?.get(key)?.as_str().map(String::from)
        };
        pins.edition = inherited("edition");
        pins.rust_version = inherited("rust-version");
    }
    if let Some(ws) = table.get("workspace").and_then(|w| w.as_table()) {
        pins.is_workspace = true;
        let strings = |key: &str| -> Vec<String> {
            ws.get(key).and_then(|v| v.as_array()).map_or_default(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        };
        pins.members = strings("members");
        pins.exclude = strings("exclude");
        if !pins.has_package {
            let wp = ws.get("package");
            pins.edition = wp.and_then(|p| p.get("edition")).and_then(|v| v.as_str()).map(String::from);
            pins.rust_version = wp.and_then(|p| p.get("rust-version")).and_then(|v| v.as_str()).map(String::from);
        }
    }
    Ok(pins)
}

/// Whether `crate_rel` (relative to the workspace root) is one of its members.
pub fn is_member(pins: &CargoPins, crate_rel: &str) -> bool {
    if crate_rel.is_empty() {
        return true;
    }
    let matches = |pats: &[String]| pats.iter().any(|m| crate::change::glob_match(m.trim_end_matches('/'), crate_rel));
    matches(&pins.members) && !matches(&pins.exclude)
}

/// `1.85`, `1.85.0` into a comparable pair.
pub fn rust_version(v: &str) -> Option<(u32, u32)> {
    major_minor(v.trim())
}

// ---------- Python ----------

/// Lowest Python a `requires-python` specifier allows, e.g. `>=3.12,<4`.
pub fn requires_python_min(spec: &str) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32)> = None;
    for clause in spec.split(',') {
        let c = clause.trim();
        let version = if let Some(v) = c.strip_prefix(">=").or_else(|| c.strip_prefix("~=")).or_else(|| c.strip_prefix("===")) {
            v
        } else if let Some(v) = c.strip_prefix("==").or_else(|| c.strip_prefix('>')) {
            v
        } else if c.starts_with(|ch: char| ch.is_ascii_digit()) {
            c
        } else {
            continue;
        };
        if let Some(v) = major_minor(version.trim().trim_end_matches(".*")) {
            best = Some(best.map_or(v, |b| b.max(v)));
        }
    }
    best
}

/// Newest Python a specifier without a lower bound allows: `<3.12` is 3.11,
/// `<=3.12` and `<3.12.4` 3.12. `None` without an upper bound inside a major
/// version (`<4`).
pub fn requires_python_max(spec: &str) -> Option<(u32, u32)> {
    let newest_below = |clause: &str| {
        let bound = clause.trim().strip_prefix('<')?;
        let (inclusive, version) = bound.strip_prefix('=').map_or((false, bound), |v| (true, v));
        let version = version.trim().trim_end_matches(".*");
        let (major, minor) = major_minor(version)?;
        let patch = version.split('.').nth(2).is_some_and(|p| !p.trim_start_matches('0').is_empty());
        if inclusive || patch { version.contains('.').then_some((major, minor)) } else { Some((major, minor.checked_sub(1)?)) }
    };
    spec.split([',', '|']).filter_map(newest_below).min()
}

/// The literal `python_requires="..."` a `setup.py` passes to `setup()`; a
/// value computed at run time is not read.
pub fn setup_py_python_requires(text: &str) -> Option<String> {
    static REQUIRES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)^[^#\n]*?\bpython_requires\s*=\s*(?:"([^"\n]+)"|'([^'\n]+)')\s*(?:[,)#]|$)"#).unwrap());
    let found = REQUIRES.captures(text)?;
    found.get(1).or_else(|| found.get(2)).map(|m| m.as_str().trim().to_string())
}

/// `.python-version`: the first `X.Y` on a non-comment line.
pub fn python_version_file(text: &str) -> Option<(u32, u32)> {
    text.lines().map(|l| l.trim().trim_start_matches('\u{feff}')).filter(|l| !l.is_empty() && !l.starts_with('#')).find_map(|l| {
        let start = l.find(|c: char| c.is_ascii_digit())?;
        major_minor(&l[start..])
    })
}

/// Lowest Python a Poetry `python` dependency constraint allows: `^3.8`,
/// `~3.9`, `~=3.9`, `>=3.8,<4.0`, `>=3.8 <4`, `3.8.*`, `^3.8 || ^3.10`
/// (alternatives: the lowest of their lower bounds). `None` when any
/// alternative has no lower bound (`*`, only `<4`) or cannot be read.
pub fn poetry_python_min(spec: &str) -> Option<(u32, u32)> {
    let mut lowest: Option<(u32, u32)> = None;
    for alternative in spec.split('|').map(str::trim).filter(|a| !a.is_empty()) {
        // `>= 3.8` and `^ 3.8` carry a space after the operator: glue each
        // bare operator to the version that follows it.
        let mut clauses: Vec<String> = Vec::new();
        let mut operator = String::new();
        for token in alternative.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
            if token.chars().all(|c| "^~=<>!".contains(c)) {
                operator.push_str(token);
            } else {
                clauses.push(format!("{operator}{token}"));
                operator.clear();
            }
        }
        let bound = clauses
            .iter()
            .filter_map(|c| {
                let version = c.strip_prefix(['^', '~', '>', '=']).map(|v| v.trim_start_matches(['=', '~']))?;
                version.starts_with(|ch: char| ch.is_ascii_digit()).then(|| major_minor(version)).flatten()
            })
            .chain(clauses.iter().filter(|c| c.starts_with(|ch: char| ch.is_ascii_digit())).filter_map(|c| major_minor(c)))
            .max()?;
        lowest = Some(lowest.map_or(bound, |l| l.min(bound)));
    }
    lowest
}

/// ruff's `target-version` (`py38`, `py310`) as a version pair.
pub fn ruff_target_version(value: &str) -> Option<(u32, u32)> {
    let digits = value.trim().strip_prefix("py")?;
    let (major, minor) = digits.split_at_checked(1)?;
    if minor.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// `python_requires` of `[options]` in a `setup.cfg` (`key = value` or `key: value`).
pub fn setup_cfg_python_requires(text: &str) -> Option<String> {
    let mut in_options = false;
    for line in text.lines().map(|l| l.trim_start_matches('\u{feff}').trim()) {
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.split_once(']')) {
            in_options = section.0.trim().eq_ignore_ascii_case("options");
        } else if in_options
            && let Some((key, value)) = line.split_once(['=', ':'])
            && key.trim().replace('-', "_").eq_ignore_ascii_case("python_requires")
        {
            let value = value.trim();
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

// ---------- Node ----------

/// Lowest Node version an `engines.node` range admits, read with npm's
/// semver range grammar: `||` alternatives, hyphen ranges (`14 - 18`),
/// comparators (`>=`, `>`, `<=`, `<`, `=`) with or without spaces before the
/// version, `^`, `~` (`~>`), `x`/`X`/`*` wildcards, a leading `v`, and
/// pre-release or build tags. `>20` is 21.0.0 and `>20.1` 20.2.0; an upper
/// bound never raises the floor. `None` when a part is not a version (`lts`).
pub fn node_min(range: &str) -> Option<(u32, u32, u32)> {
    let mut lowest: Option<(u32, u32, u32)> = None;
    for set in range.split("||").map(str::trim).filter(|s| !s.is_empty()) {
        let floor = range_set_floor(set)?;
        lowest = Some(lowest.map_or(floor, |l| l.min(floor)));
    }
    lowest
}

/// The floor of one comparator set (`>=18 <23`, `^20.11`, `14 - 18`).
fn range_set_floor(set: &str) -> Option<(u32, u32, u32)> {
    let tokens: Vec<&str> = set.split_whitespace().collect();
    if let [low, "-", high] = tokens.as_slice() {
        partial_version(high)?;
        return partial_version(low).map(|v| v.floor());
    }
    let mut floor = (0, 0, 0);
    let mut rest = tokens.iter();
    while let Some(token) = rest.next() {
        let op_len = token.len() - token.trim_start_matches(['>', '<', '=', '^', '~']).len();
        let (op, text) = token.split_at(op_len);
        // An operator may stand apart from its version: `>= 18`, `<  20`.
        let text = if text.is_empty() && !op.is_empty() { *rest.next()? } else { text };
        let version = partial_version(text)?;
        match op {
            "<" | "<=" => {}
            ">" => floor = floor.max(version.above()?),
            ">=" | "=" | "" | "^" | "~" | "~>" => floor = floor.max(version.floor()),
            _ => return None,
        }
    }
    Some(floor)
}

/// A semver version that may stop early or end in a wildcard: `20`, `20.1`, `20.x`, `*`.
struct PartialVersion {
    /// The numbers given before the first wildcard or the end.
    parts: Vec<u32>,
    /// A pre-release tag (`-rc.1`) on a full version.
    prerelease: bool,
}

impl PartialVersion {
    fn floor(&self) -> (u32, u32, u32) {
        let at = |i: usize| self.parts.get(i).copied().unwrap_or(0);
        (at(0), at(1), at(2))
    }

    /// The lowest version above it: `>20` 21.0.0, `>20.1` 20.2.0, `>20.1.2` 20.1.3; `>*` admits nothing.
    fn above(&self) -> Option<(u32, u32, u32)> {
        let (a, b, c) = self.floor();
        match self.parts.len() {
            _ if self.prerelease => Some((a, b, c)),
            0 => None,
            1 => Some((a.checked_add(1)?, 0, 0)),
            2 => Some((a, b.checked_add(1)?, 0)),
            _ => Some((a, b, c.checked_add(1)?)),
        }
    }
}

fn partial_version(text: &str) -> Option<PartialVersion> {
    let text = text.trim_start_matches(['v', 'V', '=']);
    let (core, build_or_pre) = text.split_once(['-', '+']).map_or((text, None), |(c, t)| (c, Some((t, text.as_bytes()[c.len()] == b'-'))));
    if core.is_empty() || build_or_pre.is_some_and(|(t, _)| t.is_empty()) {
        return None;
    }
    let mut parts = Vec::new();
    let mut wild = false;
    for (i, part) in core.split('.').enumerate() {
        if i > 2 {
            return None;
        }
        if matches!(part, "x" | "X" | "*") {
            wild = true;
        } else if wild || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        } else {
            parts.push(part.parse().ok()?);
        }
    }
    Some(PartialVersion { prerelease: parts.len() == 3 && build_or_pre.is_some_and(|(_, pre)| pre), parts })
}

// ---------- Go ----------

/// A Go version as go.mod and `go env GOVERSION` write it. The order is the
/// go command's: `1.21` < `1.21beta1` < `1.21rc1` < `1.21.0` < `1.21.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GoVersion {
    pub major: u32,
    pub minor: u32,
    /// 0: language version only (`1.21`), 1: beta, 2: rc, 3: release (`1.21.0`).
    stage: u8,
    /// The beta/rc number, or the patch.
    n: u32,
}

impl GoVersion {
    pub fn lang(major: u32, minor: u32) -> GoVersion {
        GoVersion { major, minor, stage: 0, n: 0 }
    }
    /// `1.24`, for `upgrade.to` and step copies.
    pub fn minor_text(self) -> String {
        format!("{}.{}", self.major, self.minor)
    }
}

/// `1.26.0`, `1.22`, `1.26rc1`, `go1.27.4` (the `go` prefix is optional);
/// `None` for anything else, like the go.mod parser.
pub fn go_version(text: &str) -> Option<GoVersion> {
    let v = text.trim();
    let v = v.trim_prefix("go");
    let number = |s: &str| (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))).then(|| s.parse().ok()).flatten();
    let (major, rest) = v.split_once('.')?;
    let major: u32 = number(major).filter(|m| *m >= 1)?;
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let minor = number(&rest[..digits])?;
    let mut rest = &rest[digits..];
    let mut out = GoVersion::lang(major, minor);
    if let Some(p) = rest.strip_prefix('.') {
        let end = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
        out = GoVersion { major, minor, stage: 3, n: number(&p[..end])? };
        rest = &p[end..];
    }
    if !rest.is_empty() {
        // `rc1`, `beta2`: lowercase letters, then digits.
        let letters = rest.find(|c: char| !c.is_ascii_lowercase()).unwrap_or(rest.len());
        let n = number(&rest[letters..])?;
        if letters == 0 || out.stage == 3 {
            return None;
        }
        let stage = if &rest[..letters] == "rc" { 2 } else { 1 };
        out = GoVersion { major, minor, stage, n };
    }
    Some(out)
}

/// The `go` and `toolchain` directives of a go.mod, as written.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GoMod {
    pub go: Option<String>,
    pub toolchain: Option<String>,
}

/// Go's rule for a go.mod without a `go` line: it means Go 1.16.
pub const GO_MOD_DEFAULT: (u32, u32) = (1, 16);

pub fn go_mod(text: &str) -> GoMod {
    let mut out = GoMod::default();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let mut words = code.split_whitespace();
        let (Some(verb), Some(value), None) = (words.next(), words.next(), words.next()) else { continue };
        match verb {
            "go" if out.go.is_none() => out.go = Some(value.to_string()),
            "toolchain" if out.toolchain.is_none() => out.toolchain = Some(value.to_string()),
            _ => {}
        }
    }
    out
}

/// `use` folders of a go.work, as written.
pub fn go_work_uses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let spec = if in_block {
            if code == ")" {
                in_block = false;
                continue;
            }
            code
        } else {
            let Some(rest) = code.strip_prefix("use").filter(|r| r.starts_with([' ', '\t', '('])) else { continue };
            let rest = rest.trim_start();
            if rest == "(" {
                in_block = true;
                continue;
            }
            rest
        };
        let path = spec.trim().trim_matches('"');
        if !path.is_empty() {
            out.push(path.to_string());
        }
    }
    out
}

/// Local folders of go.mod `replace` directives (`=> ../lib`), as written.
pub fn go_mod_replaces(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let spec = if in_block {
            if code == ")" {
                in_block = false;
                continue;
            }
            code
        } else {
            let Some(rest) = code.strip_prefix("replace").filter(|r| r.starts_with([' ', '\t', '('])) else { continue };
            let rest = rest.trim_start();
            if rest == "(" {
                in_block = true;
                continue;
            }
            rest
        };
        let Some((_, target)) = spec.split_once("=>") else { continue };
        let path = target.split_whitespace().next().unwrap_or("");
        if path == "." || path == ".." || ["./", "../", ".\\", "..\\"].iter().any(|p| path.starts_with(p)) {
            out.push(path.to_string());
        }
    }
    out
}

/// go.mod with the `go` line set to `version` (added after `module` when
/// missing) and every `toolchain` line removed; line endings are kept.
pub fn raise_go_mod(text: &str, version: &str) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + 16);
    let mut done = false;
    let mut after_module: Option<usize> = None;
    for line in text.split_inclusive('\n') {
        let first = line.split("//").next().unwrap_or("").split_whitespace().next().unwrap_or("");
        match first {
            "toolchain" => continue,
            "go" if !done => {
                out.push_str("go ");
                out.push_str(version);
                out.push_str(eol);
                done = true;
                continue;
            }
            _ => {}
        }
        out.push_str(line);
        if first == "module" && after_module.is_none() {
            if !out.ends_with('\n') {
                out.push_str(eol);
            }
            after_module = Some(out.len());
        }
    }
    if !done {
        let line = format!("{eol}go {version}{eol}");
        if let Some(at) = after_module {
            out.insert_str(at, &line);
        } else {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(line.trim_start_matches(['\r', '\n']));
        }
    }
    out
}

/// The build constraint of a Go file as a `//go:build` expression, read as
/// go/build reads it: the `//go:build` line of the header (the comments and
/// blank lines before the first other text) when there is one; else the
/// legacy `// +build` lines before the last blank line of the leading run of
/// `//` comments and blank lines (space = OR, comma = AND, `!` = NOT,
/// several lines AND-ed), so `// +build ignore` gives `ignore`.
pub fn go_build_constraint(text: &str) -> Option<String> {
    let text = text.trim_start_matches('\u{feff}');
    let mut go_build = None;
    // The end of the last blank line before the first line that is not a `//` comment.
    let mut end = 0;
    let mut ended = false;
    let mut in_star = false;
    let mut offset = 0;
    'lines: for raw in text.split_inclusive('\n') {
        offset += raw.len();
        let line = raw.trim();
        if line.is_empty() && !ended {
            end = offset;
            continue;
        }
        if !line.starts_with("//") {
            ended = true;
        }
        if !in_star
            && go_build.is_none()
            && let Some(rest) = line.strip_prefix("//go:build")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            go_build = Some(rest.trim().to_string());
        }
        let mut rest = line;
        while !rest.is_empty() {
            if in_star {
                let Some(close) = rest.find("*/") else { continue 'lines };
                in_star = false;
                rest = rest[close + 2..].trim();
                continue;
            }
            if rest.starts_with("//") {
                continue 'lines;
            }
            let Some(open) = rest.strip_prefix("/*") else { break 'lines };
            in_star = true;
            rest = open.trim();
        }
    }
    if go_build.is_some() {
        return go_build;
    }
    let lines: Vec<String> = text[..end].lines().filter_map(|l| plus_build(l.trim())).collect();
    match lines.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        many => Some(many.iter().map(|l| if l.contains("||") { format!("({l})") } else { l.clone() }).collect::<Vec<_>>().join(" && ")),
    }
}

/// A `// +build a,!b c` line as `a && !b || c` (go/build: an empty line, a
/// `!!x` or a malformed tag is `ignore`); `None` for any other line.
fn plus_build(line: &str) -> Option<String> {
    let rest = line.strip_prefix("//")?.trim().strip_prefix("+build")?;
    let words = rest.trim();
    if words.len() == rest.len() && !rest.is_empty() {
        // `+buildx`: not a build line.
        return None;
    }
    let valid = |tag: &str| !tag.is_empty() && tag.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.');
    let literal = |lit: &str| -> String {
        if lit.starts_with("!!") || lit == "!" {
            return "ignore".into();
        }
        let (neg, tag) = lit.strip_prefix('!').map_or((false, lit), |t| (true, t));
        let tag = if valid(tag) { tag } else { "ignore" };
        if neg { format!("!{tag}") } else { tag.to_string() }
    };
    let clauses: Vec<String> = words.split_whitespace().map(|clause| clause.split(',').map(literal).collect::<Vec<_>>().join(" && ")).collect();
    Some(if clauses.is_empty() { "ignore".into() } else { clauses.join(" || ") })
}

// ---------- shared ----------

/// Leading `X.Y` of a version text (`3.12.1` → (3, 12), `20` → (20, 0)).
pub fn major_minor(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.split(['.', '-', '+', ' ']);
    let a = parts.next()?.parse().ok()?;
    let b = parts.next().map_or(Some(0), |p| {
        let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() { Some(0) } else { digits.parse().ok() }
    })?;
    Some((a, b))
}

/// JSON bytes without `//` and `/* */` comments (a block comment becomes a
/// space; strings kept verbatim).
pub(crate) fn without_json_comments(b: &[u8]) -> Vec<u8> {
    json_pass(b, |b, i, out| {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = b[i..].iter().position(|c| *c == b'\n').map_or(b.len(), |n| i + n);
            return Some(end);
        }
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = b[i + 2..].windows(2).position(|w| w == b"*/").map_or(b.len(), |n| i + 2 + n + 2);
            // A comment separates tokens like whitespace does.
            out.push(b' ');
            return Some(end);
        }
        None
    })
}

/// Copies JSON bytes, strings verbatim; outside strings `skip(bytes, i, out)`
/// may consume from `i` up to the index it returns instead of copying.
fn json_pass(b: &[u8], skip: impl Fn(&[u8], usize, &mut Vec<u8>) -> Option<usize>) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
                continue;
            }
            in_str = c != b'"';
            i += 1;
        } else if let Some(end) = skip(b, i, &mut out) {
            i = end;
        } else {
            in_str = c == b'"';
            out.push(c);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csproj_target_frameworks_and_condition() {
        let p = msbuild_props(
            "<Project><PropertyGroup><TargetFrameworkVersion>v4.8</TargetFrameworkVersion>\
             <TargetFrameworks>net8.0;net10.0-windows</TargetFrameworks>\
             <LangVersion Condition=\"'$(X)'=='1'\">12</LangVersion><LangVersion>latest</LangVersion>\
             </PropertyGroup></Project>",
        );
        assert_eq!(p["TargetFrameworks"], "net8.0;net10.0-windows");
        assert_eq!(p["LangVersion"], "latest");
        assert!(!p.contains_key("TargetFramework"));
        let (name, tfm) = lowest_tfm(&p).unwrap();
        assert_eq!(name, "net8.0");
        assert_eq!(tfm, Tfm::Core(8, 0));
    }

    #[test]
    fn directory_build_props_inheritance() {
        let outer = msbuild_props(
            "<Project><PropertyGroup><TargetFramework>net9.0</TargetFramework><LangVersion>13</LangVersion><AnalysisLevel>latest</AnalysisLevel></PropertyGroup></Project>",
        );
        let inner = msbuild_props(
            "<Project><Import Project=\"$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))\" /><PropertyGroup><LangVersion>preview</LangVersion></PropertyGroup></Project>",
        );
        let project =
            msbuild_props("<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFrameworks>net10.0;net48</TargetFrameworks></PropertyGroup></Project>");
        assert!(imports_parent_props("<Import Project=\"$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '..'))\" />"));
        let merged = merge_props(&[outer.clone(), inner.clone(), project.clone()]);
        assert_eq!(merged["LangVersion"], "preview");
        assert_eq!(merged["AnalysisLevel"], "latest");
        // The props' `TargetFramework` stays set, so MSBuild builds net9.0 only
        // (`dotnet msbuild -getProperty:IsCrossTargetingBuild` is empty).
        assert_eq!(merged["TargetFramework"], "net9.0");
        assert!(!merged.contains_key("TargetFrameworks"));
        let cleared = msbuild_props("<Project><PropertyGroup><TargetFramework></TargetFramework></PropertyGroup></Project>");
        let merged = merge_props(&[outer, inner, cleared, project]);
        assert_eq!(merged["TargetFrameworks"], "net10.0;net48");
        assert_eq!(lowest_tfm(&merged).unwrap().1, Tfm::Framework(4, 8));
        assert!(!tfm_at_least(Tfm::Framework(4, 8), 6, 0));
        assert!(tfm_at_least(Tfm::Core(10, 0), 8, 0));
    }

    #[test]
    fn project_reference_paths() {
        assert_eq!(project_references("<!-- <ProjectReference Include=\"gone.csproj\" /> -->"), Vec::<String>::new());
        let r = project_references(
            "<ItemGroup><ProjectReference Include=\"..\\A\\A.csproj\" /><ProjectReference Include='../B/B.csproj'></ProjectReference></ItemGroup>",
        );
        assert_eq!(r, vec!["..\\A\\A.csproj", "../B/B.csproj"]);
    }

    #[test]
    fn tfm_forms() {
        assert_eq!(parse_tfm("net10.0-windows"), Some(Tfm::Core(10, 0)));
        assert_eq!(parse_tfm("netcoreapp3.1"), Some(Tfm::Core(3, 1)));
        assert_eq!(parse_tfm("netstandard2.0"), Some(Tfm::Standard(2, 0)));
        assert_eq!(parse_tfm("net472"), Some(Tfm::Framework(4, 7)));
        assert_eq!(parse_tfm("$(Tfm)"), None);
    }

    #[test]
    fn global_json_with_comment() {
        let g = global_json("{\n // pinned\n \"sdk\": { \"version\": \"10.0.404\", /* exact */ \"rollForward\": \"disable\" }\n}");
        assert_eq!(g["sdk.version"], "10.0.404");
        assert_eq!(g["sdk.rollForward"], "disable");
        // The .NET host ignores a global.json with a trailing comma, so it pins nothing.
        assert_eq!(global_json("{ \"sdk\": { \"version\": \"10.0.404\", \"rollForward\": \"disable\", } }"), BTreeMap::new());
    }

    #[test]
    fn cargo_workspace_inheritance() {
        let root = "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/old\"]\n[workspace.package]\nedition = \"2021\"\nrust-version = \"1.80\"\n";
        let member = "[package]\nname = \"a\"\nedition.workspace = true\nrust-version = { workspace = true }\n";
        let p = cargo_pins(member, Some(root)).unwrap();
        assert_eq!(p.name.as_deref(), Some("a"));
        assert_eq!(p.edition.as_deref(), Some("2021"));
        assert_eq!(p.rust_version.as_deref(), Some("1.80"));
        let w = cargo_pins(root, None).unwrap();
        assert!(w.is_workspace && !w.has_package);
        assert_eq!(w.edition.as_deref(), Some("2021"));
        assert!(is_member(&w, "crates/a"));
        assert!(!is_member(&w, "crates/old"));
        assert!(!is_member(&w, "tools/x"));
        let single = cargo_pins("[package]\nname = \"b\"\nedition = \"2024\"\n", None).unwrap();
        assert_eq!(single.edition.as_deref(), Some("2024"));
        assert_eq!(single.rust_version, None);
        assert!(cargo_pins("not toml [", None).is_err());
    }

    #[test]
    fn requires_python_forms() {
        assert_eq!(requires_python_min(">=3.12,<4"), Some((3, 12)));
        assert_eq!(requires_python_min(">= 3.9, != 3.9.1"), Some((3, 9)));
        assert_eq!(requires_python_min("~=3.11"), Some((3, 11)));
        assert_eq!(requires_python_min("==3.10.*"), Some((3, 10)));
        assert_eq!(requires_python_min("<3.13"), None);
        assert_eq!(requires_python_min(">=3"), Some((3, 0)));
        let max = ["<3.13", "<=3.12", "<3.12.4", "<3.13.0", "!=3.9, <3.13, <3.14", "<4", "<=3", "*", ">=3.8"].map(requires_python_max);
        assert_eq!(max, [Some((3, 12)), Some((3, 12)), Some((3, 12)), Some((3, 12)), Some((3, 12)), None, None, None, None]);
        let setup = |line: &str| setup_py_python_requires(&format!("setup(\n    name='p',\n{line}\n)\n"));
        assert_eq!(setup("    python_requires='>=3.8',").as_deref(), Some(">=3.8"));
        assert_eq!(setup("    python_requires = \">=3.8, <4\"").as_deref(), Some(">=3.8, <4"));
        assert_eq!(setup("    # python_requires='>=3.8',"), None);
        assert_eq!(setup("    python_requires=REQUIRES,"), None);
        assert_eq!(setup("    python_requires=\">=\" + OLDEST,"), None);
        assert_eq!(python_version_file("# x\ncpython@3.13.1\n"), Some((3, 13)));
        assert_eq!(python_version_file("3.12\n"), Some((3, 12)));
    }

    #[test]
    fn engines_ranges() {
        assert_eq!(node_min(">=22 <27"), Some((22, 0, 0)));
        assert_eq!(node_min("^20.11.0"), Some((20, 11, 0)));
        assert_eq!(node_min("18.x || >=20"), Some((18, 0, 0)));
        assert_eq!(node_min("14 - 18"), Some((14, 0, 0)));
        assert_eq!(node_min(">= 16.14"), Some((16, 14, 0)));
        assert_eq!(node_min("<20"), Some((0, 0, 0)));
        assert_eq!(node_min("*"), Some((0, 0, 0)));
        assert_eq!(node_min("lts"), None);
    }

    /// Item 8: `>20` admits 21.0.0 first, and `<  20` (two spaces) is an upper bound, not a floor of 20.
    #[test]
    fn engines_ranges_follow_the_semver_grammar() {
        let cases = [
            (">20", Some((21, 0, 0))),
            (">20.1", Some((20, 2, 0))),
            (">20.1.2", Some((20, 1, 3))),
            ("> 20", Some((21, 0, 0))),
            (">20.x", Some((21, 0, 0))),
            ("<  20", Some((0, 0, 0))),
            (">=18 <  23", Some((18, 0, 0))),
            ("<= 20", Some((0, 0, 0))),
            (">=  18.17", Some((18, 17, 0))),
            ("^ 20.11", Some((20, 11, 0))),
            ("~20.11.1", Some((20, 11, 1))),
            ("~>18.2", Some((18, 2, 0))),
            ("= 22", Some((22, 0, 0))),
            ("v22.1.0", Some((22, 1, 0))),
            (">=v18", Some((18, 0, 0))),
            ("20.x.x", Some((20, 0, 0))),
            ("20.*", Some((20, 0, 0))),
            ("x", Some((0, 0, 0))),
            ("18.20.0 - 22", Some((18, 20, 0))),
            ("14.x - 18.x", Some((14, 0, 0))),
            (">=22.0.0-rc.1", Some((22, 0, 0))),
            (">22.0.0-rc.1", Some((22, 0, 0))),
            ("^20.0.0+build.5", Some((20, 0, 0))),
            ("^18 || ^20 || >=22", Some((18, 0, 0))),
            (">=20 || >18", Some((19, 0, 0))),
            (" >=20   <27 ", Some((20, 0, 0))),
            ("", None),
            (">", None),
            (">*", None),
            ("node >= 20", None),
            (">=20 <latest", None),
            ("1.2.3.4", None),
            ("20..1", None),
            ("20 - ", None),
            ("-1", None),
            ("^20-", None),
        ];
        for (range, want) in cases {
            assert_eq!(node_min(range), want, "{range:?}");
        }
    }

    #[test]
    fn go_versions_and_order() {
        let v = |s: &str| go_version(s).unwrap();
        assert_eq!(v("1.26.0"), GoVersion { major: 1, minor: 26, stage: 3, n: 0 });
        assert_eq!(v("go1.27.4").minor_text(), "1.27");
        assert_eq!(v("1.22"), GoVersion::lang(1, 22));
        assert!(v("1.21") < v("1.21beta1") && v("1.21beta1") < v("1.21rc1") && v("1.21rc1") < v("1.21.0") && v("1.21.0") < v("1.21.1"));
        assert!(v("1.26rc1") < v("go1.27.4") && v("1.27.5") > v("go1.27.4") && v("1.9") < v("1.16"));
        assert_eq!(v("1.26rc1").minor_text(), "1.26");
        for junk in ["", "1", "1.x", "1.26.0.1", "1.021", "1.26rc", "1.26-rc1", "1.26.0rc1", "v1.26", "abc", "devel go1.28-abc"] {
            assert_eq!(go_version(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn go_mod_directives() {
        let m = go_mod("\u{feff}module example.com/a\r\n\r\ngo 1.26.0 // pinned\r\ntoolchain go1.27.1\r\n\r\nrequire (\r\n\tgo.uber.org/zap v1.27.0\r\n)\r\n");
        assert_eq!(m.go.as_deref(), Some("1.26.0"));
        assert_eq!(m.toolchain.as_deref(), Some("go1.27.1"));
        assert_eq!(go_mod("module x\n\nrequire golang.org/x/sys v0.1.0\n"), GoMod::default(), "missing go line");
        assert_eq!(go_mod("module x\ngo 1.26rc1\n").go.as_deref(), Some("1.26rc1"));
        assert_eq!(go_mod("module x\ngo 1.2x\n").go.and_then(|g| go_version(&g)), None, "junk stays unparsed");
        assert_eq!(go_mod("module x\n// go 1.30\ngo 1.21\n").go.as_deref(), Some("1.21"));
    }

    #[test]
    fn go_mod_local_replaces() {
        let text = "module x\nreplace example.com/a => ../a // local\nreplace (\n\texample.com/b v1.0.0 => ./third_party/b\n\texample.com/c => example.com/c2 v1.2.0\n)\nreplacement x\n";
        assert_eq!(go_mod_replaces(text), vec!["../a", "./third_party/b"]);
    }

    #[test]
    fn go_work_use_folders() {
        let text = "go 1.22\n\nuse ./app // main\nuse (\n\t./lib\n\t\"./with space\"\n)\nuser x\n";
        assert_eq!(go_work_uses(text), vec!["./app", "./lib", "./with space"]);
        assert_eq!(go_mod(&raise_go_mod("go 1.22\ntoolchain go1.23.0\nuse .\n", "1.27.4")).go.as_deref(), Some("1.27.4"), "go.work raises like go.mod");
    }

    #[test]
    fn go_mod_raise() {
        let r = raise_go_mod("module x\r\n\r\ngo 1.21\r\n\r\ntoolchain go1.22.3\r\n\r\nrequire go.uber.org/zap v1.27.0\r\n", "1.27.4");
        assert_eq!(r, "module x\r\n\r\ngo 1.27.4\r\n\r\n\r\nrequire go.uber.org/zap v1.27.0\r\n");
        let r = raise_go_mod("module x\nrequire (\n\tgolang.org/x/sys v0.1.0\n)\n", "1.24");
        assert_eq!(r, "module x\n\ngo 1.24\nrequire (\n\tgolang.org/x/sys v0.1.0\n)\n");
        assert_eq!(raise_go_mod("module x", "1.24"), "module x\n\ngo 1.24\n");
        assert_eq!(go_mod(&raise_go_mod("module x\ngo 1.16\n", "1.22")).go.as_deref(), Some("1.22"));
    }

    #[test]
    fn go_build_lines() {
        assert_eq!(go_build_constraint("// Copyright\n\n//go:build linux && amd64\n\npackage board\n").as_deref(), Some("linux && amd64"));
        assert_eq!(go_build_constraint("//go:build ignore\npackage main\n").as_deref(), Some("ignore"));
        assert_eq!(go_build_constraint("package a\n//go:build linux\n"), None, "after the package clause it is a comment");
        assert_eq!(go_build_constraint("//go:buildx linux\npackage a\n"), None);
        assert_eq!(go_build_constraint("/*\n//go:build linux\n*/\npackage a\n"), None, "inside a block comment it is text");
    }

    #[test]
    fn legacy_plus_build_lines() {
        let c = |text: &str| go_build_constraint(text);
        assert_eq!(c("// +build ignore\n\npackage main\n").as_deref(), Some("ignore"));
        assert_eq!(c("\u{feff}// Copyright\n\n// +build linux,amd64 darwin,!cgo\n\npackage a\n").as_deref(), Some("linux && amd64 || darwin && !cgo"));
        assert_eq!(c("// +build linux darwin\n// +build amd64\n\npackage a\n").as_deref(), Some("(linux || darwin) && amd64"), "lines AND together");
        assert_eq!(c("//+build windows\r\n\r\npackage a\r\n").as_deref(), Some("windows"), "the space is optional");
        assert_eq!(c("// +build\n\npackage a\n").as_deref(), Some("ignore"), "an empty line excludes the file");
        assert_eq!(c("// +build !!linux,a-b\n\npackage a\n").as_deref(), Some("ignore && ignore"), "malformed tags never hold");
        assert_eq!(c("// +build ignore\npackage main\n"), None, "without a blank line before the package clause it is a doc comment");
        assert_eq!(c("/* c */\n\n// +build ignore\n\npackage main\n"), None, "only a run of // comments and blank lines counts");
        assert_eq!(c("package main\n\n// +build ignore\n"), None);
        assert_eq!(c("// +buildx ignore\n\npackage main\n"), None);
        assert_eq!(c("//go:build linux\n// +build ignore\n\npackage a\n").as_deref(), Some("linux"), "//go:build wins");
    }

    /// A comma, then a comment, then the closing brace: the comma is still trailing.
    #[test]
    fn trailing_comma_before_a_comment() {
        // global.json is read as the .NET host reads it: comments yes, a trailing comma never.
        let g = global_json("{\n  \"sdk\": {\n    \"version\": \"10.0.100\" // pinned\n  }\n}");
        assert_eq!(g.get("sdk.version").map(String::as_str), Some("10.0.100"));
        assert_eq!(global_json("{\n  \"sdk\": {\n    \"version\": \"10.0.100\", // pinned\n  }\n}"), BTreeMap::new());
    }

    /// `MSBuild`: a comment is no definition, and the last unconditioned
    /// definition wins; a conditioned one (or one in a conditioned group)
    /// only fills a gap.
    #[test]
    fn msbuild_comments_and_last_definition() {
        let p = msbuild_props(
            "<Project><PropertyGroup>\n<!-- <TargetFramework>net48</TargetFramework> -->\n<TargetFramework>net10.0</TargetFramework>\n\
             <LangVersion>12</LangVersion>\n<LangVersion>14</LangVersion>\n</PropertyGroup>\n\
             <PropertyGroup Condition=\"'$(Configuration)' == 'Release'\"><LangVersion>preview</LangVersion><AnalysisLevel>9</AnalysisLevel></PropertyGroup>\n\
             <Choose><When Condition=\"'$(X)' == '1'\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></When></Choose>\n\
             <!-- <EnableNETAnalyzers>false</EnableNETAnalyzers> --></Project>",
        );
        assert_eq!(p.get("TargetFramework").map(String::as_str), Some("net10.0"), "{p:?}");
        assert_eq!(p.get("LangVersion").map(String::as_str), Some("14"), "{p:?}");
        assert_eq!(p.get("AnalysisLevel").map(String::as_str), Some("9"), "a conditioned value fills a gap: {p:?}");
        assert!(!p.contains_key("EnableNETAnalyzers"), "{p:?}");
        let only_comment = msbuild_props("<Project><PropertyGroup><!--<TargetFramework>net48</TargetFramework>--></PropertyGroup></Project>");
        assert_eq!(only_comment, BTreeMap::new());
    }

    /// `MSBuild` builds one framework when `TargetFramework` is set, whatever
    /// `TargetFrameworks` says (checked with `dotnet msbuild -getProperty`);
    /// an empty value is no value.
    #[test]
    fn singular_target_framework_wins_when_set() {
        let props = msbuild_props("<Project><PropertyGroup><TargetFrameworks>net48;net10.0</TargetFrameworks></PropertyGroup></Project>");
        let project = msbuild_props("<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>");
        let merged = merge_props(&[props.clone(), project]);
        assert_eq!(merged.get("TargetFramework").map(String::as_str), Some("net10.0"), "{merged:?}");
        assert_eq!(lowest_tfm(&merged).map(|(n, _)| n), Some("net10.0".to_string()), "{merged:?}");
        // An empty singular leaves the plural in charge; an empty plural is unset.
        let cleared = msbuild_props("<Project><PropertyGroup><TargetFramework></TargetFramework></PropertyGroup></Project>");
        let merged = merge_props(&[project_tf("net10.0"), props, cleared]);
        assert_eq!(lowest_tfm(&merged).map(|(n, _)| n), Some("net48".to_string()), "{merged:?}");
        let self_closed = msbuild_props("<Project><PropertyGroup><TargetFramework /></PropertyGroup></Project>");
        let merged = merge_props(&[
            project_tf("net10.0"),
            msbuild_props("<Project><PropertyGroup><TargetFrameworks>net48;net10.0</TargetFrameworks></PropertyGroup></Project>"),
            self_closed,
        ]);
        assert_eq!(lowest_tfm(&merged).map(|(n, _)| n), Some("net48".to_string()), "`<TargetFramework />` unsets it: {merged:?}");
        let empty_plural = msbuild_props("<Project><PropertyGroup><TargetFrameworks></TargetFrameworks></PropertyGroup></Project>");
        let merged = merge_props(&[project_tf("net9.0"), empty_plural]);
        assert_eq!(lowest_tfm(&merged).map(|(n, _)| n), Some("net9.0".to_string()), "{merged:?}");
    }

    fn project_tf(tf: &str) -> BTreeMap<String, String> {
        msbuild_props(&format!("<Project><PropertyGroup><TargetFramework>{tf}</TargetFramework></PropertyGroup></Project>"))
    }

    /// global.json `rollForward`, as the .NET host applies it; without one a
    /// pinned version rolls forward to the latest patch of its feature band.
    #[test]
    fn global_json_roll_forward() {
        let installed: Vec<String> = ["8.0.416", "10.0.404", "11.0.100"].iter().map(|s| (*s).to_string()).collect();
        let ok = |v: &str, r: Option<&str>| sdk_pin_satisfied(v, r, &installed);
        assert!(ok("10.0.400", None), "latestPatch by default");
        assert!(ok("10.0.401", Some("latestPatch")));
        assert!(!ok("10.0.405", None), "no newer patch in the 4xx band");
        assert!(!ok("10.0.100", None), "another feature band");
        assert!(!ok("10.0.100", Some("patch")));
        assert!(ok("10.0.100", Some("feature")) && ok("10.0.100", Some("latestFeature")));
        assert!(!ok("10.0.500", Some("latestFeature")));
        assert!(ok("10.0.404", Some("disable")) && !ok("10.0.403", Some("disable")));
        assert!(ok("9.0.100", Some("latestMajor")) && ok("9.0.100", Some("major")));
        assert!(!ok("9.0.100", Some("minor")) && ok("8.0.100", Some("latestMinor")));
        assert!(!ok("12.0.100", Some("latestMajor")));
        assert!(!ok("10.0.400", Some("sideways")), "an unknown policy resolves nothing");
    }
}

// ---------- C / C++ ----------

/// ISO publication year, accepting compiler spellings and `CMake`'s numbers.
/// A year makes C++98 older than C++11, and C99 older than C11.
pub fn c_standard(spec: &str, cpp: bool) -> Option<u16> {
    let spec = spec.trim().to_ascii_lowercase();
    let number = if cpp {
        spec.strip_prefix("gnu++").or_else(|| spec.strip_prefix("c++")).or_else(|| spec.strip_prefix("cxx_std_")).unwrap_or(&spec)
    } else {
        spec.strip_prefix("c_std_").or_else(|| spec.strip_prefix("gnu")).or_else(|| spec.strip_prefix('c')).unwrap_or(&spec)
    };
    match (cpp, number) {
        (true, "98") => Some(1998),
        (true, "03") => Some(2003),
        (true, "11" | "0x") | (false, "11" | "1x") => Some(2011),
        (true, "14" | "1y") => Some(2014),
        (true, "17" | "1z") | (false, "17" | "18") => Some(2017),
        (true, "20" | "2a") => Some(2020),
        (true, "23" | "2b") | (false, "23" | "2x") => Some(2023),
        (false, "89" | "90") => Some(1990),
        (false, "99" | "9x") => Some(1999),
        _ => None,
    }
}

/// Literal `CMake` settings only: last `set(CMAKE_*_STANDARD N)`, otherwise the
/// lowest `target_compile_features(... cxx_std_N)`. No configure or evaluation.
pub fn cmake_standard(text: &str, cpp: bool) -> Option<(String, String)> {
    let clean = build_without_comments(text);
    let name = if cpp { "CMAKE_CXX_STANDARD" } else { "CMAKE_C_STANDARD" };
    let set = regex::Regex::new(&format!(r#"(?is)\bset\s*\(\s*{name}\s+["']?([0-9]+)["']?\s*(?:\)|CACHE\b)"#)).ok()?;
    if let Some(value) = set.captures_iter(&clean).last().map(|c| c[1].to_string()).filter(|v| c_standard(v, cpp).is_some()) {
        return Some((name.into(), value));
    }
    let commands = regex::Regex::new(r"(?is)\btarget_compile_features\s*\(([^)]*)\)").ok()?;
    let prefix = if cpp { "cxx_std_" } else { "c_std_" };
    let features = regex::Regex::new(&format!(r"\b{prefix}([0-9]+)\b")).ok()?;
    commands
        .captures_iter(&clean)
        .flat_map(|c| features.captures_iter(&c[1]).map(|f| f[1].to_string()).collect::<Vec<_>>())
        .filter_map(|v| c_standard(&v, cpp).map(|year| (year, v)))
        .min_by_key(|(year, _)| *year)
        .map(|(_, v)| (format!("target_compile_features {prefix}"), format!("{prefix}{v}")))
}

/// Meson's literal `cpp_std` (or `c_std` for C), in `default_options` or a setting.
pub fn meson_standard(text: &str, cpp: bool) -> Option<(String, String)> {
    let clean = build_without_comments(text);
    let key = if cpp { "cpp_std" } else { "c_std" };
    let re = regex::Regex::new(&format!(r#"\b{key}['"]?\s*[:=]\s*['"]?([a-z0-9+]+)"#)).ok()?;
    re.captures_iter(&clean).find_map(|c| c_standard(&c[1], cpp).map(|_| (key.into(), c[1].to_string())))
}

/// Line comments outside quoted values, and `CMake` bracket comments.
fn build_without_comments(text: &str) -> String {
    let bracket = regex::Regex::new(r"(?s)#\[(=*)\[.*?\](=*)\]").expect("constant regex");
    let text = bracket.replace_all(text, "");
    text.lines().fold(String::new(), |mut result, line| {
        let mut quote = None;
        let end = line
            .char_indices()
            .find_map(|(i, ch)| {
                if matches!(ch, '\'' | '"') {
                    if quote == Some(ch) {
                        quote = None;
                    } else if quote.is_none() {
                        quote = Some(ch);
                    }
                }
                (ch == '#' && quote.is_none()).then_some(i)
            })
            .unwrap_or(line.len());
        result.push_str(&line[..end]);
        result.push('\n');
        result
    })
}

#[cfg(test)]
mod cpp_tests {
    use super::*;

    #[test]
    fn compiler_standards_use_iso_order_and_aliases() {
        for (spec, cpp, year) in [
            ("c++98", true, 1998),
            ("gnu++03", true, 2003),
            ("gnu++2a", true, 2020),
            ("c++2b", true, 2023),
            ("c99", false, 1999),
            ("gnu11", false, 2011),
            ("c2x", false, 2023),
        ] {
            assert_eq!(c_standard(spec, cpp), Some(year));
        }
        assert!(c_standard("c++26", true).is_none());
        assert!(c_standard("c++20", false).is_none());
        assert!(c_standard("c17", true).is_none());
    }

    #[test]
    fn cmake_literals_and_features_ignore_comments_and_unresolved_values() {
        assert_eq!(
            cmake_standard("# set(CMAKE_CXX_STANDARD 23)\nset(CMAKE_CXX_STANDARD 17)\nset(CMAKE_CXX_STANDARD \"20\" CACHE STRING \"\")", true),
            Some(("CMAKE_CXX_STANDARD".into(), "20".into()))
        );
        assert_eq!(
            cmake_standard("target_compile_features(\n app PUBLIC cxx_std_20)\ntarget_compile_features(lib PRIVATE cxx_std_17)", true),
            Some(("target_compile_features cxx_std_".into(), "cxx_std_17".into()))
        );
        assert_eq!(cmake_standard("set(CMAKE_C_STANDARD 99)\nset(CMAKE_CXX_STANDARD 17)", false), Some(("CMAKE_C_STANDARD".into(), "99".into())));
        assert!(cmake_standard("#[[set(CMAKE_CXX_STANDARD 23)]]\nset(CMAKE_CXX_STANDARD $VERSION)", true).is_none());
    }

    #[test]
    fn meson_default_options_and_dicts_keep_the_language_separate() {
        assert_eq!(meson_standard("project('x', 'cpp', default_options: ['cpp_std=c++17', 'c_std=c11'])", true), Some(("cpp_std".into(), "c++17".into())));
        assert_eq!(meson_standard("default_options: {'cpp_std': 'c++20'}", true), Some(("cpp_std".into(), "c++20".into())));
        assert_eq!(meson_standard("# cpp_std=c++23\ncpp_std: 'gnu++20'", true), Some(("cpp_std".into(), "gnu++20".into())));
        assert!(meson_standard("cpp_std: version", true).is_none());
    }
}
