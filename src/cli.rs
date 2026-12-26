//! Command-line options.

use crate::hook::{COOLDOWN, DEFAULT_BUDGET_SECS, DEFAULT_SLOW_SECS};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use std::path::PathBuf;
use std::time::Duration;

const SCAN_EXIT: &str = "exit: 0 no findings, 1 findings, 2 tool error or a bad command line (or a stack failed and nothing was found)
      with --gate: 1 only for high-confidence `modern` findings, 2 a stack failed, was skipped,
      left a touched file unscanned or had touched files --stacks left out (unless
      --allow-skipped names it) and none was found
      with --baseline: only regressions count; --gate counts only regressing pairs whose
      high-confidence modern count also increased (existing debt passes)";

/// The help of `hook`; its defaults are the constants `src/hook.rs` runs with.
fn hook_help() -> String {
    let cooldown_minutes = COOLDOWN.as_secs() / 60;
    format!(
        "A Claude Code PostToolUse hook for Edit, Write and MultiEdit. Reads the hook's JSON on
stdin and scans the edited file's changed lines against HEAD (an untracked file whole),
with the repository's waivers, when the file is a js, css, python, Rust, Go, C# or cargo
file (Rust, Go and C#: only the catalogue rules, nothing is built) in
a git work tree and not ignored; an untracked file must also lie outside dependency
folders (node_modules, .venv, ...) and build output (target, bin, obj of a Rust or
.NET project), as in scan. TypeScript is linted without type information.
High-confidence `modern` findings come out as one JSON object on stdout
(hookSpecificOutput.additionalContext); otherwise nothing is printed.
Always exits 0 and writes nothing to stderr: errors, a stack that fails and the time
budget running out go to the log instead. It takes no options: any argument is ignored.

  MODERN_TARA_HOOK_TIMEOUT  the whole run's budget in seconds (default {DEFAULT_BUDGET_SECS}); the stacks it stops are
                            left out in that repository for {cooldown_minutes} minutes (the first edit that
                            leaves one out logs it)
  MODERN_TARA_HOOK_SLOW     seconds after which a run is logged with its phases' times (default {DEFAULT_SLOW_SECS};
                            0 logs every run)
  MODERN_TARA_HOOK_LOG      the log file (default modern-tara/hook.log in the OS cache folder:
                            %LOCALAPPDATA% on Windows, $XDG_CACHE_HOME or ~/.cache on Linux,
                            ~/Library/Caches on macOS);
                            moved to <log>.1 when it grows past 1 MiB"
    )
}

#[derive(Debug, Parser)]
#[command(
    name = "modern-tara",
    about = "Finds old constructs on the changed lines of a repository",
    disable_version_flag = true,
    arg_required_else_help = true,
    after_help = "exit: 0 no findings, 1 findings, 2 tool error or a bad command line"
)]
struct Cli {
    /// Print this tool's version and that of every tool it runs (same as the `version` command)
    #[arg(short = 'V', long = "version")]
    version: bool,
    #[command(subcommand)]
    command: Option<Sub>,
}

#[derive(Debug, Subcommand)]
enum Sub {
    /// Scan the changed lines of a repository and print a report
    Scan(Box<ScanArgs>),
    /// Write .github/workflows/modern-tara.yml, a pull-request workflow that runs this release's action with the gate.
    Init {
        /// The repository in which to write the workflow
        #[arg(long, value_name = "PATH", default_value = ".")]
        repo: PathBuf,
        /// Overwrite an existing workflow
        #[arg(long)]
        force: bool,
    },
    /// Serve read-only scan tools over MCP stdio (`MODERN_TARA_MCP_TIMEOUT`: seconds, default 120)
    Mcp,
    #[command(about = "A Claude Code PostToolUse hook (see `modern-tara help hook`)", long_about = hook_help(), disable_help_flag = true)]
    Hook {
        /// Ignored (and logged): the hook never fails on its command line.
        #[arg(num_args = 0.., allow_hyphen_values = true, trailing_var_arg = true)]
        ignored: Vec<String>,
    },
    /// Print this tool's version and that of every tool it runs, then a warning for each that differs from tools.toml
    Version,
}

