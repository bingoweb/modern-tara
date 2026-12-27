//! Read-only git: diffs, file lists and blob contents. Every call passes
//! `--no-optional-locks` (no opportunistic index refresh), turns fsmonitor off,
//! runs with `LC_ALL=C` (git's messages in English, for the ones matched here)
//! and never runs in a mode that writes to the repository. The user's diff
//! settings never shape a diff: `GIT_DIFF_OPTS` and `GIT_EXTERNAL_DIFF` are
//! removed, prefixes, colour, context, relative paths, external diffs and
//! textconv are set on every diff command line.

use crate::change::CASE_BLIND_PATHS;
use crate::proc::{Cmd, Output};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The oldest git modern-tara runs with: `rev-parse --end-of-options`
/// ([`Git::resolve`], [`Git::request`]) came in git 2.30.
pub const MIN_GIT: (u32, u32) = (2, 30);

/// Refuses a git older than [`MIN_GIT`] with a message that says so, where
/// it would otherwise fail later with one that names the wrong cause. A
/// version line it cannot read is let through.
pub fn check_version(exe: &Path) -> Result<(), String> {
    let out = Cmd::new(exe).arg("--version").timeout(Duration::from_secs(30)).run()?;
    match too_old(&out.stdout_text()) {
        Some(why) => Err(format!("{why} ({})", exe.display())),
        None => Ok(()),
    }
}

/// `git version 2.29.2` gives the message for a git below [`MIN_GIT`].
fn too_old(version_line: &str) -> Option<String> {
    let (major, minor) = parse_version(version_line)?;
    ((major, minor) < MIN_GIT).then(|| format!("git {major}.{minor} is too old: modern-tara needs git {}.{} or newer", MIN_GIT.0, MIN_GIT.1))
}

/// `(major, minor)` of `git version 2.47.1.windows.2` or `git version
/// 2.39.3 (Apple Git-146)`; `None` when the text holds no such line.
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let rest = text.lines().find_map(|l| l.trim().strip_prefix("git version "))?;
    let mut parts = rest.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[derive(Clone)]
pub struct Git {
    pub exe: PathBuf,
    pub repo: PathBuf,
    /// Adds `-c safe.directory=<repo>` (repositories owned by another user).
    pub safe: bool,
}

/// Changed new-side line ranges per repo-relative path, inclusive and 1-based.
pub type LineMap = BTreeMap<String, Vec<(u32, u32)>>;

/// What a diff changed. Binary files have no lines; renames say where a
/// file came from (a file that moves into a stack is new to it).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Diff {
    pub lines: LineMap,
    /// New-side paths git compared as binary (`-` `-` in `--numstat`): UTF-16,
    /// NUL bytes, a `-diff` or `binary` attribute. Deleted files are left out.
    pub binary: Vec<String>,
    /// `(old, new)` for every rename.
    pub renames: Vec<(String, String)>,
}

/// A work-tree file against HEAD and the exclude rules ([`Git::path_state`]).
/// A name is the path as git names it (on Windows the index's letter case).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathState {
    /// Tracked, and neither the index nor the work tree differs from HEAD (or no such file).
    Unchanged,
    /// Untracked, and an exclude rule matches it.
    Ignored,
    /// Untracked and not ignored: every line is new.
    Untracked(String),
    /// Tracked and changed in the index or the work tree; `added`: new in the
    /// index (`git add`, or the new name of a `git mv`).
    Changed { name: String, added: bool },
}

/// A file's [`PathState`] and whether the repository has a commit yet, both
/// from one `git status` ([`Git::path_status`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathStatus {
    pub state: PathState,
    pub has_head: bool,
}

/// What `git rev-parse --show-toplevel` says about a folder ([`Git::find_toplevel`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Top {
    /// The top level of its work tree.
    Found(PathBuf),
    /// Not in a work tree: no repository, or inside `.git`.
    Outside,
    /// git refuses a repository another user owns (`safe.directory`).
    NotOwned,
    /// Any other failure, with git's last lines.
    Failed(String),
}

/// git's file mode of a symlink.
const SYMLINK_MODE: &str = "120000";

/// Options every diff gets, whatever the user's configuration says.
const DIFF_FIXED: [&str; 6] = ["--no-color", "--no-ext-diff", "--no-textconv", "--no-relative", "-M", "--ignore-submodules"];

impl Git {
    pub fn cmd(&self) -> Cmd {
        self.cmd_trusting(&self.repo)
    }

    /// `cmd` whose `safe.directory` (with `safe`) names `trusted`.
    fn cmd_trusting(&self, trusted: &Path) -> Cmd {
        let mut cmd = Cmd::new(&self.exe)
            .args(["--no-optional-locks", "-c", "core.quotepath=false", "-c", "core.fsmonitor=false"])
            .args(["-c", "diff.noprefix=false", "-c", "diff.mnemonicPrefix=false"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            // git's messages in English, whatever the user's locale: its
            // stderr is matched ("not a git repository", "dubious ownership").
            .env("LC_ALL", "C")
            .env_remove("LANGUAGE")
            // `GIT_DIFF_OPTS=--unified=3` wins over `-U0`; the external diff is off anyway.
            .env_remove("GIT_DIFF_OPTS")
            .env_remove("GIT_EXTERNAL_DIFF")
            .timeout(Duration::from_secs(120));
        if self.safe {
            let dir = trusted.to_string_lossy().replace('\\', "/");
            cmd = cmd.arg("-c").arg(format!("safe.directory={dir}"));
        }
        cmd.arg("-C").arg(&self.repo)
    }

    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let out = self.cmd().args(args).run()?;
        if out.ok() {
            Ok(out)
        } else {
            let tail = out.tail(3);
            let hint = if tail.contains("safe.directory") { " (owned by another user: pass --git-safe)" } else { "" };
            Err(format!("git {} failed: {tail}{hint}", args.first().copied().unwrap_or_default()))
        }
    }

    /// The top level of the work tree containing `dir`, or `None` outside git.
    /// A repository git cannot read (a broken config) is git's own error, not
    /// a plain folder.
    /// With `safe`, `safe.directory` names the folder git will find (the
    /// nearest one holding `.git`): git compares it with the top level, so a
    /// subfolder would never be trusted.
    pub fn toplevel(exe: &Path, dir: &Path, safe: bool) -> Result<Option<PathBuf>, String> {
        match Git::find_toplevel(exe, dir, safe)? {
            Top::Found(top) => Ok(Some(top)),
            Top::NotOwned => Err(format!("{}: owned by another user: pass --git-safe", dir.display())),
            Top::Outside => Ok(None),
            Top::Failed(why) => Err(format!("{}: git cannot read the repository: {why}", dir.display())),
        }
    }

    /// [`Git::toplevel`] with the cause of a failure kept apart: no work
    /// tree, another user's repository, or another error with git's words.
    /// `Err` only when git cannot be run.
    pub fn find_toplevel(exe: &Path, dir: &Path, safe: bool) -> Result<Top, String> {
        let probe = Git { exe: exe.to_path_buf(), repo: dir.to_path_buf(), safe };
        let out = probe.cmd_trusting(trusted_top(dir)).args(["rev-parse", "--show-toplevel"]).run()?;
        if out.ok() {
            return Ok(top_path(&out.stdout_text()).map_or(Top::Outside, Top::Found));
        }
        let tail = out.tail(3);
        Ok(if tail.contains("safe.directory") || tail.contains("dubious ownership") {
            Top::NotOwned
        } else if tail.contains("not a git repository") || tail.contains("must be run in a work tree") {
            Top::Outside
        } else {
            Top::Failed(tail)
        })
    }

    /// The id of the empty tree, for diffs in a repository without commits: it
    /// differs between SHA-1 and SHA-256 repositories.
    pub fn empty_tree(&self) -> Result<String, String> {
        let out = self.cmd().args(["hash-object", "-t", "tree", "--stdin"]).stdin(Vec::new()).run()?;
        if out.ok() { Ok(out.stdout_text().trim().to_string()) } else { Err(format!("git hash-object failed: {}", out.tail(2))) }
    }

    pub fn has_head(&self) -> bool {
        self.cmd().args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).run().is_ok_and(|o| o.ok())
    }

