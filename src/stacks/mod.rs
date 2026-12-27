//! One module per stack. Each turns its changed files into a `StackReport`
//! with findings; the caller filters them to changed lines.

pub mod astgrep;
pub mod cargo;
pub mod cpp;
pub mod csharp;
pub mod go;
pub mod js;
pub mod powershell;
pub mod python;
pub mod rust;

use crate::change::{Change, LineBreaks};
use crate::copy::TempRoot;
use crate::proc::{self, Cmd};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const ALL: [&str; 9] = ["csharp", "rust", "python", "js", "css", "powershell", "go", "cpp", "cargo"];

/// The extensions a stack takes; `cargo` takes files by name ([`cargo::takes`]).
pub fn extensions(stack: &str) -> &'static [&'static str] {
    match stack {
        "csharp" => &["cs"],
        "rust" => &["rs"],
        "python" => &["py", "pyi", "pyw"],
        "js" => &["js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx", "vue", "svelte", "astro"],
        // Components are in both: their <script> blocks are js, their <style> blocks css.
        "css" => &["css", "scss", "less", "vue", "svelte", "astro"],
        "powershell" => &["ps1", "psm1"],
        "go" => &["go"],
        "cpp" => &["c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx"],
        _ => &[],
    }
}

/// Whether `stack` scans `path` (with `/`).
pub fn takes(stack: &str, path: &str) -> bool {
    if stack == "cargo" { cargo::takes(path) } else { extensions(stack).contains(&crate::change::extension(path).as_str()) }
}

/// The stacks that take `path`, in [`ALL`] order: none, one, or js and css
/// for a component file (`.vue`, `.svelte`, `.astro`).
pub fn stacks_of(path: &str) -> Vec<&'static str> {
    ALL.into_iter().filter(|s| takes(s, path)).collect()
}

/// Whether a `--stacks` or `--allow-skipped` list names `stack`. `rust` names
/// `cargo` as well: a list written before that stack existed keeps covering
/// the whole Rust side of a change.
pub fn named<S: AsRef<str>>(list: &[S], stack: &str) -> bool {
    list.iter().any(|s| s.as_ref() == stack || (stack == "cargo" && s.as_ref() == "rust"))
}

/// What the tool behind a finding counts as a line break besides `\n` (each
/// counts `\r\n` once), read from each tool's source:
///
/// - `\n` only, as git: rustc (clippy), go/token (`go vet`), tree-sitter
///   rows (ast-grep, every catalogue finding), `PostCSS` (stylelint:
///   `Input.fromOffset` splits on `\n`).
/// - also a lone `\r`: ruff (`LineIndex::from_source_text`) and the
///   PowerShell tokenizer (`PSScriptAnalyzer`).
/// - also `\r` and form feed: `CSSTree` (`@eslint/css`, rules `css/...`).
///   In scss, less and `<style>` blocks `css/prefer-logical-properties` is
///   a stylelint rule (`PostCSS` lines); the driver (`js/modern-tara.mjs`
///   `cssTreeLine`) hands its lines over in `CSSTree`'s numbering, as this
///   mapping has the rule id but not the file.
/// - also `\r`, U+2028 and U+2029: acorn/espree and TypeScript (`ESLint`).
/// - also `\r`, U+0085, U+2028 and U+2029: Roslyn (`dotnet format`).
pub fn line_breaks(stack: &str, source: &str, rule: &str) -> LineBreaks {
    if source != "tool" {
        return LineBreaks::Lf;
    }
    match stack {
        "python" | "powershell" => LineBreaks::Cr,
        "js" => LineBreaks::CrLsPs,
        "css" if rule.starts_with("css/") => LineBreaks::CrFf,
        "csharp" => LineBreaks::CrNelLsPs,
        _ => LineBreaks::Lf,
    }
}

/// Executables, resolved once; `None` = not installed.
#[derive(Default, Clone)]
pub struct Tools {
    pub cargo: Option<PathBuf>,
    pub rustc: Option<PathBuf>,
    pub dotnet: Option<PathBuf>,
    pub ruff: Option<PathBuf>,
    pub node: Option<PathBuf>,
    pub pwsh: Option<PathBuf>,
    pub ast_grep: Option<PathBuf>,
    pub go: Option<PathBuf>,
    pub clang_tidy: Option<PathBuf>,
}

