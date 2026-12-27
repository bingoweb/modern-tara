//! What changed and where file contents come from: a git revision, the index,
//! the work tree, or a plain folder. Stacks only see this through `Change`.

use crate::git::Git;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Never copied or listed: dependencies, VCS data, caches. Build output
/// (`target/`, `bin/`, `obj/`) is skipped only next to its manifest and when
/// git does not track it, so `src/bin/*.rs` stays a source.
pub const SKIP_DIRS: [&str; 12] =
    [".git", "node_modules", ".venv", "venv", "__pycache__", ".ruff_cache", ".mypy_cache", ".pytest_cache", ".tox", ".vs", ".next", ".turbo"];

/// Larger files are neither copied nor scanned.
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

/// A repository of at most this many files is copied whole where an analysis
/// needs types from other files, so none can be missing unnoticed.
pub const WHOLE: usize = 10_000;

/// How many threads write a large temp copy.
const WRITERS: usize = 8;

/// The index side of a blob spec: `:0:<path>`. A bare `:` would read a
/// path such as `0:a.py` as stage 0 of `a.py`.
const INDEX: &str = ":0:";

#[derive(Clone)]
pub enum Source {
    /// `git show <rev>:<path>`, through one cat-file batch.
    Rev(Git, String),
    /// The index (`--staged`).
    Index(Git),
    /// Files on disk, listed by git (tracked plus untracked, not ignored).
    WorkTree(Git),
    /// Files on disk in a folder that is not a git repository.
    Dir,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lines {
    All,
    /// Inclusive, 1-based, sorted.
    Ranges(Vec<(u32, u32)>),
}

impl Lines {
    pub fn contains(&self, line: u32) -> bool {
        match self {
            Lines::All => true,
            Lines::Ranges(ranges) => ranges.iter().any(|&(a, b)| line >= a && line <= b),
        }
    }
    pub fn count(&self) -> Option<u64> {
        match self {
            Lines::All => None,
            Lines::Ranges(r) => Some(r.iter().map(|&(a, b)| u64::from(b.saturating_sub(a)) + 1).sum()),
        }
    }
}

pub struct Change {
    pub root: PathBuf,
    pub source: Source,
    pub files: BTreeMap<String, Lines>,
    /// The `change` object of the JSON report.
    pub describe: serde_json::Value,
    /// Changed files the temp copy cannot hold (see [`Change::unholdable`]),
    /// with the reason; set before the stacks run. [`Change::materialize`]
    /// never writes them, and the caller reports them unscanned.
    pub unholdable: BTreeMap<String, String>,
    /// Changed files a [`Change::materialize`] could not write, with the error.
    copy_failures: Mutex<BTreeMap<String, String>>,
    listing: OnceLock<Result<Vec<String>, String>>,
    /// `hook`: for files on disk, [`Change::exists`] and [`Change::nearest`]
    /// look at the folders on the way instead of listing the repository,
    /// and a listing that is still needed comes from one `git ls-files`.
    pub on_disk: bool,
    /// The folders [`Change::exists`] and [`Change::nearest`] read, by repo-relative path.
    disk_names: Mutex<HashMap<String, Vec<(String, bool)>>>,
    /// In-memory patch overlay; reads of every other path keep the scanned source.
    overrides: HashMap<String, Vec<u8>>,
}

impl Change {
    pub fn new(root: PathBuf, source: Source, files: BTreeMap<String, Lines>, describe: serde_json::Value) -> Change {
        Change {
            root,
            source,
            files,
            describe,
            unholdable: BTreeMap::new(),
            copy_failures: Mutex::default(),
            listing: OnceLock::new(),
            on_disk: false,
            disk_names: Mutex::default(),
            overrides: HashMap::new(),
        }
    }

    /// A change whose listing is `listing` (tests: a source no OS can hold on disk).
    #[cfg(test)]
    pub fn with_listing(root: PathBuf, source: Source, files: BTreeMap<String, Lines>, listing: Vec<String>) -> Change {
        let change = Change::new(root, source, files, serde_json::json!({}));
        let _ = change.listing.set(Ok(listing));
        change
    }

    /// Recheck patched bytes with the same revision, pins and dependency lookup.
    /// In particular a Python hook still needs no repository listing.
    pub fn patched(&self, bytes: HashMap<String, Vec<u8>>) -> Change {
        let mut copy = Change::new(self.root.clone(), self.source.clone(), self.files.clone(), self.describe.clone());
        copy.on_disk = self.on_disk;
        copy.unholdable.clone_from(&self.unholdable);
        if let Some(listing) = self.listing.get() {
            let _ = copy.listing.set(listing.clone());
        }
        copy.overrides = bytes;
        copy
    }

    /// Whether this is a [`Change::patched`] one.
    pub fn is_patched(&self) -> bool {
        !self.overrides.is_empty()
    }

    /// The symlinks git tracks in the source.
    pub fn symlinks(&self) -> Result<HashSet<String>, String> {
        match &self.source {
            Source::Rev(g, rev) => g.symlinks(Some(rev)),
            Source::Index(g) | Source::WorkTree(g) => g.symlinks(None),
            Source::Dir => Ok(HashSet::new()),
        }
    }

    /// Every file the source holds (repo-relative, `/`), skip dirs left out.
    pub fn listing(&self) -> Result<&[String], String> {
        let result = self.listing.get_or_init(|| {
            let mut all = match &self.source {
                Source::Rev(g, rev) => g.ls_tree(rev)?,
                Source::Index(g) => g.ls_index()?,
                Source::WorkTree(g) => {
                    let (mut v, untracked) = if self.on_disk { g.ls_tracked_and_untracked()? } else { (g.ls_index()?, g.ls_untracked()?) };
                    v.extend(untracked.into_iter().filter(|p| !is_build_output(&self.root, p)));
                    v.retain(|p| self.root.join(p).is_file());
                    v
                }
                Source::Dir => walk(&self.root),
            };
            all.retain(|p| !in_skip_dir(p));
            all.sort();
            all.dedup();
            Ok(all)
        });
        result.as_deref().map_err(Clone::clone)
    }

    /// Contents of `paths`; unreadable or oversized files are left out.
    pub fn read(&self, paths: &[String]) -> Result<HashMap<String, Vec<u8>>, String> {
        let mut found = HashMap::new();
        self.each_within(paths, MAX_FILE_BYTES, |path, bytes| {
            found.insert(path, bytes);
        })?;
        Ok(found)
    }

