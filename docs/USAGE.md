# modern-tara usage

modern-tara finds old constructs on the **changed lines** of a repository, per
stack, and says which ones need a newer toolchain or pin. "Modern" means the
newest stable release (STS included). Every tool runs on a temp copy
(`<temp>/modern-tara-<pid>-<n>`, removed on exit); nothing is written into the
scanned repository.

## Whole-repository debt inventories

Use the existing scan command with an explicit inventory path:

```sh
modern-tara scan --baseline-write ../debt.json --format none
modern-tara scan --baseline ../debt.json --gate --json ../report.json
```

Both switches imply whole-file scanning of **all tracked files in the entire
repository**, even when `--repo` names a subfolder. Untracked files are excluded.
`--files` is incompatible with either switch; the switches are mutually exclusive.
`--range A..B` or `A...B` inventories revision B, `--staged` inventories the index,
and otherwise the tracked working-tree files are scanned. Waivers from that source
apply before counting. `--stacks` still limits tools, with the usual skipped-stack
gate rules, but writing an inventory requires a complete scan of all stacks;
`--allow-skipped` cannot authorize an incomplete inventory. A failed inventory
write leaves an existing inventory intact when the scan is incomplete. A C++
file whose needs-newer passes ran out of time counts as incomplete here too.

There is no default inventory path. Only `--baseline-write FILE` writes one;
an explicitly requested path inside the repository is allowed. Paths are relative
to the invoking process's working directory, as with `--json`. Parent directories
must exist. Keep inventory, JSON, SARIF and patch paths distinct. Comparison reads
the inventory from disk and never updates it. The source files are never edited.

The inventory JSON has `schema_version: 1`, `version` (tool version), `date`
(UTC YYYY-MM-DD), `commit` (the scanned revision, or HEAD for index/working-tree
scans), and `counts`. Each count contains `stack`, `rule`, `file`, `count` and
`high_modern` (the high-confidence modern subset). Entries sort by stack, rule,
then repository-relative file path; no line numbers or messages are stored.
Unchanged counts and metadata produce identical bytes. Working-tree/index edits
are included in counts but do not change the recorded HEAD commit. Different
tool/rule versions can change counts; use the same toolchain for comparisons.

Comparison adds `baseline: {file, total_before, total_now, regressions, improved}`
to the usual JSON report. Each changed pair has `stack`, `rule`, `file`, `before`,
`now`, `delta` (absolute difference) and `gate` (whether it stops `--gate`).
Totals include all active kinds and confidence levels, excluding waived findings.
Only an increase in a pair's total is a regression; improvements in another file
cannot offset it. A regression stops `--gate` only if that pair's `high_modern`
count also increased. Existing debt passes. All other regressions are warnings.
Deleted files improve; Git-detected renames carry their old counts to the new
path, so a move alone cannot regress. The baseline commit must be available for
rename detection; a missing commit is exit 2, with a shallow-clone hint. Files
in skipped/failed stacks or explicitly unscanned files do not claim improvements;
totals on an incomplete scan describe only observed findings (see scan warnings).

With `--baseline`, exit 1 means any regression without `--gate`, or a qualifying
high-confidence modern regression with `--gate`. Otherwise the existing exit
contract applies: 2 for tool errors, and with `--gate` also unaccepted skipped,
unscanned or excluded stacks; 0 otherwise. A qualifying regression takes precedence
over an incomplete scan, as findings do in ordinary scans. Invalid/unreadable
inventories and output failures are exit 2. `--baseline-write` uses ordinary
scan exit codes (including 1 for existing findings); the inventory is still
written after a complete scan that exits 1.

stderr includes `debt: 12 → 9 (−3)` and lists regressing/improving pairs; `--quiet`
suppresses this. Ordinary findings, upgrades, patches, SARIF and GitHub annotations
remain available, including pre-existing debt. Annotation severity describes each
finding independently of the baseline gate decision.

For the composite action, set `baseline: debt.json` under `with` and checkout with
`fetch-depth: 0`. The action installs tools for all stacks, compares against the
event range's target revision and never refreshes the inventory. It rejects
`--baseline` and `--baseline-write` in `args`; use the input. This feature is
available in v0.10.0 and newer.

## What it runs, with your rights

The Rust and C# stacks **build repository code** in the temp copy. That means
`build.rs` scripts, procedural macros and MSBuild/NuGet targets, and they run
with the rights of the user who started modern-tara. `--git-safe` only trusts
the repository's ownership for git; it does not sandbox anything. Do not point
modern-tara at code you would not build yourself.

The Go stack type-checks repository code with `go vet`; it runs no `go generate`
and no tests, but a cgo package makes vet run the C compiler (and
`pkg-config`, if its `#cgo` lines ask for it) on the cgo preamble.

The copy never includes `target/`, `bin/` or `obj/` that are build output:
next to a `Cargo.toml` or .NET project, and untracked. Tracked sources under
such names (`src/bin/*.rs`) are copied.

Side effects outside the repository:

- A restore or build fills the global `~/.nuget/packages` and `~/.cargo/registry`
  caches, which can mean downloads.