/// A comma-separated list of stack names (see [`stack_list`]).
#[derive(Debug, Clone)]
struct StackList(Vec<String>);

/// `--range a..b` or `a...b`.
#[derive(Debug, Clone)]
struct RangeSpec {
    from: String,
    to: String,
    merge_base: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    #[default]
    Json,
    Github,
    Sarif,
    None,
}

#[derive(Debug, Args)]
#[command(after_help = SCAN_EXIT)]
#[expect(clippy::struct_excessive_bools, reason = "one field per command-line switch")]
struct ScanArgs {
    /// The repository to scan; with --all-lines also a folder that is not a git repository
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo: PathBuf,
    /// Changed lines of `git diff -U0 a b`, contents from revision b; `a...b` starts at
    /// merge-base(a, b), what a pull request adds
    #[arg(long, value_name = "A..B | A...B", value_parser = range_spec, conflicts_with = "staged")]
    range: Option<RangeSpec>,
    /// Changes in the index against HEAD
    #[arg(long, overrides_with = "staged")]
    staged: bool,
    /// Only these paths (globs allowed); with --all-lines, whole files, also in a folder that is
    /// not a git repository
    #[arg(long, value_name = "PATH", num_args = 1.., action = clap::ArgAction::Append)]
    files: Vec<String>,
    /// Whole files; alone: every file (tracked and untracked, not ignored; outside git every
    /// file but dependency and build folders)
    #[arg(long, overrides_with = "all_lines")]
    all_lines: bool,
    /// Only these stacks, comma-separated: csharp,rust,python,js,css,powershell,go,cpp,cargo
    /// (rust brings cargo along)
    #[arg(long, value_name = "LIST", value_parser = stacks_arg)]
    stacks: Option<StackList>,
    /// Write the JSON report to FILE (also with --format github, sarif or none)
    #[arg(long, value_name = "FILE")]
    json: Option<PathBuf>,
    /// Write SARIF 2.1.0 to FILE independently of the stdout format
    #[arg(long, value_name = "FILE")]
    sarif: Option<PathBuf>,
    /// Write a checked unified diff to FILE, or - for stdout (requires --format none)
    #[arg(long, value_name = "FILE")]
    patch: Option<PathBuf>,
    /// Inventory all tracked files and write line-independent debt counts to this explicit path
    #[arg(long, value_name = "FILE", conflicts_with_all = ["baseline", "files"])]
    baseline_write: Option<PathBuf>,
    /// Compare all tracked files with this debt inventory (never updates it)
    #[arg(long, value_name = "FILE", conflicts_with = "files")]
    baseline: Option<PathBuf>,
    /// Stdout format; github emits annotations, sarif emits SARIF 2.1.0, none keeps stdout empty
    #[arg(long, value_enum, default_value = "json")]
    format: Format,
    /// No summary on stderr
    #[arg(short, long, overrides_with = "quiet")]
    quiet: bool,
    /// Trust a repository owned by another user (safe.directory, per command)
    #[arg(long, overrides_with = "git_safe")]
    git_safe: bool,
    /// Seconds each child process may run before it is killed (not per stack: a stack starts
    /// several; Go and C/C++ have one budget for all their calls). Defaults: rust 900; csharp 300 for the
    /// restore, 300 for the inventory, 600 for the format; js 300 (eslint), 120 (stylelint);
    /// python 120; powershell 180; ast-grep 60; go 600 and cpp 300 for the whole stack
    #[arg(long, value_name = "SECONDS", value_parser = timeout_secs)]
    timeout: Option<Duration>,
    /// Exit 1 only for high-confidence `modern` findings, the others are warnings; exit 2 also
    /// when a stack with touched files was skipped, left one unscanned or was left out by --stacks
    #[arg(long, overrides_with = "gate")]
    gate: bool,
    /// With --gate, these stacks (or all) may be skipped, leave files unscanned or be left out by --stacks
    #[arg(long, value_name = "LIST", value_parser = allow_skipped_arg)]
    allow_skipped: Option<StackList>,
    /// Read the waivers from FILE instead of modern-tara.toml at the top level
    #[arg(long, value_name = "FILE", conflicts_with = "no_waivers")]
    waivers: Option<PathBuf>,
    /// Ignore waivers (audits)
    #[arg(long, overrides_with = "no_waivers")]
    no_waivers: bool,
}