    /// The contents of those of the `paths` that are readable and have at most
    /// `max` bytes, one after another.
    fn each_within(&self, paths: &[String], max: usize, mut each: impl FnMut(String, Vec<u8>)) -> Result<(), String> {
        let (over, plain): (Vec<&String>, Vec<&String>) = paths.iter().partition(|p| self.overrides.contains_key(*p));
        for path in over {
            if let Some(bytes) = self.overrides.get(path).filter(|b| b.len() <= max) {
                each(path.clone(), bytes.clone());
            }
        }
        match &self.source {
            Source::Rev(g, rev) => g.each_blob(&format!("{rev}:"), &plain, max, each),
            Source::Index(g) => g.each_blob(INDEX, &plain, max, each),
            Source::WorkTree(_) | Source::Dir => {
                for path in plain {
                    let Some(full) = safe_join(&self.root, path) else { continue };
                    let fits = fs::metadata(&full).is_ok_and(|m| m.is_file() && usize::try_from(m.len()).is_ok_and(|n| n <= max));
                    if let Some(bytes) = fits.then(|| fs::read(&full).ok()).flatten().filter(|b| b.len() <= max) {
                        each(path.clone(), bytes);
                    }
                }
                Ok(())
            }
        }
    }

    /// The `paths` no stack can copy: missing, unreadable or over
    /// [`MAX_FILE_BYTES`] (sizes only, no contents read).
    pub fn unreadable(&self, paths: &[String]) -> Result<Vec<String>, String> {
        let refs: Vec<&String> = paths.iter().collect();
        let ok: Vec<&String> = match &self.source {
            Source::Rev(g, rev) => g.blobs_within(&format!("{rev}:"), &refs, MAX_FILE_BYTES)?,
            Source::Index(g) => g.blobs_within(INDEX, &refs, MAX_FILE_BYTES)?,
            Source::WorkTree(_) | Source::Dir => refs
                .iter()
                .copied()
                .filter(|p| {
                    safe_join(&self.root, p)
                        .and_then(|full| fs::metadata(full).ok())
                        .is_some_and(|m| m.is_file() && usize::try_from(m.len()).is_ok_and(|n| n <= MAX_FILE_BYTES))
                })
                .collect(),
        };
        let ok: std::collections::HashSet<&String> = ok.into_iter().collect();
        Ok(paths.iter().filter(|p| !ok.contains(p)).cloned().collect())
    }

    pub fn read_text(&self, path: &str) -> Option<String> {
        let mut m = self.read(&[path.to_string()]).ok()?;
        m.remove(path).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn exists(&self, path: &str) -> bool {
        if self.reads_folders() {
            return !in_skip_dir(path) && self.names_in(parent(path)).iter().any(|(n, file)| *file && n == file_name(path));
        }
        self.listing().is_ok_and(|l| l.binary_search_by(|p| p.as_str().cmp(path)).is_ok())
    }

    /// The nearest file named `name` in `dir` or above: the exact name first,
    /// then one in another letter case (ASCII).
    pub fn nearest(&self, dir: &str, name: &str) -> Option<String> {
        if self.reads_folders() {
            return ancestors(dir).into_iter().find_map(|d| {
                if in_skip_dir(&join(&d, name)) {
                    return None;
                }
                let names = self.names_in(&d);
                let files = || names.iter().filter(|(_, file)| *file).map(|(n, _)| n);
                files().find(|n| *n == name).or_else(|| files().find(|n| n.eq_ignore_ascii_case(name))).map(|n| join(&d, n))
            });
        }
        let listing = self.listing().ok()?;
        ancestors(dir).into_iter().find_map(|d| {
            let candidate = join(&d, name);
            if let Ok(i) = listing.binary_search(&candidate) {
                return Some(listing[i].clone());
            }
            let prefix = if d.is_empty() { String::new() } else { format!("{d}/") };
            listing.iter().find(|p| p.len() == candidate.len() && p.starts_with(&prefix) && p.eq_ignore_ascii_case(&candidate)).cloned()
        })
    }

    /// Whether [`Change::exists`] and [`Change::nearest`] read the folders on disk ([`Change::on_disk`]).
    fn reads_folders(&self) -> bool {
        self.on_disk && matches!(self.source, Source::WorkTree(_) | Source::Dir)
    }

    /// The entries of the folder `dir` (repo-relative, "" the root), each
    /// with whether it is a file (a link followed); read once. A folder that
    /// cannot be read has none.
    fn names_in(&self, dir: &str) -> Vec<(String, bool)> {
        let mut seen = self.disk_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.entry(dir.to_string())
            .or_insert_with(|| {
                let full = if dir.is_empty() { Some(self.root.clone()) } else { safe_join(&self.root, dir) };
                let entries = full.and_then(|f| fs::read_dir(f).ok());
                entries
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| {
                        let file = e.file_type().is_ok_and(|t| if t.is_symlink() { fs::metadata(e.path()).is_ok_and(|m| m.is_file()) } else { t.is_file() });
                        (e.file_name().to_string_lossy().into_owned(), file)
                    })
                    .collect()
            })
            .clone()
    }

    /// Writes `paths` under `dest` keeping their relative layout. Returns how
    /// many were written. [`Change::unholdable`] files and names this OS
    /// cannot create are never written; a changed file that fails to write
    /// is kept in [`Change::copy_failures`] (the caller reports it unscanned),
    /// any other file the copy cannot take is left out. `Err` only when the
    /// contents cannot be read.
    pub fn materialize(&self, dest: &Path, paths: &[String]) -> Result<usize, String> {
        self.materialize_within(dest, paths, MAX_FILE_BYTES)
    }