impl Tools {
    pub fn find() -> Tools {
        let (cargo_bin, local_bin) = user_bins(std::env::home_dir().as_deref(), std::env::var_os("CARGO_HOME"));
        // Where the install scripts and cargo put a tool: only the absolute folders of the two.
        let installed = |name: &str, dirs: &[Option<&Path>]| -> Vec<PathBuf> { dirs.iter().flatten().map(|d| exe_in(d, name)).collect() };
        let (cargo_bin, local_bin) = (cargo_bin.as_deref(), local_bin.as_deref());
        Tools {
            cargo: proc::which("cargo", &installed("cargo", &[cargo_bin])),
            rustc: proc::which("rustc", &installed("rustc", &[cargo_bin])),
            dotnet: proc::which("dotnet", &fallbacks("dotnet")),
            ruff: proc::which("ruff", &installed("ruff", &[local_bin])),
            node: proc::which("node", &fallbacks("node")),
            pwsh: proc::which("pwsh", &fallbacks("pwsh")),
            ast_grep: proc::which("ast-grep", &installed("ast-grep", &[local_bin, cargo_bin])),
            go: proc::which("go", &fallbacks("go")),
            clang_tidy: installed_clang_tidy(local_bin).or_else(|| proc::which("clang-tidy", &[])),
        }
    }
}

/// The installed LLVM tree retains resource headers and runtime libraries.
fn installed_clang_tidy(bin: Option<&Path>) -> Option<PathBuf> {
    let tools = crate::toolset::load(&crate::home()).ok()?;
    let pin = tools.tools.get("clang-tidy")?;
    let exe = exe_in(&bin?.join(format!("llvm-{pin}")).join("bin"), "clang-tidy");
    exe.is_file().then_some(exe)
}

/// `(cargo's bin folder, ~/.local/bin)` for this user's home and `CARGO_HOME`
/// (set and not empty, it replaces `~/.cargo`; an empty one counts as unset,
/// as cargo's own `home` crate takes it). A folder that is not absolute,
/// from an empty or relative HOME or a relative `CARGO_HOME`, is `None`: a
/// tool must never be looked up, let alone run, from the scanned folder.
fn user_bins(home: Option<&Path>, cargo_home: Option<OsString>) -> (Option<PathBuf>, Option<PathBuf>) {
    let absolute = |p: PathBuf| p.is_absolute().then_some(p);
    let cargo_home = match cargo_home.filter(|dir| !dir.is_empty()) {
        Some(dir) => absolute(PathBuf::from(dir)),
        None => home.and_then(|h| absolute(h.join(".cargo"))),
    };
    (cargo_home.map(|c| c.join("bin")), home.and_then(|h| absolute(h.join(".local").join("bin"))))
}

/// `dir/name` with the platform's executable suffix.
pub fn exe_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Usual install locations of `name`, tried when it is not on PATH.
pub fn fallbacks(name: &str) -> Vec<PathBuf> {
    fallbacks_in(name, std::env::home_dir().as_deref(), std::env::var_os("ProgramFiles"))
}

/// [`fallbacks`] for a given home and `ProgramFiles`; every path is absolute
/// (an empty or relative HOME leaves out the paths under it).
fn fallbacks_in(name: &str, home: Option<&Path>, program_files: Option<OsString>) -> Vec<PathBuf> {
    if cfg!(windows) {
        let pf = program_files.map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        match name {
            "git" => vec![pf.join("Git").join("cmd").join("git.exe")],
            "dotnet" => vec![pf.join("dotnet").join("dotnet.exe")],
            "node" => vec![pf.join("nodejs").join("node.exe")],
            "pwsh" => vec![pf.join("PowerShell").join("7").join("pwsh.exe")],
            "go" => vec![pf.join("Go").join("bin").join("go.exe")],
            _ => Vec::new(),
        }
    } else {
        let own_dotnet = home.map(|h| h.join(".dotnet").join("dotnet")).filter(|p| p.is_absolute());
        match name {
            "dotnet" => own_dotnet.into_iter().chain([PathBuf::from("/usr/share/dotnet/dotnet"), PathBuf::from("/usr/lib/dotnet/dotnet")]).collect(),
            "pwsh" => vec![PathBuf::from("/opt/microsoft/powershell/7/pwsh"), PathBuf::from("/usr/bin/pwsh")],
            "go" => vec![PathBuf::from("/usr/local/go/bin/go"), PathBuf::from("/usr/lib/go/bin/go")],
            "git" | "node" => vec![PathBuf::from("/usr/bin").join(name)],
            _ => Vec::new(),
        }
    }
}