#[derive(Debug, Default, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "one field per command-line switch")]
pub struct Opts {
    pub repo: PathBuf,
    pub range: Option<(String, String)>,
    /// `--range a...b`: the diff starts at merge-base(a, b).
    pub merge_base: bool,
    pub staged: bool,
    pub files: Vec<String>,
    pub all_lines: bool,
    pub stacks: Option<Vec<String>>,
    pub json_out: Option<PathBuf>,
    pub sarif_out: Option<PathBuf>,
    pub patch_out: Option<PathBuf>,
    pub baseline_write: Option<PathBuf>,
    pub baseline: Option<PathBuf>,
    pub format: Format,
    pub quiet: bool,
    pub git_safe: bool,
    pub timeout: Option<Duration>,
    /// `--gate`: only high-confidence `modern` findings make exit 1.
    pub gate: bool,
    /// `--waivers FILE`: read the waivers from this file on disk.
    pub waivers: Option<PathBuf>,
    /// `--no-waivers`: ignore waivers entirely.
    pub no_waivers: bool,
    /// `--allow-skipped`: stacks that may be skipped or leave files unscanned under `--gate`.
    pub allow_skipped: Vec<String>,
    /// Set by `modern-tara hook`, never by a flag: what git said about the one
    /// file in `files` (`--repo` is its top level, the file its name as git
    /// gives it) and about HEAD. The scan then diffs that path alone, looks
    /// for config files in the folders on its way, and lints TypeScript
    /// without type information.
    pub hook: Option<crate::git::PathStatus>,
    /// Internal MCP default: Rust, Go and C# run only build-free catalogue rules.
    pub catalog_only: bool,
}