    pub fn resolve(&self, rev: &str) -> Result<String, String> {
        if rev.starts_with('-') {
            return Err(format!("not a revision: {rev}"));
        }
        let spec = format!("{rev}^{{commit}}");
        let out = self.cmd().args(["rev-parse", "--verify", "--quiet", "--end-of-options", &spec]).run()?;
        if out.ok() {
            return Ok(out.stdout_text().trim().to_string());
        }
        // `--quiet` leaves stderr empty, so the revision has to be named here.
        let tail = out.tail(3);
        let hint = if tail.contains("safe.directory") { " (owned by another user: pass --git-safe)" } else { "" };
        Err(format!("not a commit in this clone: {rev} (shallow clone? use fetch-depth: 0){hint}"))
    }

    /// `git diff -U0` between `from` and `to` (`None` = work tree, `Some("")`
    /// = index); a second `--numstat -z` pass names the binary files and the
    /// renames. `only` limits the diff to that one path, taken literally: no
    /// rename is found then (its other side is outside the path), so the
    /// patch alone tells whether the path is binary (`Binary files … differ`)
    /// and there is no second pass.
    pub fn diff(&self, from: &str, to: Option<&str>, only: Option<&str>) -> Result<Diff, String> {
        let spec = only.map(|p| format!(":(literal){p}"));
        let run = |mode: &[&str]| -> Result<Output, String> {
            let mut args: Vec<&str> = vec!["diff"];
            args.extend(mode);
            args.extend(DIFF_FIXED);
            match to {
                Some("") => args.extend(["--cached", from]),
                Some(b) => args.extend([from, b]),
                None => args.push(from),
            }
            args.push("--");
            args.extend(spec.as_deref());
            self.run(&args)
        };
        let patch = run(&["-U0", "--inter-hunk-context=0", "--src-prefix=a/", "--dst-prefix=b/"])?;
        if let Some(path) = only {
            let text = String::from_utf8_lossy(&patch.stdout);
            let binary = if binary_in_patch(&text) { vec![path.to_string()] } else { Vec::new() };
            return Ok(Diff { lines: parse_diff(&text), binary, renames: Vec::new() });
        }
        let stat = run(&["--numstat", "-z", "--diff-filter=d"])?;
        let (binary, renames) = parse_numstat(&stat.stdout);
        Ok(Diff { lines: parse_diff(&String::from_utf8_lossy(&patch.stdout)), binary, renames })
    }

    /// NUL-separated output split into paths.
    fn list(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let out = self.run(args)?;
        Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
    }

    /// The symlinks of a commit, or of the index (`None`).
    pub fn symlinks(&self, rev: Option<&str>) -> Result<HashSet<String>, String> {
        let entries = match rev {
            Some(rev) => self.list(&["ls-tree", "-r", "-z", "--full-tree", rev])?,
            None => self.list(&["ls-files", "-z", "--cached", "--stage"])?,
        };
        // `<mode> <type> <id>\t<path>` and `<mode> <id> <stage>\t<path>`.
        Ok(entries.iter().filter(|e| e.starts_with(SYMLINK_MODE)).filter_map(|e| e.split_once('\t')).map(|(_, path)| path.to_string()).collect())
    }

    pub fn ls_tree(&self, rev: &str) -> Result<Vec<String>, String> {
        self.list(&["ls-tree", "-r", "-z", "--name-only", "--full-tree", rev])
    }
    pub fn ls_index(&self) -> Result<Vec<String>, String> {
        self.list(&["ls-files", "-z", "--cached"])
    }
    pub fn ls_untracked(&self) -> Result<Vec<String>, String> {
        self.list(&["ls-files", "-z", "--others", "--exclude-standard"])
    }
    /// [`Git::ls_index`] and [`Git::ls_untracked`] from one `ls-files -t`:
    /// `(tracked, untracked)`.
    pub fn ls_tracked_and_untracked(&self) -> Result<(Vec<String>, Vec<String>), String> {
        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for entry in self.list(&["ls-files", "-z", "-t", "--cached", "--others", "--exclude-standard"])? {
            match entry.split_at_checked(2) {
                Some(("? ", path)) if !path.is_empty() => untracked.push(path.to_string()),
                Some((_, path)) if !path.is_empty() => tracked.push(path.to_string()),
                _ => {}
            }
        }
        Ok((tracked, untracked))
    }

    /// Where the work-tree file `path` (repo-relative) stands, from one
    /// `git status` on that path alone (`--no-optional-locks`: the index is
    /// never refreshed). The path is taken literally, so `app/[id]/page.ts`
    /// is no glob. Not `check-ignore` for the ignored case: it refuses
    /// `:(literal)`, and a glob that matches a tracked file (`app/d/page.ts`)
    /// makes it call the ignored file not ignored. On Windows and macOS the letter case
    /// is ignored too ([`CASE_BLIND_PATHS`]): after a rename on disk that
    /// changed only the case (`App.py` to `app.py`), git still tracks the
    /// file under the index's name, which the state then carries.
    #[cfg(test)]
    pub fn path_state(&self, path: &str) -> Result<PathState, String> {
        Ok(self.path_status(path)?.state)
    }