pub struct Ctx<'a> {
    pub change: &'a Change,
    pub temp: &'a TempRoot,
    /// The modern-tara folder: `js/`, `rules/`, `ps/`, `sgconfig.yml`.
    pub home: PathBuf,
    pub tools: Tools,
    /// `--timeout`, else each stack's default.
    pub timeout: Option<Duration>,
    /// `[js] classic-scripts` of the scanned source's `modern-tara.toml`.
    pub classic_scripts: &'a [crate::change::Glob],
    /// Whether TypeScript under a tsconfig is linted with type information
    /// (its project copied and loaded); `hook` turns it off, which leaves out
    /// the type-aware typescript-eslint rules.
    pub type_info: bool,
    /// Collect native fixes for --patch or the hook; disabled during rechecking.
    pub patch: bool,
    /// MCP's default uses only catalogue rules for Rust, Go and C#.
    pub catalog_only: bool,
}

impl Ctx<'_> {
    pub fn timeout_or(&self, default_secs: u64) -> Duration {
        self.timeout.unwrap_or(Duration::from_secs(default_secs))
    }
}

/// First line of `<exe> --version`, trimmed.
pub fn version_line(exe: &Path, args: &[&str]) -> Option<String> {
    // A neutral cwd: a rust-toolchain.toml or global.json in the caller's
    // folder must not change (or install) the tool being probed.
    let out = Cmd::new(exe).args(args).cwd(&std::env::temp_dir()).timeout(Duration::from_secs(30)).run().ok()?;
    out.ok().then(|| out.stdout_text().lines().next().unwrap_or("").trim().to_string()).filter(|s| !s.is_empty())
}

/// Repo-relative form of a path a tool printed for a file in `copy`.
pub fn rel_to(copy: &Path, printed: &str) -> Option<String> {
    let printed = printed.replace('\\', "/");
    if let Some(rest) = crate::change::strip_dir(&printed, &copy.to_string_lossy()) {
        return crate::change::normalize(&rest);
    }
    if Path::new(&printed).is_absolute() || printed.contains(':') {
        return None;
    }
    crate::change::normalize(printed.trim_start_matches("./"))
}

/// FNV-1a, for stable cache folder names.
pub fn fnv64(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The OS cache folder: `%LOCALAPPDATA%` on Windows, `~/Library/Caches` on
/// macOS, else `$XDG_CACHE_HOME` or `~/.cache`.
pub fn os_cache_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        std::env::home_dir().map(|h| h.join("Library").join("Caches"))
    } else {
        var("XDG_CACHE_HOME").or_else(|| std::env::home_dir().map(|h| h.join(".cache")))
    }
}