    /// [`Change::materialize`] for files of up to `max` bytes, written by
    /// [`WRITERS`] threads when they are many.
    pub fn materialize_within(&self, dest: &Path, paths: &[String], max: usize) -> Result<usize, String> {
        let wanted: Vec<String> = paths.iter().filter(|p| !self.unholdable.contains_key(*p) && invalid_name(p).is_none()).cloned().collect();
        let write = &|path: String, bytes: Vec<u8>| {
            let Some(target) = safe_join(dest, &path) else { return false };
            let wrote = match target.parent() {
                Some(parent) => fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display())),
                None => Ok(()),
            }
            .and_then(|()| fs::write(&target, bytes).map_err(|e| format!("{}: {e}", target.display())));
            match wrote {
                Ok(()) => return true,
                Err(e) if self.files.contains_key(&path) => {
                    self.copy_failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(path).or_insert(e);
                }
                Err(_) => {}
            }
            false
        };
        if wanted.len() < WRITERS * 4 {
            let mut written = 0;
            self.each_within(&wanted, max, |path, bytes| written += usize::from(write(path, bytes)))?;
            return Ok(written);
        }
        // Creating a file takes far longer than reading its contents. Paths that
        // only case tells apart go to one writer, so the last one stays.
        std::thread::scope(|s| {
            let (queues, writers): (Vec<_>, Vec<_>) = (0..WRITERS)
                .map(|_| {
                    let (queue, files) = std::sync::mpsc::sync_channel::<(String, Vec<u8>)>(4);
                    (queue, s.spawn(move || files.into_iter().map(|(path, bytes)| usize::from(write(path, bytes))).sum::<usize>()))
                })
                .unzip();
            let read = self.each_within(&wanted, max, |path, bytes| {
                let mut hasher = DefaultHasher::new();
                fold_case(&path).hash(&mut hasher);
                let writer = usize::try_from(hasher.finish() % WRITERS as u64).unwrap_or_default();
                // A queue closes only when its writer panicked, which the join tells.
                let _ = queues[writer].send((path, bytes));
            });
            drop(queues);
            let written = writers.into_iter().map(|w| w.join().map_err(|_| "a writer of the temp copy panicked".to_string())).sum::<Result<usize, String>>()?;
            read.map(|()| written)
        })
    }

    /// Changed files some [`Change::materialize`] could not write, with the error.
    pub fn copy_failures(&self) -> BTreeMap<String, String> {
        self.copy_failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// The changed files the temp copy cannot hold, with the reason: a name
    /// this OS cannot create (`a:b.py` on Windows), or, when the copy's file
    /// system ignores letter case (`folds_case`), a path that only case tells
    /// apart from another file or folder of the source (`Mod.py` and
    /// `mod.py`): both would land in one file.
    pub fn unholdable(&self, folds_case: bool) -> Result<BTreeMap<String, String>, String> {
        let mut out = BTreeMap::new();
        for f in self.files.keys() {
            if let Some(why) = invalid_name(f) {
                out.insert(f.clone(), format!("{why}: not copied"));
            }
        }
        if !folds_case {
            return Ok(out);
        }
        let listing = self.listing()?;
        let mut paths: HashMap<String, Vec<&str>> = HashMap::new();
        let mut dirs: HashMap<String, &str> = HashMap::new();
        for p in listing.iter().chain(self.files.keys()) {
            let same = paths.entry(fold_case(p)).or_default();
            if !same.contains(&p.as_str()) {
                same.push(p);
            }
            let mut dir = parent(p);
            while !dir.is_empty() {
                dirs.entry(fold_case(dir)).or_insert(dir);
                dir = parent(dir);
            }
        }
        for f in self.files.keys() {
            if out.contains_key(f) {
                continue;
            }
            let folded = fold_case(f);
            let other = paths.get(&folded).and_then(|same| same.iter().find(|p| **p != f.as_str()).copied()).or_else(|| dirs.get(&folded).copied());
            let ancestor =
                || ancestors(parent(f)).into_iter().filter(|d| !d.is_empty()).find_map(|d| paths.get(&fold_case(&d)).and_then(|s| s.first().copied()));
            if let Some(other) = other.or_else(ancestor) {
                out.insert(f.clone(), format!("same path as {other} but for letter case, which this file system does not tell apart: not copied"));
            }
        }
        Ok(out)
    }

    /// Changed files of one stack.
    pub fn files_of(&self, stack: &str) -> Vec<String> {
        self.files.keys().filter(|p| crate::stacks::takes(stack, p)).cloned().collect()
    }

    /// The changed file a tool means by `file`: `file` itself when git has it, or, where paths
    /// ignore letter case, the one git spells differently (`#[path = "Foo.rs"]`
    /// or `<Compile Include="Src/Foo.cs">` for `src/foo.cs`).
    pub fn listed_name(&self, file: String) -> String {
        if !CASE_BLIND_PATHS || self.files.contains_key(&file) || self.exists(&file) {
            return file;
        }
        let key = fold_case(&file);
        self.files.keys().find(|f| fold_case(f) == key).cloned().unwrap_or(file)
    }

    /// Listing entries under `dir` ("" = root) passing `keep`.
    pub fn under(&self, dir: &str, keep: impl Fn(&str) -> bool) -> Vec<String> {
        let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
        self.listing().map_or_default(|l| l.iter().filter(|p| p.starts_with(&prefix) && keep(p)).cloned().collect())
    }
}

/// What a tool counts as a line break besides `\n`; every tool counts `\n`,
/// and `\r\n` as one break. git counts `\n` alone. Which tool counts what:
/// [`crate::stacks::line_breaks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineBreaks {
    /// `\n` only.
    Lf,
    /// Also a lone `\r`.
    Cr,
    /// Also a lone `\r` and form feed.
    CrFf,
    /// Also a lone `\r`, U+2028 and U+2029.
    CrLsPs,
    /// Also a lone `\r`, U+0085, U+2028 and U+2029.
    CrNelLsPs,
}

impl LineBreaks {
    /// Whether `c` (not part of a `\r\n`) ends a line here, `\n` aside.
    fn extra(self, c: char) -> bool {
        match c {
            '\r' => self != LineBreaks::Lf,
            '\u{c}' => self == LineBreaks::CrFf,
            '\u{2028}' | '\u{2029}' => matches!(self, LineBreaks::CrLsPs | LineBreaks::CrNelLsPs),
            '\u{85}' => self == LineBreaks::CrNelLsPs,
            _ => false,
        }
    }
}

/// The git line (`\n`-counted, 1-based) each line a tool with `breaks`
/// counts in `text` starts on: `starts[tool_line - 1]`. `None` when the text
/// holds no break besides git's, so every tool line already is a git line.
pub fn git_line_starts(text: &str, breaks: LineBreaks) -> Option<Vec<u32>> {
    let mut chars = text.chars().peekable();
    let mut extra = false;
    let mut git = 1u32;
    let mut starts = vec![1u32];
    while let Some(c) = chars.next() {
        if c == '\n' {
            git = git.saturating_add(1);
            starts.push(git);
        } else if c == '\r' && chars.peek() == Some(&'\n') {
            // One break for every tool, counted at its `\n`.
        } else if breaks.extra(c) {
            extra = true;
            starts.push(git);
        }
    }
    extra.then_some(starts)
}

/// `tool_line` (1-based) as a git line, from [`git_line_starts`]; a line
/// past the end keeps its distance from the last one, 0 (unknown) stays 0.
pub fn to_git_line(starts: &[u32], tool_line: u32) -> u32 {
    let Some(index) = tool_line.checked_sub(1).and_then(|i| usize::try_from(i).ok()) else { return 0 };
    if let Some(&git) = starts.get(index) {
        return git;
    }
    let beyond = u32::try_from(index + 1 - starts.len()).unwrap_or(u32::MAX);
    starts.last().copied().unwrap_or(1).saturating_add(beyond)
}

/// The text a tool reads from `bytes`: UTF-16 by its BOM, else UTF-8 (invalid
/// bytes replaced, which never adds or removes a line break).
pub fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|&pair| word(pair)).collect::<Vec<u16>>());
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

pub fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or_default(|(_, e)| e.to_ascii_lowercase())
}

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Parent directory of a repo-relative path ("" at the root).
pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

/// `dir` and its ancestors up to the root (""), nearest first.
pub fn ancestors(dir: &str) -> Vec<String> {
    let mut out = vec![dir.to_string()];
    let mut cur = dir;
    while !cur.is_empty() {
        cur = parent(cur);
        out.push(cur.to_string());
    }
    out
}

pub fn in_skip_dir(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    parts.iter().any(|seg| SKIP_DIRS.iter().any(|s| seg.eq_ignore_ascii_case(s)))
}