    /// [`Git::path_state`], and from the same `git status` (its `-b` header,
    /// `## No commits yet on <branch>`) whether HEAD has a commit. The header
    /// leaves out the ahead/behind count (`--no-ahead-behind`, git 2.17), which
    /// would walk the history between the branch and its upstream.
    pub fn path_status(&self, path: &str) -> Result<PathStatus, String> {
        let spec = format!(":({}){path}", if CASE_BLIND_PATHS { "literal,icase" } else { "literal" });
        let args = [
            "status",
            "--porcelain=v1",
            "-z",
            "-b",
            "--no-ahead-behind",
            "--untracked-files=all",
            "--ignored=matching",
            "--no-renames",
            "--ignore-submodules=all",
            "--",
            &spec,
        ];
        let out = self.run(&args)?;
        Ok(PathStatus { state: path_state_of(&out.stdout, path), has_head: has_head_of(&out.stdout) })
    }

    /// The `paths` that are blobs of at most `max` bytes under `prefix`
    /// (`rev:`, or `:0:` for the index), from one `cat-file --batch-check` (no contents read).
    /// A failed run or an answer that ends early is an error, never a
    /// shorter list.
    pub fn blobs_within<'a>(&self, prefix: &str, paths: &[&'a String], max: usize) -> Result<Vec<&'a String>, String> {
        Ok(self.sized(prefix, paths, max)?.into_iter().map(|(path, ..)| path).collect())
    }

    /// [`Git::blobs_within`], each path with the line that asks `cat-file` for it and its size.
    fn sized<'a>(&self, prefix: &str, paths: &[&'a String], max: usize) -> Result<Vec<(&'a String, String, usize)>, String> {
        let mut specs = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(request) = self.request(prefix, path)? {
                specs.push((*path, request));
            }
        }
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let requests: Vec<&str> = specs.iter().map(|(_, r)| r.as_str()).collect();
        let check = self.cat_file("--batch-check", &requests)?;
        let text = String::from_utf8_lossy(&check.stdout).into_owned();
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() != specs.len() {
            return Err(format!("git cat-file --batch-check answered {} of {} requests", lines.len(), specs.len()));
        }
        let mut within = Vec::new();
        for ((path, request), line) in specs.into_iter().zip(lines) {
            if let Header::Object { kind, size } = batch_header(line)?
                && kind == "blob"
                && size <= max
            {
                within.push((path, request, size));
            }
        }
        Ok(within)
    }

    /// The line that asks `cat-file` for `<prefix><path>`: that spec, or, for a
    /// path its newline-separated input cannot carry (a `\n` in it, or a last
    /// `\r`, which git strips from the line), the object id `rev-parse` gives
    /// for the spec; `None` when there is no such object. Object ids work
    /// with the oldest git modern-tara takes ([`MIN_GIT`], 2.30, for this
    /// `rev-parse --end-of-options`); `cat-file -z` would need git 2.38.
    fn request(&self, prefix: &str, path: &str) -> Result<Option<String>, String> {
        let spec = format!("{prefix}{path}");
        if !path.contains('\n') && !path.ends_with('\r') {
            return Ok(Some(spec));
        }
        let out = self.cmd().args(["rev-parse", "--verify", "--quiet", "--end-of-options"]).arg(&spec).run()?;
        let oid = out.stdout_text().trim().to_string();
        match out.code {
            // `--verify --quiet`: exit 1 and nothing printed is "no such object".
            Some(1) if oid.is_empty() && !out.timed_out => Ok(None),
            Some(0) if !oid.is_empty() && oid.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(Some(oid)),
            _ => Err(format!("git rev-parse failed (exit {:?}): {}", out.code, out.tail(3))),
        }
    }

    /// `git cat-file <mode>` for these request lines; a failed run is an error.
    fn cat_file(&self, mode: &str, requests: &[&str]) -> Result<Output, String> {
        let request: Vec<u8> = requests.iter().flat_map(|r| format!("{r}\n").into_bytes()).collect();
        let out = self.cmd().args(["cat-file", mode]).stdin(request).run()?;
        if out.timed_out {
            return Err(format!("git cat-file {mode} timed out"));
        }
        if !out.ok() {
            return Err(format!("git cat-file {mode} failed (exit {:?}): {}", out.code, out.tail(3)));
        }
        Ok(out)
    }

    /// The best common ancestor of two commits (`--range a...b`).
    pub fn merge_base(&self, a: &str, b: &str) -> Result<String, String> {
        let out = self.cmd().args(["merge-base", a, b]).run()?;
        // Exit 1 with nothing printed: no common commit in the history this clone has.
        if out.code == Some(1) && out.tail(1).is_empty() {
            if self.is_shallow() {
                return Err(format!(
                    "no common ancestor of {a} and {b} in this shallow clone: fetch more history (git fetch --unshallow, or actions/checkout with fetch-depth: 0)"
                ));
            }
            return Err(format!("no common ancestor of {a} and {b} (unrelated histories): use {a}..{b}"));
        }
        let out = if out.ok() { out } else { self.run(&["merge-base", a, b])? };
        out.stdout_text().lines().next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).ok_or_else(|| format!("no merge base of {a} and {b}"))
    }

    fn is_shallow(&self) -> bool {
        self.cmd().args(["rev-parse", "--is-shallow-repository"]).run().is_ok_and(|o| o.ok() && o.stdout_text().trim() == "true")
    }

    /// Blob contents for `<prefix><path>` specs (`rev:`, or `:0:` for the index).
    /// `cat-file --batch-check` first, so blobs above `max` bytes are never
    /// read; then one `cat-file --batch`. Missing objects are left out; a
    /// failed or cut-off `cat-file` is an error.
    /// `each` gets them one by one; no more than [`GROUP_BYTES`], or one larger
    /// file, are held at a time.
    pub fn each_blob(&self, prefix: &str, paths: &[&String], max: usize, mut each: impl FnMut(String, Vec<u8>)) -> Result<(), String> {
        let wanted = self.sized(prefix, paths, max)?;
        let mut rest = wanted.as_slice();
        while !rest.is_empty() {
            let mut bytes = 0usize;
            let fitting = rest.iter().take_while(|(_, _, size)| {
                bytes = bytes.saturating_add(*size);
                bytes <= GROUP_BYTES
            });
            let (group, later) = rest.split_at(fitting.count().max(1));
            let requests: Vec<&str> = group.iter().map(|(_, r, _)| r.as_str()).collect();
            let out = self.cat_file("--batch", &requests)?;
            let names: Vec<&String> = group.iter().map(|(p, ..)| *p).collect();
            for (path, body) in parse_batch(&out.stdout, &names)? {
                each(path, body);
            }
            rest = later;
        }
        Ok(())
    }
}

/// How much [`Git::each_blob`] reads at once.
const GROUP_BYTES: usize = 64 * 1024 * 1024;

/// The nearest folder at or above `dir` that holds `.git` (a folder, or the
/// file of a linked work tree or submodule): the top level git will find.
/// A `.git` that cannot be looked at stops the search there, as if it were found.
pub fn trusted_top(dir: &Path) -> &Path {
    dir.ancestors().find(|d| std::fs::exists(d.join(".git")).unwrap_or(true)).unwrap_or(dir)
}