/// `MODERN_TARA_CACHE`, else `<OS cache folder>/modern-tara/cache`.
pub fn cache_base() -> PathBuf {
    std::env::var_os("MODERN_TARA_CACHE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| os_cache_dir().map(|d| d.join("modern-tara").join("cache")))
        .unwrap_or_else(|| std::env::temp_dir().join("modern-tara-cache"))
}

/// `<cache base>/<hash>` for this repo and key ([`cache_base`]).
pub fn cache_dir(repo: &Path, key: &str) -> PathBuf {
    cache_base().join(cache_key(&repo.to_string_lossy(), key))
}

/// The 16 hex digits that name a cache folder: the FNV-1a of the path (on
/// Windows, where paths ignore case and take either slash, lower-cased with
/// `\`) and the key.
pub fn cache_key(path: &str, key: &str) -> String {
    let path = if cfg!(windows) { path.to_lowercase().replace('/', "\\") } else { path.to_string() };
    format!("{:016x}", fnv64(&format!("{path}|{key}")))
}

/// The file in a cache folder that names the repository it belongs to (its
/// first line) and whose time is the folder's last use.
pub const CACHE_SOURCE: &str = "source.txt";

/// The lock a running scan holds on the cache folder it uses.
pub const CACHE_LOCK: &str = ".modern-tara.lock";

/// The stamp whose time is the last [`prune_cache`].
const PRUNE_STAMP: &str = ".pruned";

/// A cache folder unused this long is removed.
pub const CACHE_UNUSED: Duration = Duration::from_hours(30 * 24);

/// [`prune_cache`] runs at most this often.
const PRUNE_EVERY: Duration = Duration::from_hours(24);

/// [`prune_cache`] on [`cache_base`], at most once a [`PRUNE_EVERY`] (its
/// stamp's time says when it last ran). Errors are let be.
pub fn prune_cache_daily() {
    prune_cache_if_due(&cache_base(), SystemTime::now());
}

/// [`prune_cache`] on `base` unless its stamp was touched within
/// [`PRUNE_EVERY`] of `now` or `base` does not exist; the stamp is touched
/// first. `None` when it did not run.
fn prune_cache_if_due(base: &Path, now: SystemTime) -> Option<Vec<PathBuf>> {
    let stamp = base.join(PRUNE_STAMP);
    let recent = fs::metadata(&stamp).and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).unwrap_or_default() < PRUNE_EVERY);
    if recent || !fs::exists(base).unwrap_or(false) {
        return None;
    }
    // Its time set outright: rewriting an empty file leaves the time as it
    // was on Windows, which would prune on every run once a day had passed.
    let _ = fs::File::create(&stamp).and_then(|f| f.set_modified(now));
    Some(prune_cache(base, now))
}