impl From<ScanArgs> for Opts {
    fn from(a: ScanArgs) -> Self {
        let (merge_base, range) = a.range.map_or((false, None), |r| (r.merge_base, Some((r.from, r.to))));
        Opts {
            repo: a.repo,
            range,
            merge_base,
            staged: a.staged,
            files: a.files,
            all_lines: a.all_lines || a.baseline.is_some() || a.baseline_write.is_some(),
            stacks: a.stacks.map(|l| l.0),
            json_out: a.json,
            sarif_out: a.sarif,
            patch_out: a.patch,
            baseline_write: a.baseline_write,
            baseline: a.baseline,
            format: a.format,
            quiet: a.quiet,
            git_safe: a.git_safe,
            timeout: a.timeout,
            gate: a.gate,
            waivers: a.waivers,
            no_waivers: a.no_waivers,
            allow_skipped: a.allow_skipped.map_or_default(|l| l.0),
            hook: None,
            catalog_only: false,
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Scan(Box<Opts>),
    Init {
        repo: PathBuf,
        force: bool,
    },
    Mcp,
    /// `hook`, with any arguments after it (ignored, and logged).
    Hook(Vec<String>),
    Version,
}

/// The longest `--timeout` taken (about 136 years): a larger value means the
/// same, no timeout, and every deadline stays computable.
pub const MAX_TIMEOUT_SECS: u64 = u32::MAX as u64;

/// A comma-separated list of known stack names; `all` (when allowed) is every stack.
fn stack_list(v: &str, all: bool) -> Result<Vec<String>, String> {
    let list: Vec<String> = v.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
    if let Some(s) = list.iter().find(|s| !(crate::stacks::ALL.contains(&s.as_str()) || all && *s == "all")) {
        return Err(format!("unknown stack: {s} (known: {})", crate::stacks::ALL.join(",")));
    }
    if all && list.iter().any(|s| s == "all") {
        return Ok(crate::stacks::ALL.iter().map(ToString::to_string).collect());
    }
    Ok(list)
}

fn stacks_arg(v: &str) -> Result<StackList, String> {
    let list = stack_list(v, false)?;
    // An empty list would scan nothing and pass every gate.
    if list.is_empty() {
        return Err(format!("--stacks needs at least one stack (known: {})", crate::stacks::ALL.join(",")));
    }
    Ok(StackList(list))
}

fn allow_skipped_arg(v: &str) -> Result<StackList, String> {
    stack_list(v, true).map(StackList)
}

fn range_spec(v: &str) -> Result<RangeSpec, String> {
    let merge_base = v.contains("...");
    let sep = if merge_base { "..." } else { ".." };
    let (from, to) = v.split_once(sep).filter(|(f, t)| !f.is_empty() && !t.is_empty() && !t.starts_with('.')).ok_or("--range wants <a>..<b> or <a>...<b>")?;
    Ok(RangeSpec { from: from.to_string(), to: to.to_string(), merge_base })
}

fn timeout_secs(v: &str) -> Result<Duration, String> {
    let secs: u64 = v.parse().map_err(|_| "--timeout wants seconds")?;
    Ok(Duration::from_secs(secs.clamp(1, MAX_TIMEOUT_SECS)))
}

/// The command `args` (without the program name) ask for. An `Err` is what
/// clap prints: help and version requests (exit 0, on stdout) and usage
/// errors (exit 2, on stderr) alike; see [`clap::Error::exit_code`].
pub fn parse(args: &[String]) -> Result<Command, clap::Error> {
    // Never an option error: the hook must exit 0 whatever its command line says.
    if let Some((first, rest)) = args.split_first()
        && first == "hook"
    {
        return Ok(Command::Hook(rest.to_vec()));
    }
    let cli = Cli::try_parse_from(std::iter::once("modern-tara").chain(args.iter().map(String::as_str)))?;
    if cli.version {
        return Ok(Command::Version);
    }
    match cli.command {
        Some(Sub::Scan(scan)) => {
            if scan.patch.as_deref() == Some(std::path::Path::new("-")) && scan.format != Format::None {
                return Err(Cli::command().error(ErrorKind::ArgumentConflict, "--patch - requires --format none; use --json FILE for the report"));
            }
            let outputs = [&scan.json, &scan.sarif, &scan.patch, &scan.baseline_write, &scan.baseline];
            for (i, path) in outputs.iter().enumerate() {
                if let Some(path) = path
                    && outputs[..i].iter().any(|p| p.as_ref() == Some(path))
                {
                    return Err(Cli::command().error(ErrorKind::ArgumentConflict, "report, patch and baseline must use distinct paths"));
                }
            }
            Ok(Command::Scan(Box::new((*scan).into())))
        }
        Some(Sub::Init { repo, force }) => Ok(Command::Init { repo, force }),
        Some(Sub::Mcp) => Ok(Command::Mcp),
        Some(Sub::Hook { ignored }) => Ok(Command::Hook(ignored)),
        Some(Sub::Version) => Ok(Command::Version),
        None => Err(Cli::command().error(ErrorKind::MissingSubcommand, "a command is required")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn parsed(args: &[&str]) -> Result<Command, clap::Error> {
        parse(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())
    }

    fn scan(args: &[&str]) -> Opts {
        match parsed(args).unwrap() {
            Command::Scan(o) => *o,
            other => panic!("not scan: {other:?}"),
        }
    }

    /// The error's text, and where it goes: `(stdout?, exit code)`.
    fn refused(args: &[&str]) -> (String, bool, i32) {
        let e = parsed(args).unwrap_err();
        (e.to_string(), !e.use_stderr(), e.exit_code())
    }

    #[test]
    fn the_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn options() {
        let o = scan(&["scan", "--repo", "C:/r", "--range", "abc..HEAD", "--files", "a/*.rs", "b.rs", "--all-lines", "--stacks", "rust,python", "--quiet"]);
        assert_eq!(o.range, Some(("abc".into(), "HEAD".into())));
        assert_eq!(o.files, vec!["a/*.rs", "b.rs"]);
        assert!(o.all_lines && o.quiet && !o.gate);
        assert!(scan(&["scan", "--gate"]).gate);
        assert_eq!(o.stacks, Some(vec!["rust".into(), "python".into()]));
        assert_eq!(scan(&["scan", "--stacks", "Go,rust"]).stacks, Some(vec!["go".into(), "rust".into()]));
        assert!(o.waivers.is_none() && !o.no_waivers);
        assert_eq!(scan(&["scan"]).repo, PathBuf::from("."));
        assert!(scan(&["scan", "-q"]).quiet);
    }

    #[test]
    fn equals_signs_and_flags_after_files() {
        let o = scan(&["scan", "--repo=C:/r", "--json=out.json", "--timeout=7", "--stacks=js", "--range=a..b"]);
        assert_eq!((o.repo, o.json_out), (PathBuf::from("C:/r"), Some(PathBuf::from("out.json"))));
        assert_eq!((o.timeout, o.stacks, o.range), (Some(Duration::from_secs(7)), Some(vec!["js".into()]), Some(("a".into(), "b".into()))));
        let o = scan(&["scan", "--files", "a.py", "b.py", "-q", "--gate", "--files", "c.py"]);
        assert_eq!(o.files, vec!["a.py", "b.py", "c.py"]);
        assert!(o.quiet && o.gate);
    }

    #[test]
    fn waiver_options() {
        let w = scan(&["scan", "--waivers", "ci/waivers.toml", "--gate"]);
        assert_eq!(w.waivers, Some(PathBuf::from("ci/waivers.toml")));
        assert!(!w.no_waivers && w.gate);
        let n = scan(&["scan", "--no-waivers"]);
        assert!(n.no_waivers && n.waivers.is_none());
        let (text, _, code) = refused(&["scan", "--waivers", "a.toml", "--no-waivers"]);
        assert!(text.contains("--waivers") && text.contains("--no-waivers") && text.contains("cannot be used with"), "{text}");
        assert_eq!(code, 2);
        assert!(parsed(&["scan", "--no-waivers", "--waivers", "a.toml"]).is_err());
        let (help, _, _) = refused(&["scan", "--help"]);
        assert!(help.contains("--waivers") && help.contains("--no-waivers"));
    }

    #[test]
    fn patch_output_options_keep_stdout_unambiguous() {
        assert_eq!(scan(&["scan", "--patch", "fix.patch"]).patch_out, Some(PathBuf::from("fix.patch")));
        assert_eq!(scan(&["scan", "--patch=-", "--format=none"]).patch_out, Some(PathBuf::from("-")));
        assert!(parsed(&["scan", "--patch", "-"]).is_err());
        assert!(parsed(&["scan", "--patch", "same", "--json", "same"]).is_err());
        assert!(parsed(&["scan", "--patch", "same", "--sarif", "same"]).is_err());
    }

    #[test]
    fn baseline_options_imply_whole_files_and_reject_partial_or_aliased_inventories() {
        for flag in ["--baseline", "--baseline-write"] {
            assert!(scan(&["scan", flag, "debt.json"]).all_lines);
            assert!(parsed(&["scan", flag, "debt.json", "--files", "a.py"]).is_err());
            assert!(parsed(&["scan", flag, "debt.json", flag, "other.json"]).is_err());
            assert!(parsed(&["scan", flag, "debt.json", "--json", "debt.json"]).is_err());
        }
        assert!(parsed(&["scan", "--baseline", "a", "--baseline-write", "b"]).is_err());
    }

    #[test]
    fn output_formats() {
        assert_eq!(scan(&["scan"]).format, Format::Json);
        assert_eq!(scan(&["scan", "--format=json"]).format, Format::Json);
        assert_eq!(scan(&["scan", "--format=none"]).format, Format::None);
        let sarif = scan(&["scan", "--format=sarif", "--json=report.json", "--sarif=report.sarif"]);
        assert_eq!(sarif.format, Format::Sarif);
        assert_eq!(sarif.json_out, Some(PathBuf::from("report.json")));
        assert_eq!(sarif.sarif_out, Some(PathBuf::from("report.sarif")));
        let o = scan(&["scan", "--format", "github", "--json", "report.json", "--quiet"]);
        assert_eq!(o.format, Format::Github);
        assert_eq!(o.json_out, Some(PathBuf::from("report.json")));
        assert!(o.quiet);
        for args in [&["scan", "--format", "text"][..], &["scan", "--format"], &["scan", "--format", "json", "--format=github"]] {
            let (_, stdout, code) = refused(args);
            assert!(!stdout && code == 2, "{args:?}");
        }
    }

    #[test]
    fn three_dot_range_and_allow_skipped() {
        let o = scan(&["scan", "--range", "origin/main...HEAD"]);
        assert_eq!(o.range, Some(("origin/main".into(), "HEAD".into())));
        assert!(o.merge_base);
        let two = scan(&["scan", "--range", "a..b"]);
        assert!(!two.merge_base && two.range == Some(("a".into(), "b".into())));
        assert_eq!(scan(&["scan", "--allow-skipped", "JS,rust"]).allow_skipped, vec!["js", "rust"]);
        assert_eq!(scan(&["scan", "--allow-skipped", "all"]).allow_skipped, crate::stacks::ALL.to_vec());
        assert_eq!(scan(&["scan"]).allow_skipped, Vec::<String>::new());
        let (help, _, _) = refused(&["scan", "-h"]);
        assert!(help.contains("--allow-skipped") && help.contains("A...B"), "{help}");
    }

    #[test]
    fn bad_options() {
        let bad = |a: &[&str]| parsed(a).is_err_and(|e| e.exit_code() == 2 && e.use_stderr());
        assert!(bad(&["scan", "--range", "a....b"]));
        assert!(bad(&["scan", "--range", "...b"]));
        assert!(bad(&["scan", "--range", "a..."]));
        assert!(bad(&["scan", "--allow-skipped", "cobol"]));
        assert!(bad(&["scan", "--allow-skipped", "all,cobol"]), "every name is checked, also next to all");
        assert!(bad(&["scan", "--allow-skipped", "cobol,all"]));
        assert!(bad(&["scan", "--allow-skipped"]));
        assert!(bad(&["scan", "--range", "a.."]));
        assert!(bad(&["scan", "--stacks", "cobol"]));
        assert!(bad(&["scan", "--range", "a..b", "--staged"]));
        assert!(bad(&["scan", "--files"]));
        assert!(bad(&["scan", "--waivers"]));
        assert!(bad(&["scan", "--waivers", "--gate"]));
        assert!(bad(&["scan", "--waivers", "a.toml", "--no-waivers"]));
        assert!(bad(&["scan", "--bogus"]));
        assert!(bad(&["scan", "--timeout", "soon"]));
        assert!(bad(&["lint"]));
    }

    /// The action appends the caller's arguments after its own: a second value is an error, never a silent winner.
    #[test]
    fn a_repeated_single_value_option_is_an_error() {
        let repeated: [&[&str]; 9] = [
            &["--repo", "a", "--repo", "b"],
            &["--json", "a", "--json=b"],
            &["--sarif", "a", "--sarif=b"],
            &["--patch", "a", "--patch=b"],
            &["--timeout", "1", "--timeout", "2"],
            &["--stacks", "js", "--stacks", "css"],
            &["--allow-skipped", "js", "--allow-skipped", "css"],
            &["--waivers", "a", "--waivers", "b"],
            &["--range", "a..b", "--range", "c..d"],
        ];
        for twice in repeated {
            let args = [&["scan"][..], twice].concat();
            let (text, to_stdout, code) = refused(&args);
            assert!(!to_stdout && code == 2 && text.contains("cannot be used multiple times"), "{twice:?}: {text}");
        }
        // A switch said twice means the same as once.
        let o = scan(&["scan", "--gate", "-q", "--gate", "--quiet", "--staged", "--staged"]);
        assert!(o.gate && o.quiet && o.staged);
    }

    /// `--stacks ""` and `--stacks ","` used to select nothing, so a gate passed on nothing.
    #[test]
    fn an_empty_stack_list_is_refused() {
        for list in ["", ",", " , ,"] {
            let (text, _, code) = refused(&["scan", "--stacks", list]);
            assert!(code == 2 && text.contains("--stacks needs at least one stack (known: csharp,"), "{list:?}: {text}");
        }
        assert_eq!(scan(&["scan", "--stacks", " python ,"]).stacks, Some(vec!["python".into()]));
    }

    /// `hook` takes no options, and a stray argument is no usage error (exit 2 would block Claude Code).
    #[test]
    fn hook_takes_any_arguments_without_an_error() {
        assert_matches!(parsed(&["hook"]), Ok(Command::Hook(extra)) if extra.is_empty());
        assert_matches!(parsed(&["hook", "--gate", "x"]), Ok(Command::Hook(extra)) if extra == ["--gate", "x"]);
        assert_matches!(parsed(&["hook", "--help", "-q", "--"]), Ok(Command::Hook(extra)) if extra == ["--help", "-q", "--"]);
        let (help, to_stdout, code) = refused(&["help", "hook"]);
        assert!(to_stdout && code == 0 && help.contains("MODERN_TARA_HOOK_TIMEOUT") && help.contains("MODERN_TARA_HOOK_LOG"), "{help}");
    }

    /// The numbers the hook's help prints are the constants `src/hook.rs` runs with.
    #[test]
    fn hook_help_states_the_hooks_real_defaults() {
        let (help, _, _) = refused(&["help", "hook"]);
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("js, css, python, Rust, Go, C# or cargo file"), "{help}");
        assert!(flat.contains(&format!("MODERN_TARA_HOOK_TIMEOUT the whole run's budget in seconds (default {DEFAULT_BUDGET_SECS});")), "{help}");
        assert!(
            flat.contains(&format!("MODERN_TARA_HOOK_SLOW seconds after which a run is logged with its phases' times (default {DEFAULT_SLOW_SECS};")),
            "{help}"
        );
        assert!(flat.contains(&format!("left out in that repository for {} minutes", COOLDOWN.as_secs() / 60)), "{help}");
    }

    #[test]
    fn version_and_help_have_their_aliases() {
        for alias in ["--version", "-V", "version"] {
            assert_matches!(parsed(&[alias]), Ok(Command::Version));
        }
        for alias in ["--help", "-h", "help", "scan --help", "scan -h", "help scan"] {
            let args: Vec<&str> = alias.split(' ').collect();
            let (text, to_stdout, code) = refused(&args);
            assert!(to_stdout && code == 0 && text.contains("scan"), "{alias}: {text}");
        }
        let (help, _, _) = refused(&["--help"]);
        assert!(help.contains("hook") && help.contains("version") && help.contains("--version"), "{help}");
    }

    /// No arguments used to print the usage and exit 0.
    #[test]
    fn no_arguments_is_the_usage_error() {
        let (text, to_stdout, code) = refused(&[]);
        assert!(!to_stdout && code == 2 && text.contains("Usage: modern-tara"), "{text}");
    }

    #[test]
    fn a_huge_timeout_is_kept_in_range() {
        assert_eq!(scan(&["scan", "--timeout", "18446744073709551615"]).timeout, Some(Duration::from_secs(MAX_TIMEOUT_SECS)));
        assert_eq!(scan(&["scan", "--timeout", "0"]).timeout, Some(Duration::from_secs(1)));
        assert_eq!(scan(&["scan", "--timeout", "90"]).timeout, Some(Duration::from_secs(90)));
    }

    #[test]
    fn the_timeout_help_says_per_child_process() {
        let (help, _, _) = refused(&["scan", "--help"]);
        assert!(!help.contains("per-stack timeout") && help.contains("child process"), "{help}");
        assert!(help.contains("csharp 300") && help.contains("600 for the format") && help.contains("cpp 300"), "{help}");
    }
}