/// Whether the `## <branch>` header of `git status --porcelain=v1 -z -b`
/// names a branch with a commit: porcelain output is never translated, and
/// git before 2.15 wrote `Initial commit on`. No header: assumed.
fn has_head_of(stdout: &[u8]) -> bool {
    let first = stdout.split(|b| *b == 0).next().unwrap_or_default();
    let Some(branch) = first.strip_prefix(b"## ") else { return true };
    !(branch.starts_with(b"No commits yet on ") || branch.starts_with(b"Initial commit on "))
}

/// Whether a `-U0` patch says a file is binary (`Binary files a/x and b/x
/// differ`); a deleted file's (`and /dev/null differ`) is left out, as
/// `--numstat --diff-filter=d` leaves it out.
fn binary_in_patch(text: &str) -> bool {
    text.lines().map(|l| l.trim_end_matches('\r')).any(|l| l.starts_with("Binary files ") && l.ends_with(" differ") && !l.ends_with(" and /dev/null differ"))
}

/// The state `git status --porcelain=v1 -z` gives for `path` (`XY <name>`
/// entries): `!!` ignored, `??` untracked, anything else a change in the
/// index or the work tree (`A` first: new in the index). The entry named
/// `path` exactly wins over one a case-blind pathspec also matched, and of
/// those the last (after `git rm --cached x` git lists `D  x` before `?? x`,
/// and the file on disk is the untracked one); no entry means the file is
/// as HEAD has it.
fn path_state_of(stdout: &[u8], path: &str) -> PathState {
    let entries: Vec<(&[u8], String)> = stdout
        .split(|b| *b == 0)
        .filter(|e| !e.starts_with(b"## "))
        .filter_map(|e| Some((e.get(..2)?, String::from_utf8_lossy(e.get(3..).filter(|n| !n.is_empty())?).into_owned())))
        .collect();
    let Some((xy, name)) = entries.iter().rfind(|(_, n)| n == path).or(entries.first()) else { return PathState::Unchanged };
    match *xy {
        b"!!" => PathState::Ignored,
        b"??" => PathState::Untracked(name.clone()),
        _ => PathState::Changed { name: name.clone(), added: xy[0] == b'A' },
    }
}

/// One `cat-file --batch(-check)` header line.
#[derive(Debug, PartialEq, Eq)]
enum Header<'a> {
    /// `<oid> <type> <size>`.
    Object { kind: &'a str, size: usize },
    /// `<request> missing` or `<request> ambiguous` (the request may hold spaces).
    Absent,
}

fn batch_header(line: &str) -> Result<Header<'_>, String> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut parts = line.splitn(3, ' ');
    if let (Some(oid), Some(kind), Some(size)) = (parts.next(), parts.next(), parts.next())
        && !oid.is_empty()
        && oid.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(size) = size.parse::<usize>()
    {
        return Ok(Header::Object { kind, size });
    }
    match line.rsplit_once(' ') {
        Some((_, "missing" | "ambiguous")) => Ok(Header::Absent),
        _ => Err(format!("git cat-file: unexpected header `{}`", line.chars().take(200).collect::<String>())),
    }
}

/// The blobs of a `cat-file --batch` answer to `wanted`, in request order.
/// Every request has a header, every object its body and a newline: an
/// answer that ends early is an error (never a shorter map, never a panic).
fn parse_batch(bytes: &[u8], wanted: &[&String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let cut = |path: &str| format!("git cat-file --batch: the answer ended before {path}");
    let mut found = Vec::new();
    let mut at = 0usize;
    for path in wanted {
        let rest = bytes.get(at..).unwrap_or_default();
        let nl = rest.iter().position(|b| *b == b'\n').ok_or_else(|| cut(path))?;
        let header = String::from_utf8_lossy(&rest[..nl]).into_owned();
        at += nl + 1;
        if let Header::Object { kind, size } = batch_header(&header)? {
            let end = at.checked_add(size).ok_or_else(|| cut(path))?;
            let body = bytes.get(at..end).ok_or_else(|| cut(path))?;
            if bytes.get(end) != Some(&b'\n') {
                return Err(cut(path));
            }
            if kind == "blob" {
                found.push(((*path).clone(), body.to_vec()));
            }
            at = end + 1;
        }
    }
    Ok(found)
}

/// `git diff --numstat -z` output: the binary entries (`-` `-`) by their new
/// path, and every rename (`\0old\0new\0` after the counts).
pub fn parse_numstat(bytes: &[u8]) -> (Vec<String>, Vec<(String, String)>) {
    let mut binary = Vec::new();
    let mut renames = Vec::new();
    let mut fields = bytes.split(|b| *b == 0).map(|f| String::from_utf8_lossy(f).into_owned());
    while let Some(entry) = fields.next() {
        let mut cols = entry.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) = (cols.next(), cols.next(), cols.next()) else { continue };
        let path = if path.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else { break };
            renames.push((old, new.clone()));
            new
        } else {
            path.to_string()
        };
        if added == "-" && deleted == "-" {
            binary.push(path);
        }
    }
    (binary, renames)
}

/// Parses `git diff -U0` output into new-side changed line ranges. Hunk bodies
/// are skipped by count, so content lines that look like headers are safe.
/// The ranges come from the `+` lines themselves: a context line (which
/// `-U0` never prints, but a user's setting could) counts as a line of both
/// sides and is never a change. Pure deletions add nothing; deleted files
/// (`+++ /dev/null`) are left out.
pub fn parse_diff(text: &str) -> LineMap {
    let mut map: LineMap = BTreeMap::new();
    let mut current: Option<String> = None;
    // A symlink's blob is the path it points to, no source code.
    let mut symlink = false;
    let mut old_left: u64 = 0;
    let mut new_left: u64 = 0;
    let mut new_line: u32 = 0;
    for raw in text.split('\n') {
        if old_left > 0 || new_left > 0 {
            match raw.as_bytes().first() {
                Some(b'-') if old_left > 0 => {
                    old_left -= 1;
                    continue;
                }
                Some(b'+') if new_left > 0 => {
                    new_left -= 1;
                    if let Some(path) = &current {
                        add_line(map.entry(path.clone()).or_default(), new_line);
                    }
                    new_line = new_line.saturating_add(1);
                    continue;
                }
                // A context line; `diff.suppressBlankEmpty` prints an empty one bare.
                Some(b' ' | b'\r') | None if old_left > 0 && new_left > 0 => {
                    old_left -= 1;
                    new_left -= 1;
                    new_line = new_line.saturating_add(1);
                    continue;
                }
                Some(b'\\') => continue,
                _ => {
                    old_left = 0;
                    new_left = 0;
                }
            }
        }
        let line = raw.trim_suffix('\r');
        if line.starts_with("diff --git ") {
            current = None;
            symlink = false;
        } else if line.ends_with(SYMLINK_MODE) && ["new file mode ", "new mode ", "index "].iter().any(|p| line.starts_with(p)) {
            symlink = true;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            current = diff_path(path).filter(|_| !symlink);
            if let Some(p) = &current {
                map.entry(p.clone()).or_default();
            }
        } else if line.starts_with("@@ ")
            && let Some((old_count, new_start, new_count)) = parse_hunk(line)
        {
            old_left = old_count;
            new_left = new_count;
            new_line = new_start;
        }
    }
    map.retain(|_, ranges| !ranges.is_empty());
    map
}