/// `root/rel` when `rel` is a plain relative path (no `..`, no drive, no
/// root). On Windows a `:` (drive, alternate stream) or a `\` (a separator
/// there, a name character in git) is refused too; elsewhere both are name
/// characters.
pub fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let candidate = Path::new(rel);
    if rel.is_empty() || (cfg!(windows) && rel.contains([':', '\\'])) {
        return None;
    }
    candidate.components().all(|c| matches!(c, Component::Normal(_))).then(|| root.join(candidate))
}

/// Why `rel` (a git path, `/`-separated) cannot be created as a file on this
/// OS, or `None`. Windows refuses `< > : " \ | ? *` and control characters,
/// names ending in a dot or a space (it drops them, so the file would get
/// another name) and device names (`CON`, `NUL`, `COM1`, `LPT¹`, also with
/// an extension).
pub fn invalid_name(rel: &str) -> Option<String> {
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Some("not a plain relative path".into());
        }
        if !cfg!(windows) {
            continue;
        }
        if let Some(c) = seg.chars().find(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || c.is_ascii_control()) {
            return Some(format!("name not allowed on Windows (`{}`)", c.escape_default()));
        }
        if seg.ends_with(['.', ' ']) {
            return Some("name not allowed on Windows (ends with a dot or a space)".into());
        }
        let stem = seg.split('.').next().unwrap_or(seg).trim_end_matches(' ').to_ascii_uppercase();
        let numbered = stem.chars().count() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().last().is_some_and(|c| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'));
        if numbered || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
            return Some(format!("name not allowed on Windows (device name {stem})"));
        }
    }
    None
}

/// Whether a path names its file in any letter case: on Windows and macOS,
/// whose default file systems (NTFS, APFS) ignore case and where git sets
/// `core.ignorecase`.
pub const CASE_BLIND_PATHS: bool = cfg!(any(windows, target_os = "macos"));

/// `path` as a file system that ignores letter case compares it: every
/// character's simple uppercase (when that is one character), so `ı`, `i`
/// and `I` are one letter there and `ß` stays itself.
pub fn fold_case(path: &str) -> String {
    path.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

/// `path` below `dir`, compared component by component (case-insensitive),
/// so no byte offset from one string ever cuts the other.
pub fn strip_dir(path: &str, dir: &str) -> Option<String> {
    let p: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let d: Vec<&str> = dir.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if d.is_empty() || p.len() < d.len() {
        return None;
    }
    p.iter().zip(&d).all(|(a, b)| a.to_lowercase() == b.to_lowercase()).then(|| p[d.len()..].join("/"))
}

/// Resolves `a/../b` and `./` in a repo-relative path; `None` if it leaves the root.
pub fn normalize(rel: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    Some(out.join("/"))
}

/// `target/` next to a `Cargo.toml`, `bin/` or `obj/` next to a .NET project.
fn output_dir_of(parent: &Path, name: &str) -> bool {
    if name.eq_ignore_ascii_case("target") {
        return parent.join("Cargo.toml").is_file();
    }
    if name.eq_ignore_ascii_case("bin") || name.eq_ignore_ascii_case("obj") {
        return fs::read_dir(parent)
            .is_ok_and(|entries| entries.flatten().any(|e| matches!(extension(&e.file_name().to_string_lossy()).as_str(), "csproj" | "fsproj" | "vbproj")));
    }
    false
}

/// Whether an untracked path sits in a build output folder.
pub fn is_build_output(root: &Path, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    (0..parts.len().saturating_sub(1)).any(|i| output_dir_of(&root.join(parts[..i].join("/")), parts[i]))
}

/// Every file under `root`, skip dirs and build output pruned, repo-relative with `/`.
fn walk(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = join(&rel, &name);
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if !SKIP_DIRS.iter().any(|s| name.eq_ignore_ascii_case(s)) && !output_dir_of(&dir, &name) {
                    stack.push((entry.path(), child_rel));
                }
            } else if kind.is_file() {
                out.push(child_rel);
            }
        }
    }
    out
}

/// Most plain patterns one brace pattern may expand to.
pub const MAX_BRACE_EXPANSIONS: usize = 256;

/// Whether globs ignore letter case: on Windows (ASCII only), as its paths
/// do; elsewhere a path's case is part of its name.
pub const GLOB_IGNORES_CASE: bool = cfg!(windows);

/// Glob match on `/` paths: `**` as a whole segment spans segments, `*`,
/// `?` and `[...]` classes stay inside one (so `**.py` is `*.py`, as in
/// `.gitignore`); `{a,b}` is expanded first. ASCII case-insensitive on
/// Windows only ([`GLOB_IGNORES_CASE`]). A pattern over the expansion cap,
/// or one ending in `/`, matches nothing.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    Glob::new(pattern).is_ok_and(|g| g.matches(path))
}

/// A glob compiled once: braces expanded, every alternative split into
/// segments of tokens. Matching never re-parses the pattern and takes at
/// most (pattern length × path length) steps: no backtracking blow-up.
#[derive(Debug, Clone)]
pub struct Glob {
    alternatives: Vec<Vec<Segment>>,
}

#[derive(Debug, Clone)]
enum Segment {
    /// `**`: any number of whole segments.
    Any,
    Part(Vec<Token>),
}

#[derive(Debug, Clone)]
enum Token {
    Star,
    One,
    Class(Class),
    Char(char),
}

impl Glob {
    /// Errors when braces expand to more than [`MAX_BRACE_EXPANSIONS`]
    /// patterns, or when an alternative ends in `/` (it would match no file).
    pub fn new(pattern: &str) -> Result<Glob, String> {
        let mut alternatives = Vec::new();
        for plain in expand_braces(pattern)? {
            if plain.ends_with('/') {
                return Err(format!("`{plain}` ends with `/` and matches no file: write `{plain}**` for every file below it"));
            }
            alternatives.push(plain.split('/').filter(|seg| !seg.is_empty()).map(compile_segment).collect());
        }
        Ok(Glob { alternatives })
    }

    pub fn matches(&self, path: &str) -> bool {
        let segments: Vec<Vec<char>> = path.split('/').map(|seg| seg.chars().collect()).collect();
        self.alternatives.iter().any(|p| match_segments(p, &segments))
    }
}

fn compile_segment(seg: &str) -> Segment {
    if seg == "**" {
        return Segment::Any;
    }
    let chars: Vec<char> = seg.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => tokens.push(Token::Star),
            '?' => tokens.push(Token::One),
            // No closing `]` in the segment: the `[` is a plain character.
            '[' if let Some((class, used)) = parse_class(&chars[i + 1..]) => {
                tokens.push(Token::Class(class));
                i += used;
            }
            c => tokens.push(Token::Char(c)),
        }
        i += 1;
    }
    Segment::Part(tokens)
}