- The Rust target cache lives in `<OS cache folder>/modern-tara/cache/<hash>`
  (see [Cache](#cache)). Each folder's `source.txt` names its repository.
- Every child process inherits `RUSTUP_AUTO_INSTALL=0`, and version probes run
  from the temp folder, so a project's `rust-toolchain.toml` never makes rustup
  install anything.
- `go vet` fills the Go module cache (`GOMODCACHE`, downloads through
  `GOPROXY`) and the build cache (`GOCACHE`). Every go call runs with
  `GOTOOLCHAIN=local`, so a go.mod `go` or `toolchain` line never downloads
  a toolchain.

How the tools end with the run:

- Windows: modern-tara joins a Job Object with `KILL_ON_JOB_CLOSE` before it
  starts anything (as cargo does for its builds). Only modern-tara holds a
  handle to that job, and Windows closes it when the process ends, however
  it ends, so Ctrl+C, `taskkill /F` or a cancelled CI job ends every tool it
  started. If Windows refuses to create or join the job, modern-tara runs on
  without it, and the tools of a run killed then live on.
- Linux and macOS: each tool leads its own process group. modern-tara passes
  SIGINT, SIGTERM, SIGHUP and SIGQUIT on to every running tool's group, kills
  a group still running 2 s later (at once on a second such signal), starts
  nothing new and then ends as the signal would have ended it. A SIGKILL to
  modern-tara itself cannot be caught: the tools running at that moment live
  on. A process that leaves its tool's group (`setsid`) is out of reach of
  the signal and of the timeout.
- A timeout kills the tool's whole tree: its process group, or on Windows
  `taskkill /T` and the tool's own Job Object, which also holds a process
  whose parent already exited.

## Command line

```
modern-tara scan [--repo <dir>] [--range <a>..<b> | <a>...<b> | --staged] [--files <f>...] [--all-lines]
                 [--stacks csharp,rust,python,js,css,powershell,go,cpp,cargo] [--json <out.json>] [--sarif <out.sarif>]
                 [--format json|github|sarif|none] [--patch <FILE|->] [--quiet]
                 [--git-safe] [--timeout <seconds>] [--gate] [--allow-skipped <stack,...|all>]
                 [--waivers <file> | --no-waivers]
modern-tara hook          # a Claude Code PostToolUse hook, see below
modern-tara --version     # this tool, every underlying tool, and tools.toml mismatches
modern-tara --help        # the options (also `scan --help`; `help [command]` too)
```

Short forms: `-q` is `--quiet`, `-V` and the command `version` are
`--version`, `-h` and the command `help` are `--help`.

| change source | lines | file contents |
|---|---|---|
| `--range a..b` | `git diff -U0 a b` | revision `b` (`git cat-file --batch`), never the work tree |
| `--range a...b` | `git diff -U0 $(git merge-base a b) b` (what a pull request adds; histories with no common commit are an error that says to use `a..b`, or, in a shallow clone, to fetch more history) | revision `b` |
| `--staged` | `git diff -U0 --cached HEAD` | the index |
| neither | `git diff -U0 HEAD`, untracked files whole (none under the `node_modules`-style folders `--all-lines` leaves out, none in untracked build output) | the work tree |
| `--files f... --all-lines` | whole files (globs allowed, also outside git) | work tree / folder |
| `--all-lines` alone | git: every tracked file and every untracked file that is not ignored; a plain folder: every file except under `.git`, `node_modules`, `target`, `bin` (but `src/bin`), `obj`, `.venv`, `__pycache__`, `dist`, `build` | as above |

In a repository without a commit, `HEAD` is the empty tree (SHA-1 and SHA-256
repositories alike). A repository git cannot read, such as one with a broken
`.git/config`, is exit 2 with git's message, also with `--all-lines`. Two kinds of
change have no lines to name, so a stack's file is then scanned **whole**: a
file git compares as binary (UTF-16 with a BOM, NUL bytes, a `-diff` or
`binary` attribute; `git diff --numstat` prints `-` `-` for it), and a file
renamed into a stack (`git mv notes.txt tool.py`) from no stack or another
one. A rename inside one stack adds only its changed lines. A symlink in git
is no source file (its content is the path it points to) and is left out; its
target is scanned under its own name. Named with `--files ... --all-lines` it is
read through the link in the work tree; with `--staged` or `--range` it gives a
warning, and exit 2 when nothing else is named. A binary file no
stack takes is left out, as before.

The user's git settings never shape the diff: `GIT_DIFF_OPTS` and
`GIT_EXTERNAL_DIFF` are removed from git's environment, and every diff runs
with `-U0 --inter-hunk-context=0 --no-color --no-ext-diff --no-textconv
--no-relative --src-prefix=a/ --dst-prefix=b/` and `-c diff.noprefix=false -c
diff.mnemonicPrefix=false -c core.quotepath=false`. The changed lines are the
`+` lines themselves, never a hunk's context.

- stdout: JSON (or `--json FILE`); stderr: one line per stack, a total line,
  up to five upgrade suggestions, and with `--gate` a final gate line.
  `--quiet` drops all of stderr.
- `--format github` writes GitHub workflow commands to stdout instead of JSON:
  one `::error` for each high-confidence `modern` finding, `::warning` for
  every other active finding, none for `waived`. Each command has `file`,
  `line`, `col` and `title` (`modern-tara: <rule>`) and the finding's message.
  Percent signs, CR and LF are escaped in messages and properties; properties
  also escape colons and commas, following
  [actions/toolkit](https://github.com/actions/toolkit/blob/main/packages/core/src/command.ts).
  `--json FILE` still writes the complete JSON report alongside these
  commands. Without `--format`, stdout and `--json` behave as before;
  `--format json` explicitly selects that default. Summary and exit codes are
  unchanged; `--quiet` does not suppress annotations. All commands are emitted,
  even when GitHub's display limit is exceeded. For example:

  ```sh
  modern-tara scan --range origin/main..HEAD --gate --format github --json report.json
  ```
- `--format none` keeps stdout empty, without creating a report file. The
  stderr summary and exit code are unchanged; `--quiet` also suppresses the
  summary. `--json FILE` can still save the complete report with this format.
- `--format sarif` writes SARIF 2.1.0 to stdout, also with `--json FILE`.
  `--sarif FILE` saves SARIF independently of the stdout format: JSON,
  GitHub annotations, SARIF or none. `--quiet` affects only stderr.
  Both outputs describe the same scan and preserve its exit code; an
  unwritable output file exits 2. See [SARIF](#sarif).
- No arguments at all print the usage on stderr and exit 2.
- The command line is parsed by clap. `--option=value` works as well as
  `--option value`. An option that takes one value (`--repo`, `--range`,
  `--json`, `--sarif`, `--patch`, `--format`, `--stacks`, `--timeout`, `--allow-skipped`, `--waivers`) given
  twice is an error (exit 2), never a silent last-one-wins: the action appends
  the caller's `args` after its own. A switch (`--quiet`, `--gate`, ...)
  given twice means the same as once. `--files` takes paths up to the next
  option, so `--files a.py -q` is one path and the flag `-q`; it may be
  repeated and adds up. A bad command line (an unknown option, a missing or
  bad value, `--range` with `--staged`, `--waivers` with `--no-waivers`)
  exits 2 with the message on stderr and nothing on stdout; help and
  version go to stdout and exit 0. A write to stdout that fails (a full
  disk, not a closed pipe) exits 2 with a message; a reader that closed the
  pipe is ignored.
- `--repo <subdir>` without `--files` limits the change to that subfolder.
- `--stacks` takes at least one stack name; an empty list (`--stacks ""`,
  `--stacks ","`) is an error (exit 2). Changed files of the stacks it leaves
  out are counted in `excluded` and on stderr (`modern-tara: <n> changed
  file(s) left out by --stacks (rust 2)`). Under `--gate` they stop the gate
  (exit 2) unless `--allow-skipped` names their stack; without `--gate` they
  are only reported.
- `--git-safe` adds `-c safe.directory=<top level>` to each git call (for
  repositories owned by another user). Git compares that value with the top
  level of the work tree, so from `--repo <subdir>` the first git call names
  the nearest folder above it that holds `.git`. Git always runs with
  `--no-optional-locks` and fsmonitor off.
- `--timeout` (and each default) applies **per child process**, not per stack,
  except for Go: there it is one budget for all go calls of the stack
  (default 600 s). The defaults: rust 900 s; csharp 300 s for the restore, 300 s
  for the inventory and 600 s for `dotnet format`; js 300 s (ESLint) and 120 s
  (stylelint); python 120 s; powershell 180 s; ast-grep 60 s. A value above 4294967295 (about 136 years) counts as that.
- Every tool that takes a file list on its command line (ruff, ast-grep,
  `go list`/`go vet`) runs in chunks that keep each command line under 24000
  UTF-16 units (Windows allows 32767); a `.cmd` or `.bat` program (npm's
  `ast-grep.cmd`) runs through `cmd.exe`, so its chunks stay under 8000
  (cmd allows 8191); the results are merged. For
  `dotnet format` a list that does not fit drops `--include` and formats the
  touched projects whole (findings are still cut to the changed lines).
- `--waivers FILE` reads the waivers from FILE instead of the repository's
  `modern-tara.toml`; `--no-waivers` ignores every waiver (an audit's full
  view). See [Waivers](#waivers).

### `--files` patterns

Paths are relative to `--repo`, with `/` or `\`. A pattern with `*`, `?`, `[`
or `{` is a glob, matched against the change source's file list. Letter case
counts, except on Windows, whose paths ignore it: there the match is ASCII
case-insensitive (`SRC/**` matches `src/a.py` on Windows only). The same
rules hold for waiver `paths` and `[js] classic-scripts`:

| syntax | matches |
|---|---|
| `*`, `?` | any run of characters, one character, inside one path segment |
| `**` | as a whole segment, any number of whole segments (`src/**/*.js`, `**/*.css`); inside a segment it is a plain `*`, as in `.gitignore`, so `**.py` is `*.py` (top level only): write `**/*.py` |
| `[abc]`, `[a-l]`, `[!_]` or `[^_]` | one character from the class, or not from it; `]` first in the class is literal |
| `{js,mjs}`, `{src,lib}/**`, `x{,.min}.js` | each alternative in turn, nested braces allowed (at most 256 expansions) |

A pattern (or a brace alternative) ending in `/` matches no file and is
refused with the fix: `` `src/` ends with `/` and matches no file: write
`src/**` for every file below it ``. Matching takes at most pattern length
times path length steps, however many stars a pattern holds.

```
modern-tara scan --range origin/main..HEAD --files "tests/[a-l]*.test.js" "src/*.{js,mjs}"
```

Quote patterns in the shell so it does not expand them first. A pattern
that names an existing file is always taken literally first, so
`--files "app/[id]/page.tsx"` scans that file and never `app/d/page.tsx`
(`--repo "app/[id]"` is a plain folder too). The exact name wins over one in
another letter case (`--files mod.py` next to `Mod.py` is `mod.py`); another
case is taken only on Windows. A glob that matches nothing is
**a warning, not an error**: the scan goes on with the other patterns,
`change.unmatched` lists it and stderr says
`modern-tara: warning: --files <p> matches nothing`. Only when every pattern
matches nothing is it a tool error (exit 2), so a typo cannot pass a gate by
scanning nothing. A plain path that does not exist is always an error.

### Exit codes and the gate

| exit | without `--gate` | with `--gate` |
|---|---|---|
| `0` | no findings | no finding with `kind: "modern"` and `confidence: "high"` (other findings are warnings) |
| `1` | at least one finding (any kind) | at least one `modern` + `high` finding |
| `2` | tool error, or a stack failed and nothing was found | tool error, or a stack failed, or a stack with touched files was `skipped`, left a touched file unscanned or was left out by `--stacks` (see below), and no `modern` + `high` finding was found |

`needs-newer`, `baseline` and every `low` finding never stop the gate; they
are still in the JSON and in the counts. A finding an active waiver covers is
never counted, with or without `--gate` ([Waivers](#waivers)). With `--gate` the last stderr line is
`modern-tara: gate passed` (exit 0) or
`modern-tara: gate stopped (<n> high-confidence modern findings)` (exit 1);
an exit 2 caused by stacks prints
`modern-tara: gate failed (<stack> error, <stack> skipped, <stack> <n> unscanned, <stack> <n> left out by --stacks; ...)`.

**No false green.** Under `--gate`, a stack that has at least one touched
file and ends `skipped` (tool missing, `js/node_modules` missing) or leaves a
touched file unscanned makes the exit 2. Unscanned means: a `.rs` file with
no `Cargo.toml` above it, or one no clippy run compiled (no `mod` reaches it,
or a feature or `cfg` leaves it out; catalogue rules only), a `.cs`
file with no `.csproj` above it, a `.go` file with no `go.mod` above it or in
a package go cannot load or no GOOS and build-tag pass compiled, a file ESLint, ruff,
stylelint, @eslint/css or PSScriptAnalyzer could not parse (a fatal parse
error is an unscanned file, never a clean one and never a finding; a missing
module (`using module`) or type in PowerShell is only a note, and a file ruff
cannot read, such as one that is not UTF-8, is unscanned), a cargo file that
is not valid TOML, a file
over 8 MiB or unreadable, a file the temp copy cannot hold (see below), every
file of a skipped stack, and the files of a workspace or project whose tool
did not finish. A tool that ends well but prints something that is not its
report is an error of its stack, never a clean result. Lines a `cfg` or an
`#if` leaves out *inside* a compiled file are not known to be unchecked:
the compilers do not say so. A stack with touched files that `--stacks` left out stops
the gate the same way: its files were never scanned. `--allow-skipped
<stack,...|all>` (every name is checked like `--stacks`, also next to `all`) accepts skipped,
unscanned and left out for those stacks; it never accepts an `error`, which stays exit 2
as before. A stack with no touched file never fails. Without `--gate` the exit
codes stay as in the table; the same facts are reported. Changed files
under `vendor/`, `testdata/`, `_`/`.` folders or `//go:build ignore`
(Go) are left out by design and are not unscanned.

**Files the copy cannot hold.** Before any stack runs, every changed file
whose path the temp copy cannot hold is unscanned for its stack, with the
reason, and never written: a name Windows does not allow (`< > : " \ | ? *`,
control characters, a name ending in a dot or a space, a device name such as
`CON`, `NUL`, `COM1`, also with an extension), and, when the temp folder's
file system ignores letter case (Windows, macOS by default; a probe file
tells), a path that only case tells apart from another file or folder of the
source (`Mod.py` and `mod.py`: both would land in one file, one scanned with
the other's text). A `:` is a plain name character on Linux and macOS. A
changed file whose copy fails to write is unscanned the same way
(`not copied: <error>`). Not covered: two names that differ only in Unicode
normalization (NFC/NFD), which macOS also takes for one.

Changed files no stack takes (`.html`, `.md`, no extension, ...) are
counted in `no_stack` and on stderr (`modern-tara: <n> changed file(s) match
no stack (html 2, md 1)`); they never fail anything.

**Line numbers.** A finding's `line` is git's line (counted at `\n`), which
is also what the changed lines are. Some tools count more line breaks, so on
a file that holds one their line is moved back to git's before it is matched
to the changed lines: ruff and the PowerShell tokenizer also break at a lone
CR, @eslint/css (CSSTree) at a lone CR and form feed, ESLint (acorn/espree,
TypeScript) at a lone CR, U+2028 and U+2029, and Roslyn (`dotnet format`) also
at U+0085. rustc, `go vet`, stylelint (PostCSS) and ast-grep (tree-sitter)
count `\n` like git. Every tool counts `\r\n` once. `column` stays the tool's,
counted from where the tool's line starts. A construct that spans several lines
is reported when the line it starts on (the tool's own position) was changed.

The summary counts findings per kind and confidence, per stack and in total:

```
python     ok        1 files  2 modern high, 1 needs-newer low                0.4s
rust       ok        2 files  no findings, 1 unscanned                        1.2s
modern-tara: rust unscanned: tools/x.rs: no Cargo.toml above it: clippy did not run (catalogue rules only)
modern-tara: 3 findings (2 modern high, 1 needs-newer low) in 0.6s
upgrades:
  python requires-python: >=3.8 -> >=3.12 (unlocks 1 findings)
modern-tara: gate stopped (2 high-confidence modern findings)
```

The `upgrades:` section lists at most five targets, by descending `unlocks`
(lower targets included), and is absent when there are none. `-q` suppresses
it on stderr. The GitHub action includes it in the job summary even with `-q`,
using the JSON report if necessary; the same dynamically sized code fence
protects pin names and versions as well as finding text.

## Suggested patches

`--patch FILE` writes a unified diff of safe fixes without applying anything
to the scanned repository. For example:

```sh
modern-tara scan --range origin/main..HEAD --gate --patch ../modern-tara.patch --json ../report.json
git apply --check ../modern-tara.patch
git apply ../modern-tara.patch
modern-tara scan --gate
```

The gate and findings still describe the original scan; generating a patch
does not make the gate pass. The explicit patch/report outputs are the only
files written at the requested paths. A patch output cannot overwrite an
existing file inside the repository. JSON, SARIF and patch paths must be
distinct, including aliases. Missing parent directories are not created.

`--patch - --format none` writes only the diff to stdout. Save JSON separately
with `--json FILE`; other stdout formats with `--patch -` are a command-line
error. A file output works with any stdout format. Without `--patch` the JSON
`patch` field is absent. With it, the field is:

```json
{"patch":{"file":"../modern-tara.patch","files":1,"hunks":2,"skipped":[{"file":"src/other.py","reason":"..."}]}}
```

`files` and `hunks` count the checked diff; `skipped` lists omissions with
reasons (a file can have both an emitted fix and an omitted rule). These
reasons also appear in `warnings` and on stderr unless `--quiet` is set.
No applicable fixes produce an empty patch file, with both counts zero;
there is then no diff to apply. An unwritable output or a failed final
`git apply --check` exits 2.

Only active, high-confidence `modern` findings on the selected changed
lines qualify, exactly as for `--gate`. Waived, low-confidence,
`needs-newer` and `baseline` findings never supply edits. Fixes use the
tools' own replacements, rather than modern-tara rewriting constructs:

| stack | native fix source |
|---|---|
| Python | ruff's `safe` JSON edits, the edits used by `ruff --fix` without `--unsafe-fixes` |
| Rust | Clippy JSON suggestion spans, every part `MachineApplicable` |
| JS/TS | ESLint autofix ranges, restricted to findings the existing confidence and pin checks consider definite |
| CSS | stylelint's own computed edit info (the replacements used by `--fix`), with the same confidence checks |
| C# | `dotnet format` in the restored temporary solution, restricted to the eligible diagnostic and file |
| Go | cmd/fix's native `suggested_fixes` from the base pass, subject to the existing analyzer confidence and Go pin checks |
| catalogue | ast-grep's expanded `fix:` replacement and byte range, only for definite findings |

An exact catalogue pattern without `fix:`, a suggestion without an
autofix, a Go replacement only available after raising the copy's pin, or
any stack without safe native edits is omitted with a reason. PowerShell
currently has no gate-stopping modern findings and supplies no patch.

Atomic edits are selected before applying them to temporary copies. Native
edits outside the changed lines, cross-file or overlapping edits exclude
the entire file with a warning. Context lines in the final diff may be
unchanged; only its actual additions/deletions make edits. UTF-8 source
(including CRLF) is supported; other encodings and work-tree paths through
symlinks are omitted.

`dotnet format` hands back whole files, not edits, and a fix may reach far
from its finding: a closing bracket, a new `[GeneratedRegex]` member and the
`partial` of its class. So each diagnostic is fixed in all its files at once,
in a scratch copy where a `#pragma warning disable` around every other finding
(waived, or on an unchanged line) keeps it as it is, and the next diagnostic
starts from that result. In each file, a diagnostic's changes are taken whole
or not at all: they are left out, with the reason, when they reach an
unchanged line or a finding that is to stay. New lines get the file's own line
ends. SYSLIB1054 is left out where the project does not set
`AllowUnsafeBlocks`: the code `[LibraryImport]` generates needs it, and the
patch changes no project file. SYSLIB1045 is left out in a file with several
such findings: the formatter can give the members it adds the same name.

The `prefer-template` fix of ESLint keeps the spaces around each `+`
(`${  id  }`); the patch drops them, comments and the file's own templates
excepted.

The patched copy is scanned again with the same pins and source revision.
The same rule must disappear from the fixed location and its occurrence
count must decrease; an incomplete recheck or a remaining diagnostic
excludes that file. After exclusions, remaining files are rechecked together.
Patched C# is also compiled in the copy, as some fixes of `dotnet format` do
not fit the code around them (two files of a partial class that both get a
`MyRegex`). A file stays in the patch only when its project compiles and the
compiler has no error and no `CS` warning the source did not have; the files of
a project that does not compile there without the patch either (a signing key
that is not in git) are left out, as their fixes cannot be checked. The
projects with patched files and those they reference are compiled, not the ones
that reference them, nor another project that links a patched file
(`<Compile Include="../A/F.cs" />`): build the solution after applying a patch. The build stops at the compiler's output and leaves it in
the copy, whatever `OutputPath`, `DocumentationFile`, `PdbFile` or `ErrorLog`
say; a project whose `IntermediateOutputPath` is outside the repository is not
compiled. Targets hung on `Build` or on the copy of the output (an installer)
do not run, those hung on the compilation or on the references do.
The final diff has repository-relative `a/` and `b/` paths and is checked
by `git apply --check` against the original bytes in a temporary directory.

Apply against the source actually scanned: `--range a..b` targets revision
`b`, not a different work tree. A `--staged` patch targets the index;
use `git apply --cached --check FILE` and `git apply --cached FILE` when
the work tree differs. Review the patch and rerun modern-tara after applying.

## pre-commit and lefthook

Install the release zip and its pinned tools as described in the README,
and put `modern-tara` on PATH (also for the process running `git commit`).
These hooks use the installed executable and tools; `language: system`
does not download or build them. They run from the repository root and scan
the index with `--staged`: partially staged files are read as committed,
including staged pins and waivers, independently of their work tree contents.
They do not change the index or fix source files.

### pre-commit

In the consuming repository's `.pre-commit-config.yaml`:

```yaml
repos:
  - repo: https://github.com/bingoweb/modern-tara
    rev: v0.12.0
    hooks:
      - id: modern-tara
```

These hooks and `--format none` are available in v0.10.0 and newer.
Install the matching zip, then run `uvx pre-commit install` (or `pre-commit install` if already
installed). Update the tag periodically: only the newest five stable
releases and their tags are retained.

Choose **one** hook. `modern-tara` scans all nine stacks. To avoid the
Rust/C#/Go/C++ build and type-check passes, replace its id with
`modern-tara-fast`, which runs:

```sh
modern-tara scan --staged --gate --format none --stacks python,js,css,powershell --allow-skipped rust,csharp,go,cpp
```

`rust` in `--stacks` and `--allow-skipped` also stands for `cargo` (cargo's own
files), so a list written before that stack existed keeps its meaning.

The fast hook explicitly accepts excluded Rust, C#, Go and C/C++ files, even in a
mixed-language commit. Missing tools or unscanned files in the four selected
stacks still fail the gate. Keep the full scan in CI.

Both hooks set `pass_filenames: false` and `require_serial: true`: modern-tara
reads the staged diff itself, once, instead of receiving batches of paths.
`always_run: false` and the `files` filters trigger only on supported source
extensions (case-insensitive, components included), pins and configuration
files: Cargo/clippy manifests, Python/ruff configs, package/TypeScript/
browserslist configs, Go module/workspace files, .NET project/build files,
and `modern-tara.toml`. The fast filter covers its four stacks' files and
the shared waiver file. An unrelated documentation-only commit runs neither.
The filters only decide when to start: a pin-only commit does not rescan
unchanged source lines. For that audit use `scan --staged --all-lines`.
Custom ruff `extend` or TypeScript `extends` filenames may need an expanded
`files` filter in the consuming configuration.

### lefthook

In `lefthook.yml`, then run `lefthook install`:

```yaml
pre-commit:
  commands:
    modern-tara:
      run: modern-tara scan --staged --gate --format none
```

No `{staged_files}` argument is needed. To use the fast scan, replace `run`
with the full fast command above. This minimal lefthook example runs on every
commit; modern-tara ignores files no stack supports.

### Plain git hook

Save this as `.git/hooks/pre-commit` (or in `core.hooksPath` if configured),
with LF line endings; on Unix, make it executable with
`chmod +x .git/hooks/pre-commit`:

```sh
#!/bin/sh
exec modern-tara scan --staged --gate --format none
```

For PowerShell, save `.git/hooks/pre-commit.ps1`:

```powershell
$ErrorActionPreference = 'Stop'
& modern-tara scan --staged --gate --format none
exit $LASTEXITCODE
```

Git does not run a `.ps1` hook by itself. Use this executable, LF-terminated
`.git/hooks/pre-commit` launcher (Git for Windows supplies `sh`):

```sh
#!/bin/sh
exec pwsh -NoProfile -NonInteractive -File "$(dirname "$0")/pre-commit.ps1"
```

With `--gate`, exit **0** allows the commit (including only `needs-newer`,
`baseline`, low-confidence or waived findings). Exit **1** blocks it for at
least one high-confidence `modern` finding. Exit **2** blocks it for a bad
command, a tool error or incomplete coverage, unless `--allow-skipped`
explicitly accepts that stack. If both a blocking finding and incomplete
coverage exist, the scan returns 1. The launchers preserve the exit code;
pre-commit and lefthook also stop the commit on either nonzero result.
`--format none` keeps JSON off stdout without leaving report files in the
repository. The stderr counts and gate reason remain visible; add `--quiet`
to hide that summary. To investigate individual findings, rerun without
`--format none` or add `--json <report-path-outside-the-repository>`.

## Claude Code hook

C/C++ (`cpp`) is deliberately excluded: compilation database context and
multiple standard passes belong to `scan`, not the edit-time hook.

`modern-tara hook` is a Claude Code `PostToolUse` hook: after each edit it
scans the edited file's changed lines and hands the high-confidence `modern`
findings back as context. In `~/.claude/settings.json`:

```json
{
  "hooks": {
    "PostToolUse": [{"matcher": "Edit|Write|MultiEdit", "hooks": [{"type": "command", "command": "modern-tara hook", "timeout": 60}]}]
  }
}
```

It reads the hook's JSON from stdin and uses `tool_name`,
`tool_input.file_path` (a relative path is the payload's `cwd`'s) and
`hook_event_name`. It scans only when all of these hold, and otherwise
ends quietly:

- the tool is `Edit`, `Write` or `MultiEdit` (any other tool, and a payload
  with `tool_input.notebook_path`, is left alone);
- the file is a js, css or python file (every extension those stacks take,
  `.vue`, `.svelte` and `.astro` included), or a Rust (`.rs`), Go (`.go`)
  or C# (`.cs`) file. These three run only their own ast-grep catalogue
  (`rules/rust.yml`, `rules/go.yml`, `rules/csharp.yml`), without clippy,
  go vet/fix or dotnet format; the full scan remains in `scan`.
  Cargo's own files (`Cargo.toml`, `.cargo/config.toml`, `rust-toolchain.toml`)
  are scanned as in `scan`, because the `cargo` stack starts no tool.
  PowerShell has no high-confidence
  `modern` finding to report (`PSAvoidUsingWMICmdlet` is `low`,
  `PSUseCompatibleSyntax` is `baseline`), so its scan would only cost time;
- it is in a git work tree (the top level is found from the file's real
  folder), and no link on its way leads it out of the work tree its path is
  written in (the nearest folder above it, by name, that holds `.git`);
- one `git status` on that path alone says it is neither ignored nor as
  HEAD has it (a change only in the index counts). On Windows the path
  matches in any letter case, so a file renamed on disk in letter case only
  (`App.py` to `app.py`) is still the tracked `App.py`, the name its
  findings get;
- an untracked file is not where `scan` never lists one: a dependency
  folder (`node_modules`, `.venv`, `venv`, `__pycache__`, ...) or build
  output (`target` next to a `Cargo.toml`, `bin` or `obj` next to a .NET
  project). A tracked file is scanned wherever it is, as `scan --gate` does.

For Rust, Go and C#, version pins are read as text using the same pin parsers
as `scan`: edition/rust-version (including workspace inheritance), the nearest
go.mod `go` line, and TargetFramework/LangVersion (including
Directory.Build.props). A rule that needs an unreadable or unknown pin is
skipped; an older pin still makes it `needs-newer`, which is not listed as
an actionable finding. Ambiguous C# projects are left out of pin-dependent
rules because resolving them would need MSBuild. The current C# catalogue
contains only low-confidence rules, so it alone produces no context.
Missing ast-grep is a silent skip recorded in hook.log. These scans share
the same budget and per-repository, per-language cooldown as the other stacks.
Catalogue `fix:` fields also participate in the small suggested diff; its
recheck runs only that language's catalogue and never builds the project.

Apart from those catalogue-only scans, the scan is
`scan --repo <top level> --files <file> --stacks <its stacks>`:
the work tree against HEAD (an untracked file whole), the top level's
`modern-tara.toml` waivers applied, the same read-only git calls, with a few
differences that keep an edit's scan short. git diffs that one path in one
pass (a file new in the index is diffed with the whole work tree, so a
`git mv` is still a rename), and an untracked file needs no diff at all.
Whether HEAD has a commit comes from the hook's one `git status` (its `-b`
header), the git version is not checked (its minimum guards range and index
reads only), and the file is the one `git status` named, with no `--files`
lookup. Config files (`modern-tara.toml`, `pyproject.toml`, `ruff.toml`,
`package.json`, `tsconfig.json`, ...) are looked for in the folders on the
file's way up, not in a listing of the repository; the js and css stacks
still list it (one `git ls-files`) for the configs they copy. Being looked
for on disk, a config file git ignores counts in the hook, where `scan`,
which takes only the files git lists, never sees it: a git-ignored
`.python-version` (or `pyproject.toml`, `package.json`, ...) can make the
hook and `scan` disagree on whether a finding is `needs-newer`. On a file
system that ignores letter case, only the file's own name is checked for a
copy it cannot hold: git named it, and no other file can share it on disk.
TypeScript is linted
without type information: the type-aware typescript-eslint rules
(`prefer-optional-chain`, `prefer-nullish-coalescing`, `prefer-includes`,
`prefer-string-starts-ends-with`) run in `scan`, not in the hook. With at
least one high-confidence `modern` finding on the changed lines, stdout gets
one JSON object:

```json
{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"modern-tara: 2 high-confidence modern finding(s) in src/app.py on changed lines — apply the named construct now:\nsrc/app.py:6 UP018: Unnecessary `str` call (rewrite as a literal)\nsrc/app.py:7 UP018: Unnecessary `str` call (rewrite as a literal)\nAlso on changed lines, not listed: 1 low-confidence finding(s)."}}
```

A verified suggested diff is appended when it has at most 40 lines and
16 KiB, including diff headers and context. These are the `PATCH_LINES`
and `PATCH_BYTES` constants in `src/hook.rs`. Larger diffs are omitted whole,
never truncated. Patch generation and rechecking run inside the same total
time budget (15 seconds by default), under the same worker and process-tree
timeout. The recheck is a second scan: it is not started when the first took
longer than what is left of the budget, and when the budget runs out during
it, the findings are printed without the diff (with a line in the hook log,
and no cooldown). No patch file is written by the hook.

At most ten findings are listed, then `… and <k> more`. The last finding-summary line counts
the `low` findings (`baseline` ones included) and the `needs-newer` ones, and
is left out when there are none. Without a high-confidence `modern` finding
nothing is printed; `baseline` findings with `high` confidence are not
mentioned.

The exit code is always 0 and nothing is written to stderr. Input that is
not a `PostToolUse` payload, an edit tool's payload without a path, a git or
`modern-tara.toml` error, a stack that ends in `error`, the time budget
running out and a panic all end without output (once the scan is done and only
its diff is missing, with the findings) and with one line in the
hook log: `MODERN_TARA_HOOK_LOG`, else `modern-tara/hook.log` in the OS
cache folder (`%LOCALAPPDATA%` on Windows, `$XDG_CACHE_HOME` or `~/.cache`
on Linux, `~/Library/Caches` on macOS), moved to `<log>.1` (replacing the one before) when it grows past
1 MiB. One hook at a time moves it: the one that holds the lock on
`<log>.lock` (an OS file lock, freed when its hook ends however it ends; the
file itself stays) moves the log only if it is still past the limit, so
hooks running side by side never move a fresh log over the full one. A stack that was `skipped` or left the file unscanned
is logged too; what the other stack of a component file found is still
printed. A run slower than `MODERN_TARA_HOOK_SLOW` seconds (default 5; 0
logs every run) is logged with its time and its phases: each stack's time,
`locate` (reading the payload, `rev-parse --show-toplevel` and `git status`)
and `other` (the rest of the scan: diff, configs, copies). A quiet skip
(another tool, another stack, outside git, ignored, unchanged) logs nothing.
A `git rev-parse --show-toplevel` that fails for another reason than "not a
git repository" is logged with git's words (every git call runs with
`LC_ALL=C`, so these are its English messages under any locale); for a repository owned by
another user the line gives the `git config --global --add safe.directory`
command that trusts it (the hook takes no `--git-safe`).

`MODERN_TARA_HOOK_TIMEOUT` is the budget of the whole run in seconds
(default 15, at least 1); keep Claude Code's `timeout` above it. Each stack
tool gets what is left of the budget plus 2 s as its timeout, so the budget
always runs out first and the log names it. When the
budget runs out the hook logs it and exits; the tools still running end with
it (the Job Object on Windows; on Linux and macOS their process groups are
killed), and the run's temp folder is left for a later run's sweep.

A budget stop during the scan also starts a cooldown: for the next 10 minutes, edits in the
same repository (top level) leave out the stacks that run was scanning with,
before any further git call, so a repository whose scan (or whose git, a
slow clean filter say) cannot finish in time does not cost every edit the
whole budget. The stop's log line names the stacks left out; the first edit
a cooldown leaves out logs `<stack> left out until <time>`, later ones log
nothing. The cooldown is one file per repository and stack in
`<cache base>/hook-cooldown` (see [Cache](#cache)); deleting it ends the
cooldown at once.

## MCP server

Run `modern-tara mcp` to expose scans on demand over stdio. Install the CLI and
its pinned helper tools first. The server does not install tools or modify client
configuration. It uses the same in-process scan, waiver, upgrade and checked-patch
pipelines as the CLI; it never invokes a nested `modern-tara scan`.

### Connect Claude Code and Codex

For [Claude Code](https://code.claude.com/docs/en/mcp):

```sh
claude mcp add modern-tara -- modern-tara mcp
```

Or add a project-level `.mcp.json`:

```json
{
  "mcpServers": {
    "modern-tara": {
      "type": "stdio",
      "command": "modern-tara",
      "args": ["mcp"],
      "env": {"MODERN_TARA_MCP_TIMEOUT": "120"}
    }
  }
}
```

For [Codex](https://developers.openai.com/codex/mcp), in `~/.codex/config.toml`:

```toml
[mcp_servers.modern-tara]
command = "modern-tara"
args = ["mcp"]
env = { MODERN_TARA_MCP_TIMEOUT = "120" }
tool_timeout_sec = 150
```

Use an absolute executable path for `command` when the client cannot find
`modern-tara` on PATH. Keep the client tool timeout above the server's budget.
On Windows a TOML literal string such as `'C:\Tools\modern-tara\modern-tara.exe'`
avoids backslash escaping. These are configuration examples, not commands the
server runs on your behalf.

### Tools and safety

All four tools declare JSON Schema object inputs and read-only annotations.
Unknown arguments and wrong types are rejected. There are no output-file,
baseline-write or gate arguments.

| Tool | Arguments | Result |
|---|---|---|
| `scan` | `repo` required; `range?`, `staged?`, `files?`, `all_lines?`, `stacks?` | Human summary in text content and the usual JSON report in `structuredContent`, including `findings`, `upgrades`, waivers and coverage |
| `patch` | Same as `scan` | Verified unified diff in text content and `structuredContent.diff`; report includes the usual `patch` summary and skipped fixes |
| `baseline_compare` | `repo`, `baseline` required; `stacks?` | Whole-repository tracked-file debt comparison, with `structuredContent.baseline` and a debt summary |
| `explain_rule` | `rule` required | Short description and `helpUri`, using SARIF's known documentation routes, catalogue messages, or native Ruff rule metadata for additional Ruff codes |

`repo` must be an **absolute path into a Git working tree**, including for
`all_lines: true`; ordinary non-Git folders and bare repositories are tool errors.
`files` is an array of paths/globs relative to `repo`, `stacks` an array of known
stack names, and `staged`/`all_lines` booleans. `range` accepts `A..B` and
`A...B` and conflicts with `staged: true`. Omit both to scan working-tree changes
against HEAD. Empty `stacks` is invalid. A relative `baseline` path resolves
against `repo`; comparison never updates that file.

When `stacks` is omitted, Python, JS/TS, CSS and PowerShell run normally,
along with the `cargo` stack and the build-free Rust, Go and C# ast-grep
catalogues. Native Clippy,
dotnet format, go vet/fix and clang-tidy do not run. C/C++ files are reported
as excluded; Rust/Go/C# reports explicitly warn that only catalogue rules ran.
The same choice is preserved during patch rechecking. Baseline comparisons
cannot claim improvements in stacks whose native tools were omitted.
Missing tools and unscanned files remain visible in coverage; this is not a
complete native scan of those languages.

Explicit `stacks` selects full scanners for those names, for example
`{"repo": "/absolute/repo", "stacks": ["rust"], "all_lines": true}`.
**Rust, C# and C/C++ build or compile repository code; Go can compile cgo.**
These tools run with the invoking user's rights on temporary copies. Build scripts,
macros, targets and tool configurations can have external side effects; the
existing [execution model](#what-it-runs-with-your-rights) applies. Neither this
server nor its read-only annotation is a sandbox.

Tools never write source files, reports, inventories or patches into the scanned
repository. Patch generation applies candidate edits only to temporary copies,
rescans and checks the diff as with `--patch`; it does not apply it to `repo`.
An empty diff returns an explanation and coverage instead. Findings and debt
regressions are successful reports, without gate decisions. Tool failures use
`isError: true`; a failed scan can still include its partial JSON report.

For example, a legacy client can call:

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"scan","arguments":{"repo":"/absolute/repo","files":["src/app.py"]}}}
```

### Protocol, cancellation and limits

The [current stable specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning),
verified on 2026-12-13, is **2026-07-28**. Modern clients send required metadata
on every request and may discover this server without a handshake:

```json
{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}
```

Modern results include `resultType: "complete"` and server identity in `_meta`.
An unsupported per-request version returns `-32022` with supported versions.
For clients using [initialization](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle),
`initialize` echoes 2025-11-25 or 2025-06-18, otherwise offers 2025-11-25.
It returns `capabilities: {"tools": {}}` and `serverInfo: {name, version}`.
Send `notifications/initialized` before legacy tool requests.
`ping`, `tools/list` and `tools/call` are supported; unknown methods return
JSON-RPC `-32601`, malformed JSON `-32700`, invalid envelopes `-32600`
and invalid method parameters `-32602`. Notifications never receive replies.
Each UTF-8 JSON-RPC message occupies one line. Only protocol messages reach stdout;
diagnostics and panic reports go to stderr. Input lines above 1 MiB are discarded
through their delimiter and reported as parse errors.

`MODERN_TARA_MCP_TIMEOUT` is a **whole-call** budget, including Git, copies,
all stack passes and patch verification: default 120 seconds. Whole seconds
are clamped to 1 through the CLI's maximum; malformed values log a warning and
use the default. A timeout returns a tool error, cancels the call's process trees
and leaves the server available. Up to four calls may be active; excess calls
receive a retryable tool error.

Send [cancellation](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/cancellation)
with the exact request ID (string and numeric IDs are distinct):

```json
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3,"reason":"User cancelled"}}
```

The cancelled call receives no further response. Children stop through the existing
Windows Job Object / Unix process-group machinery, including nested stack passes;
new children cannot start for a cancelled call. Other calls keep their own budgets.
Closing stdin cancels outstanding work, waits for cleanup and exits. No network
listener, MCP SDK or new runtime dependency is used.

## JSON

```json
{ "tool": "modern-tara", "version": "0.12.0", "repo": "C:/...",
  "change": { "mode": "range|staged|worktree|files", "from", "to", "all_lines", "files", "changed_lines", "git_safe",
              "merge_base", "unmatched": [] },
  "stacks": [ { "stack", "files": [], "pins": {}, "newest": {}, "tool": "ruff 0.17.6",
                "status": "ok|skipped|error", "message", "duration_ms",
                "unscanned": [ { "file", "reason" } ], "allowed": false,
                "rules": [ "UP", "FURB", "PTH", "SIM", "python-asyncio-gather" ] } ],
  "findings": [ { "stack", "file", "line", "column", "rule", "message",
                  "kind": "modern|needs-newer|baseline", "confidence": "high|low",
                  "source": "tool|ast-grep",
                  "upgrade": { "pin", "from", "to", "note" } | null } ],
  "upgrades": [ { "stack": "python", "pin": "requires-python",
                  "from": [">=3.8"], "to": ">=3.12", "findings": 2,
                  "unlocks": 5, "rules": ["UP040"], "files": 1 } ],
  "waived": [ { ...the finding's keys..., "waiver": { "index", "rule", "reason", "card" } } ],
  "waivers": { "file": "modern-tara.toml" | "<--waivers path>" | null,
               "entries": [ { "index", "rule", "paths", "stack", "reason", "card", "expires",
                              "status": "active|expired", "matched" } ] },
  "warnings": [],
  "no_stack": { "files": 3, "extensions": { "html": 2, "(none)": 1 } },
  "excluded": { "files": 2, "stacks": { "rust": 2 }, "left_out": [ "rust" ] } }
```

`patch` is present only with `--patch`: `{file, files, hunks, skipped}`;
see [Suggested patches](#suggested-patches) for counts and omissions.

`upgrades` is always an array (`[]` without eligible findings). Each entry
groups active `needs-newer` findings with an `upgrade` by the exact
`(stack, pin, to)` strings. Waived findings never contribute. Both confidence
levels count; the existing findings, annotations and gate behaviour stay the
same.

| field | meaning |
|---|---|
| `stack`, `pin`, `to` | the group's stack, pin name and target value, copied from the findings |
| `from` | sorted, distinct original values in this exact group; an array because different projects can pin different versions |
| `findings` | number of findings requiring this exact target |
| `rules` | sorted, distinct rule ids in this exact group |
| `files` | number of distinct repo-relative file paths in this exact group |
| `unlocks` | total findings covered by this target for the same stack and pin, including lower or equivalent targets |

For example, three findings targeting 3.12 and two targeting 3.13 produce two
entries with `findings` 3 and 2, and `unlocks` 3 and 5. Counts are findings,
not automatic edits: individual `upgrade.note` values still describe any
additional requirements, such as raising both Rust's edition and MSRV.

Targets compare by dot-separated numeric parts, with missing trailing parts
treated as zero (`3.9 < 3.12`, `1.99 < 1.100`, `3.12 = 3.12.0`). An optional
`>=` is ignored for comparison; numeric parts with the same alphabetic prefix
also compare numerically (`net9.0 < net10.0`, `py39 < py312`, `ES2023 < ES2024`).
Rust editions compare as integers (`2021 < 2024`); `ESNext` covers numeric
`ES` targets. Different prefixes never cover one another. Other labels sort
lexically and cover only an identical label, so an unknown target never
silently unlocks an unrelated one. This is a summary of reported requirements,
not a general dependency or version-constraint solver.

Entries sort by descending `unlocks`, then stack, pin, numeric target order
and the original target string as a final tie-breaker. Only the stderr and
job summaries are limited to five; JSON contains every group.

`rules` lists the rule ids that ran, from the same constants the stack passes
to its tool: ruff's `--select` codes, the clippy lints (`clippy::manual_*`
stands for every `manual_*` lint) and `rustc::deprecated`, the `cargo/*` rules,
the IDE/CA/SYSLIB ids, the ESLint and
stylelint rules the generated configs turn on, the PSScriptAnalyzer rules,
`go/<analyzer>` for `ANALYZERS`, and the stack's ast-grep catalogue rules
(only when ast-grep ran). `allowed` is true when `--allow-skipped` names the
stack. `change.merge_base` is true for `--range a...b` (`from` is then the
merge base).

`change.unmatched` is there only when a `--files` glob matched nothing.
Outside a git repository (`--all-lines`, with or without `--files`) the
`change` object is `{"mode": "files", "git": false, "all_lines": true,
"files": <n>}` (plus `unmatched`): it has no `from`, `to`, `changed_lines`,
`git_safe` or `merge_base` key, and `git` is there only in this form.
`excluded` counts the changed files of the stacks `--stacks` left out, per
stack (`{"files": 0, "stacks": {}, "left_out": []}` without `--stacks`);
`left_out` names the stacks among them that `--allow-skipped` does not name,
the ones that stop `--gate` (exit 2).
`warnings` holds the texts of the warning lines stderr prints, without their
`modern-tara: warning: ` prefix (also under `--quiet`).

Paths are repo-relative with `/`. Kinds:

- **modern**: an old form whose modern replacement works under the current pins.
- **needs-newer**: works only after an upgrade; `upgrade` names the pin.
- **baseline**: the target may not support the code (CSS Baseline, ES2022+
  features above `engines.node`, PowerShell 5.1 syntax).

Confidence:

- **high**: only a finding whose fix is exact, mechanical and
  behaviour-preserving, so it can be applied without a human judging it:
  ruff with a `safe` fix (any code), clippy with a suggestion that is
  `MachineApplicable` in every part (any lint but `allow_attributes`), an
  ESLint, stylelint or @eslint/css finding that carries the tool's own
  autofix (any rule but those whose autofix is known to change behaviour,
  see [Shortening rules](#shortening-rules), and logical properties;
  `prefer-nullish-coalescing`, which only suggests, where
  `??` provably keeps the result), and the findings of `dotnet format`,
  PSScriptAnalyzer and `go fix` outside the exceptions below; plus ast-grep
  catalogue rules whose pattern is the old form itself. `baseline` findings
  name a feature the targets may lack, not a fix, and keep `high`.
- **low**: everything a human must judge. ruff without a `safe` fix (PTH118's
  `Path` is not a `str`, SIM108's ternary fix is unsafe), clippy without a
  `MachineApplicable` suggestion (`needless_range_loop`, a `manual_let_else`
  clippy cannot write out) and always `allow_attributes` (`#[expect]` breaks
  `-D warnings` where a `cfg` hides the linted code), an ESLint, stylelint or
  @eslint/css finding without an autofix (`prefer-top-level-await`,
  `prefer-module`, `prefer-for-of`, `no-var` on a global `var` in a classic
  or Svelte script, where `let` would not create the global), one whose
  autofix is known to change behaviour (`prefer-includes`,
  `prefer-array-find`, `prefer-spread`, `prefer-group-by`, `prefer-array-some`, `no-for-each`, `no-for-loop`),
  every logical property, fix or not (it matches the physical one only in a
  left-to-right, horizontal writing mode), and
  ast-grep catalogue heuristics, where the old form is often right where it
  is. The level is `metadata.confidence` in each `rules/*.yml` rule
  (a rule without it counts as `low`). Low today: `csharp-datetime-now`,
  `csharp-httpclient-per-call`, `csharp-new-random`, `python-asyncio-gather`,
  `javascript-http-client-package` and its `typescript-` and `tsx-` twins,
  `go-ioutil-readdir`, `go-math-rand-v2`, `rust-strip-unwrap-or-trim` (it
  matches `Path::strip_prefix` too, which has no `trim_prefix`),
  `rust-oncelock-static-lazylock-captures` and `rust-oncelock-static-lazylock-pub`.
  Also low: the shortening families without a mechanical fix (see
  [Shortening rules](#shortening-rules)), stylelint `declaration-block-no-redundant-longhand-properties`
  (see [Rule selection](#rule-selection)), `go/omitzero` (its fix changes
  encoding/json output) and any `go fix` analyzer not yet in `ANALYZERS` in
  `src/stacks/go.rs`.

A missing tool sets the stack to `skipped`, and `message` says what to install.

## SARIF

```sh
modern-tara scan --range origin/main..HEAD --gate --format sarif --json report.json
modern-tara scan --range origin/main..HEAD --gate --format github --json report.json --sarif report.sarif
modern-tara scan --staged --gate --format none --sarif report.sarif
```

The log follows [SARIF 2.1.0](https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json):
`$schema`, `version` and one `run`, with the modern-tara driver name, version,
repository URL and one rule descriptor per reported rule, including waived
rules. `shortDescription.text` is the stable rule id. Known documentation
routes supply `helpUri` for Clippy, ESLint (including Unicorn and
typescript-eslint), stylelint, PSScriptAnalyzer and IDE/CA rules. Ruff's
known descriptive slugs are mapped explicitly; unknown routes, including
catalogue rules, have no speculative link.

Results retain the rule, message and repository-relative location. Paths are
UTF-8 percent-encoded URI paths with `uriBaseId: "%SRCROOT%"`; the run's
`originalUriBaseIds` maps that base to the absolute source directory URI.
Line and column are at least 1. High-confidence `modern` results have level `error`; all
others, including `baseline`, use `warning`, matching GitHub annotations.
`properties` retain `kind`, `confidence`, `stack`, `source` and, when present,
the full `upgrade`. Waived findings remain in `results` with
`suppressions: [{kind: "external", justification: reason}]`; they still do not
count at the gate.

`partialFingerprints["modernTara/v1"]` is modern-tara's versioned fingerprint,
distinct from GitHub's own `primaryLocationLineHash`. It is a deterministic FNV-1a 64-bit hash
of length-delimited UTF-8 fields: rule id, repository-relative path and the
source line with leading/trailing whitespace trimmed (literal contents stay
intact). The text comes from the scanned revision or index for `--range` or
`--staged`, respectively. It never includes line/column numbers, so inserting
lines above a finding keeps its fingerprint. If the file or line cannot be
read, the diagnostic message replaces the source line. Identical occurrences
of the same rule on identical lines in one file share this partial fingerprint.

`invocations[0].executionSuccessful` is true when every selected stack
completed and every touched stack file was covered. Findings, including gate
errors, do not make execution fail. A failed/skipped stack, an unscanned file
or a stack excluded by `--stacks` makes it false even when `--allow-skipped`
accepts the omission. `toolExecutionNotifications` explain failed/skipped
stacks and each unscanned/excluded file, with locations when available.
This reports coverage independently of the existing gate policy.

## Inline suppressions

Inline suppressions do not hide findings: ruff runs with `--ignore-noqa`,
the ESLint and /css configs set `linterOptions.noInlineConfig: true`, stylelint runs
with `ignoreDisables`, and clippy gets every reported lint (and the
`pedantic`, `style`, `complexity`, `perf` and `suspicious` groups) as
`--force-warn`, so `#[allow]`, `#[expect]` and `deny` do not change them.
That also turns on the lints a derive or attribute macro allows in the code it
generates, which clippy then reports at the type or name the macro was given:
`redundant_closure`, `redundant_closure_for_method_calls` and
`needless_question_mark` are dropped where that place holds no `|` or `?`.
`--cap-lints` is always `warn`: `allow` in the `rustflags` of a repository's
`.cargo/config.toml` (changed in the copy only), or in `RUSTFLAGS`,
`CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS` or
`CARGO_TARGET_<triple>_RUSTFLAGS`, would turn every lint off. The other flags
there stay, so a `--cfg` counts and `-D warnings` fails no build; only `-Z` flags
in the variables are left out when the scan's toolchain is no nightly.
`CLIPPY_CONF_DIR` is removed from clippy's environment.
Waivers in `modern-tara.toml` are the only sanctioned suppression.
PSScriptAnalyzer runs with `-IncludeSuppressed`, so `[SuppressMessageAttribute]`
does not hide a finding either. `dotnet format` still honours the
suppressions in the code: a `#pragma warning disable` or a
`[SuppressMessage]` (also `[assembly: SuppressMessage]`, as in
`GlobalSuppressions.cs`) hides the Roslyn findings (IDE, CA) it covers; only
the ast-grep catalogue rules still see those lines. Generated code is left out
by `dotnet format` in the same way: a file with an `<auto-generated>` header or
a name such as `*.g.cs` or `*.Designer.cs`, which a report note lists, and one
an `.editorconfig` marks `generated_code = true`. The project-level
switches do not hide them: in the copy, `NoWarn`, `EnableNETAnalyzers=false`,
`RunAnalyzers=false`, `WarningLevel` 0, a ruleset (`CodeAnalysisRuleSet`),
`AnalysisLevel` `none` and a `dotnet_diagnostic.<id>.severity` in an
`.editorconfig` or `.globalconfig` are overridden for the reported IDs (see
the C# part of [Stacks](#stacks)). A style option the repository's
`.editorconfig` sets still wins over the tool's preference:
`csharp_style_namespace_declarations = block_scoped` there means no IDE0161
for those files.

## Waivers

A deliberate exception lives in `modern-tara.toml` at the repository's top
level, one `[[waiver]]` table per exception (the file may also hold a `[js]`
table, see [Classic browser scripts](#classic-browser-scripts); any other
top-level key is refused):

```toml
# CommonJS stays until the ES-module series lands.
[[waiver]]
rule = "unicorn/prefer-module"
paths = ["src/**/*.js", "bin/*.js"]
reason = "CommonJS until the ES-module series; require(esm) callers break otherwise"
card = "MT20"
expires = "2027-03-01"

# Fire-and-forget startup chains: awaiting would block startup.
[[waiver]]
rule = "unicorn/prefer-top-level-await"
paths = ["server.js"]
reason = "the .catch() chain must not block startup"

# The kiosk browser still needs the prefixed property.
[[waiver]]
rule = "property-no-vendor-prefix"
stack = "css"
paths = ["kiosk/**/*.css"]
reason = "kiosk-only -webkit-text-size-adjust"
```

| key | | meaning |
|---|---|---|
| `rule` | required | the finding's `rule`, ASCII case-insensitive; or a prefix ending in `*` (`unicorn/prefer-*`), which then needs `stack`. A bare `*`, or `*` elsewhere, is refused |
| `paths` | required | one or more globs ([`--files` syntax](#--files-patterns)) relative to the top level, `/` or `\`, a leading `./` dropped; `..` and absolute paths are refused; `**` waives the rule in the whole repository |
| `reason` | required | why the old form stays; shown with every waived finding |
| `stack` | optional | only findings of this stack (`csharp`, `rust`, `python`, `js`, `css`, `powershell`, `go`, `cpp`, `cargo`) |
| `card` | optional | the card or issue that removes the waiver |
| `expires` | optional | `YYYY-MM-DD` (UTC); from the day after, the waiver is `expired` and waives nothing |

The file is read **from the scanned source**: revision `b` of `--range a..b`,
the index for `--staged`, the work tree otherwise. A waiver therefore goes
through review like any other change, and a pull request that adds one shows
it in its diff. Unknown keys, wrong types, empty strings, a bad date or a
wildcard-only rule are a tool error (exit 2) naming the entry
(`modern-tara.toml: waiver 2: ...`), and so is a `modern-tara.toml` that
exists but cannot be read; a missing file means no waivers. If the system
clock cannot be read, every entry with `expires` counts as expired.

A finding is waived by the first active entry whose `rule`, `stack` and one
of `paths` match it. Waived findings move from `findings` to `waived`, with
the entry's index, rule, reason and card; they never count for the exit
code, with or without `--gate`. The stderr total says how many were waived
(`modern-tara: 3 findings (...), 2 waived in 1.2s`). Warnings, on stderr and
in `warnings`:

- an expired entry: `waiver <n> (<rule>) expired on <date> (card <card>); its
  findings count again`, so an expiry reopens the gate on its own;
- with `--all-lines` only, an active entry that matched nothing (in a diff
  scan an idle waiver is normal): remove it or narrow it.

`--no-waivers` shows everything as if there were no waivers; audits use it.
`--waivers FILE` takes the waivers from a file on disk instead (relative to
the current folder), for a shared or a trial list; FILE holds `[[waiver]]`
entries only.

### Classic browser scripts

Files a page loads with a plain `<script>` (no `type="module"`) are not
modules and never will be. Name them in the same file:

```toml
[js]
classic-scripts = ["public/**/*.js", "kiosk/*.js"]
```

The globs follow the `paths` rules. A matching `.js` or `.jsx` file is parsed
with `sourceType: "script"`, and `unicorn/prefer-top-level-await` and
`unicorn/prefer-import-meta-properties` are not run on it; every other rule
is. `unicorn/prefer-module` still runs, but only its `require`, `module`,
`exports`, `__dirname` and `__filename` findings count there (a `'use strict'`
directive is fine in a classic script): a listed file that uses them is
CommonJS, not a classic script, so it keeps its `prefer-module` finding and
raises the warning `<file> is in classic-scripts but uses
require/module/exports/__dirname (CommonJS): unicorn/prefer-module still
applies`. Each file's entry in the stack's `pins.files` has `type` (the
package kind, as before) and `sourceType` (the kind it was parsed as), and
the stack's `pins.classic-scripts` lists each entry that applied (`entry`, its
1-based position, `pattern` and `files`), as the report lists waivers.
`.mjs`, `.cjs` and TypeScript files keep their own kind even when a glob
matches (the stack message counts them). A file in the list that only parses
as an ES module is linted as a module with every rule and raises the warning
`<file> is in classic-scripts but parses only as an ES module`, so a
too-broad glob cannot hide a module's findings. The list describes files;
it is not a waiver, so it is always read from the scanned source's
`modern-tara.toml`: `--no-waivers` and `--waivers FILE` leave it alone (a
`[js]` table in a `--waivers` file is refused).

## Rule selection

A rule is run only when it moves code to a newer language or runtime
construct. Pure style rules are left out:

| stack | left out | why |
|---|---|---|
| PowerShell | `PSAvoidUsingPositionalParameters` | parameter names are style; on a real repository it was 497 of 1069 findings |
| PowerShell | `PSAvoidUsingCmdletAliases` | alias vs. full cmdlet name is style |
| PowerShell | `PSAvoidUsingWriteHost` | output streams, not age |
| ESLint core | `prefer-const` | `let` and `const` are the same ES2015 generation |
| stylelint | `alpha-value-notation` | number vs. percentage alpha are both current |
| stylelint | `shorthand-property-no-redundant-values` | redundancy, not age |
| JS (unicorn) | `prefer-await` | low precision (kept promises, fire-and-forget calls) |

Kept from the reviewed sets: `PSAvoidUsingWMICmdlet` (WMI → CIM cmdlets),
`PSUseCompatibleSyntax` (baseline), ESLint `no-var`, `prefer-template`,
`object-shorthand` (ES2015 constructs), `prefer-object-has-own` (ES2022),
stylelint `color-function-notation`, `media-feature-range-notation`, the five
`*-no-vendor-prefix` rules (standard over prefixed; `high` only when the
unprefixed form is Baseline for the file, see [CSS](#stacks)), `plugin/use-baseline`.
stylelint `declaration-block-no-redundant-longhand-properties` stays only for
shorthands newer than their longhands (`inset`, `inset-block`, `inset-inline`,
`margin-block`, `margin-inline`, `padding-block`, `padding-inline`, `gap`,
`place-items`, `place-content`, `place-self`, `overflow`), as `modern` with
`low` confidence; its other findings (`margin`, `list-style`, …) are dropped.

### Shortening rules

Rules that turn long code into a shorter construct are kept too, with one
principle: a finding is `high` only when its tool's own fix is mechanical and
safe, otherwise `low` (a warning that never stops `--gate`). Every finding is
`modern`. The same gate holds for the older families too: every ruff code,
every clippy lint and every ESLint, stylelint and @eslint/css rule (see [JSON](#json)).

| stack | rules | `high` when | `low` otherwise |
|---|---|---|---|
| Python | ruff `PERF101 PERF102 PERF401 PERF403 C4 RUF005 RUF015 RUF017 PLR1714 PLR1730 PLR1733 PLR1736 FLY002` (and every other code) | the JSON record has a `fix` with `applicability: "safe"` | the fix is `unsafe` or `display`, or there is none (ruff makes a fix unsafe when a comment sits inside it) |
| Rust | clippy `SHORTENING` in `src/stacks/rust.rs`, 39 lints: filter_next, map_clone, explicit_counter_loop, bool_comparison, needless_bool, len_zero, redundant_closure, needless_question_mark, bind_instead_of_map, search_is_some, map_entry, for_kv_map, … (and every other lint) | the message has a suggestion and every child span's `suggestion_applicability` is `"MachineApplicable"` | `MaybeIncorrect` and the rest (`explicit_counter_loop`), no suggestion at all, and `allow_attributes` and `rustc::deprecated` always |
| C# | IDE0074 IDE0031 IDE0029 IDE0030 IDE0270, CA1829 CA1865 CA1847 CA1858 CA1872 | always (Roslyn code fixes are mechanical) | - |
| C# | CA1866 | never | always: its fix swaps a culture-aware string comparison for an ordinal char one (`"\u00ADabc".StartsWith("a")` is true, `StartsWith('a')` false) |
| JS/TS | unicorn `no-useless-spread`, `prefer-negative-index`, `prefer-string-slice` (`substr()` findings), and every other ESLint rule but `prefer-nullish-coalescing` and the rows below | the ESLint message carries a `fix` | no `fix` (a suggestion alone does not count) |
| JS/TS | unicorn and typescript-eslint `prefer-includes`, unicorn `prefer-array-find`, `prefer-spread`, `prefer-group-by`, `prefer-array-some`, `no-for-each` (`BEHAVIOUR_CHANGING_FIX` in `src/stacks/js.rs`) | never | always: the autofix is known to change behaviour on the values the rule is meant for. `[NaN].indexOf(NaN) !== -1` is false, `[NaN].includes(NaN)` true; `[, 5].filter((x) => x !== 1)[0]` is 5, `.find(...)` `undefined`; `s.slice()` on a string becomes the array `[...s]`; `Object.groupBy()` has no prototype where the `{}` it replaces had one; `[, 1].findIndex((x) => x === undefined) !== -1` is true, `.some(...)` skips the hole; `Array(3).forEach(f)` never calls `f`, `for (const x of Array(3))` does, 3 times |
| JS/TS | unicorn `prefer-string-slice` on `substring()` | never | always: its fix `s.slice(Math.max(0, start))` is longer and `substring` is not deprecated |
| JS/TS | unicorn `prefer-global-this` | the finding is about Node's `global` | it is about `window` or `self`: they are the global object only in a real browser window or worker, and a test that runs the script on Node with a `window` of its own (a `vm` context, `global.window = dom.window`) gives it another object |
| JS/TS | unicorn `no-for-loop` | never | always: its for-of fix changes behaviour on strings (UTF-16 units against code points) and unicorn cannot tell strings from arrays |
| JS/TS | unicorn `no-array-sort`, `no-array-reverse` (`toSorted`/`toReversed`, ES2023) | never | always: there is no autofix and the mutation may be intended |

`manual_ok_or` and `iter_kv_map` are in the same spirit and were already kept
(`manual_*`, `MODERN_EXTRA`), under the same gate. `option_map_unit_fn` is not run:
its fix is longer and clashes with `redundant_closure`.

Known limits. CA1829 (`Count()` instead of the `Count` property) also fires on
a custom type's own `Count` property, a Roslyn limitation; its fix is
mechanical for the common case, so it stays `high`. The ES2023 check
(`no-array-sort`, `no-array-reverse`) is the tsconfig `lib` check of every ES
API rule (see [JS/TS](#stacks)); these findings are always `low`.

**PowerShell adds nothing.** No PSScriptAnalyzer rule replaces long code with a
shorter construct: its rules are about correctness, security, naming, aliases
and whitespace, none about a shorter equivalent, so a rule here would only be
style.

## Stacks

**C#** (`.cs`). Pins: nearest `*.csproj`, then the `Directory.Build.props` chain
(`TargetFramework(s)`, `LangVersion`, `AnalysisLevel`), then `global.json`.
The MSBuild files are read as MSBuild reads them: comments are no
definitions, the last unconditioned definition wins (one with a `Condition`,
or inside a conditioned `PropertyGroup` or a `When`, only fills a gap), an
empty value unsets, and a set `TargetFramework` is the one framework built
even when `TargetFrameworks` is set too (MSBuild cross-targets only when
`TargetFramework` is empty). The global.json is the nearest at or above the
touched project's folder (the shallowest one when touched projects differ,
with a note), read like the .NET host reads it: comments are fine, but a
trailing comma makes it invalid, the host ignores it, and it pins nothing.
It is put at the copy's root when an installed SDK satisfies its
`rollForward` (without one, `latestPatch`: the same feature band, `10.0.4xx`,
with a patch at least as high); otherwise its `sdk` section is left out, and
so is that of every other global.json the copy holds (the MSBuild SDK
resolver reads the one nearest each project), while `msbuild-sdks` (the
versions of project SDKs such as MSTest.Sdk or Traversal) stays; a copied
global.json that is not JSON even with comments allowed goes whole.
`message` says the copy runs on the installed SDK. The
repository, or what the touched projects need of a large one, is copied
twice. A `modern-tara.slnx` with the touched projects is generated and
restored in each copy: at the root or, when a project file uses
`$(SolutionDir)`, one in each folder with a `.sln` or `.slnx` nearest above
some of them, so that each project sees the folder its own solution gives it.
The two copies then run in parallel:
`dotnet format style` with IDE0019 IDE0020 IDE0028 IDE0038 IDE0041 IDE0066
IDE0078 IDE0083 IDE0161 IDE0290 IDE0300-IDE0306 IDE0330 IDE0360 IDE0090
IDE0057 IDE0056 IDE0074 IDE0031 IDE0029 IDE0030 IDE0270, and `dotnet format
analyzers` with CA1510 CA1511 CA1512 CA1513 CA1839 CA1854 CA1860 CA1870
CA1877 CA2263 SYSLIB1045 SYSLIB1054 CA1829 CA1865 CA1866 CA1847 CA1858
CA1872 (all present in the .NET 10 and .NET 11 SDKs). `dotnet format`
reports only diagnostics that have a code fix, so CA1863 (`CompositeFormat`,
no fix) is not run: it reported nothing on SDK 10.0.404 or 11.0.100.

A source or generator input that is not in the copy takes its types away, the
rules say nothing about them, and no tool complains. So a repository of up to
10,000 files is copied whole, except for projects of other kinds (`.fsproj`,
`.esproj`), with pictures, sound, fonts and archives as empty files. Of a larger
one the copy holds every file of the folders of the touched projects and of those
they reference and, from the whole repository, the C#, Visual Basic and shared
projects, the `.props`, `.targets`, `.projitems` and `.tasks` files, the
`.nupkg` files, and what those projects and files name: each file by its name, and
for a wildcard that leaves the project's folder (`../shared/**/*.cs`) the files
with that extension in folders of that name, or in all folders when a property
hides the name. Not seen there are a wildcard without an extension on `None`,
`Content` or `EmbeddedResource`, and paths only a task or a program puts
together. A project is also found when its reference is a list, begins with a
property or stands in an imported file, as MSBuild is asked for the references
too: in a larger repository the changed files of a project that refers to one
whose sources were not copied are unscanned. A file over 8 MiB is copied only when
it is named so or is in the folder of one of those projects (up to 256 MiB). When a
source, project, import or library of these did not reach the copy, the changed C#
files are unscanned; for another file `message` says so.

An analyzer or source generator that is a project of the repository
(`OutputItemType="Analyzer"`) is built in the copy before `dotnet format` runs, as
its types would be missing without a word; when it does not compile, the changed
files of the projects that use it are unscanned.

Last, the compiler runs in the style copy on what `dotnet format` loaded: on the
touched projects and those they reference, with `DesignTimeBuild=true`, so a
source that only a real build makes is missing here as it was there. Only the
compiler tells of a name it does not know. When it reports an error in the code (or
a source or reference that is not there), or does not finish, the changed files of
that project are unscanned with that reason: a type may come from a file that is
not in git, from a submodule or from a step of the build. When something else fails
before it (a task of the project, a signing key that is not in git), or a project
refers to one outside the repository, `message` says that this was not checked. The
targets of the repository and its packages that run at design time run in the copy
twice this way. The compilation costs a few seconds for one project and about half a
minute to a minute for a solution of 480 files.

The tool's files sit in the copy's `.modern-tara/` folder. `modern-tara.globalconfig` (`is_global`, `global_level = 1000000`, above a
repository `.globalconfig`'s default 100) sets these IDs to `suggestion` and
picks the modern style options (for example, file-scoped namespaces;
collection expressions only where the types match exactly,
`when_types_exactly_match`, because on a looser match such as
`IEnumerable<int> e = new List<int> { 1 }` the expression builds another
runtime type); every
`.editorconfig` of the copy also ends with the severities, because an
`.editorconfig` severity beats a global config. A nested `.editorconfig`
with `root = true` therefore cuts nothing off, and a style option the
repository sets in an `.editorconfig` still wins. `modern-tara.targets`
joins every project through the `CustomAfterMicrosoftCommonTargets`
environment variable (`modern-tara.crosstargeting.targets` through
`CustomAfterMicrosoftCommonCrossTargetingTargets`), which MSBuild imports
after the project's own Directory.Build.targets; that file stays as it is,
and a value the caller's environment already had is imported from the
tool's file. The targets add the global config to the compilation, set
`EnableNETAnalyzers` and `RunAnalyzers` to true, clear `CodeAnalysisRuleSet`,
raise `WarningLevel` 0 to 4 and remove the reported IDs from `NoWarn` (any
case, `;` or `,` lists), at evaluation and again just before `CoreCompile`.
They also keep warnings as warnings in the copy (`TreatWarningsAsErrors` and
`WarningsAsErrors` off) and turn `NuGetAudit` off: a package with a new
advisory (NU1903) or one the framework already has (NU1510) says nothing
about the code, and as an error it would leave the whole project unscanned.

After the restore, `dotnet msbuild` asks each copied project (each framework
of a multi-targeting one) for its `Compile` items and its
`ProjectAssetsFile`. A changed `.cs` file no framework of its project
compiles (a `<Compile Remove>` or a condition leaves it out) is unscanned;
so is every changed file of a project MSBuild cannot evaluate, except the
files `dotnet format` reported on (it still loads a project with a missing
import). When a touched project, or one it references, names a source, an
analyzer or an `AdditionalFiles` entry that is not there after the load (a generated file that
is not in git), its changed files are unscanned too. `dotnet format --no-restore` skips a project without
`project.assets.json` ("Required references did not load ... Run `dotnet
restore`") and exits 0, so when the restore fails, `message` says so and
the files of every touched project whose closure has a project without
that file in the copy are unscanned: a `net11.0` project on SDK 10, for
example. An offline NU1301 or an unknown package (NU1101) still writes the
assets file, so those projects are analysed (package types stay
unresolved). A project `dotnet format` names in that message makes the
files of every touched project that references it unscanned; a name that is
none of theirs makes every touched project's files unscanned. `dotnet
format` runs with `--verbosity diag`, which prints each project whose
design-time build failed while the workspace loaded ("Msbuild failed when
processing the file '...' with message: ..."; the default verbosity says only
"Warnings were encountered while loading the workspace", and the exit code
stays 0). It prints the same line for a mere warning of that build, and
neither its code nor its severity. So the injected targets leave a mark next
to the project once `CoreCompile` is reached, and `dotnet msbuild` runs the
same design-time build of the named projects again to see the codes. With the
mark of every framework, no error and no warning of MSBuild itself (`MSB…`:
a reference it did not find, a command that failed), the project loaded and
`message` only repeats the warning; MSB3270 and MSB3277, another processor or
version of a reference it did take, do not count either. The targets drop the
references that give no types: one with `ReferenceOutputAssembly="false"` (and no
`OutputItemType`) and one to an `.esproj`, `.njsproj`, `.dcproj` or `.wixproj`.
A reference to an F# project does count: `dotnet format` does not load F#.
Otherwise it can have
loaded without its references or documents, so the files of every touched
project whose closure holds it are unscanned and `message` has the reason. A
design-time build is normally silent about a reference it does not find; the
targets turn that off. Of the `.dll` files of a repository with over 10,000 files
(up to 256 MiB each) outside the projects' folders (`libs/`) the copy has every
folder with one whose name stands in one of those files: a `HintPath` to a library
in git is found. This is conservative: an `<Error>` in a
target before `CoreCompile` or reference resolution also counts, although
`dotnet format` was seen to analyse such a project anyway. An exit code other than 0 or 2
(`--verify-no-changes` found something) fails the stack. When the changed
files do not fit on one command line, `dotnet format` runs on the whole
solution without `--include` (`message` says so; findings are still cut to
the changed lines).

`dotnet format` analyses a file once per target framework of its project, so
`netstandard2.0;net10.0` reports a shared file twice. Each finding is kept
once; one that fewer of the file's frameworks report than compile it (MSBuild
lists them per framework, else the project's `TargetFrameworks`) needs an API
or language version the lowest framework lacks, as CA1510's
`ArgumentNullException.ThrowIfNull` is missing from netstandard2.0: it is
`needs-newer`, `upgrade.pin` `TargetFramework`, `from` the lowest framework
and `to` the highest. A style rule that needs only a language version (an
IDE rule other than IDE0056, IDE0057, IDE0330, IDE0303 and IDE0304, which
also need an API) is missed there only because that framework's default C#
version is older (7.3 for .NET Framework and netstandard2.0, 8 for
netstandard2.1 and .NET Core 3.x, major + 4 from .NET 5): when the project
sets no `LangVersion` and that default is below the rule's C# version, the
pin is `LangVersion`, `from` `default (7.3 for netstandard2.0)`, `to` the C#
version the rule needs (`<LangVersion>` in the project). A finding on a line
inside an `#if` block that fewer frameworks report than compile the file
stays `modern` but `low` (with a note), since that line may be compiled for
some frameworks only. Without
ast-grep every changed `.cs` file is unscanned (the catalogue rules did not
run); a tool home without C# catalogue rules makes the stack an error.
Messages are in English because of `DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1`
(`dotnet format` follows the OS culture and ignores `DOTNET_CLI_UI_LANGUAGE`).
In that mode MSBuild cannot tell that `Strings.tr.resx` is culture-specific
and embeds it as a neutral resource; the build still succeeds and what the
projects compile, and so what is analysed, does not change. In that mode a
package's satellite cultures (`cs`, `de`, ... in MSTest's packages) are "not
recognized by .NET" and the design-time build would report a load failure,
so the copy also runs with `SatelliteResourceLanguages=en` (an MSBuild
property from the environment; a project's own value wins): only English
satellites are resolved, which changes nothing that is analysed.
`newest` (.NET 11 / C# 15) comes from a constant table; when `dotnet
--list-sdks` has no SDK 11 or newer, `message` says the C# 15 checks need it
(catalogue only), and no C# needs-newer findings come from the tools. An
IDE0090 finding on a file and line another finding already reports is
dropped.
The IDE rules report without any `.editorconfig` severity, except IDE0161
(needs `file_scoped`). The restore runs in the copy (about 2 s with a warm
NuGet cache), the `Compile` listing adds about 3 s to the style copy. A
combined `dotnet format` run is not used: its whitespace pass shifts the
line numbers.

**Rust** (`.rs`). Pins: nearest `Cargo.toml`, with workspace inheritance
(`edition`, `rust-version`). The workspace and its path dependencies (including
`[patch]` and `[replace]` paths outside it) are copied, together with any
`clippy.toml` or `.clippy.toml` above a sub-workspace root, but `rust-toolchain*` is
left out, so rustup never installs anything.
The tool runs `cargo clippy --message-format=json --all-targets --keep-going <--workspace | -p <crate>...> -- --cap-lints warn --force-warn <groups and lints>`.
In a workspace it names only the touched crates (`-p`), which is most of a large
workspace's scan time, and `message` says which. It takes `--workspace` (every
member, also where the root is a package itself) when leaving the others out
could hide something: a touched crate has `[features]` or an optional
dependency, which another member may turn on; another crate compiles a file
that is not its own (`#[path]`, `include!`, a target `path` in another crate's
folder, a crate inside another one's `src`, `examples`, `tests` or `benches`); or the
touched crates do not build alone.
`--cap-lints warn` keeps a deny-by-default lint (clippy's `correctness` group,
for example `absurd_extreme_comparisons`) from becoming a build error: it is
only a warning and the file is scanned. A real compile error is still an
error and leaves the workspace's files unscanned.
**Every pin is the pin of the crate that holds the file**, never the oldest
of the workspace: the catalogue's `rust-version` check, the `from` of an
`incompatible_msrv` finding and the choice between an `edition` and a
`rust-version` upgrade in the raised run are all made per crate (a
`clippy.toml` `msrv` is the nearest one above the crate; it wins over
`rust-version`). `pins.workspaces.<root>.edition` and `rust-version` in the JSON
are the oldest of the touched crates and are for information only; each crate's
own pins are in `crates`.
It reports only modern-idiom lints: `WARN`, every `manual_*` lint,
`MODERN_EXTRA` and `SHORTENING` in `src/stacks/rust.rs` (map_unwrap_or,
io_other_error, legacy_numeric_constants, question_mark, ptr_as_ptr, …; the
shortening lints are listed under [Shortening rules](#shortening-rules)),
any message that mentions stabilization or MSRV, and rustc's own `deprecated`
lint as `rustc::deprecated`: a call to an item whose author marked it
deprecated, with the note that names its replacement, also under
`#[allow(deprecated)]`. It is always `low`, because the replacement may need a
newer Rust than the crate's `rust-version`. A second copy gets `rust-version` raised to the
newest Rust (the larger of the installed toolchain's version and `NEWEST_RUST`)
and edition 2024 (if older), and clippy msrv is removed. That run passes
`--ignore-rust-version` to cargo, because cargo refuses a `rust-version` above
the installed `rustc` ("requires rustc 1.101") and every needs-newer finding
would otherwise be lost on an older toolchain.
`clippy::incompatible_msrv` in the base run is `needs-newer`, with
`rust-version` raised to the version the lint names. Findings that appear only
in the raised run are `needs-newer`, and `message` says how many there were.
If the raised copy fails to compile (for example edition 2024 on a toolchain
older than 1.85, or code that uses a word edition 2024 reserves), `message`
says so and so does a `warnings` entry (`rust: the raised copy (...) of <root>
did not compile, so there are no needs-newer findings: ...`), so it is never
silent; the base findings are unaffected and the exit code does not change.
A raised run that cannot run at all (a timeout, a manifest that cannot be
rewritten, a copy that cannot be made) fails the stack (exit 2).
The ast-grep catalogue is part of the scan: a missing ast-grep, a missing
`rules/rust.yml` (or one without a `rust-version` rule) or a catalogue copy that
cannot be made makes the stack `error` (exit 2 under `--gate` unless a
high-confidence `modern` finding already stops it), never a clean pass.
A `.rs` file with no `Cargo.toml` above it is unscanned (catalogue rules
only). `collapsible_if` is collected in both runs and reported only for a `let`
chain (clippy's suggestion writes `if let ... &&`; a plain nested `if` is a style
lint and is never reported). It is `needs-newer` when the raised run alone shows
it, and `modern` (high) when the base run already shows it: the crate's edition
is 2024 and its `rust-version` (or, without one, the toolchain) is 1.88 or newer.
Clippy
will not collapse an `if` whose block contains a comment. `CARGO_TARGET_DIR`
is the [cache](#cache) folder for `fnv(repo|rust|workspace)`, with
`CARGO_INCREMENTAL=0`. Local-crate artifacts older than the run are pruned,
because each run's copy path makes a new hash. `CC` and `CXX` are removed from
the child environment on an `*-msvc` host. Every `.cargo/config.toml` above the
workspace root is copied too.

**Files the default build leaves out.** After the base run, rustc's dep-info
files tell which sources were compiled. When a changed `.rs` file is not among
them, clippy runs again over the crates the base run covered: with `--all-features` when one
of them has features, then with `--target` for the other OS families the
crates' `cfg`s speak of (Linux, macOS, Windows), as far as that target's
standard library is installed (`rustup target add x86_64-unknown-linux-gnu`),
without and with all features. Only findings on the files that were missing are
taken from these runs, `message` names each run that helped, and the raised copy
is checked the same way. An extra run that fails while files are still left is
tried over the whole workspace (or only the touched crates) and
then is no error (two features may exclude each other); the reason of a file it
left out says so. No extra run starts for a file whose module name appears
nowhere in the workspace. A file no run compiled (a stray script next to `main.rs`
that no `mod` reaches, a `trybuild` case, code of an OS whose target is not
installed) is unscanned, with the reason: exit 2 under `--gate` unless
`--allow-skipped rust` accepts it. A `.rs` file that is only read with
`include_str!` counts as compiled, because dep-info lists it as well.

**Cargo** (stack `cargo`: `Cargo.toml`, `.cargo/config.toml`, `.cargo/config`,
`rust-toolchain.toml`, `rust-toolchain`). Available in v0.11.0 and newer. The
files are parsed by modern-tara itself: nothing is built or started, so the
stack takes milliseconds and also runs in the Claude Code hook and in the MCP
server's default set. A file that is not valid TOML is unscanned (exit 2 under
`--gate`). Pins: the manifest's `edition` and `rust-version`, inherited keys
resolved. `rust` in `--stacks` or `--allow-skipped` covers this stack too.

| rule | reports | confidence |
|---|---|---|
| `cargo/deprecated-key` | `[project]`, `dev_dependencies`, `build_dependencies`, `default_features`, `crate_type`, `proc_macro`: refused in edition 2024; `--patch` renames them, but not a table whose old name stands elsewhere in the file, such as in a second header | high (low when the new spelling is there as well) |
| `cargo/edition` | an edition older than 2024 | low, `needs-newer` |
| `cargo/rust-version` | a package without `rust-version` | low |
| `cargo/resolver` | `resolver` 1 or 2, and a virtual workspace without one (it falls back to 1) | low; 1.84 |
| `cargo/replace-table` | `[replace]` instead of `[patch]` | low |
| `cargo/std-replaces-crate` | `lazy_static`, `once_cell` (1.80), `atty`, `is-terminal` (1.70), `num_cpus` (1.59), `fs2`, `fs4` (1.89), `memoffset` (1.77), `matches` (1.42), `static_assertions` (1.79), `async-trait` (1.75), `cfg-if` (1.95) | low |
| `cargo/superseded-crate` | `tempdir`, `failure`, `ansi_term`, `dotenv`, `structopt`, `serde_yaml` | low |
| `cargo/config-file-name` | `.cargo/config` without `.toml` | low |
| `cargo/default-setting` | `registries.crates-io.protocol` (1.70) and `-fuse-ld=lld` on `x86_64-unknown-linux-gnu` (1.90), both the default now | low |
| `cargo/toolchain` | the old file name `rust-toolchain`, and a pinned version older than the newest stable (`needs-newer`) | low |

A rule with a version is `needs-newer` when the manifest's `rust-version` is
older than it. A dependency inherited with `workspace = true` is judged once, in
`[workspace.dependencies]`.

**Python** (`.py .pyi .pyw`). Pins, in this order (the first that applies to the
file wins; `pins.requires-python` in the JSON shows the one used):

1. `target-version` of the ruff config ruff itself would load for the file:
   in the nearest folder (from the file's own up) that has a `.ruff.toml`, a
   `ruff.toml` or a `pyproject.toml` with a `[tool.ruff]` table, in that order
   inside one folder (checked against ruff 0.17.6, whose docs say
   `target-version` "takes precedence over `requires-python`"); `extend` to
   another file inside the repository is followed (at most 8 deep). That config
   decides alone: ruff does not merge in a farther one. A config without a
   readable `target-version` (`py38`, `py312`) gives no pin, and the next
   sources apply. ruff does not read `.python-version`, so this pin is only
   needed because the scan runs `ruff --isolated`, which also drops the
   project's `[tool.ruff]`.
2. folder by folder, nearest first, and in each folder in this order:
   `pyproject.toml` `project.requires-python`; `[tool.poetry.dependencies]
   python` (`^3.8`, `~3.9`, `~=3.9`, `>=3.8,<4.0`, `>=3.8 <4`, `3.11.*`, `3.11`,
   `^3.9 || ^3.11`, or `{ version = "..." }`; the lowest lower bound, and no pin
   when it has none, like `*` or `<4`); `setup.cfg` `[options] python_requires`;
   `setup.py` `python_requires="..."` (a literal only, the file is not run);
   `.python-version`. A specifier with only an upper bound (`<3.12`) is judged
   on the newest Python it allows (3.11).
3. otherwise unknown (assumed 3.15).

`upgrade.pin` names the source: `ruff target-version` (with `to` like
`py312`), `requires-python`, `poetry python`, `setup.cfg python_requires`,
`setup.py python_requires` or `.python-version` (all but the first with `to` like `>=3.12`). The catalogue's
`asyncio.gather` rule uses the same pin; it reaches `.pyw` files and
upper-case extensions too (`sgconfig.yml` `languageGlobs`: ast-grep alone
would skip them without a word). A missing ast-grep, a missing
`rules/python.yml` (or one without a `requires-python` rule) makes the stack
`error`, never a clean pass; a failed needs-newer ruff pass is a `warnings`
entry, not a silent note. The tool runs
`ruff check --no-cache --isolated --ignore-noqa --select UP,FURB,PTH,SIM,PERF101,PERF102,PERF401,PERF403,C4,RUF005,RUF015,RUF017,PLR1714,PLR1730,PLR1733,PLR1736,FLY002,E902 --ignore SIM300 --target-version pyXY`
with no `--preview`, then the same at `py315`. Findings that only the newer
targets show are `needs-newer`. `to` is the first target that shows them,
found by running each version in between. The PERF, C4, RUF and PLR codes are
the [shortening rules](#shortening-rules): `high` only with a `safe` fix. E902 (io-error) is never a finding:
a file ruff cannot read (for example Windows-1254 bytes, which are not UTF-8,
ruff's `Failed to lint ... not valid UTF-8`) is an unscanned file.

**JS/TS** (`.js .mjs .cjs .jsx .ts .mts .cts .tsx`, and the `<script>` blocks
of `.vue .svelte .astro`). Pins: nearest `package.json` (`engines.node`,
`type`), the nearest `tsconfig.json` as TypeScript resolves it (`extends`
included: `target`, `lib`, `module`, `allowJs`, `checkJs`; when that config
does not take the file, as a create-vite `files: []` solution config with
`references` does not, the first referenced config that takes it, breadth
first, `.vue`/`.svelte`/`.astro` included), and browserslist (see below). ESLint runs through `js/modern-tara.mjs` with the tool-owned flat
config `js/modern-tara.eslint.mjs`, which never loads a repository config. A
file under `node_modules/` or `.git/` that is passed in is linted like any
other (ESLint's default ignores are lifted); a file ESLint still returns no
result for, or ignores, is unscanned with ESLint's reason.

Component files go to their own parsers: `vue-eslint-parser` (`<script>` and
`<script setup>`), `svelte-eslint-parser` (with `svelte`) and
`astro-eslint-parser` (frontmatter and template); a `<script lang="ts">` block,
the Astro frontmatter and Astro's bundled client `<script>` blocks (lifted out
by a processor, with everything else blanked so lines and columns stay the
file's own) go to typescript-eslint's parser. Astro bundles only a
`<script>` with no attribute other than `src`
([script processing](https://docs.astro.build/en/guides/client-side-scripts/#script-processing));
any other attribute (`is:inline`, `type="module"`, `defer`, `data-*`, a
spread) leaves it as written, so it is linted as plain JavaScript: a classic
script (no `prefer-module`, `prefer-top-level-await`,
`prefer-import-meta-properties`) unless `type="module"`; a `define:vars`
script is always a classic one (Astro wraps it in a function). A `src=`
script, a non-JavaScript `type` and a commented-out script are not code.
Script tags are found by the Astro compiler's own template parser (through
`astro-eslint-parser`), so a `<script` or `<!--` inside a string or an
expression is not markup, and a capitalised `<Script>` is a component, not a
script; a template it cannot read (or stops reading early), a `<script>`
whose `type` is an expression, a mixed-case `<sCript>` or a `<script>` inside
an `is:raw` element (written out as it is, but read as text) leaves the file
unscanned. They get the same rules as JS, without type information (the four
type-aware typescript-eslint rules are skipped and the stack message counts
the files) and without es-x;
`prefer-top-level-await` is off in `.vue` and `.svelte` (await in a component
script makes a Vue component async, needing `<Suspense>`, and is experimental
in Svelte). A component that does not parse is unscanned. The rules:

- unicorn (`prefer-module` is reduced to one finding per file: its first use on
  a changed line, with the number of uses; every ESLint finding here and
  below is `high` only with an ESLint `fix`, else `low`): prefer-at, prefer-structured-clone,
  prefer-node-protocol, prefer-string-replace-all, prefer-array-find,
  prefer-array-flat-map, prefer-array-some, prefer-includes,
  prefer-number-properties, prefer-global-this, prefer-module,
  prefer-top-level-await, prefer-abort-signal-timeout, prefer-url-can-parse,
  prefer-set-methods, prefer-iterator-helpers, prefer-promise-with-resolvers,
  prefer-import-meta-properties, prefer-string-starts-ends-with, prefer-spread,
  prefer-modern-dom-apis, prefer-modern-math-apis, prefer-object-from-entries,
  prefer-optional-catch-binding, no-for-each, prefer-group-by,
  prefer-array-from-async, prefer-regexp-escape, and the
  [shortening rules](#shortening-rules) no-useless-spread,
  prefer-negative-index, prefer-string-slice (`high` with an ESLint `fix`, else
  `low`; `substring()` findings always `low`) and no-for-loop, no-array-sort,
  no-array-reverse (always `low`). prefer-includes, prefer-array-find, prefer-array-some, no-for-each,
  prefer-spread and prefer-group-by are always `low` too: their autofix is
  known to change behaviour (see [Shortening rules](#shortening-rules)).
  prefer-global-this is `low` for `window` and `self`.
- typescript-eslint: prefer-for-of. With a tsconfig, `projectService` also
  enables prefer-optional-chain, prefer-nullish-coalescing, prefer-includes
  (always `low`, as unicorn's: a `number[]` may hold `NaN`) and
  prefer-string-starts-ends-with. TypeScript reads the repository's
  `node_modules` through a read-only `ts.sys` overlay. The copy has every
  JavaScript, TypeScript and JSON file of a repository of up to 10,000 files, so
  types from a sibling folder are known. Of a larger one it has those of the
  folders of the tsconfigs, and every TypeScript file when a file there names a
  path outside them or some tsconfig does (`paths`, `references`, `include`, also
  in one it extends). These rules say nothing about a value without a type: when an imported module
  is not found (packages not installed), `message` says how many and names the
  first. A prefer-nullish-coalescing
  finding is `high` only where `??` keeps the behaviour: the tested value's
  type allows no falsy value other than `null` and `undefined` (a type
  parameter counts by its constraint, an unconstrained one as anything; `any`,
  `unknown`, `{}` and `Object` allow `''` and `0`), or the test is an explicit
  null/undefined check. Elsewhere it is `low`, since `??` keeps `''`, `0`,
  `0n`, `false` and `NaN` where `||` replaces them. Any string, number,
  bigint or boolean type makes it `low`, literal unions such as
  `'light' | 'dark'` included.
- core: prefer-object-has-own, no-var, prefer-template, object-shorthand.

`RULES` in `src/stacks/js.rs` gives each rule the first Node version that
supports it, the ES edition of TypeScript's `lib` it needs, and the BCD keys of
what it suggests. A finding is `needs-newer` when the first of these pins is
below it, in this order, and `modern` otherwise:

1. `engines.node`: its lower bound (npm's semver range grammar: `||`, hyphen
   ranges, `^`, `~`, `x`, `>=`, `>`, `<`, spaces; `>20` is 21.0.0) below the
   rule's Node version (`to: "26"`). TS syntax rules are exempt: tsc compiles
   them down. So is browser code: an Astro client script, and a `.vue` or
   `.svelte` script unless the nearest `package.json` lists a framework that
   renders components on the server (`nuxt`, `@sveltejs/kit`, `astro`,
   `vike`, `vite-plugin-ssr`, `vitepress`, `vuepress`, `@vuepress/core`,
   `vite-ssg`, in any dependency list); the
   Astro frontmatter runs on Node and is limited.
2. The tsconfig, for a file tsc checks (TS, a `lang="ts"` component, Astro, JS
   with `allowJs` and `checkJs`): an ES API (`.at()`, `Object.hasOwn` ES2022,
   `replaceAll` ES2021, the ES2023 copy methods, ...) above the `lib` (or the
   default lib of `target`) is tsc's TS2550, so `upgrade.pin` is `tsconfig lib`
   (from the list) or `tsconfig target`, `to` the edition (`ESNext` above
   ES2025). Iteration syntax (spread, for-of) needs target ES2015.
   Top-level await needs `module` es2022/esnext/system/node16+/preserve and
   target ES2017 (TS1378), `import.meta` `module` es2020 or newer (TS1343):
   `upgrade.pin` is `tsconfig module` or `tsconfig target`.
3. The module kind of plain CommonJS JS: top-level await and `import.meta`
   are syntax errors there, so `upgrade.pin` is `package.json type`
   (`commonjs` to `module`), or `file extension` (`.cjs` to `.mjs`).
4. browserslist (not for TS syntax rules, which tsc lowers): a target that
   lacks one of the rule's BCD keys.

tsc emits CommonJS for a `.cts` file, and for a `.ts` (or an `allowJs` `.js`)
under `module: commonjs`, or under `module: node16`/`nodenext` without
`"type": "module"`: there `prefer-module`, `prefer-top-level-await` and
`prefer-import-meta-properties` are not run (tsc rejects top-level await and
`import.meta` in CommonJS output, TS1309 and TS1343). `pins.files.<file>.ts`
shows what the driver read (`target`, `lib`, `libYear`, `module`, `cjs`,
`topLevelAwait`, `importMeta`, `checked`). A tsconfig TypeScript cannot
resolve (an `extends` package that is not installed) is named in the stack
message, and the findings it would limit are `low`.

browserslist is resolved by the `browserslist` package in Node, never by hand:
the nearest `browserslist` file, `.browserslistrc` or `package.json`
`browserslist` key at or above the file (never above the repository), its
`production` section (else its default queries), then the queries to browser
versions. For each finding the driver checks every target against the
rule's BCD keys with web-features (`status.by_compat_key`, the first version
of Chrome, Edge, Firefox and Safari, desktop and mobile); Samsung Internet,
Opera, Android WebView, UC, QQ and KaiOS count as the Blink or Gecko version
baseline-browser-mapping gives them. A target neither covers (Opera Mini,
IE, BlackBerry, Baidu, a downstream version it does not list) is left out of
the floor and named once in the stack message (`browserslist: no feature
data, not evaluated: op_mini all`); the targets with data still form the
floor (with `defaults`, KaiOS 2.5/3.0 as Gecko 48/84 keep `.at()`
`needs-newer`).
`upgrade.pin` is `browserslist`, `from` the queries and `to` the versions that
have it (`safari 15.4`). `pins.files.<file>.browserslist` holds `config`,
`queries` and `targets`; a config that does not resolve makes the findings
it would limit `low`, with the error in the stack message.

The JS catalogue (`rules/js.yml`) runs through ast-grep on the JS and TS
files (ast-grep has no grammar for components). Nothing here passes
silently: without ast-grep those files are unscanned (`ast-grep not found:
...`); a missing `rules/js.yml`, or one without an `engines.node` rule, is a
stack error; a scanned file the temp copy lacks is unscanned, and a pin file
(package.json, tsconfig, browserslist config) the copy lacks is a stack error.

eslint-plugin-es-x adds a `baseline` check for JS files. It covers ES2022+
features only, from the per-feature table `ES_X` in `src/stacks/js.rs`, which
gives each es-x rule and the first Node release that ships the feature
unflagged. Examples: `Object.hasOwn` 16.9, `findLast` 18.0, the `v` flag 20.0,
Set methods and iterator helpers 22.0, `RegExp.escape` 24.0. A rule is enabled
only when the `engines.node` minimum (major.minor) is below that release.
Source status (2026-11-22): `Float16Array` and `RegExp.escape` at 24.0 are
confirmed by the Node 24.0.0 release notes; the other minimums follow the V8
version each Node line ships and are not yet confirmed from a primary source.
Treat `baseline` findings as advisory. Features that unicorn also suggests
carry the same minimum in both tables, and a test checks this. The check is
skipped when `engines.node` is missing, and for TS files (tsc lowers the
syntax).

**CSS** (`.css .scss .less`, and the `<style>` blocks of `.vue .svelte
.astro`, and their `style="..."` attributes; extensions in any case). stylelint 18 with
`js/modern-tara.stylelint.mjs`; `.scss` is parsed by `postcss-scss`, `.less`
by `postcss-less`, components by `postcss-html` (a `<style lang="scss">` or
`lang="less"` block by those two). A `<style>` block in another language
(`stylus`, `sass`) is not parsed, so the file is unscanned with that reason,
as is a block postcss-html skips for any other reason (a `postcss-disable`
comment); an empty `<style src="...">` holds no code and does not count.
A file under `node_modules/` or `.git/` is linted like any other
(`disableDefaultIgnores`), and a file stylelint returns no result for or
ignores is unscanned. These rules give `modern`:
color-function-notation (modern), media-feature-range-notation (context) and
the five `*-no-vendor-prefix` rules; declaration-block-no-redundant-longhand-properties
gives `modern` + `low` for the newer shorthands only. A vendor-prefix finding is
`high` only when stylelint's own fix gives a form that
stylelint-plugin-use-baseline knows and finds Baseline at the file's
`available` level, and that every browserslist target has; else `low`, since
removing the prefix breaks a browser that still needs it
(`-webkit-user-select`, `-webkit-backdrop-filter`, `-webkit-text-size-adjust`,
`-webkit-box-decoration-break`, `-webkit-background-clip: text`). The old
prefixed gradients (`-webkit-linear-gradient(top, ...)`, a different syntax)
and `media-feature-name-no-vendor-prefix` (its fix,
`min-device-pixel-ratio`, is no standard feature) are always `low`.
Logical properties come from @eslint/css `css/prefer-logical-properties` in
`.css` files (kind `modern`), as the CSS catalogue prescribes, and a stylelint
rule of the same name and messages covers `.scss`, `.less` and `<style>`
blocks, which @eslint/css does not parse (stylelint's own
`property-layout-mappings` and `value-keyword-layout-mappings` have other
rule ids and messages, so they are not used): the options keep only
`margin-left/right`, `padding-left/right`,
`border-left/right` (and their `-color`, `-style`, `-width`), `left` and
`right` (`LOGICAL_PROPERTIES` in `src/stacks/js.rs`) and the values of
`text-align`, `float`, `clear`, `resize`, ...; all `low`, with a fix or
without: the logical form is the physical one only in a left-to-right,
horizontal writing mode (and a positioned box's `left` and `right` are
often physical on purpose); `width`, `height`, `top`, `bottom`, the other properties and the
viewport units (`vh` → `dvh`, not `vb`, in the catalogue) are not reported. `plugin/use-baseline` gives `baseline`, with `available` taken from
the browserslist queries (`baseline widely|newly|<year>`), else `widely`.
browserslist is resolved as for JS (see above): a `modern` finding whose
suggestion a target lacks (media range syntax before Safari 16.4, the
space-separated `rgb()`, a logical property or shorthand) is `needs-newer`
with `upgrade.pin` `browserslist`; `pins.files.<file>` holds `browserslist`
and `available`. @eslint/css runs
with `languageOptions.tolerant`, so modern syntax its parser rejects
(`@custom-variant`, `@import "tailwindcss" source(none)`, CSS `if()`) does not make a
file unscanned; stylelint's syntax errors still do.

**PowerShell** (`.ps1 .psm1`). Runs wherever `pwsh` (PowerShell 7) is found,
Linux included; without it the stack is `skipped`. Host: `#Requires -Version 6+`
/ `-PSEdition Core` means pwsh 7 and `-PSEdition Desktop` means 5.1. Otherwise
a launcher in the repo (.cmd .bat .ps1 .xml .json … including UTF-16 task
XML) that names the script within 3 lines of `pwsh` or `powershell.exe`
decides; with no launcher the host is unknown. `ps/run-pssa.ps1` runs through
`pwsh -NoProfile -NonInteractive -File`, never a command string built from
paths; a runner that is missing, does not finish or writes no readable
output fails the stack and leaves every script unscanned. Rules:
PSAvoidUsingWMICmdlet gives `modern` with `low` confidence (the CIM cmdlets
return other objects, `CimInstance` without WMI methods, and reach remote
hosts over WinRM instead of DCOM, so the fix is not behaviour-neutral);
PSUseCompatibleSyntax
gives `baseline`, with TargetVersions 7.0, 5.1, or both for an unknown host. A
5.1 host adds a needs-newer note: PowerShell 7.7 is the newest stable. Only real
syntax errors (`ParseError` records) make a file unscanned; `using module` of a
module that is not installed (`ModuleNotFoundDuringParse`) and `TypeNotFound`
become a note and the file is analysed. `[SuppressMessageAttribute]` does not
hide findings (`-IncludeSuppressed`). `Invoke-ScriptAnalyzer` has no
`-LiteralPath` and its `-Path` is a wildcard, so the runner passes
`[WildcardPattern]::Escape(<file>)` (a file named `a[1].ps1` is analysed,
not skipped); a file that `Test-Path -LiteralPath` does not find, or whose
escaped path does not resolve to exactly that file, is unscanned, as is a
changed file whose name the temp copy cannot hold. The runner works the
same under pwsh 7 and Windows PowerShell 5.1.

**Go** (`.go`). Needs Go 1.26 or newer, whose `go fix` (cmd/fix) has the
modernizers; with an older Go or none the stack is `skipped`. Pins: the `go`
line of the nearest `go.mod` (`go 1.26.0`, `go 1.22`; a go.mod without one
counts as 1.16, as in Go; a go.mod the scan cannot read fails the stack). A module whose `go` line is newer than the
installed toolchain fails with that reason. Each module is copied: go.mod,
go.sum, `vendor/`, and every file in a folder that holds a .go file or below
such a folder (so `//go:embed` finds its files). Nested modules stay out;
folders of local `replace` directives come along. When the nearest `go.work`
at or above the module lists it in `use`, the copy also gets that go.work,
its go.work.sum and every `use` module in the same layout, and `GOWORK` points
at the copied go.work; otherwise `GOWORK=off`. Only changed files the go tool
builds are analysed, by the tool and by the catalogue: what `./...` leaves
out (a folder below a `vendor` folder at any depth, a `testdata` folder,
folders and file names starting with `_` or `.`) and files excluded by
`//go:build ignore` (without a `//go:build` line, by the legacy
`// +build ignore`; `// +build` lines count as go/build reads them) are
named in `message` and skipped, and `.go` files with no go.mod above them
are not analysed at all (no catalogue either). A generated file (go/ast's
rule: a `// Code generated … DO NOT EDIT.` line in a comment before the
package clause) is analysed with its package, but its findings, from vet
and from the catalogue, are dropped, because go fix does not edit it;
`message` says how many were skipped. `go list -e -json ./...` for
the host GOOS says which changed files that build compiled (GoFiles,
CgoFiles, TestGoFiles, XTestGoFiles), and only the packages holding them are
vetted: `go vet -vettool=<GOTOOLDIR>/fix -json -buildtag=false
-hostport=false ./<pkg>` for each (`buildtag` and `hostport` are correctness
checks, not modernizers). The folders of the other changed files are listed
and vetted again with GOOS=linux, then windows, then darwin (GOARCH=amd64,
`CGO_ENABLED=0`), until each file is covered; `message` names the files no
GOOS compiled. vet analyses each package as two units, named exactly (never
folded by a `_test` suffix: a folder `e2e_test` is a package of its own):
`<ImportPath>` (GoFiles and TestGoFiles) and `<ImportPath>_test`
(XTestGoFiles, which need the first). A unit with a JSON entry counts as
analysed. A unit fails when a `# <id>` failure header names it and it has no
entry (code that type-checks only on Linux), when an analyzer reports an
`error` for it, or when the JSON stream is cut (then every package of that
run fails); a failure header that names no listed unit (a dependency that
does not compile) silences its dependents, so when fewer `{}` objects came
than units without an entry, all of those fail. Failed units are retried
under the next GOOS; the module fails only when no GOOS analysed any changed
file, with each GOOS's error line. A file only a build tag or another GOOS includes
(`//go:build integration`, `//go:build tools`, `x_freebsd.go`, `y_arm64.go`, `linux && arm64`)
is then compiled by an extra pass for its (GOOS, GOARCH, `-tags`) combination, the fewest
custom tags that satisfy the constraint (GOARCH is the host's on the host GOOS, else amd64, else the first one the GOOS has (js and wasip1: wasm; the pairs come from `go tool dist list -json`) unless the file names another, no cgo; a constraint that only negates, such as `!amd64 && !arm64` or `!windows && !linux && !darwin`, also tries a GOOS and a GOARCH it does not name: freebsd/netbsd/openbsd, 386, then arm, then the rest, whichever pair is valid);
at most 3 such passes per module, and a file still uncovered after every pass has run that was beyond the cap, or whose constraint
no pass meets (`cgo`), is unscanned with the reason. A changed package go cannot load (`go list`
`Error` or `DepsErrors`, such as a `//go:embed` pattern on files git does not
track) is left out of vet and named in `message` with its error and what to
do; the stack fails only when no changed package of the host pass loads. A
finding's rule is `go/<analyzer>`, kind `modern`, confidence `high`, except
`go/omitzero` and analyzers not in `ANALYZERS` (`low`). The rules listed as
run are the analyzers `<GOTOOLDIR>/fix -flags` lists (the flags whose usage
is `enable "<name>" analysis`, `buildtag` and `hostport` left out); an
analyzer of `ANALYZERS` that this toolchain lacks is named in `message`. An `inline`
diagnostic without a fix ("cannot inline call to ioutil.ReadFile ... into a
file using go1.21") is not a finding: the inliner refuses std callees until
the file's go line reaches the toolchain's, so the catalogue reports those
calls with their real minimum, and an `inline` finding of a callee one of the
`INLINE_RULES` covers (`Call of ioutil.ReadAll …`, `Constant reflect.Ptr …`)
on a line that rule matched is dropped; another callee on the same line keeps
its finding. The catalogue must run: a missing `rules/go.yml`, no ast-grep or
a copy that cannot be made fails the stack, and a file the copy lacks is
unscanned. A raised-only `inline` finding whose base
pass refused the same std call as "declared using go1.<toolchain minor>"
(the callee's import path is in `go list std`; the inliner names the callee
by its package's own name, so an aliased import such as `iu "io/ioutil"` or
a dot import resolves to that path, a blank import never does, and when a
module package of the same name is imported too, the call on the line
decides; `go list std` is read once per scan; only if
that fails, a path with no dot in its first element) is `modern` `high`, its
message ending in "std replacement exists;
go fix applies it once the go line reaches 1.<minor>", and is never stepped.
When the callee is one an `INLINE_RULES` rule covers and the module's go line
is below that rule's `min` (`ioutil.ReadAll` at `go 1.13`: `io.ReadAll` is Go
1.16), it is `needs-newer` instead, `upgrade.pin` `go.mod go`, `to` that
`min`, as the catalogue rule would be (the call the rule's pattern does not
reach: a parenthesised callee, an aliased or dot import).
Such a call never vanishes with the raised copy: when that copy cannot be
made, does not load, reports errors or runs out of time, each refused std
call it did not show is reported from the base pass's refusal (same rule,
kind and confidence; a catalogued call, a generated file or a file the passes
do not analyse excepted), its message adding why, for example "the newer-Go
check could not run: its copy did not load, so this comes from go fix's
refusal alone". The raised vet runs' own notes appear in `message`.
When the `go` line is below the toolchain's minor, a second copy gets
`go <toolchain version>` (`go 1.27.4`, the go.work too) without its
`toolchain` line and runs the same passes (with `-mod=mod` unless the module
is vendored or in a workspace). Findings that only it shows (compared by
file, line, column, analyzer and message) are `needs-newer` with
`upgrade.pin` `go.mod go`; `to` is the first minor whose `go` line shows
them, found by vetting only their packages at each minor in between (if the
time budget runs out there, the rest keep the toolchain's minor and a note
says so; the stack still ends as `error` on purpose, because the needs-newer
check did not finish). Every go call gets `GOTOOLCHAIN=local`,
`GOFLAGS=-buildvcs=false` (an empty GOFLAGS falls back to `go env -w
GOFLAGS`), `GO111MODULE=on`, `NO_COLOR=1`, `GOWORK` as above and explicit
`GOOS`/`GOARCH` (the host's for the host pass), with the copy as its folder;
GOPATH, GOMODCACHE, GOPROXY and GOCACHE stay the user's. `--timeout` (default
600 s) is one budget for all go calls of the stack; when it runs out the stack
fails and `message` says what was not analysed. `newest` is the larger of the
toolchain's minor and `NEWEST_GO` (1.27); an older toolchain adds a note.


**C/C++** (`.c .h .cc .cpp .cxx .hh .hpp .hxx`, stack `cpp`).
This stack is available in v0.10.0 and newer and needs clang-tidy with the
checks in `src/stacks/cpp.rs` (LLVM
23.1.7 is pinned). A missing tool is `skipped`; an older tool that lacks a
selected check is also `skipped`, with its missing checks listed. Both
leave touched files unscanned, so `--gate` exits 2 unless `--allow-skipped
cpp` accepts that. Compiler errors, unreadable exports and missing include
files are unscanned too. The Claude Code `hook` does **not** run this stack:
compilation context and multiple standard passes do not fit its budget.
The full pre-commit hook does run it; the fast pre-commit hook accepts it
as excluded, alongside Rust, C# and Go.

Language is decided per file. A matching compilation command's last explicit
`-x c`, `-x c-header`, `-x c++` or `-x c++-header` wins; otherwise its
`-std=` decides. Without either, `.c` and `.h` are C, while `.cc .cpp
.cxx .hh .hpp .hxx` are C++. In particular, an ambiguous `.h` is **C**;
a header does not borrow a neighbouring translation unit's flags. Put a
direct header entry with `-x c++-header` in the database, or use a C++
header extension, to scan that header as C++.

Pins are resolved in this order, independently for each touched file:

1. The last `-std=` in a matching `compile_commands.json` entry, either
   its `arguments` vector or its tokenized `command` string. Commands
   are parsed, never executed. GNU dialects (`gnu++17`, `gnu11`) and
   aliases (`c++2a`, `c2x`) retain their meaning. Unsupported standards
   such as `c++26` are unscanned rather than silently replaced.
2. The nearest `CMakeLists.txt` with a literal
   `set(CMAKE_CXX_STANDARD N)` / `set(CMAKE_C_STANDARD N)` (last set),
   otherwise `target_compile_features(... cxx_std_N)` /
   `c_std_N`. With several targets, the lowest literal feature standard
   is conservative; no target/source association is inferred. These files
   are read, never configured: variables, includes, conditions and computed
   values are not evaluated. Line and bracket comments are ignored.
3. The nearest `meson.build` literal `cpp_std` (`c_std` for C),
   including string/list and dictionary `default_options`.
4. No readable pin: assume **C++17** or **C17**, with a `pin not found`
   message. JSON `stacks[].pins.files.<file>` records `standard`, `pin`,
   `value`, `source`, `found: false` and `compilation_database`;
   a found pin has `found: true`.

Listed databases at any depth are read, plus the conventional root and
`build/compile_commands.json` paths (including an ignored build database
in a work tree scan). A range or staged scan reads its revision/index's
database and pins, never a live build database from another snapshot.
Relative `directory` values are resolved against the database's folder;
relative `file` values against that directory. Absolute directories and
files must belong to the repository. Multiple matching commands use the
oldest readable standard and lower confidence; no configuration is claimed
to represent all builds. Response-file commands (`@flags.rsp`) are
unsupported and fail explicitly.

The source snapshot is copied, including listed local headers and build
support files. A private database in that copy rebases repository absolute
paths and compilation directories; external SDK paths remain external.
No CMake/Meson build or compiler command from the database is executed.
Generated or ignored headers absent from the snapshot are not recreated;
a resulting compiler error is unscanned. Without a matching database entry,
clang-tidy runs directly with `-- -x <language> -std=<pin>`: useful for a
small standalone file, but **every finding is low confidence**, because
defines, include paths and target flags are unknown. This mode never emits
a suggested patch.

Only the fixed `CPP_CHECKS` / `C_CHECKS` allowlists run, starting from
`Checks: '-*,...'` in an explicit tool-owned config. A repository's
`.clang-tidy` cannot add style, correctness or analyzer checks. C++ runs
these `modernize-` checks (prefix omitted):

- avoid-bind, concat-nested-namespaces, deprecated-headers, loop-convert,
  make-shared, make-unique, pass-by-value, raw-string-literal,
  replace-auto-ptr, replace-random-shuffle, return-braced-init-list,
  shrink-to-fit, unary-static-assert;
- use-emplace, use-equals-default, use-equals-delete,
  use-noexcept, use-nullptr, use-override, use-ranges, use-starts-ends-with,
  use-std-print, use-transparent-functors, use-uncaught-exceptions, use-using.

The fixed `EXCLUDED` list explains noisy checks: use-trailing-return-type,
use-auto, use-bool-literals, redundant-void-arg and
use-designated-initializers primarily choose spelling; use-nodiscard is API
policy; avoid-c-arrays changes storage/API design; use-default-member-init
chooses initialization policy. New upstream checks are not enabled
implicitly. For C, the separate allowlist contains only **use-nullptr**
(C23), which LLVM documents as supporting C as well as C++11.

The base pass uses the resolved standard. The same allowlist is replayed
at C++11/14/17/20/23, or C23, in ascending order above the pin; LLVM decides
which checks and matches the language mode supports.
A finding absent from earlier passes is `needs-newer`, with
`upgrade {pin, from, to}` naming the actual setting: `-std` (for example
`c++17 → c++23`), `CMAKE_CXX_STANDARD` (`17 → 23`),
`target_compile_features cxx_std_` (`cxx_std_17 → cxx_std_23`), or
`cpp_std`. Thus use-ranges first requires C++20, use-std-print C++23,
and C's use-nullptr C23. Replaying earlier checks also detects matches that only a later language
mode enables. Language mode does
not guarantee that the target's standard library implements the API.
A failed raised pass is a warning; base results remain. All native scan
passes share `--timeout` (default 300 s). Every file is scanned at its own
standard before any newer one, so the budget runs out on the needs-newer
passes first (a warning names those files); a file it left without its base
pass is unscanned.

Findings come from `--export-fixes` YAML, including byte offsets and
atomic replacements. **High confidence** requires one matching compilation
command, a nonempty, complete replacement set inside readable copied files,
and a rule in `SAFE`: **use-nullptr** or **use-override**. An out-of-bounds
replacement or alternative fixes in diagnostic notes lowers confidence.
Allocation, ownership, iteration, initialization, API and library rewrites
stay low even when LLVM exports a fix; user types, overloads and runtime
behaviour may matter. `modernize-loop-convert.MinConfidence=safe` and
`modernize-use-std-print.StrictMode=true` further constrain LLVM's output.
Only active `modern/high` fixes enter the shared `--patch` pipeline,
which enforces changed-line boundaries, waivers, overlap rejection and
rechecking. No edits are synthesized. `NOLINT*` tokens in comments are
masked without shifting bytes in the temporary copy; strings stay intact.
Use modern-tara waivers for an intentional exception. No extra C/C++
ast-grep catalogue is required.

**ast-grep catalogue** (`rules/*.yml`, `sgconfig.yml`; `metadata.gate/min`
decide needs-newer, `metadata.confidence` the confidence; a broken rule
file, an `Error:`/`ERROR:` line on stderr or a failed run makes the stack
`error`, never clean): C# `new HttpClient()`
in a method, `DateTime.UtcNow/Now` → `TimeProvider`, `new Random()` →
`Random.Shared` (all low); Rust `strip_prefix(..).unwrap_or(s | &s)` →
`trim_prefix` (1.100; low: ast-grep cannot see types, and `Path::strip_prefix`
matches too), `static X: OnceLock<T>` filled by `get_or_init` and never
`.set()`, `.try_insert()`, `.get()`, `.get_mut()`, `.take()` or `.into_inner()`
in the file → `LazyLock` (1.80; high only for a private static whose every
use in the file is the receiver of its one `get_or_init`, but
`rust-oncelock-static-lazylock-captures`, low, when a `get_or_init` may
capture: it sits in a function with parameters, its argument names a
`let`, `for`, `if let`/`while let`, match-arm, parameter or closure-parameter
binding of its function (lower-case names), or its argument holds a macro or
a string with `{name` (`format!("v{version}")`), or it can panic (`.unwrap()`,
`.expect(`, `Option::unwrap`, indexing, a macro such as `panic!`: a panic poisons a
`LazyLock` for good, where `OnceLock` retries; a panic inside a function the
closure calls is not seen); a heuristic that errs
towards low; and `rust-oncelock-static-lazylock-pub`, low, for a static with
a visibility such as `pub` or `pub(crate)`, one in a file whose module has
code in another file (a body-less `mod x;`, `include!`), either of which
may `.set()` it, one with a second `get_or_init`, and one used otherwise in
the file, `&X` handed on or `.wait()`),
`(std::time::)Duration::from_secs(x * 60 | 60 * x | x * 3600 | 3600 * x)` → `from_mins`/`from_hours` (1.91; no other `x * 60`;
clippy's duration_suboptimal_units only fires on constants; high),
`std::mem::size_of`, `size_of_val`, `align_of`, `align_of_val` → the prelude
name (1.80; high; not in a `use`, nor in a file where the bare name could be
something else: an item, binding or foreign import of that name, a glob import),
`a.partial_cmp(&b).unwrap()` → `total_cmp`/`cmp` (1.62, low), `cfg_if!` →
`cfg_select!` (1.95, low); Python
`asyncio.gather` → `TaskGroup` (3.11, low); JS/TS axios / node-fetch → global
`fetch` (low); Go (`metadata.gate: go`, read from go.mod; a rule on
`pkg.Name` text holds only in a file that imports the std package under its
own name, never for a module package of that name, another alias, a dot or a
blank import) `ioutil.ReadAll/
ReadFile/WriteFile/NopCloser/TempFile/TempDir` → `io`/`os` and
`ioutil.Discard` → `io.Discard` (1.16), `reflect.Ptr/PtrTo` →
`Pointer/PointerTo` (1.18), `importer.For` → `importer.ForCompiler` (1.12),
`types.NewSignature` → `types.NewSignatureType` (1.18),
`sort.Strings/Ints/Float64s` → `slices.Sort`
(1.21), a loop that deletes every map key → `clear` (1.21; not matched when
the loop body holds a comment) (all high), `ioutil.ReadDir` → `os.ReadDir`
(1.16) and `import "math/rand"` → `math/rand/v2` (1.22) (both low).
`JSON.parse(JSON.stringify())` has no rule here because unicorn
prefer-structured-clone already reports it.

## Tool home

modern-tara reads `js/`, `rules/`, `ps/`, `sgconfig.yml` and `tools.toml` from
its home folder: `MODERN_TARA_HOME` if set, else the nearest of the
executable's folder and its four parents that has `sgconfig.yml` and `js/`
(the unpacked release zip, or the repository for `target/<profile>/`), else
the executable's folder.

External tools are looked up on `PATH`, then in the usual install folders:
`~/.local/bin` (ruff, ast-grep), `~/.cargo/bin` (cargo, rustc, ast-grep), and
on Windows `%ProgramFiles%` (git, dotnet, node, pwsh, go), elsewhere
`~/.dotnet`, `/usr/share/dotnet`, `/opt/microsoft/powershell/7`, `/usr/bin`,
`/usr/local/go/bin`, `/usr/lib/go/bin`. On Windows that is `<name>.exe`;
only when neither `PATH` nor those folders have one, the first `PATH` folder
with `<name>.bat` or `<name>.cmd` (the default PATHEXT order) is taken, so
npm's `ast-grep.cmd` shim is found and a found `.exe` never changes. std runs
a batch file through `cmd.exe` with its own quoting and refuses an argument it
cannot quote.

## Cache

The Rust stack's target folder is `<base>/<fnv64 hash>`. `<base>` is
`MODERN_TARA_CACHE` if set, else `<OS cache folder>/modern-tara/cache`:
`%LOCALAPPDATA%` on Windows, `$XDG_CACHE_HOME` or `~/.cache` on Linux,
`~/Library/Caches` on macOS. It reaches about 820 MB for a Tauri app. To
evict it, delete the folder (or the whole `cache` folder); the next run is
then a cold run.

Each folder's `source.txt` names the repository it belongs to (first line)
and is rewritten on every use. `scan` prunes the cache at most once a day
(the time of `<base>/.pruned` says when it last did), after its report is
out: a folder whose repository no longer exists (a removed
`.claude/worktrees/<name>` work tree, say) or that went unused for 30 days
is removed. A folder whose lock (`.modern-tara.lock`) a running scan holds,
or whose repository cannot be looked at, is left alone; pruning holds that
lock itself until the folder is gone.

## Pinned tools

`tools.toml` lists the exact version of each external tool: ruff, ast-grep,
PSScriptAnalyzer and clang-tidy (`[sha256]` holds the SHA-256 of every download), and the npm set
(eslint, eslint-plugin-unicorn, eslint-plugin-es-x, typescript-eslint,
typescript, vue-eslint-parser, svelte-eslint-parser, svelte,
astro-eslint-parser, @eslint/css, stylelint, stylelint-plugin-use-baseline,
postcss, postcss-scss, postcss-less, postcss-html, browserslist, web-features,
baseline-browser-mapping), which must equal `js/package.json` (a test checks
this); `js/package-lock.json` pins every package with its integrity hash from
registry.npmjs.org, and none has an install script. A js or css scan whose
package is missing is `skipped` with the package's name. `modern-tara --version` prints a
`warning:` line for each pinned tool whose installed version differs or is
missing; the exit code stays 0. Rust, .NET, Node, git, pwsh and Go come from the
machine (`go fix`'s cmd/fix ships with the Go toolchain, so there is no
x/tools pin). git must be 2.30 or newer (`rev-parse --end-of-options`): a
scan in a git repository with an older git stops with exit 2 and says so.

The freshness workflow checks these pins every Monday at 05:17 UTC against the latest upstream versions without changing any files.
When a pin is outdated, it opens or updates the issue `Araç sürümleri güncel değil` with the outdated versions.
A held pin is reported as held with its reason instead of outdated: TypeScript stays below 7 until typescript-eslint accepts it, and eslint-plugin-unicorn stays below 81 because its prefer-top-level-await no longer checks CommonJS files.

Install or repair the set for the current user (both scripts read
`tools.toml` and leave a tool alone when it is already at its version):

- Windows: `scripts/install-tools.ps1` (PowerShell 7.6 LTS or newer): the ruff and
  ast-grep release archives for the platform from GitHub, SHA-256 checked,
  executables into `~/.local/bin` (`-BinDir`); PSScriptAnalyzer through
  `Save-PSResource -AsNupkg` into a temp folder, SHA-256 checked, then
  `Install-PSResource -Scope CurrentUser` from that folder; `npm ci
  --ignore-scripts` in `js/`. `-Only` runs some of these parts.
- Linux and macOS: `scripts/install-tools.sh`: the same, with PSScriptAnalyzer only when
  `pwsh` exists (through `install-tools.ps1 -Only PSScriptAnalyzer`).
  `MODERN_TARA_BIN` changes the executable folder.

Hashes in `tools.toml` cover x86_64 Windows/Linux and aarch64/x86_64 macOS.
The macOS assets are `ruff-<arch>-apple-darwin.tar.gz` and
`app-<arch>-apple-darwin.zip`; each hash was calculated from its upstream
GitHub release archive. SHA-256 uses `sha256sum`, falling back to
`shasum -a 256` on macOS. PSScriptAnalyzer uses the same Gallery package
through PowerShell 7.6 LTS or newer on every platform. Elsewhere the scripts
stop and name the missing `[sha256]` entry.

The release workflow builds `modern-tara-<target>.zip` for
`x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`,
`aarch64-apple-darwin` (Apple Silicon, `macos-15`) and
`x86_64-apple-darwin` (Intel, `macos-15-intel`). See the
[GitHub runner labels](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
macOS packages are available in v0.10.0 and newer. Keep the whole unpacked folder
together and put a symlink to `modern-tara` in `~/.local/bin` on macOS,
with that directory on PATH. The default build cache is
`~/Library/Caches/modern-tara/cache` and the hook log is
`~/Library/Caches/modern-tara/hook.log`; `MODERN_TARA_CACHE` and
`MODERN_TARA_HOOK_LOG` override them.

To move a pin: edit `tools.toml` (and, for npm, the exact versions in
`js/package.json`, then `npm install` in `js/`), check the rule names (the old
`no-array-for-each` is `no-for-each` in unicorn 80; stylelint 18 needs
stylelint-plugin-use-baseline 1.5.0 and Node ^22.22.2, ^24.15 or 26+), and raise the `NEWEST_*` constants in
`src/pins.rs` when a new stable ships.
`overrides` in `js/package.json` lifts `domutils` to a release without known
advisories: `htmlparser2` 9, which `postcss-html` 2.0.1 needs, asks for the old
one. Drop it once `postcss-html` takes a newer `htmlparser2`.


clang-tidy is pinned to **LLVM 23.1.7**, verified on 2026-12-13 against the
[official latest release](https://github.com/llvm/llvm-project/releases/tag/llvmorg-23.1.7).
The Windows x64 and Linux x64 `.tar.xz` assets were downloaded in full
and their SHA256 values computed locally; the names and hashes are in
`tools.toml`. `-Only clang-tidy` / `--only clang-tidy` downloads the
official asset, verifies its hash before extraction, verifies its native
version, and keeps the full LLVM layout in `<BinDir>/llvm-23.1.7`
(default `~/.local/bin/llvm-23.1.7`). The CLI finds that default tree
before PATH; a custom BinDir needs its LLVM `bin/` on PATH. Keeping the
resource headers and runtime libraries is necessary; moving just the
executable is insufficient. Downloads are large (about 0.9 GB Windows,
2.0 GB Linux) and extraction requires additional space.

**macOS limitation:** the official 23.1.7 release asset list has no macOS
binary. No macOS LLVM archive was downloaded or hashed, and the scripts do
not substitute an unverified community build. On macOS (and other platforms
without a verified asset), installation is limited to **clang-tidy already
on PATH**; if absent, the script says so and a touched cpp stack is
`skipped`. `modern-tara --version` reports its version or absence.
Native Linux/macOS execution still needs verification on those systems.

## GitHub Action

`runner.os` and `runner.arch` select the zip: Windows/Linux X64 or macOS
ARM64/X64. Unsupported combinations stop with exit 2 before downloading.
Every zip uses the same SHA-256 and build provenance verification. macOS
support is available in v0.10.0 and newer action and CLI releases.

```yaml
permissions:
  contents: read
steps:
  - uses: actions/checkout@<sha> # fetch-depth 0 saves the action an unshallow fetch
    with:
      fetch-depth: 0
      persist-credentials: false
  # Only for the Go stack: Go 1.26 or newer, else that stack is skipped.
  - uses: actions/setup-go@d8cbb8045d7f43706b9177cceb36c1f91a6644d5 # v7.1.0
    with:
      go-version: "1.27.4"
      cache: false
  - uses: bingoweb/modern-tara@v0.12.0
```

`@v0.12.0` runs release v0.12.0. `@<sha>`, the full 40-character id of a
release tag's commit, runs the release that commit's `Cargo.toml` names and
also checks that the release was built from that very commit
(`--source-digest`, below); a commit that is not a release tag's commit fails
there with exit 2. Any other ref (`@main`) needs the `version` input.

| input | default | meaning |
|---|---|---|
| `version` | the release of the tag or commit the action is used at | a release tag (`v<major>.<minor>.<patch>`, with an optional `-<pre-release>`), v0.7.0 or newer: older releases do not fail the gate when `--stacks` leaves out a stack the change touches, so a green run would be false; the action refuses an older tag with that reason |
| `range` | chosen from the event ([below](#which-commits-are-scanned)) | `a..b` or `a...b`, used as given; a value that starts with `-`, holds a space or has no `..` is refused |
| `args` | none | more `scan` arguments, split on spaces (`--repo <dir>` is one: the action itself passes no `--repo`, and `.` is scan's default); the action passes `--range`, `--json`, `--gate`, optionally `--format` and, from their inputs, `--sarif`, `--waivers` and `--allow-skipped` itself, so use the `range`, `annotations`, `sarif`, `waivers` and `allow-skipped` inputs instead of those options (`--range`, `--json`, `--format` and `--sarif` in `args` stop the action with exit 2; so do `-h`, `--help`, `-V` and `--version`, which would scan nothing); with `--stacks`, a change that touches a stack the list leaves out fails the gate (exit 2) unless `allow-skipped` names that stack |
| `waivers` | the scanned revision's own `modern-tara.toml` | a waiver file in the checkout, passed as `--waivers`; most repositories leave it empty |
| `annotations` | `true` | emit file and line annotations for active findings; `false` disables them without changing the JSON, job summary or gate |
| `sarif` | empty | write SARIF 2.1.0 to this path (relative to the scan step's working directory, or absolute), alongside JSON and optional annotations; no upload; the selected CLI release must support `--sarif`, otherwise exit 2 |
| `allow-skipped` | none, so a skipped stack, an unscanned file or a touched stack `--stacks` leaves out fails the gate | passed as `--allow-skipped` |
| `allow-pull-request-target` | `false` | `true` lets the action run under `pull_request_target`; read [pull_request_target](#pull_request_target) first |
| `archive`, `test-event` | none | for testing this action only ([below](#testing-the-action)) |

Output `report` is the JSON report's path. The scan step ends with the
scan's own exit code: 0, 1 for findings at the gate, 2 for a failed scan; a scan
that exits 0 or 1 without having written its report (a `-h` it took for a
request for its usage) did not scan, and ends the step with exit 2 as well.
Every stop before it (runner, refused event, fetch, download, attestation,
checksum, install) ends its step with exit 2, never 1.

### Which commits are scanned

| event | range |
|---|---|
| `pull_request` (and the other events with a `pull_request` payload) | `base...head`: what the pull request adds since its merge base |
| `merge_group` | `base_sha...head_sha` of the merge group |
| `push` to the default branch | `before..sha` when `before` is an ancestor of `sha`. After a force push (amend, rebase) `before...sha`, from their merge base, so a reworded red commit is never an empty diff. Every file of `sha` when `before` is all zeros (the branch was just created), is gone from GitHub, or shares no history with `sha` |
| `push` to any other branch, or a tag | `<default branch>...sha`: everything the branch adds to the default branch, however it was pushed (a new branch, a force push, a red push followed by a clean one). Every file of `sha` when it shares no history with the default branch |
| `workflow_dispatch`, `schedule` and the rest | as a push to the same ref without `before`: a branch against the default branch, the default branch itself every file |

Every file of `sha` is `--range <sha>..<sha> --all-lines`: each file of that
commit, read from the commit, never the work tree. A long-lived branch that
left the default branch long ago is scanned for everything it added since;
give it its own `range` if that is too much. The default branch comes from
`github.event.repository.default_branch`, else from
`git ls-remote --symref origin HEAD`. The step prints what it chose and why,
for example `modern-tara: <tip>...<sha> (push on refs/heads/feature: what it
adds to origin/main)`.

When the checkout is shallow the action first runs `git fetch --unshallow
origin` (when no `range` is given, or the `range` holds `...`). Then it
fetches what it compares with, unless the clone already holds it: the pull
request or merge group commits, a force-pushed-away `before` (GitHub still
serves it by its id for a while), or the default branch into
`refs/remotes/origin/<default>`. A failed fetch stops the step with exit 2
and names what could not be fetched: use `actions/checkout` with
`fetch-depth: 0` and, for a private repository, a token that can read it. A
clone that is still shallow stops with exit 2 as well, since a merge base in
a cut history can be wrong.

### pull_request_target

Under `pull_request_target` the action stops with exit 2 unless
`allow-pull-request-target: true`. That event runs the base branch's
workflow in the base repository, with a token that can write to it and with
its secrets, also for a pull request from a fork; and the action builds the
pull request's code there: Rust `build.rs` scripts and procedural macros run
in `cargo clippy`, MSBuild targets and NuGet in `dotnet restore`. That code
can read whatever the job can: the token `actions/checkout` keeps in the
checkout's git config, tokens and secrets in the environment, and on a
GitHub-hosted runner (passwordless sudo) the runner process's memory, which
holds the job's token and secrets. It can also write the base repository's
Actions cache, which later workflows restore. Prefer `pull_request`: it runs
a fork's code with a read-only token and no secrets, which is all this scan
needs.

With `allow-pull-request-target: true` the action still stops (exit 2) when
it sees a credential the build could read: `GITHUB_TOKEN`, `GH_TOKEN` or
`ACTIONS_ID_TOKEN_REQUEST_TOKEN` (`id-token: write`) in its environment, or
an `http.<url>.extraheader` or a plain `http.extraheader` in git's config
(the token `actions/checkout` persists, in `.git/config` or in the file v6
and later include from it), also one set through `GIT_CONFIG_*` variables.
Every file the checkout's own config includes is read whether or not git's
`includeIf` condition matches on this runner, since the build can read it
either way; includes inside those files are followed as git follows them,
so their conditions still apply. Every
`$RUNNER_TEMP/git-credentials-*.config` is read too: that is where
`actions/checkout` v6 and later keep the token of every checkout of the
job, so for v6 and later the check is complete. A second checkout made with
`actions/checkout` v4 or v5 (`path: tools`) keeps its token in its own
`.git/config`, which this check does not look at: every such checkout must
set `persist-credentials: false`. The stop names the file, never what it
holds. A malformed config or include, or a checkout git refuses to open
(dubious ownership: add `safe.directory`), stops the action too (exit 2)
rather than call it clean. It reads the configs git itself reads under the
job's environment, so a token left where a job-level `GIT_DIR`,
`GIT_CONFIG_NOSYSTEM` or `GIT_CONFIG_GLOBAL` points git away from is not
seen. It does not detect a token in a remote's
URL (`remote.<name>.url`) or in `url.<base>.insteadOf`, includes in
`.git/config.worktree`, or a credential helper's store (`~/.git-credentials`
and the like): keep those out of the job yourself. It cannot see
the job's permissions or the secrets in runner memory, so the job itself
must hold nothing worth stealing:

```yaml
on: pull_request_target
permissions:
  contents: read   # nothing else: no write, no id-token
jobs:
  modern-tara:
    runs-on: ubuntu-24.04
    # no environment:, and no secrets.* anywhere in this job
    steps:
      - uses: actions/checkout@<sha>
        with:
          fetch-depth: 0
          persist-credentials: false
      - uses: bingoweb/modern-tara@v0.12.0
        with:
          allow-pull-request-target: true
```

On a private repository `persist-credentials: false` leaves the action no
credential to fetch with; `fetch-depth: 0` with the pull request head in the
clone means it needs none. A `workflow_run` job that checks out a pull
request's head carries the same risk; the action cannot tell that apart
from a normal run and does not refuse it.

### Download, verification and tools

The action stops on runners other than Windows or Linux x64, and, before
any download, when the GitHub CLI (`gh`) is not on PATH. It downloads
`modern-tara-<target>.zip` and `SHA256SUMS` from the release and checks the
zip's build provenance with

```
gh attestation verify <zip> --repo bingoweb/modern-tara
  --signer-workflow bingoweb/modern-tara/.github/workflows/release.yml
  --source-ref refs/tags/<version> --deny-self-hosted-runners
  [--source-digest <sha>]        # when the action is used at a commit
```

so the zip must have been built by this repository's release workflow, for
that very tag, on a GitHub-hosted runner: an older attested zip cannot pass
under a newer tag. That check alone decides: a gh too old for it is named
only in its refusal (`gh may be too old: its help lacks …`, the flags its
`gh attestation verify --help` does not list), never from the help text
before it. Then it checks the zip's SHA-256 against `SHA256SUMS`.

It installs only the tools the changed files need: ast-grep always; ruff for
`.py`, `.pyi` and `.pyw`; clang-tidy for `.c .h .cc .cpp .cxx .hh .hpp .hxx`;
PSScriptAnalyzer for `.ps1` and `.psm1`; Node 26
(`actions/setup-node`) and the npm set for `.js .mjs .cjs .jsx .ts .mts .cts
.tsx .css .scss .less .vue .svelte .astro` (the extensions the stacks scan;
a test checks the list against them); and all of them when
`args` holds `--files`, `--all-lines` or `--staged`, or the changed files
cannot be listed. So a PowerShell Gallery outage cannot stop a Python-only
change. (The Linux install script of releases before 0.7.0 ignores this and
installs everything.) ruff and ast-grep go to `~/.local/bin`, which the
scan step alone puts first on its PATH, so the pinned ones run even when
the runner has another ruff on PATH; the action adds nothing to the job's
PATH. A failed install ends its step with exit 2. Node 26
from `actions/setup-node` does stay on PATH for the job's later steps (an
action cannot take a PATH entry back), which is why that step runs only when
the change has files the npm set lints. Rust, .NET, Go and pwsh come from the
runner (pwsh 7.6 or newer: a self-hosted runner needs it, the GitHub-hosted
windows-2025 and ubuntu-24.04 images have 7.6). The Go stack needs `actions/setup-go` with Go 1.26 or newer before
this step (as above); a runner's preinstalled older Go makes the stack
`skipped`.

The stderr summary goes to the job summary, followed by every finding's
file, line, column, kind, confidence, rule and message. Waived findings are
also listed, marked `waived`, with their reasons. A code fence longer than
any run of backticks covers the whole text (a file name may hold three).

By default, the scan step also emits an annotation for every active finding:
high-confidence `modern` findings use `::error`, all others use `::warning`.
Waived findings emit no command. Annotations name the file, line and column
and have the title `modern-tara: <rule>`, so GitHub can display them on the
pull request's **Files changed** tab. Set `annotations: 'false'` under
`with` to disable them. The gate still uses scan's exit code; annotation
commands themselves do not change it.

GitHub displays at most 10 error and 10 warning annotations per step. If
either count exceeds its limit, the job summary says so and gives both
counts; all findings remain listed in the summary and JSON, and every
command is still emitted to the log. The action uses Rust's `--format github`
when the binary's `scan --help` advertises `--format`; for older supported
releases it converts the JSON to the same escaped commands in PowerShell,
without scanning again. The `annotations` input controls both paths.

### Uploading SARIF

The action writes the file only when the `sarif` input names a path; it does
not upload it or request extra permissions. The CLI's `--sarif` option is
available in v0.10.0 and newer. Add a separate
[`upload-sarif` step](https://docs.github.com/en/code-security/how-tos/find-and-fix-code-vulnerabilities/integrate-with-existing-tools/upload-sarif-file):

```yaml
permissions:
  contents: read
  security-events: write
steps:
  - uses: actions/checkout@<sha>
    with:
      fetch-depth: 0
      persist-credentials: false
  - uses: bingoweb/modern-tara@v0.12.0
    with:
      sarif: modern-tara.sarif
  - uses: github/codeql-action/upload-sarif@v4
    if: ${{ !cancelled() && hashFiles('modern-tara.sarif') != '' }}
    with:
      sarif_file: modern-tara.sarif
      category: modern-tara
```

The upload condition also runs after a gate failure when a report exists.
Keep the SARIF file path distinct from the JSON report path. Missing parent
directories are not created. The scan step removes an old file at the SARIF
path before invoking the CLI. If an earlier action step fails before the scan
starts, a reused working directory must still avoid uploading a stale file.

By default the scan reports changed lines only. Uploading that subset is not
a whole-repository inventory: a later upload may close alerts outside the
latest change. For a complete inventory, use `args: --all-lines` with a separate
category. The action still chooses the event's revision; ensure the tools for
all relevant stacks are installed (the action installs only the touched ones).

### Testing the action

Two inputs exist for this repository's CI (the `action` job in
`.github/workflows/ci.yml`) and do not belong in other workflows:

- `archive`: a local `modern-tara-<target>.zip` with `SHA256SUMS` next to
  it, run instead of the release download. Its SHA-256 is checked, its build
  provenance is not (a warning says so); it cannot be combined with
  `version`, and it is refused (exit 2) unless the action itself runs from
  a folder in the workspace (`uses: ./...`). The CI job builds the zip from the commit under test, so it
  needs no release of that commit.
- `test-event`: a JSON file with `event_name`, `sha`, `ref`, `before`,
  `default_branch`, and for `pull_request*` and `merge_group` `base` and
  `head`, which replaces the workflow's own event when the range is chosen.
  The `pull_request_target` check always reads the real event.

## init

Run `modern-tara init` in your repository (or `modern-tara init --repo PATH`)
to write `.github/workflows/modern-tara.yml` with this release's action:

```yaml
name: modern-tara
on:
  pull_request:
permissions:
  contents: read
jobs:
  modern-tara:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          fetch-depth: 0
          persist-credentials: false
      - uses: bingoweb/modern-tara@v0.12.0
```

If the file already exists, the command exits 2 without changing it; use
`--force` to overwrite it.

## Timings

Release build on Windows 11, stacks in parallel threads. "Cold" is the first
run, "warm" the second.

| repository / change | stacks | files | cold | warm |
|---|---|---|---|---|
| a .NET MCP server, a commit range | csharp | 6 | 31.5 s | 32.2 s |
| a small Rust crate, `--files src/*.rs --all-lines` (fresh cache) | rust | 8 | 1.8 s | 1.5 s |
| a Tauri app, last 5 `.rs` commits | rust | 5 | 129.8 s | 12.4 s |
| a workspace of 17 manifests, one file of one crate (v0.11.0) | rust | 1 | 22.3 s | 2.2 s |
| the same file with v0.10.0, which checked the whole workspace | rust | 1 | 21.6 s | 10.3 s |
| the same workspace, every manifest | cargo | 17 | 0.1 s | 0.1 s |
| a Python + JS app, 4 commits | python, js | 16 + 1 | 2.7 s | 2.8 s |
| a Python + PowerShell tool, 10 commits | python, powershell | 2 + 2 | 11.9 s | 7.4 s |
| a JS course repository, 10 commits (`--git-safe`) | js | 39 | 6.0 s | 5.9 s |
| the Tauri app, last 10 TS commits | js (TS), css | 25 + 3 | 8.9 s | 7.9 s |
| a Go service (go 1.26.0, one module), `--all-lines` | go | 166 | 35.9 s | 24.2 s |
| the Go service, last 5 `.go` commits | go | 20 | – | 23.1 s |

The Go rows ran while other programs kept the CPU near 100%, with a warm
module cache; each scan made a host, a GOOS=linux and a raised-copy `go vet`.

C# warm is not faster: both `dotnet format` passes reload the workspace on
every run. When the cold Tauri compile ran at the same time, the C# scan took
52–58 s. The worst case per stack is the timeout times the sequential
children:

- rust: 2 clippy runs × 900 s
- csharp: 300 s restore + 300 s `Compile` listing (style copy only; once more for
  each round of projects only MSBuild knows of) + 300 s for the repository's own
  analyzers and generators + 600 s format (the style and analyzer copies run in
  parallel; restore and format once per solution folder when `$(SolutionDir)` is
  used) + 300 s for the compiler + 300 s when MSBuild printed a message while the
  projects loaded; with `--patch`, each recheck is
  a scan of its own and 300 s for the compiler, and 300 s once for the source
  (writing the copies is not counted: seconds, or minutes when a project takes
  tens of thousands of files from outside its folder)
- js: 300 s
- css: 120 s
- powershell: 180 s
- python: up to 9 ruff runs × 120 s (each normally under 0.2 s)
- cpp: 300 s shared by all files and standard passes
- go: 600 s for the whole stack (per module, a `go list` and a `go vet` for
  each GOOS pass, up to 4, the same vet passes on the raised copy, and one
  vet per GOOS and minor in between, all from one budget)

The ast-grep pass adds up to 60 s on every stack.

## Building and testing

`tests/mcp.rs` drives the actual server over stdin/stdout: legacy negotiation,
modern discovery, scan/patch/baseline/rule tools, protocol errors, source isolation,
default build exclusions, explicit Rust builds, repository byte snapshots (including
Git metadata), and cancellation/timeout/EOF with a sleeping grandchild. Native Ruff
is required for scan and patch assertions; those checks do not silently skip.


`tests/cpp.rs` covers real clang-tidy scans with and without a compilation
database, C23, exported patches, output formats, upgrades, waivers, baseline
comparison and revision/index isolation. A missing clang-tidy is reported
and returns early, following the other integration fixtures; pin/YAML and
missing-tool unit tests always run. Native Windows 23.1.7 was exercised
locally; Linux/macOS native runs are not implied by a Windows test run.

`cargo build --release`; `cargo test` runs unit tests, fixture repositories
built from `tests/fixtures/` (most stack tests skip a missing tool; the patch
fixtures require the native tools, so they cannot pass without checking a patch) and
`tests/action.rs`, which runs the action's steps under pwsh, the way a
runner does, on repositories built at test time. CI
(`.github/workflows/ci.yml`) runs `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and
`cargo nextest run --locked --no-fail-fast` (the same tests, each in its own
process; locally `cargo test` runs them as well) on Windows and Linux (job
`test`), and the action itself on both (job `action`, see
[Testing the action](#testing-the-action)): with a zip built like a
release's for a normal push, a force push, a new branch and a branch after a
red push, then with a published release, for its download and attestation.

A release is a `v*` tag that matches `Cargo.toml`'s version and points at a
commit on `main`. `.github/workflows/release.yml` checks both first (job
`verify`), runs ci.yml on the tagged commit (job `ci`), and only then builds
`x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu` and uploads
`modern-tara-<target>.zip` (executable, `js/` without `node_modules`,
`rules/`, `ps/`, `scripts/install-tools.*`, `sgconfig.yml`, `tools.toml`,
`LICENSE`; the maintainers' `scripts/retain.ps1` and `scripts/package.ps1` are
not in it) and
`SHA256SUMS`. Each build job unpacks its own zip the way a user does
(Expand-Archive, unzip) and runs `modern-tara --version` from it, outside the
checkout: it must print the tag's version and find its home and a readable
`tools.toml` in the unpacked folder. The build jobs have read-only
permissions and hand the zips over as a workflow artifact; a separate
`attest` job checks them against their SHA-256 lines, attests their build
provenance, and makes the release in three steps: it is created as a draft
with every asset, checked to hold exactly `SHA256SUMS` and both zips, and only
then published. The repository uses immutable releases: once published, a
release's assets and tag cannot change and the tag name cannot be used again,
so nothing is published before it is complete. A tag with a `-`
(`v1.2.3-rc.1`) is published as a pre-release (`--prerelease`); any other tag
is a stable release.

A last job (`retain`, one at a time: concurrency group `release-retain`) keeps
the newest five stable releases by version (semantic version order, not by
date) and deletes the older ones with their tags, and the pre-releases that
are older than the newest stable one. Drafts, tags that are not
`v<major>.<minor>.<patch>[-<pre-release>]` in ASCII (a capital `V`, a `+build`
suffix) and the tag being released are never deleted. A deleted tag name
cannot be reused, so a pin to a deleted release must move up. Run with
`-DryRun`, `scripts/retain.ps1` prints what would be deleted and deletes
nothing (`-ReleasesJson <file> -DryRun -Current <tag>`).

Re-running the workflow for a tag is safe. If the tag's release is already
published with `SHA256SUMS` and both zips, the `attest` job skips attesting,
creating and publishing and succeeds (a rebuild would not give the same zips,
and a published release cannot change); a published release that lacks an
asset fails the job. If an earlier run died before publishing, its draft
release is deleted first and a new one is made, so the tag never ends up with
two releases. The `action` job of ci.yml tests the newest stable published
release, looked up at run time, so the retention can never delete the version
it tests.