/// Appends `line` to the ranges (git prints a file's lines in order),
/// joining it to the last range when adjacent.
fn add_line(ranges: &mut Vec<(u32, u32)>, line: u32) {
    match ranges.last_mut() {
        Some((_, end)) if end.checked_add(1) == Some(line) => *end = line,
        _ => ranges.push((line, line)),
    }
}

/// `@@ -a[,b] +c[,d] @@` into `(b, c, d)`.
fn parse_hunk(line: &str) -> Option<(u64, u32, u64)> {
    let inner = line.strip_prefix("@@ ")?;
    let end = inner.find(" @@")?;
    let mut parts = inner[..end].split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let count = |spec: &str| -> Option<(u64, u64)> {
        match spec.split_once(',') {
            Some((start, n)) => Some((start.parse().ok()?, n.parse().ok()?)),
            None => Some((spec.parse().ok()?, 1)),
        }
    };
    let (_, old_count) = count(old)?;
    let (new_start, new_count) = count(new)?;
    Some((old_count, u32::try_from(new_start).ok()?, new_count))
}

/// The path of a `+++` line: `b/` prefix removed, C quoting undone, and the
/// trailing tab git adds to names containing spaces dropped.
fn diff_path(spec: &str) -> Option<String> {
    if spec == "/dev/null" {
        return None;
    }
    let path = if spec.starts_with('"') { unquote(spec)? } else { spec.trim_suffix('\t').to_string() };
    Some(path.trim_prefix("b/").to_string())
}