/// `{a,b}` alternation turned into plain patterns, nested braces and empty
/// alternatives included (`x{,.min}.js`). An unbalanced `{`, or a `{...}`
/// without a top-level comma, stays literal. More than
/// [`MAX_BRACE_EXPANSIONS`] results is an error.
pub fn expand_braces(pattern: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    for open in (0..chars.len()).filter(|&i| chars[i] == '{') {
        let Some((close, commas)) = brace_group(&chars, open) else { continue };
        if commas.is_empty() {
            continue;
        }
        let prefix: String = chars[..open].iter().collect();
        let suffix: String = chars[close + 1..].iter().collect();
        let mut bounds = vec![open];
        bounds.extend(&commas);
        bounds.push(close);
        let mut out: Vec<String> = Vec::new();
        for &[from, to] in bounds.array_windows() {
            let alternative: String = chars[from + 1..to].iter().collect();
            out.extend(expand_braces(&format!("{prefix}{alternative}{suffix}"))?);
            if out.len() > MAX_BRACE_EXPANSIONS {
                return Err(format!("more than {MAX_BRACE_EXPANSIONS} brace expansions"));
            }
        }
        return Ok(out);
    }
    Ok(vec![pattern.to_string()])
}

/// The matching `}` of the `{` at `open` and the top-level commas between them.
fn brace_group(chars: &[char], open: usize) -> Option<(usize, Vec<usize>)> {
    let mut depth = 0usize;
    let mut commas = Vec::new();
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, commas));
                }
            }
            ',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    None
}

/// Path segments against pattern segments: greedy, remembering only the
/// last `**` (where to resume and which path segment it has taken up to).
/// Every other segment takes exactly one path segment, so that one point is
/// all a retry needs.
fn match_segments(p: &[Segment], s: &[Vec<char>]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while si < s.len() {
        match p.get(pi) {
            Some(Segment::Any) => {
                pi += 1;
                resume = Some((pi, si));
            }
            Some(Segment::Part(tokens)) if match_part(tokens, &s[si]) => {
                pi += 1;
                si += 1;
            }
            _ => {
                let Some((after, taken)) = resume else { return false };
                pi = after;
                si = taken + 1;
                resume = Some((after, si));
            }
        }
    }
    p[pi..].iter().all(|seg| matches!(seg, Segment::Any))
}

/// One path segment against one pattern segment, the same way: only the last
/// `*` is remembered.
fn match_part(p: &[Token], s: &[char]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while si < s.len() {
        match p.get(pi) {
            Some(Token::Star) => {
                pi += 1;
                resume = Some((pi, si));
            }
            Some(token) if token_matches(token, s[si]) => {
                pi += 1;
                si += 1;
            }
            _ => {
                let Some((after, taken)) = resume else { return false };
                pi = after;
                si = taken + 1;
                resume = Some((after, si));
            }
        }
    }
    p[pi..].iter().all(|t| matches!(t, Token::Star))
}

fn token_matches(token: &Token, c: char) -> bool {
    match token {
        Token::Star | Token::One => true,
        Token::Class(class) => class.matches(c),
        Token::Char(want) => *want == c || (GLOB_IGNORES_CASE && want.eq_ignore_ascii_case(&c)),
    }
}

/// A parsed `[...]`: inclusive character ranges, maybe negated.
#[derive(Debug, Clone)]
struct Class {
    negated: bool,
    ranges: Vec<(char, char)>,
}

impl Class {
    fn matches(&self, c: char) -> bool {
        let inside = |x: char| self.ranges.iter().any(|&(a, b)| (a..=b).contains(&x));
        let hit = inside(c) || (GLOB_IGNORES_CASE && (inside(c.to_ascii_lowercase()) || inside(c.to_ascii_uppercase())));
        hit != self.negated
    }
}

/// The class whose `[` was just consumed (`rest` starts after it), and how
/// many characters of `rest` it used, its `]` included. `None` when there is
/// no closing `]` in the segment.
fn parse_class(rest: &[char]) -> Option<(Class, usize)> {
    let negated = matches!(rest.first(), Some('!' | '^'));
    let start = usize::from(negated);
    // A `]` first is a member, not the end.
    let search_from = if rest.get(start) == Some(&']') { start + 1 } else { start };
    let close = rest.iter().skip(search_from).position(|&c| c == ']')? + search_from;
    let body = &rest[start..close];
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i + 1] == '-' {
            ranges.push((body[i], body[i + 2]));
            i += 3;
        } else {
            ranges.push((body[i], body[i]));
            i += 1;
        }
    }
    Some((Class { negated, ranges }, close + 1))
}

