//! Command-line options.

use std::path::PathBuf;
use std::time::Duration;

pub const USAGE: &str = "usage: modern-tara scan [--repo <dir>] [--range <a>..<b> | <a>...<b> | --staged] [--files <f>...] [--all-lines]
                        [--stacks csharp,rust,python,js,css,powershell,go] [--json <out.json>] [--quiet]
                        [--git-safe] [--timeout <seconds>] [--gate] [--allow-skipped <stack,...|all>]
                        [--waivers <file> | --no-waivers]
       modern-tara hook
       modern-tara --version

  --range a..b  changed lines of `git diff -U0 a b`, contents from revision b
  --range a...b the same from merge-base(a, b) to b (what a pull request adds)
  --staged      changes in the index against HEAD
  (neither)     work tree against HEAD, untracked files whole
  --files       only these paths (globs allowed); with --all-lines, whole files,
                also in a folder that is not a git repository
  --all-lines   whole files; alone: every file (tracked and untracked, not ignored;
                outside git every file but dependency and build folders)
  --json FILE   write the JSON report to FILE instead of stdout
  --quiet       no summary on stderr
  --git-safe    trust a repository owned by another user (safe.directory, per command)
  --timeout S   per-stack timeout in seconds (defaults: rust 900, csharp 600, js 300, go 600 for the whole stack, others 120-180)
  --gate        exit 1 only for high-confidence `modern` findings; the others are warnings;
                exit 2 also when a stack with touched files was skipped, left one unscanned
                or was left out by --stacks
  --allow-skipped L  with --gate, these stacks (or all) may be skipped, leave files unscanned
                or be left out by --stacks
  --waivers F   read the waivers from file F instead of modern-tara.toml at the top level
  --no-waivers  ignore waivers (audits); excludes --waivers

exit: 0 no findings, 1 findings, 2 tool error (or a stack failed and nothing was found)
      with --gate: 1 only for high-confidence `modern` findings, 2 a stack failed, was skipped,
      left a touched file unscanned or had touched files --stacks left out (unless
      --allow-skipped names it) and none was found

hook: a Claude Code PostToolUse hook for Edit, Write and MultiEdit. Reads the hook's JSON on
      stdin and scans the edited file's changed lines against HEAD (an untracked file whole),
      with the repository's waivers, when the file is a js, css or python file in
      a git work tree and not ignored; an untracked file must also lie outside dependency
      folders (node_modules, .venv, ...) and build output (target, bin, obj of a Rust or
      .NET project), as in scan. TypeScript is linted without type information.
      High-confidence `modern` findings come out as one JSON object on stdout
      (hookSpecificOutput.additionalContext); otherwise nothing is printed.
      Always exits 0 and writes nothing to stderr: errors, a stack that fails and the time
      budget running out go to the log instead.
  MODERN_TARA_HOOK_TIMEOUT  the whole run's budget in seconds (default 45)
  MODERN_TARA_HOOK_LOG      the log file (default modern-tara/hook.log in the OS cache folder:
                            %LOCALAPPDATA% on Windows, $XDG_CACHE_HOME or ~/.cache on Linux);
                            moved to <log>.1 when it grows past 1 MiB";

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
    /// file in `files` (`--repo` is its top level). The scan then diffs that
    /// path alone and lints TypeScript without type information.
    pub hook: Option<crate::git::PathState>,
}