/// Git's C-style quoting: `\t \n \" \\` and octal byte escapes.
pub fn unquote(spec: &str) -> Option<String> {
    let body = spec.strip_prefix('"')?;
    let end = body.rfind('"')?;
    let body = &body.as_bytes()[..end];
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        let b = body[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let next = *body.get(i + 1)?;
        i += 2;
        match next {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'0'..=b'7' => {
                let digits = &body[i - 1..(i + 2).min(body.len())];
                let value = digits.iter().take(3).try_fold(0u32, |acc, d| (b'0'..=b'7').contains(d).then(|| acc * 8 + u32::from(d - b'0')))?;
                out.push(u8::try_from(value).ok()?);
                i += 2;
            }
            other => out.push(other),
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// `git rev-parse --show-toplevel` output as a path, unchanged: Windows takes
/// `/` as a separator, and a POSIX path must keep its leading `/`.
fn top_path(text: &str) -> Option<PathBuf> {
    let top = text.trim();
    (!top.is_empty()).then(|| PathBuf::from(top))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toplevel_paths_stay_as_git_prints_them() {
        let posix = top_path("/srv/repo\n").unwrap();
        assert_eq!(posix.to_string_lossy(), "/srv/repo");
        assert!(posix.has_root(), "a POSIX top level must stay absolute");
        #[cfg(unix)]
        assert!(posix.is_absolute());
        assert_eq!(top_path("C:/src/repo\n").unwrap().to_string_lossy(), "C:/src/repo");
        assert_eq!(top_path("  \n"), None);
    }
    #[test]
    fn merge_base_of_unrelated_histories_says_so() {
        let dir = std::env::temp_dir().join(format!("usta-mt-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "a"]);
        git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", "one"]);
        git(&["checkout", "-q", "--orphan", "b"]);
        git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", "two"]);
        let repo = Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let err = repo.merge_base("a", "b").unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(err, "no common ancestor of a and b (unrelated histories): use a..b");
    }

    #[test]
    fn adds_and_counts() {
        let d = "diff --git a/x.rs b/x.rs\nindex 1..2 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -2 +2 @@ fn a\n-old\n+new\n@@ -3,0 +4,3 @@\n+a\n+b\n+c\n";
        let m = parse_diff(d);
        assert_eq!(m["x.rs"], vec![(2, 2), (4, 6)]);
    }

    #[test]
    fn pure_deletion_and_deleted_file_add_nothing() {
        let d = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -5,2 +4,0 @@\n-gone\n-gone\n\
                 diff --git a/y.rs b/y.rs\ndeleted file mode 100644\n--- a/y.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n";
        assert!(parse_diff(d).is_empty());
    }

    #[test]
    fn rename_uses_new_path() {
        let d = "diff --git a/old.py b/new.py\nsimilarity index 50%\nrename from old.py\nrename to new.py\n--- a/old.py\n+++ b/new.py\n@@ -1,0 +2 @@ q\n+r\n";
        assert_eq!(parse_diff(d)["new.py"], vec![(2, 2)]);
    }

    #[test]
    fn crlf_lines_and_header_lookalikes_in_bodies() {
        let d = "diff --git a/a.cs b/a.cs\r\n--- a/a.cs\r\n+++ b/a.cs\r\n@@ -1,2 +1,2 @@\r\n--- a/evil\r\n-x\r\n+++ b/evil\r\n+@@ -9 +9 @@\r\n";
        let m = parse_diff(d);
        assert_eq!(m.len(), 1);
        assert_eq!(m["a.cs"], vec![(1, 2)]);
    }

    #[test]
    fn header_lookalike_then_second_hunk_stays_with_its_file() {
        // Without skip-by-count, `+++ b/evil` would switch files and the
        // second hunk would land on "evil".
        let d = "diff --git a/a.cs b/a.cs\n--- a/a.cs\n+++ b/a.cs\n@@ -1,2 +1,2 @@\n--- a/evil\n-x\n+++ b/evil\n+y\n@@ -9 +9 @@\n-p\n+q\n";
        let m = parse_diff(d);
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["a.cs"]);
        assert_eq!(m["a.cs"], vec![(1, 2), (9, 9)]);
    }

    #[test]
    fn no_newline_marker_inside_a_hunk_keeps_counting() {
        // The marker sits between the removed and the added line; treating it
        // as the end of the hunk would read `+++ b/evil` as a header.
        let d = "--- a/a.cs\n+++ b/a.cs\n@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+++ b/evil\n\\ No newline at end of file\n@@ -5 +5 @@\n-p\n+q\n";
        let m = parse_diff(d);
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["a.cs"]);
        assert_eq!(m["a.cs"], vec![(1, 1), (5, 5)]);
    }

    #[test]
    fn turkish_and_spaced_and_quoted_names() {
        let d = "--- a/ğüşıöç.txt\n+++ b/ğüşıöç.txt\n@@ -2 +2,2 @@ x\n-y\n+Y\n+z\n\
                 --- a/with space.txt\t\n+++ b/with space.txt\t\n@@ -3,0 +4 @@ c\n+d\n\
                 --- \"a/t\\tab.txt\"\n+++ \"b/t\\tab.txt\"\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n\
                 --- \"a/\\303\\274.txt\"\n+++ \"b/\\303\\274.txt\"\n@@ -1 +1 @@\n-a\n+b\n";
        let m = parse_diff(d);
        assert_eq!(m["ğüşıöç.txt"], vec![(2, 3)]);
        assert_eq!(m["with space.txt"], vec![(4, 4)]);
        assert_eq!(m["t\tab.txt"], vec![(1, 1)]);
        assert_eq!(m["ü.txt"], vec![(1, 1)]);
    }

    /// A binary change has no lines in the patch, so `--numstat` names it
    /// (it used to vanish); a mode-only change adds nothing anywhere.
    #[test]
    fn binary_changes_are_named_and_mode_only_changes_add_nothing() {
        let d = "diff --git a/s.ps1 b/s.ps1\nBinary files a/s.ps1 and b/s.ps1 differ\ndiff --git a/s.sh b/s.sh\nold mode 100644\nnew mode 100755\n";
        assert!(parse_diff(d).is_empty(), "no lines in the patch");
        let (binary, renames) = parse_numstat(b"-\t-\ts.ps1\x001\t0\twith\ttab.py\x00-\t-\tdir/i.png\x00");
        assert_eq!(binary, vec!["s.ps1", "dir/i.png"]);
        assert_eq!(renames, Vec::<(String, String)>::new());
        assert_eq!(parse_numstat(b""), (Vec::new(), Vec::new()));
    }

    #[test]
    fn numstat_renames_and_binary_renames() {
        let (binary, renames) = parse_numstat(b"0\t0\t\x00notes.txt\x00tool.py\x00-\t-\t\x00a b.bin\x00c.ps1\x002\t1\tx.py\x00");
        assert_eq!(renames, vec![("notes.txt".to_string(), "tool.py".to_string()), ("a b.bin".to_string(), "c.ps1".to_string())]);
        assert_eq!(binary, vec!["c.ps1"]);
        // Cut off after the rename marker: nothing invented.
        assert_eq!(parse_numstat(b"0\t0\t\x00old.txt"), (Vec::new(), Vec::new()));
    }

    /// `GIT_DIFF_OPTS=--unified=3` used to make context lines "changed" and
    /// reset the skip-by-count guard (a body line `+++ b/evil` then switched files).
    #[test]
    fn context_lines_are_neither_changes_nor_headers() {
        // The added line's text is `++ b/evil`.
        let d = "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -3,3 +3,3 @@ def f():\n ctx\n-old\n+++ b/evil\n ctx\n@@ -9 +9 @@\n-p\n+q\n";
        let m = parse_diff(d);
        assert_eq!(m.keys().collect::<Vec<_>>(), vec!["a.py"], "{m:?}");
        assert_eq!(m["a.py"], vec![(4, 4), (9, 9)]);
        // A merged hunk (`diff.interHunkContext`) keeps only its `+` lines; a bare empty context line counts too.
        let merged = "--- a/a.py\n+++ b/a.py\n@@ -5,5 +5,5 @@\n-a\n+A\n x\n\n y\n-b\n+B\n";
        assert_eq!(parse_diff(merged)["a.py"], vec![(5, 5), (9, 9)]);
        // The same with CRLF output: the bare empty context line is a lone `\r`.
        let crlf = merged.replace('\n', "\r\n");
        assert_eq!(parse_diff(&crlf)["a.py"], vec![(5, 5), (9, 9)], "{crlf:?}");
        // Its `+++ b/evil` lookalike after the bare line stays a body line.
        let lookalike = "--- a/a.py\r\n+++ b/a.py\r\n@@ -1,3 +1,3 @@\r\n x\r\n\r\n-old\r\n+++ b/evil\r\n";
        assert_eq!(parse_diff(lookalike).keys().collect::<Vec<_>>(), vec!["a.py"]);
        assert_eq!(parse_diff(lookalike)["a.py"], vec![(3, 3)]);
    }

    /// A path with a `\n`, or ending in `\r`, cannot ride `cat-file`'s
    /// newline-separated input: such files used to be left out (unreadable,
    /// so unscanned). They are read by object id now, from a commit and from the index.
    #[test]
    fn paths_with_a_newline_or_a_last_cr_are_read() {
        let dir = std::env::temp_dir().join(format!("mt-git-newline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.protectNTFS=false"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        let names = ["a\nb.py", "c.py\r", "plain.py", "x\r\ny.py"];
        for (i, name) in names.iter().enumerate() {
            std::fs::write(dir.join("body.txt"), format!("print({i})\n")).unwrap();
            let oid = git(&["hash-object", "-w", "body.txt"]);
            git(&["update-index", "--add", "--cacheinfo", &format!("100644,{oid},{name}")]);
        }
        git(&["commit", "-q", "--no-verify", "-m", "odd names"]);
        let repo = Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let mut wanted: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
        wanted.push("gone\n.py".into());
        for prefix in ["HEAD:", ":0:"] {
            let mut found = std::collections::HashMap::new();
            let refs: Vec<&String> = wanted.iter().collect();
            repo.each_blob(prefix, &refs, 1 << 20, |path, body| {
                found.insert(path, body);
            })
            .unwrap();
            for (i, name) in names.iter().enumerate() {
                assert_eq!(found.get(*name).map(Vec::as_slice), Some(format!("print({i})\n").as_bytes()), "{prefix}{name:?}: {found:?}");
            }
            assert!(!found.contains_key("gone\n.py"), "a missing path stays missing");
            let refs: Vec<&String> = wanted.iter().collect();
            assert_eq!(repo.blobs_within(prefix, &refs, 1 << 20).unwrap().len(), names.len(), "{prefix}");
            assert!(repo.blobs_within(prefix, &refs, 3).unwrap().is_empty(), "{prefix}: over the size limit");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cat_file_answers_that_end_early_are_errors_not_panics() {
        let a = "a.py".to_string();
        let b = "b.py".to_string();
        let wanted = [&a, &b];
        let oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        let whole = format!("{oid} blob 1\nx\n{oid} blob 2\nyz\n");
        let found = parse_batch(whole.as_bytes(), &wanted).unwrap();
        assert_eq!(found, [(a.clone(), b"x".to_vec()), (b.clone(), b"yz".to_vec())]);
        // The body's newline missing, then the next header: used to index past the end.
        for cut in [format!("{oid} blob 1\nx"), format!("{oid} blob 1\nx\n"), format!("{oid} blob 1\nx\n{oid} blob 2\ny"), String::new()] {
            let err = parse_batch(cut.as_bytes(), &wanted).unwrap_err();
            assert!(err.contains("ended before"), "{cut:?}: {err}");
        }
        // A missing object is left out; a request with spaces still reads as missing.
        let missing = format!("HEAD:a b missing\n{oid} blob 1\nq\n");
        let found = parse_batch(missing.as_bytes(), &wanted).unwrap();
        assert_eq!(found, [(b.clone(), b"q".to_vec())]);
        assert!(parse_batch(b"garbage\n", &wanted).unwrap_err().contains("unexpected header"));
        assert_eq!(batch_header("HEAD:x blob missing").unwrap(), Header::Absent, "a path named `x blob` is no object");
        assert_eq!(batch_header(&format!("{oid} tree 30")).unwrap(), Header::Object { kind: "tree", size: 30 });
    }

    /// An untracked file an exclude rule matches is ignored; a tracked one
    /// never is, and a name with glob characters is matched as itself. A
    /// change only in the index is a change; a tracked file as HEAD has it is unchanged.
    #[test]
    fn path_states_take_the_path_literally() {
        let dir = std::env::temp_dir().join(format!("mt-git-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("gen")).unwrap();
        std::fs::create_dir_all(dir.join("app").join("[id]")).unwrap();
        std::fs::create_dir_all(dir.join("app").join("d")).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::write(dir.join(".gitignore"), "gen/\napp/[[]id]/*.ts\n").unwrap();
        for f in ["gen/kept.py", "gen/new.py", "plain.py", "app/[id]/page.ts", "app/d/page.ts"] {
            std::fs::write(dir.join(f), "x = 1\n").unwrap();
        }
        git(&["init", "-q", "-b", "main"]);
        git(&["add", ".gitignore", "plain.py", "app/d/page.ts"]);
        git(&["add", "-f", "gen/kept.py"]);
        git(&["commit", "-q", "--no-verify", "-m", "one"]);
        std::fs::write(dir.join("gen").join("kept.py"), "x = 2\n").unwrap();
        std::fs::write(dir.join("staged.py"), "x = 1\n").unwrap();
        git(&["add", "staged.py"]);
        std::fs::write(dir.join("new.py"), "x = 1\n").unwrap();
        let repo = Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let paths = ["gen/new.py", "gen/kept.py", "plain.py", "app/[id]/page.ts", "app/d/page.ts", "staged.py", "new.py", "gone.py"];
        let seen = paths.map(|p| repo.path_state(p).unwrap());
        let changed = |name: &str, added| PathState::Changed { name: name.into(), added };
        let (ignored, unchanged) = (PathState::Ignored, PathState::Unchanged);
        let expected = [
            ignored.clone(),
            changed("gen/kept.py", false),
            unchanged.clone(),
            ignored,
            unchanged.clone(),
            changed("staged.py", true),
            PathState::Untracked("new.py".into()),
            unchanged,
        ];
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seen, expected, "{paths:?}: `[id]` is no class");
    }

    /// One `ls-files -t` splits into tracked and untracked (`? `) paths, as
    /// `ls_index` and `ls_untracked` list them: an untracked file in build
    /// output (`bin/` next to a .NET project) is in the untracked list,
    /// where the listing drops it, and a tracked one there stays tracked.
    #[test]
    fn tracked_and_untracked_come_apart_from_one_listing() {
        let dir = std::env::temp_dir().join(format!("mt-git-ls-t-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        for f in ["App.csproj", "bin/kept.py", "src/a.py", ".gitignore"] {
            std::fs::write(dir.join(f), if f == ".gitignore" { "*.log\n" } else { "x = 1\n" }).unwrap();
        }
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "--no-verify", "-m", "one"]);
        for f in ["bin/out.py", "src/new.py", "src/run.log"] {
            std::fs::write(dir.join(f), "x = 2\n").unwrap();
        }
        let repo = Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let (tracked, untracked) = repo.ls_tracked_and_untracked().unwrap();
        let (index, others) = (repo.ls_index().unwrap(), repo.ls_untracked().unwrap());
        let kept: Vec<&String> = untracked.iter().filter(|p| !crate::change::is_build_output(&dir, p)).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tracked, [".gitignore", "App.csproj", "bin/kept.py", "src/a.py"]);
        assert_eq!(untracked, ["bin/out.py", "src/new.py"], "the ignored log is in neither");
        assert_eq!((tracked.clone(), untracked.clone()), (index, others));
        assert_eq!(kept, ["src/new.py"], "build output dropped");
    }

    /// git runs with `LC_ALL=C` and no `LANGUAGE`, so its messages are the
    /// English ones matched here; an alias's shell shows the environment it gets.
    #[test]
    fn git_runs_in_the_c_locale() {
        let repo = Git { exe: PathBuf::from("git"), repo: std::env::temp_dir(), safe: false };
        let out = repo.cmd().args(["-c", "alias.locale=!echo \"$LC_ALL/${LANGUAGE-unset}\"", "locale"]).run().unwrap();
        assert!(out.ok(), "{}", out.stderr_text());
        assert_eq!(out.stdout_text().trim(), "C/unset");
    }

    /// A rename on disk that changes only the letter case (`Mod.py` to
    /// `mod.py`), then an edit: on Windows git still tracks the file as
    /// `Mod.py`, changed (an exact pathspec used to find nothing, so
    /// "unchanged"); elsewhere `mod.py` is a new file next to a deleted one.
    #[test]
    fn a_rename_that_changes_only_the_letter_case_is_a_change() {
        let dir = std::env::temp_dir().join(format!("mt-git-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::write(dir.join("Mod.py"), "x = 1\n").unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "Mod.py"]);
        git(&["commit", "-q", "--no-verify", "-m", "one"]);
        std::fs::rename(dir.join("Mod.py"), dir.join("mod.py")).unwrap();
        std::fs::write(dir.join("mod.py"), "x = 2\n").unwrap();
        let repo = Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let seen = repo.path_state("mod.py").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let expected = if CASE_BLIND_PATHS { PathState::Changed { name: "Mod.py".into(), added: false } } else { PathState::Untracked("mod.py".into()) };
        assert_eq!(seen, expected);
    }

    #[test]
    fn the_status_header_tells_whether_head_has_a_commit() {
        assert!(has_head_of(b"## main...origin/main\0 M a.py\0"));
        assert!(has_head_of(b"## HEAD (no branch)\0"));
        assert!(!has_head_of(b"## No commits yet on main\0A  a.py\0"));
        assert!(!has_head_of(b"## Initial commit on master\0"));
        assert!(has_head_of(b""), "no header: assumed");
        assert_eq!(path_state_of(b"## No commits yet on main\0", "a.py"), PathState::Unchanged, "the header is no entry");
        assert_eq!(path_state_of(b"## main\0A  a.py\0", "a.py"), PathState::Changed { name: "a.py".into(), added: true });
    }

    #[test]
    fn a_patch_says_which_file_is_binary() {
        assert!(binary_in_patch("diff --git a/x.py b/x.py\nindex 1..2 100644\nBinary files a/x.py and b/x.py differ\n"));
        assert!(binary_in_patch("diff --git a/x.py b/x.py\nnew file mode 100644\nBinary files /dev/null and b/x.py differ\r\n"));
        assert!(!binary_in_patch("diff --git a/x.py b/x.py\ndeleted file mode 100644\nBinary files a/x.py and /dev/null differ\n"));
        assert!(!binary_in_patch("diff --git a/x.py b/x.py\n@@ -1 +1 @@\n-Binary files a and b differ\n+x\n"));
    }

    #[test]
    fn status_entries_give_the_state_and_the_name() {
        let state = |out: &[u8]| path_state_of(out, "src/a.py");
        assert_eq!(state(b""), PathState::Unchanged);
        assert_eq!(state(b"!! src/\0"), PathState::Ignored, "an ignored folder stands for its file");
        assert_eq!(state(b"?? src/a.py\0"), PathState::Untracked("src/a.py".into()));
        assert_eq!(state(b" M src/A.py\0"), PathState::Changed { name: "src/A.py".into(), added: false }, "the index's name");
        assert_eq!(state(b"M  src/A.py\0?? src/a.py\0"), PathState::Untracked("src/a.py".into()), "the exact name wins");
        assert_eq!(state(b"D  src/a.py\0?? src/a.py\0"), PathState::Untracked("src/a.py".into()), "after git rm --cached: the file on disk");
        assert_eq!(state(b"AM src/a.py\0"), PathState::Changed { name: "src/a.py".into(), added: true });
        assert_eq!(state(b" A src/a.py\0"), PathState::Changed { name: "src/a.py".into(), added: false }, "intent to add: diffed alone");
        assert_eq!(state(b"M\0 M\0"), PathState::Unchanged, "entries without a name are skipped");
    }

    #[test]
    fn safe_directory_names_the_folder_that_holds_dot_git() {
        let dir = std::env::temp_dir().join(format!("mt-git-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("top").join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("top").join("sub").join("deep")).unwrap();
        assert_eq!(trusted_top(&dir.join("top").join("sub").join("deep")), dir.join("top"));
        assert_eq!(trusted_top(&dir.join("top")), dir.join("top"));
        // A linked work tree has a `.git` file.
        std::fs::create_dir_all(dir.join("wt").join("a")).unwrap();
        std::fs::write(dir.join("wt").join(".git"), "gitdir: x\n").unwrap();
        assert_eq!(trusted_top(&dir.join("wt").join("a")), dir.join("wt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// In a shallow clone the missing merge base is missing history, not
    /// unrelated histories: the error says to fetch more.
    #[test]
    fn merge_base_in_a_shallow_clone_says_to_fetch_more_history() {
        let dir = std::env::temp_dir().join(format!("usta-mt-git-shallow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("origin")).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"])
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let origin = dir.join("origin");
        git(&origin, &["init", "-q", "-b", "main"]);
        for m in ["one", "two"] {
            git(&origin, &["commit", "-q", "--allow-empty", "--no-verify", "-m", m]);
        }
        git(&origin, &["branch", "x"]);
        git(&origin, &["checkout", "-q", "-b", "y"]);
        git(&origin, &["commit", "-q", "--allow-empty", "--no-verify", "-m", "y"]);
        git(&origin, &["checkout", "-q", "x"]);
        git(&origin, &["commit", "-q", "--allow-empty", "--no-verify", "-m", "x"]);
        let url = format!("file://{}", origin.to_string_lossy().replace('\\', "/"));
        git(&dir, &["clone", "-q", "--depth", "1", "--no-single-branch", &url, "shallow"]);
        let repo = Git { exe: PathBuf::from("git"), repo: dir.join("shallow"), safe: false };
        let err = repo.merge_base("origin/x", "origin/y").unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("shallow clone: fetch more history"), "{err}");
    }

    /// `rev-parse --end-of-options` needs git 2.30: an older git used to fail
    /// `--range` with "not a commit in this clone", which names the wrong cause.
    #[test]
    fn git_older_than_2_30_is_refused_by_name() {
        assert_eq!(parse_version("git version 2.47.1.windows.2\n"), Some((2, 47)));
        assert_eq!(parse_version("git version 2.39.3 (Apple Git-146)"), Some((2, 39)));
        assert_eq!(parse_version("git version 3.0.0"), Some((3, 0)));
        assert_eq!(parse_version("not git"), None);
        assert_eq!(parse_version("git version x"), None);
        assert_eq!(too_old("git version 2.29.2").as_deref(), Some("git 2.29 is too old: modern-tara needs git 2.30 or newer"));
        assert!(too_old("git version 1.9.5").is_some_and(|m| m.starts_with("git 1.9 is too old")));
        for ok in ["git version 2.30.0", "git version 2.34.1", "git version 3.1.0", "unreadable"] {
            assert_eq!(too_old(ok), None, "{ok}");
        }
        // The git these tests run with passes.
        check_version(Path::new("git")).unwrap();
    }

    #[test]
    fn hunk_header_forms() {
        assert_eq!(parse_hunk("@@ -1 +1 @@"), Some((1, 1, 1)));
        assert_eq!(parse_hunk("@@ -10,0 +11,4 @@ ctx"), Some((0, 11, 4)));
        assert_eq!(parse_hunk("@@ -3,2 +2,0 @@"), Some((2, 2, 0)));
        assert_eq!(parse_hunk("@@ junk"), None);
    }

    #[test]
    fn a_symlink_has_no_changed_lines() {
        let hunk = "--- a/x.py\n+++ b/x.py\n@@ -1 +1 @@\n-old\n+new\n";
        let lines = |head: &str| parse_diff(&format!("diff --git a/x.py b/x.py\n{head}\n{hunk}")).len();
        assert_eq!(["index 1..2 120000", "new file mode 120000\nindex 0..2"].map(lines), [0, 0]);
        assert_eq!(["index 1..2 100644", "new file mode 100644\nindex 0..2"].map(lines), [1, 1]);
        // A link that becomes a file, then a file: the state does not leak.
        let typed = format!(
            "diff --git a/x.py b/x.py\ndeleted file mode 120000\n--- a/x.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\ndiff --git a/x.py b/x.py\nnew file mode 100644\n{hunk}"
        );
        assert_eq!(parse_diff(&typed).len(), 1);
    }
}