pub fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_output_only_next_to_its_manifest() {
        let root = std::env::temp_dir().join(format!("mt-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (p, body) in [
            ("Cargo.toml", "[package]"),
            ("src/bin/tool.rs", "fn main() {}"),
            ("target/debug/out.rs", ""),
            ("lib/target/keep.rs", ""),
            ("app/App.csproj", "<Project />"),
            ("app/obj/x.cs", ""),
            ("app/bin/y.cs", ""),
            ("node_modules/m/i.js", ""),
        ] {
            let f = root.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
        let mut files = walk(&root);
        files.sort();
        assert_eq!(files, vec!["Cargo.toml", "app/App.csproj", "lib/target/keep.rs", "src/bin/tool.rs"]);
        assert!(is_build_output(&root, "target/debug/out.rs") && is_build_output(&root, "app/obj/x.cs"));
        assert!(!is_build_output(&root, "src/bin/tool.rs") && !is_build_output(&root, "lib/target/keep.rs"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lines_contain() {
        let l = Lines::Ranges(vec![(2, 4), (9, 9)]);
        assert!(!l.contains(1));
        assert!(l.contains(2) && l.contains(4) && l.contains(9));
        assert!(!l.contains(5));
        assert_eq!(l.count(), Some(4));
        assert!(Lines::All.contains(12345));
    }

    #[test]
    fn globs() {
        assert!(glob_match("demo-tool/src/*.rs", "demo-tool/src/main.rs"));
        assert!(!glob_match("demo-tool/src/*.rs", "demo-tool/src/sub/x.rs"));
        assert!(glob_match("**/*.rs", "a/b/c.rs"));
        assert!(glob_match("**/*.rs", "c.rs"));
        assert!(glob_match("src/?.cs", "src/a.cs"));
    }

    /// Letter case counts off Windows (`SRC/**` used to waive `src/` on
    /// Linux); on Windows, whose paths ignore it, ASCII case is ignored.
    #[test]
    fn glob_case_follows_the_os() {
        for (pattern, path) in [("SRC/?.CS", "src/a.cs"), ("SRC/**", "src/x/y.rs"), ("*.PY", "a.py"), ("[A-L].rs", "b.rs"), ("[a-l].rs", "B.rs")] {
            assert_eq!(glob_match(pattern, path), cfg!(windows), "{pattern} against {path}");
        }
        assert!(glob_match("src/**", "src/x/y.rs") && glob_match("[a-l].rs", "b.rs"));
        assert_eq!(!glob_match("[!a].rs", "A.rs"), cfg!(windows), "a negated class follows the same rule");
    }

    /// `src/` used to match nothing, silently: it is refused with the fix.
    #[test]
    fn glob_ending_in_a_slash_is_refused_with_a_hint() {
        let err = Glob::new("src/").unwrap_err();
        assert_eq!(err, "`src/` ends with `/` and matches no file: write `src/**` for every file below it");
        assert!(Glob::new("{lib,src/}").unwrap_err().contains("`src/`"), "every alternative is checked");
        assert!(!glob_match("src/", "src/a.py"));
        assert!(Glob::new("src/**").is_ok() && Glob::new("/src/*.py").is_ok());
    }

    /// `**` spans segments only as a whole segment; `**.py` is `*.py`, as in `.gitignore`.
    #[test]
    fn double_star_inside_a_segment_is_a_plain_star() {
        assert!(glob_match("**.py", "a.py"));
        assert!(!glob_match("**.py", "src/a.py"));
        assert!(glob_match("**/*.py", "src/a.py") && glob_match("src/**/x/**", "src/a/x/b/c"));
        assert!(glob_match("a/**", "a/b") && glob_match("a/**", "a"), "a trailing ** also takes no segment");
        assert!(!glob_match("a/**/b", "a/c") && glob_match("a/**/b", "a/b") && glob_match("a/**/b", "a/x/y/b"));
    }

    /// Many stars against a name that almost matches used to take time
    /// exponential in the number of stars (1.4 s to 68 s of a gate run).
    #[test]
    fn many_stars_take_linear_time() {
        let started = std::time::Instant::now();
        let stars = format!("{}c", "*a".repeat(16));
        assert!(!glob_match(&stars, &"a".repeat(60)));
        assert!(glob_match(&stars, &format!("{}c", "a".repeat(60))));
        let deep = ["a"; 60].join("/");
        let globstars = format!("{}/b", ["**/a"; 12].join("/"));
        assert!(!glob_match(&globstars, &deep));
        assert!(glob_match(&globstars, &format!("{deep}/b")));
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[test]
    fn glob_bracket_classes() {
        assert!(glob_match("tests/[a-l]*.test.js", "tests/alpha.test.js"));
        assert_eq!(glob_match("tests/[a-l]*.test.js", "tests/Lima.test.js"), cfg!(windows), "ranges ignore ASCII case on Windows only");
        assert!(!glob_match("tests/[a-l]*.test.js", "tests/mike.test.js"));
        assert!(glob_match("[abc].rs", "b.rs") && !glob_match("[abc].rs", "d.rs"));
        assert!(glob_match("[!_]*.py", "app.py") && !glob_match("[!_]*.py", "_private.py"));
        assert!(glob_match("[^_]*.py", "app.py") && !glob_match("[^_]*.py", "_private.py"));
        // A `]` right after `[`, `[!` or `[^` is a member.
        assert!(glob_match("[]a].rs", "].rs") && glob_match("[]a].rs", "a.rs") && !glob_match("[]a].rs", "b.rs"));
        assert!(glob_match("[!]a].rs", "b.rs") && !glob_match("[!]a].rs", "].rs"));
        assert!(glob_match("[^]a].rs", "b.rs") && !glob_match("[^]a].rs", "a.rs"));
        // `-` first or last is literal.
        assert!(glob_match("[-a].rs", "-.rs") && glob_match("[a-].rs", "-.rs") && !glob_match("[-a].rs", "b.rs"));
        assert!(glob_match("[a-c-e].rs", "-.rs") && glob_match("[a-c-e].rs", "e.rs") && glob_match("[a-c-e].rs", "b.rs") && !glob_match("[a-c-e].rs", "d.rs"));
        // A class matches one character, never `/`.
        assert!(!glob_match("a[/]b", "a/b") && !glob_match("a[!x]b", "a/b"));
        assert!(!glob_match("[a-z]", "ab"));
    }

    #[test]
    fn glob_literal_open_bracket() {
        assert!(glob_match("app/[id]/page.tsx", "app/i/page.tsx"), "still a class");
        assert!(!glob_match("app/[id]/page.tsx", "app/[id]/page.tsx"));
        assert!(glob_match("a[b.rs", "a[b.rs"), "no closing bracket: literal");
        assert!(glob_match("a[b/c]d.rs", "a[b/c]d.rs"), "a class never spans a segment");
        assert!(glob_match("[", "[") && !glob_match("[", "a"));
        assert!(glob_match("x[!", "x[!"));
    }

    #[test]
    fn glob_braces() {
        assert!(glob_match("*.{js,mjs}", "a.js") && glob_match("*.{js,mjs}", "a.mjs") && !glob_match("*.{js,mjs}", "a.cjs"));
        assert!(glob_match("{src,lib}/**/*.ts", "src/a/b/c.ts") && glob_match("{src,lib}/**/*.ts", "lib/c.ts"));
        assert!(!glob_match("{src,lib}/**/*.ts", "test/c.ts"));
        assert!(glob_match("{a,{b,c}}d", "ad") && glob_match("{a,{b,c}}d", "bd") && glob_match("{a,{b,c}}d", "cd") && !glob_match("{a,{b,c}}d", "dd"));
        assert!(glob_match("x{,.min}.js", "x.js") && glob_match("x{,.min}.js", "x.min.js") && !glob_match("x{,.min}.js", "x.max.js"));
        assert!(glob_match("{a/b,c}/d", "a/b/d") && glob_match("{a/b,c}/d", "c/d"));
        assert!(glob_match("{**/a,b}.rs", "x/y/a.rs") && glob_match("{**/a,b}.rs", "b.rs"));
        // No comma, or no closing brace: literal.
        assert!(glob_match("{a}.rs", "{a}.rs") && !glob_match("{a}.rs", "a.rs"));
        assert!(glob_match("{a,b.rs", "{a,b.rs") && !glob_match("{a,b.rs", "a.rs"));
        assert!(glob_match("a}.rs", "a}.rs"));
        assert!(glob_match("{{a,b}}.rs", "{a}.rs") && glob_match("{{a,b}}.rs", "{b}.rs"));
    }

    #[test]
    fn brace_expansion_lists_and_cap() {
        assert_eq!(expand_braces("a{b,c}d").unwrap(), vec!["abd", "acd"]);
        assert_eq!(expand_braces("{a,{b,c}}d").unwrap(), vec!["ad", "bd", "cd"]);
        assert_eq!(expand_braces("x{,.min}.js").unwrap(), vec!["x.js", "x.min.js"]);
        assert_eq!(expand_braces("{a}b").unwrap(), vec!["{a}b"]);
        assert_eq!(expand_braces("plain/*.rs").unwrap(), vec!["plain/*.rs"]);
        let exactly_256 = "{a,b}".repeat(8);
        assert_eq!(expand_braces(&exactly_256).unwrap().len(), 256);
        let over = "{a,b}".repeat(9);
        let err = expand_braces(&over).unwrap_err();
        assert!(err.contains("256"), "{err}");
        assert!(!glob_match(&over, "aaaaaaaaa"), "over the cap: no match");
        let huge = "{a,b}".repeat(40);
        assert!(expand_braces(&huge).is_err());
    }

    #[test]
    fn compiled_glob_matches_like_glob_match() {
        let g = Glob::new("{src,lib}/**/[!_]*.{js,mjs}").unwrap();
        for path in ["src/a.js", "lib/x/y/b.mjs", "lib/x/y/c.MJS", "src/_c.js", "app/a.js", "src/a.ts", "src"] {
            assert_eq!(g.matches(path), glob_match("{src,lib}/**/[!_]*.{js,mjs}", path), "{path}");
        }
        assert!(g.matches("src/a.js") && g.matches("lib/x/y/b.mjs") && !g.matches("src/_c.js") && !g.matches("app/a.js"));
        // One compiled glob serves many paths.
        let paths: Vec<String> = (0..2000).map(|i| format!("src/d{i}/f{i}.js")).collect();
        assert_eq!(paths.iter().filter(|p| g.matches(p)).count(), 2000);
        assert!(Glob::new(&"{a,b}".repeat(9)).unwrap_err().contains("256"));
        assert!(Glob::new(&"{a,b}".repeat(8)).is_ok());
    }

    #[test]
    fn is_glob_knows_all_four() {
        for p in ["*.rs", "a?.rs", "[ab].rs", "{a,b}.rs", "app/[id]/page.tsx"] {
            assert!(is_glob(p), "{p}");
        }
        assert!(!is_glob("src/main.rs"));
    }

    #[test]
    fn paths() {
        assert_eq!(normalize("./a/../b//c.rs").as_deref(), Some("b/c.rs"));
        assert_eq!(normalize("../x"), None);
        assert!(safe_join(Path::new("C:/t"), "../x").is_none());
        assert!(safe_join(Path::new("C:/t"), "a/b.rs").is_some());
        assert!(in_skip_dir("Node_Modules/a.js") && in_skip_dir("a/.git/x"));
        assert!(!in_skip_dir("src/bin/tool.rs") && !in_skip_dir("src/obj/x.cs") && !in_skip_dir("target/x.rs"));
        assert_eq!(strip_dir("C:/Users/x/mt-rev-ş/İİ.py", "c:\\users\\x\\MT-REV-ş").as_deref(), Some("İİ.py"));
        assert_eq!(strip_dir("C:/a/b", "C:/a/b").as_deref(), Some(""));
        assert_eq!(strip_dir("C:/ab/c", "C:/a"), None);
        assert_eq!(ancestors("a/b"), vec!["a/b", "a", ""]);
        assert_eq!(extension("dir.v2/File.TSX"), "tsx");
    }

    /// A `:` or `\` is a name character off Windows (`a:b.py` used to be
    /// refused everywhere, so it was never copied and never reported).
    #[test]
    fn colon_and_backslash_are_refused_on_windows_only() {
        for rel in ["C:/x", "a:b.py", "x\\y.py"] {
            assert_eq!(safe_join(Path::new("/t"), rel).is_none(), cfg!(windows), "{rel}");
        }
    }

    #[test]
    fn names_windows_cannot_create() {
        for rel in ["a:b.py", "x\\y.py", "q?.py", "dir/CON", "nul.txt", "Com1.py", "lpt¹.py", "aux/x.py", "end.py.", "space.py ", "tab\t.py"] {
            let why = invalid_name(rel);
            assert_eq!(why.is_some(), cfg!(windows), "{rel}: {why:?}");
            if let Some(why) = why {
                assert!(why.starts_with("name not allowed on Windows ("), "{why}");
            }
        }
        if cfg!(windows) {
            assert_eq!(invalid_name("a:b.py").as_deref(), Some("name not allowed on Windows (`:`)"));
            assert_eq!(invalid_name("con.d/x.py").as_deref(), Some("name not allowed on Windows (device name CON)"));
        }
        for rel in ["src/app.py", "COM10.py", "console.py", "cond/x.py", "a.b.c", "İİ.py"] {
            assert_eq!(invalid_name(rel), None, "{rel}");
        }
        assert_eq!(invalid_name("a//b").as_deref(), Some("not a plain relative path"));
    }

    /// `// note<U+2028>more` on line 1: `ESLint`'s line 4 is git's line 3. A
    /// lone CR moves ruff the same way; `\r\n` is one break for everybody.
    #[test]
    fn tool_lines_turn_into_git_lines() {
        let js = "// note\u{2028}more\nconst a = 1;\nvar b = a;\n";
        let starts = git_line_starts(js, LineBreaks::CrLsPs).unwrap();
        assert_eq!(starts, vec![1, 1, 2, 3, 4]);
        assert_eq!((to_git_line(&starts, 4), to_git_line(&starts, 2), to_git_line(&starts, 1)), (3, 1, 1));
        assert_eq!(git_line_starts(js, LineBreaks::Lf), None, "\\n only: nothing to convert");
        assert_eq!(git_line_starts(js, LineBreaks::Cr), None, "ruff does not break at U+2028");
        let py = "import os\r\n# a\rb = 1\r\nx = 1\ny = 2\n";
        let starts = git_line_starts(py, LineBreaks::Cr).unwrap();
        assert_eq!(to_git_line(&starts, 5), 4);
        assert_eq!(to_git_line(&starts, 3), 2, "the text after the lone CR sits on git line 2");
        let cs = "class A {} // x\u{85}y\nint b;\n";
        assert_eq!(to_git_line(&git_line_starts(cs, LineBreaks::CrNelLsPs).unwrap(), 3), 2);
        assert_eq!(git_line_starts(cs, LineBreaks::CrLsPs), None, "only Roslyn breaks at U+0085");
        let css = "a{}\u{c}b{}\nc{margin-left:0}\n";
        assert_eq!(to_git_line(&git_line_starts(css, LineBreaks::CrFf).unwrap(), 3), 2);
        // Past the end keeps its distance; 0 stays unknown.
        assert_eq!((to_git_line(&[1, 1, 2], 5), to_git_line(&[1, 1, 2], 0)), (4, 0));
    }

    #[test]
    fn decoding_follows_the_bom() {
        let le: Vec<u8> = [0xFF, 0xFE].into_iter().chain("a\u{2028}b\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let be: Vec<u8> = [0xFE, 0xFF].into_iter().chain("a\nb".encode_utf16().flat_map(u16::to_be_bytes)).collect();
        assert_eq!((decode_text(&le), decode_text(&be)), ("a\u{2028}b\n".to_string(), "a\nb".to_string()));
        assert_eq!(decode_text(b"x\xff\ny"), "x\u{fffd}\ny");
    }

    #[test]
    fn folding_follows_simple_uppercase() {
        assert_eq!(fold_case("Mod.py"), fold_case("mod.PY"));
        assert_eq!(fold_case("ı.py"), fold_case("I.py"), "dotless i folds to I");
        assert_ne!(fold_case("İ.py"), fold_case("i.py"), "İ has no one-letter lowercase partner here");
        assert_eq!(fold_case("ß"), "ß", "a two-letter uppercase keeps the letter");
    }

    fn rev_change(files: &[&str], listing: &[&str]) -> Change {
        let files: BTreeMap<String, Lines> = files.iter().map(|f| ((*f).to_string(), Lines::All)).collect();
        Change::with_listing(PathBuf::from("/r"), Source::Dir, files, listing.iter().map(|s| (*s).to_string()).collect())
    }

    /// `Mod.py` and `mod.py` used to land in one copied file (one scanned with
    /// the other's text); an invalid name was skipped without a word.
    #[test]
    fn unholdable_names_case_twins_and_folder_clashes() {
        let listing = ["Mod.py", "mod.py", "lib/Util.py", "LIB/other.py", "a:b.py", "README", "readme/x.py", "keep.py"];
        let change = rev_change(&["Mod.py", "mod.py", "a:b.py", "README", "keep.py", "LIB/other.py"], &listing);
        let ignoring = change.unholdable(true).unwrap();
        assert!(ignoring["Mod.py"].contains("same path as mod.py but for letter case") && ignoring["Mod.py"].ends_with(": not copied"), "{ignoring:?}");
        assert!(ignoring["mod.py"].contains("same path as Mod.py"), "{ignoring:?}");
        assert!(ignoring["README"].contains("same path as readme but for letter case"), "a file and a folder: {ignoring:?}");
        assert!(!ignoring.contains_key("keep.py"));
        assert!(!ignoring.contains_key("LIB/other.py"), "two folders that fold together still hold different files: {ignoring:?}");
        assert_eq!(ignoring.contains_key("a:b.py"), cfg!(windows));
        let exact = change.unholdable(false).unwrap();
        assert_eq!(exact.keys().map(String::as_str).collect::<Vec<_>>(), if cfg!(windows) { vec!["a:b.py"] } else { Vec::new() });
        // A changed file below a path that is a file in another case.
        let nested = rev_change(&["a/x.py"], &["A", "a/x.py"]);
        assert!(nested.unholdable(true).unwrap()["a/x.py"].contains("same path as A"));
    }

    /// `:0:a.py` is git's spec for stage 0 of `a.py`, so a staged file named
    /// `0:a.py` (a valid name on Linux) used to be read as `a.py`, and scanned
    /// with that file's text. The index prefix is `:0:` now.
    #[test]
    fn a_staged_file_named_like_a_stage_is_read_as_itself() {
        assert_eq!(format!("{INDEX}0:a.py"), ":0:0:a.py");
        // Git for Windows refuses `0:a.py` in the index (`Invalid path`), so
        // the read itself is checked where such a name can be staged.
        if cfg!(windows) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("mt-index-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git").args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        // Index entries only, no work tree file needed.
        for (name, body) in [("a.py", "print('a')\n"), ("0:a.py", "print('zero')\n")] {
            fs::write(dir.join("body.txt"), body).unwrap();
            let oid = git(&["hash-object", "-w", "body.txt"]);
            git(&["update-index", "--add", "--cacheinfo", &format!("100644,{oid},{name}")]);
        }
        let g = crate::git::Git { exe: PathBuf::from("git"), repo: dir.clone(), safe: false };
        let change = Change::new(dir.clone(), Source::Index(g), BTreeMap::new(), serde_json::json!({}));
        let wanted = vec!["0:a.py".to_string(), "a.py".to_string()];
        let found = change.read(&wanted).unwrap();
        let unreadable = change.unreadable(&wanted).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found.get("0:a.py").map(Vec::as_slice), Some(b"print('zero')\n".as_slice()), "{found:?}");
        assert_eq!(found.get("a.py").map(Vec::as_slice), Some(b"print('a')\n".as_slice()), "{found:?}");
        assert!(unreadable.is_empty(), "{unreadable:?}");
    }

    #[test]
    fn a_big_file_is_copied_only_within_the_limit_asked_for() {
        let root = std::env::temp_dir().join(format!("mt-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/big.dll"), vec![0u8; MAX_FILE_BYTES + 1]).unwrap();
        let change = Change::new(root.join("src"), Source::Dir, BTreeMap::new(), serde_json::json!({}));
        let (dest, big) = (root.join("dest"), ["big.dll".to_string()]);
        assert_eq!(change.materialize(&dest, &big), Ok(0));
        assert_eq!(change.materialize_within(&dest, &big, MAX_FILE_BYTES + 1), Ok(1));
        assert!(dest.join("big.dll").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    /// Many files go through several writers: each with its own contents, and
    /// one that cannot be written is recorded as in a small copy.
    #[test]
    fn many_files_are_all_written_with_their_own_contents() {
        let root = std::env::temp_dir().join(format!("mt-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths: Vec<String> = (0..300).map(|i| format!("d{}/f{i}.txt", i % 7)).collect();
        for p in &paths {
            fs::create_dir_all(root.join("src").join(parent(p))).unwrap();
            fs::write(root.join("src").join(p), p).unwrap();
        }
        let files = BTreeMap::from([("d3/f3.txt".to_string(), Lines::All)]);
        let change = Change::new(root.join("src"), Source::Dir, files, serde_json::json!({}));
        let dest = root.join("dest");
        // A folder stands where the changed file should go.
        fs::create_dir_all(dest.join("d3/f3.txt")).unwrap();
        assert_eq!(change.materialize(&dest, &paths), Ok(299));
        assert_eq!(change.copy_failures().keys().collect::<Vec<_>>(), ["d3/f3.txt"]);
        let wrong: Vec<_> = paths.iter().filter(|p| *p != "d3/f3.txt" && fs::read_to_string(dest.join(p)).ok().as_ref() != Some(*p)).collect();
        assert!(wrong.is_empty(), "{wrong:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A changed file the copy fails to write is recorded for the caller;
    /// the rest are written and counted. Unholdable files are never written.
    #[test]
    fn materialize_records_changed_files_it_cannot_write() {
        let root = std::env::temp_dir().join(format!("mt-materialize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        for (p, body) in [("ok.py", "x"), ("blocked/inner.py", "y"), ("twin.py", "z"), ("support.txt", "s")] {
            let f = src.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
        let files: BTreeMap<String, Lines> = ["ok.py", "blocked/inner.py", "twin.py"].iter().map(|f| ((*f).to_string(), Lines::All)).collect();
        let mut change = Change::new(src.clone(), Source::Dir, files, serde_json::json!({}));
        change.unholdable.insert("twin.py".into(), "same path as Twin.py but for letter case: not copied".into());
        let dest = root.join("dest");
        fs::create_dir_all(&dest).unwrap();
        // A file where the copy needs a folder: `blocked/inner.py` cannot be written.
        fs::write(dest.join("blocked"), "a file").unwrap();
        let all: Vec<String> = ["ok.py", "blocked/inner.py", "twin.py", "support.txt"].iter().map(|s| (*s).to_string()).collect();
        assert_eq!(change.materialize(&dest, &all).unwrap(), 2, "ok.py and support.txt");
        assert!(dest.join("ok.py").is_file() && !dest.join("twin.py").exists());
        let failures = change.copy_failures();
        assert_eq!(failures.keys().collect::<Vec<_>>(), vec!["blocked/inner.py"], "{failures:?}");
        let _ = fs::remove_dir_all(&root);
    }
}