#[derive(Debug)]
pub enum Command {
    Scan(Box<Opts>),
    /// `hook`, with any arguments after it (ignored, and logged).
    Hook(Vec<String>),
    Version,
    Help,
    /// No arguments: the usage on stderr, exit 2.
    Usage,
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

pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(first) = args.first() else { return Ok(Command::Usage) };
    match first.as_str() {
        "--version" | "-V" | "version" => return Ok(Command::Version),
        "--help" | "-h" | "help" => return Ok(Command::Help),
        // Never an option error: the hook must exit 0 whatever its command line says.
        "hook" => return Ok(Command::Hook(args[1..].to_vec())),
        "scan" => {}
        other => return Err(format!("unknown command: {other}")),
    }
    let mut o = Opts { repo: PathBuf::from("."), ..Opts::default() };
    let mut i = 1;
    let value = |i: &mut usize, name: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i).filter(|v| !v.starts_with("--")).cloned().ok_or_else(|| format!("{name} needs a value"))
    };
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--repo" => o.repo = PathBuf::from(value(&mut i, a)?),
            "--range" => {
                let v = value(&mut i, a)?;
                o.merge_base = v.contains("...");
                let sep = if o.merge_base { "..." } else { ".." };
                let (from, to) =
                    v.split_once(sep).filter(|(f, t)| !f.is_empty() && !t.is_empty() && !t.starts_with('.')).ok_or("--range wants <a>..<b> or <a>...<b>")?;
                o.range = Some((from.to_string(), to.to_string()));
            }
            "--staged" => o.staged = true,
            "--all-lines" => o.all_lines = true,
            "--quiet" | "-q" => o.quiet = true,
            "--git-safe" => o.git_safe = true,
            "--gate" => o.gate = true,
            "--no-waivers" => o.no_waivers = true,
            "--waivers" => o.waivers = Some(PathBuf::from(value(&mut i, a)?)),
            "--json" => o.json_out = Some(PathBuf::from(value(&mut i, a)?)),
            "--timeout" => {
                let secs: u64 = value(&mut i, a)?.parse().map_err(|_| "--timeout wants seconds")?;
                o.timeout = Some(Duration::from_secs(secs.clamp(1, MAX_TIMEOUT_SECS)));
            }
            "--stacks" => {
                let list = stack_list(&value(&mut i, a)?, false)?;
                // An empty list would scan nothing and pass every gate.
                if list.is_empty() {
                    return Err(format!("--stacks needs at least one stack (known: {})", crate::stacks::ALL.join(",")));
                }
                o.stacks = Some(list);
            }
            "--allow-skipped" => o.allow_skipped = stack_list(&value(&mut i, a)?, true)?,
            "--files" => {
                while args.get(i + 1).is_some_and(|v| !v.starts_with("--")) {
                    i += 1;
                    o.files.push(args[i].clone());
                }
                if o.files.is_empty() {
                    return Err("--files needs at least one path".into());
                }
            }
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    if o.range.is_some() && o.staged {
        return Err("--range and --staged exclude each other".into());
    }
    if o.waivers.is_some() && o.no_waivers {
        return Err("--waivers and --no-waivers exclude each other".into());
    }
    Ok(Command::Scan(Box::new(o)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    fn scan(args: &[&str]) -> Opts {
        let v: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        match parse(&v).unwrap() {
            Command::Scan(o) => *o,
            _ => panic!("not scan"),
        }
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
    }

    #[test]
    fn waiver_options() {
        let w = scan(&["scan", "--waivers", "ci/waivers.toml", "--gate"]);
        assert_eq!(w.waivers, Some(PathBuf::from("ci/waivers.toml")));
        assert!(!w.no_waivers && w.gate);
        let n = scan(&["scan", "--no-waivers"]);
        assert!(n.no_waivers && n.waivers.is_none());
        let both = parse(&["scan", "--waivers", "a.toml", "--no-waivers"].iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
        assert!(both.is_err_and(|e| e.contains("exclude each other")));
        let flipped = parse(&["scan", "--no-waivers", "--waivers", "a.toml"].iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
        assert!(flipped.is_err());
        assert!(USAGE.contains("--waivers") && USAGE.contains("--no-waivers"));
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
        assert!(USAGE.contains("--allow-skipped") && USAGE.contains("<a>...<b>"));
    }

    #[test]
    fn bad_options() {
        let bad = |a: &[&str]| parse(&a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()).is_err();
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
        assert!(bad(&["lint"]));
    }

    /// `--stacks ""` and `--stacks ","` used to select nothing, so a gate passed on nothing.
    #[test]
    fn an_empty_stack_list_is_refused() {
        for list in ["", ",", " , ,"] {
            let err = parse(&["scan".to_string(), "--stacks".to_string(), list.to_string()]).map(|_| ()).unwrap_err();
            assert!(err.starts_with("--stacks needs at least one stack (known: csharp,"), "{list:?}: {err}");
        }
        assert_eq!(scan(&["scan", "--stacks", " python ,"]).stacks, Some(vec!["python".into()]));
    }

    /// `hook` takes no options, and a stray argument is no usage error (exit 2 would block Claude Code).
    #[test]
    fn hook_takes_any_arguments_without_an_error() {
        let parsed = |a: &[&str]| parse(&a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
        assert_matches!(parsed(&["hook"]), Ok(Command::Hook(extra)) if extra.is_empty());
        assert_matches!(parsed(&["hook", "--gate", "x"]), Ok(Command::Hook(extra)) if extra == ["--gate", "x"]);
        assert!(USAGE.contains("modern-tara hook") && USAGE.contains("MODERN_TARA_HOOK_TIMEOUT") && USAGE.contains("MODERN_TARA_HOOK_LOG"));
    }

    /// No arguments used to print the usage and exit 0.
    #[test]
    fn no_arguments_is_the_usage_error() {
        assert!(matches!(parse(&[]), Ok(Command::Usage)));
        assert!(matches!(parse(&["--help".to_string()]), Ok(Command::Help)));
    }

    #[test]
    fn a_huge_timeout_is_kept_in_range() {
        assert_eq!(scan(&["scan", "--timeout", "18446744073709551615"]).timeout, Some(Duration::from_secs(MAX_TIMEOUT_SECS)));
        assert_eq!(scan(&["scan", "--timeout", "0"]).timeout, Some(Duration::from_secs(1)));
        assert_eq!(scan(&["scan", "--timeout", "90"]).timeout, Some(Duration::from_secs(90)));
    }
}