/// Removes the cache folders under `base` (16 hex digits) whose repository
/// (the first line of their [`CACHE_SOURCE`]) is gone, or that were unused
/// for [`CACHE_UNUSED`] (the time of their [`CACHE_SOURCE`], else of the
/// folder). One whose lock a running scan holds (or that cannot be locked),
/// or whose repository cannot be looked at, is left alone. The lock is held
/// until the folder is gone, so a scan that starts on it meanwhile finds it
/// taken. Returns the folders removed.
pub fn prune_cache(base: &Path, now: SystemTime) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(base) else { return removed };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() != 16 || !name.bytes().all(|b| b.is_ascii_hexdigit()) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let source = dir.join(CACHE_SOURCE);
        let repo = fs::read_to_string(&source).ok().and_then(|t| t.lines().next().map(str::to_string)).filter(|l| !l.trim().is_empty());
        let gone = repo.is_some_and(|r| matches!(fs::exists(r.trim()), Ok(false)));
        let used = fs::metadata(&source).or_else(|_| entry.metadata()).and_then(|m| m.modified());
        let unused = used.is_ok_and(|t| now.duration_since(t).unwrap_or_default() >= CACHE_UNUSED);
        if !(gone || unused) {
            continue;
        }
        let Ok(held) = crate::copy::lock_file(&dir.join(CACHE_LOCK)) else { continue };
        let gone_now = fs::remove_dir_all(&dir).is_ok();
        drop(held);
        if gone_now {
            removed.push(dir);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse real YAML and exercise its filters against the stack registry,
    /// so a new scanner extension cannot silently bypass the commit hook.
    #[test]
    fn pre_commit_hooks_cover_supported_extensions_and_pins() {
        use crate::cli::{self, Command, Format};
        use serde_yaml_ng::Value;

        let hooks: Vec<Value> = serde_yaml_ng::from_str(include_str!("../../.pre-commit-hooks.yaml")).unwrap();
        assert_eq!(hooks.len(), 2);
        for (hook, id) in hooks.iter().zip(["modern-tara", "modern-tara-fast"]) {
            let fast = id.ends_with("-fast");
            assert_eq!(hook["id"].as_str(), Some(id));
            assert_eq!(hook["language"].as_str(), Some("system"));
            assert_eq!(hook["pass_filenames"].as_bool(), Some(false));
            assert_eq!(hook["always_run"].as_bool(), Some(false));
            assert_eq!(hook["require_serial"].as_bool(), Some(true));
            let entry: Vec<String> = hook["entry"].as_str().unwrap().split_whitespace().map(str::to_string).collect();
            assert_eq!(entry[0], "modern-tara");
            let Command::Scan(opts) = cli::parse(&entry[1..]).unwrap() else { panic!("not a scan") };
            assert!(opts.staged && opts.gate && opts.files.is_empty());
            assert_eq!(opts.format, Format::None);
            assert!(opts.json_out.is_none());
            if fast {
                assert_eq!(opts.stacks, Some(vec!["python".into(), "js".into(), "css".into(), "powershell".into()]));
                assert_eq!(opts.allow_skipped, ["rust", "csharp", "go", "cpp"]);
            } else {
                assert!(opts.stacks.is_none() && opts.allow_skipped.is_empty());
            }
            let filter = regex::Regex::new(hook["files"].as_str().unwrap()).unwrap();
            for stack in ALL {
                let expected = !fast || !["rust", "csharp", "go", "cpp"].contains(&stack);
                for ext in extensions(stack) {
                    for path in [format!("file.{ext}"), format!("src/sub/FILE.{}", ext.to_ascii_uppercase())] {
                        assert_eq!(filter.is_match(&path), expected, "{id}: {path} ({stack})");
                    }
                }
            }
            let shared = [
                "pyproject.toml",
                "ruff.toml",
                ".ruff.toml",
                "setup.cfg",
                ".python-version",
                "package.json",
                "package-lock.json",
                "tsconfig.json",
                "tsconfig.base.json",
                "jsconfig.json",
                ".browserslistrc",
                "browserslist",
                "modern-tara.toml",
            ];
            let build = [
                "Cargo.toml",
                "Cargo.lock",
                ".cargo/config.toml",
                ".cargo/config",
                "clippy.toml",
                ".clippy.toml",
                "rust-toolchain",
                "rust-toolchain.toml",
                "go.mod",
                "go.sum",
                "go.work",
                "go.work.sum",
                "compile_commands.json",
                "CMakeLists.txt",
                "meson.build",
                "App.csproj",
                "Directory.Build.props",
                "Directory.Build.targets",
                "Directory.Build.rsp",
                "Directory.Packages.props",
                "global.json",
                "nuget.config",
                ".editorconfig",
                "app.globalconfig",
            ];
            for (files, expected) in [(shared.as_slice(), true), (build.as_slice(), !fast)] {
                for file in files {
                    for path in [(*file).to_string(), format!("nested/{file}")] {
                        assert_eq!(filter.is_match(&path), expected, "{id}: {path}");
                    }
                }
            }
            for path in ["README.md", "docs/USAGE.md", "app.html", "style.sass", "module.psd1", "app.py.bak", "notpackage.json", "src/Cargo.toml.bak"] {
                assert!(!filter.is_match(path), "{id}: unrelated {path}");
            }
        }
    }

    #[test]
    fn rel_to_strips_copy_prefix() {
        let copy = Path::new(r"C:\Temp\modern-tara-1-0\rust");
        assert_eq!(rel_to(copy, r"C:\Temp\modern-tara-1-0\rust\src\main.rs").as_deref(), Some("src/main.rs"));
        assert_eq!(rel_to(copy, r"c:/temp/MODERN-TARA-1-0/rust/a/b.rs").as_deref(), Some("a/b.rs"));
        assert_eq!(rel_to(copy, "src\\lib.rs").as_deref(), Some("src/lib.rs"));
        assert_eq!(rel_to(copy, r"C:\Users\x\.cargo\registry\a.rs"), None);
        // A byte cut at the copy path's length would land inside `ş`.
        let short = Path::new("C:/T/abc");
        assert_eq!(rel_to(short, "C:/T/aaş.rs"), None);
        assert_eq!(rel_to(Path::new("C:/T/mt-ş"), "C:/t/MT-ş/src/aşşşşşşş.rs").as_deref(), Some("src/aşşşşşşş.rs"));
    }

    #[test]
    fn pyw_is_python_and_only_components_have_two_stacks() {
        assert_eq!(stacks_of("gui/app.PYW"), ["python"]);
        assert_eq!(stacks_of("a.pyi"), ["python"]);
        assert_eq!((stacks_of("x.css"), stacks_of("x.tsx")), (vec!["css"], vec!["js"]));
        assert!(stacks_of("x.html").is_empty() && stacks_of("Makefile").is_empty());
        assert_eq!(stacks_of("src/App.Vue"), ["js", "css"]);
        // Component files: <script> blocks are js, <style> blocks css; every other extension has one stack.
        for s in ALL {
            for e in extensions(s) {
                let want: &[&str] = if ["vue", "svelte", "astro"].contains(e) { &["js", "css"] } else { &[s] };
                assert_eq!(stacks_of(&format!("x.{e}")), want, "{e}");
            }
        }
    }

    /// Cargo's files are known by name, and a `rust` list covers them too.
    #[test]
    fn cargo_takes_files_by_name_and_comes_with_rust() {
        assert_eq!((stacks_of("a/Cargo.toml"), stacks_of(".cargo/config.toml")), (vec!["cargo"], vec!["cargo"]));
        assert!(stacks_of("pyproject.toml").is_empty() && extensions("cargo").is_empty());
        assert!(named(&["rust"], "cargo") && named(&["cargo"], "cargo") && named(&["rust"], "rust"));
        assert!(!named(&["cargo"], "rust") && !named(&["python"], "cargo") && !named::<&str>(&[], "cargo"));
    }

    #[test]
    fn each_tool_has_its_line_break_rule() {
        assert_eq!(line_breaks("js", "tool", "no-var"), LineBreaks::CrLsPs);
        assert_eq!(line_breaks("js", "ast-grep", "javascript-http-client-package"), LineBreaks::Lf, "tree-sitter counts \\n");
        assert_eq!(line_breaks("css", "tool", "css/prefer-logical-properties"), LineBreaks::CrFf);
        assert_eq!(line_breaks("css", "tool", "color-function-notation"), LineBreaks::Lf, "stylelint (PostCSS) counts \\n");
        assert_eq!((line_breaks("python", "tool", "PTH118"), line_breaks("powershell", "tool", "PSAvoidUsingWMICmdlet")), (LineBreaks::Cr, LineBreaks::Cr));
        assert_eq!(line_breaks("csharp", "tool", "IDE0090"), LineBreaks::CrNelLsPs);
        assert_eq!((line_breaks("rust", "tool", "clippy::x"), line_breaks("go", "tool", "go/any")), (LineBreaks::Lf, LineBreaks::Lf));
    }

    /// An empty HOME or `CARGO_HOME` must not give `.cargo/bin/cargo` or `.local/bin/ruff`
    /// (relative paths, found in the scanned folder).
    #[test]
    fn an_empty_home_or_cargo_home_gives_no_relative_candidate() {
        let empty = Path::new("");
        assert_eq!(user_bins(Some(empty), None), (None, None));
        assert_eq!(user_bins(None, None), (None, None));
        assert_eq!(user_bins(Some(empty), Some(OsString::new())), (None, None));
        assert_eq!(user_bins(Some(Path::new("rel")), Some("rel-cargo".into())), (None, None));
        let home = std::env::temp_dir();
        assert_eq!(user_bins(Some(&home), Some(OsString::new())).0, Some(home.join(".cargo").join("bin")), "an empty CARGO_HOME is unset, as cargo takes it");
        assert_eq!(user_bins(Some(&home), Some("rel-cargo".into())).0, None, "a relative CARGO_HOME is dropped, never resolved against ~");
        let (cargo, local) = user_bins(Some(&home), None);
        assert_eq!((cargo, local), (Some(home.join(".cargo").join("bin")), Some(home.join(".local").join("bin"))));
        assert_eq!(user_bins(Some(empty), Some(home.clone().into_os_string())).0, Some(home.join("bin")), "an absolute CARGO_HOME alone is enough");
        for name in ["git", "dotnet", "node", "pwsh", "go", "ruff"] {
            for found in [fallbacks_in(name, Some(empty), Some(OsString::new())), fallbacks_in(name, None, None)] {
                assert!(found.iter().all(|p| p.is_absolute()), "{name}: {found:?}");
            }
        }
    }

    /// Cache folders whose repository is gone or that went unused for 30
    /// days are removed; one in use (its lock held), one whose repository
    /// is there and was used lately, and folders that are no cache entry stay.
    #[test]
    fn the_cache_loses_folders_of_gone_or_unused_repositories() {
        let base = std::env::temp_dir().join(format!("mt-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let entry = |name: &str, repo: &Path| {
            let dir = base.join(name);
            fs::create_dir_all(dir.join("debug")).unwrap();
            fs::write(dir.join(CACHE_SOURCE), format!("{}\n.\n", repo.display())).unwrap();
            dir
        };
        let live = entry("00000000000000a1", &repo);
        let gone = entry("00000000000000a2", &base.join("no-such-repo"));
        let held = entry("00000000000000a3", &base.join("no-such-repo"));
        let stale = entry("00000000000000a4", &repo);
        let other = base.join("hook-cooldown");
        fs::create_dir_all(&other).unwrap();
        let lock = crate::copy::lock_file(&held.join(CACHE_LOCK)).unwrap();
        // 31 days from now, `stale`'s source.txt is old; `live`'s is touched then.
        let later = SystemTime::now() + CACHE_UNUSED + Duration::from_hours(24);
        fs::File::options().write(true).open(live.join(CACHE_SOURCE)).unwrap().set_modified(later).unwrap();
        let mut removed = prune_cache(&base, later);
        removed.sort();
        let left = (live.is_dir(), held.is_dir(), other.is_dir());
        drop(lock);
        // A program another test starts at this moment has the lock too, until it runs.
        let mut after = Vec::new();
        for _ in 0..100 {
            after = prune_cache(&base, SystemTime::now());
            if !after.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = fs::remove_dir_all(&base);
        assert_eq!(removed, [gone, stale]);
        assert_eq!(left, (true, true, true));
        assert_eq!(after, [held], "free once its scan ended");
    }

    /// The daily pruning runs only when its stamp is a day old (or missing),
    /// and touches it: a second run the same day does nothing. A cache base
    /// that does not exist is not made.
    #[test]
    fn the_cache_is_pruned_at_most_once_a_day() {
        let base = std::env::temp_dir().join(format!("mt-prune-daily-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let now = SystemTime::now();
        assert_eq!(prune_cache_if_due(&base, now), None);
        assert!(!base.exists(), "no cache base is made");
        let gone = base.join("00000000000000b1");
        fs::create_dir_all(&gone).unwrap();
        fs::write(gone.join(CACHE_SOURCE), format!("{}\n.\n", base.join("no-such-repo").display())).unwrap();
        let stamp = base.join(PRUNE_STAMP);
        fs::write(&stamp, b"").unwrap();
        let fresh = prune_cache_if_due(&base, now);
        let kept = gone.is_dir();
        fs::File::options().write(true).open(&stamp).unwrap().set_modified(now - PRUNE_EVERY - Duration::from_hours(1)).unwrap();
        let due = prune_cache_if_due(&base, now);
        let touched = fs::metadata(&stamp).and_then(|m| m.modified()).unwrap();
        let again = prune_cache_if_due(&base, now);
        let _ = fs::remove_dir_all(&base);
        assert_eq!((fresh, kept), (None, true), "a stamp from today: nothing runs");
        assert_eq!(due, Some(vec![gone]), "a day-old stamp: it runs");
        assert!(now.duration_since(touched).unwrap_or_default() < PRUNE_EVERY, "the stamp is touched");
        assert_eq!(again, None, "and the next run waits a day");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_cache_uses_library_caches() {
        assert_eq!(os_cache_dir(), std::env::home_dir().map(|home| home.join("Library/Caches")));
    }

    #[test]
    fn cache_dir_is_stable_and_keyed() {
        let a = cache_dir(Path::new(r"C:\Repo"), "rust|");
        let b = cache_dir(Path::new("c:/repo"), "rust|");
        let c = cache_dir(Path::new(r"C:\Repo"), "rust|sub");
        if cfg!(windows) {
            assert_eq!(a, b);
        }
        assert_ne!(a, c);
    }
}
