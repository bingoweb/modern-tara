//! Native patches on fixture repositories, including the unchanged and waived
//! occurrences of the same rule. No tool may alter the scanned repository.

use serde_json::Value;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new("git")
        .args([
            "-c",
            "user.name=modern-tara-test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap().flatten() {
        let path = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &path);
        } else {
            fs::write(path, fs::read(e.path()).unwrap()).unwrap();
        }
    }
}

impl Scratch {
    fn fixture(name: &str) -> Scratch {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let s = Scratch(std::env::temp_dir().join(format!("mt-patch-{name}-{}-{n}", std::process::id())));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(format!("patch-{name}"));
        copy(&source.join("base"), &s.repo());
        git(&s.repo(), &["init", "-q", "-b", "main"], b"");
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "base"], b"");
        copy(&source.join("change"), &s.repo());
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "change"], b"");
        s
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
    fn patch(&self) -> PathBuf {
        self.0.join("fix.patch")
    }

    fn scan(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_modern-tara"))
            .arg("scan")
            .arg("--repo")
            .arg(self.repo())
            .args(args)
            .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
            .env("MODERN_TARA_CACHE", self.0.join("cache"))
            .output()
            .unwrap()
    }

    fn scan_patch(&self) -> (Value, String) {
        let out = self.scan(&["--range", "HEAD~1..HEAD", "--gate", "--patch", self.patch().to_str().unwrap()]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        for stack in report["stacks"].as_array().unwrap() {
            assert_eq!(stack["status"], "ok", "native tool must run: {report}");
        }
        assert_eq!(out.status.code(), Some(1), "{report}");
        (report, fs::read_to_string(self.patch()).unwrap())
    }
}

fn changed_lines(diff: &str) -> Vec<&str> {
    diff.lines().filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || (l.starts_with('-') && !l.starts_with("---"))).collect()
}

#[test]
fn python_patch_applies_without_fixing_unchanged_or_waived_occurrences() {
    let s = Scratch::fixture("python");
    let original = fs::read(s.repo().join("app.py")).unwrap();
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert_eq!(report["patch"]["hunks"], 1);
    assert!(diff.contains("--- a/app.py\n+++ b/app.py\n"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("untouched") && !l.contains("waived")), "{diff}");
    assert!(diff.contains("+label = \"ç\"; value = \"changed\""), "{diff}");
    assert!(!diff.contains("b/waived.py"), "{diff}");
    assert!(report["waived"].as_array().unwrap().iter().any(|f| f["rule"] == "UP018"));
    assert_eq!(fs::read(s.repo().join("app.py")).unwrap(), original);
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    let after = s.scan(&["--gate", "--quiet"]);
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stdout));
    assert!(fs::read_to_string(s.repo().join("app.py")).unwrap().starts_with("untouched = str(\"old\")"));
}

#[test]
fn javascript_patch_applies_and_keeps_same_rule_on_unchanged_and_waived_lines() {
    let s = Scratch::fixture("js");
    let original = fs::read(s.repo().join("app.cjs")).unwrap();
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert!(diff.contains("+const changed = require(\"node:path\");"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("untouched") && !l.contains("waived")), "{diff}");
    assert!(!diff.contains("b/waived.cjs"), "{diff}");
    assert_eq!(fs::read(s.repo().join("app.cjs")).unwrap(), original);
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    let after = s.scan(&["--gate", "--quiet"]);
    assert_eq!(after.status.code(), Some(0), "{}", String::from_utf8_lossy(&after.stdout));
}

/// The `prefer-template` fix of `ESLint` keeps the spaces that stood around each `+`;
/// the patch has none, whatever the expression, and leaves comments and the
/// file's own templates alone.
#[test]
fn template_literals_in_a_patch_have_no_leftover_spaces() {
    let s = Scratch::fixture("js");
    let old = "export const f = async (id, x) => [\n  '/a/' + id + '/b',\n  'n-' + (x + 2) + '.pdf',\n  'k' +\n    (await x) + ' { ' + `${ id }`,\n  'c' + /* why */ id,\n];\n";
    let new = "export const f = async (id, x) => [\n  `/a/${id}/b`,\n  `n-${x + 2}.pdf`,\n  `k${await x} { ` + `${ id }`,\n  `c${  /* why */ id}`,\n];\n";
    for name in ["t.mjs", "t.ts"] {
        fs::write(s.repo().join(name), old).unwrap();
    }
    git(&s.repo(), &["add", "-A"], b"");
    git(&s.repo(), &["commit", "-qm", "templates"], b"");
    s.scan_patch();
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    for name in ["t.mjs", "t.ts"] {
        assert_eq!(fs::read_to_string(s.repo().join(name)).unwrap(), new, "{name}");
    }
}

#[test]
fn patch_stdout_is_only_diff_with_json_saved_separately() {
    let s = Scratch::fixture("python");
    let json = s.0.join("report.json");
    let out = s.scan(&["--range", "HEAD~1..HEAD", "--patch", "-", "--format", "none", "--json", json.to_str().unwrap(), "--quiet"]);
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
    assert_eq!(report["patch"]["file"], "-");
    assert!(out.stdout.starts_with(b"diff --git "));
    git(&s.repo(), &["apply", "--check", "-"], &out.stdout);
    let plain = s.scan(&["--range", "HEAD~1..HEAD", "--quiet"]);
    let plain: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain.get("patch").is_none());
}

#[test]
fn patch_uses_index_bytes_and_does_not_change_the_worktree_or_index() {
    let s = Scratch::fixture("python");
    git(&s.repo(), &["reset", "--soft", "HEAD~1"], b"");
    fs::write(s.repo().join("app.py"), "worktree = str(\"different\")\n").unwrap();
    let index = git(&s.repo(), &["ls-files", "--stage"], b"").stdout;
    let out = s.scan(&["--staged", "--patch", s.patch().to_str().unwrap(), "--gate", "--quiet"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let diff = fs::read_to_string(s.patch()).unwrap();
    assert!(diff.contains("value = str(\"changed\")") && !diff.contains("different"), "{diff}");
    assert_eq!(git(&s.repo(), &["ls-files", "--stage"], b"").stdout, index);
    assert_eq!(fs::read_to_string(s.repo().join("app.py")).unwrap(), "worktree = str(\"different\")\n");
    git(&s.repo(), &["apply", "--cached", "--check", s.patch().to_str().unwrap()], b"");
}

#[test]
fn small_patch_is_in_hook_context_and_remains_applicable() {
    let s = Scratch::fixture("python");
    fs::write(s.repo().join("app.py"), "untouched = str(\"old\")\n\nlabel = \"ç\"; value = str(\"hook\")\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("hook")
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .env("MODERN_TARA_CACHE", s.0.join("cache"))
        .env("MODERN_TARA_HOOK_TIMEOUT", "15")
        .env("MODERN_TARA_HOOK_LOG", s.0.join("hook.log"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({"hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{"file_path":s.repo().join("app.py")}});
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", fs::read_to_string(s.0.join("hook.log"))));
    let text = report["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    let start = text.find("diff --git ").expect("small diff in context");
    let diff = &text[start..];
    assert!(diff.lines().count() <= 40);
    git(&s.repo(), &["apply", "--check", "-"], diff.as_bytes());
}

#[test]
fn patch_output_cannot_overwrite_source_and_aliased_outputs_are_refused() {
    let s = Scratch::fixture("python");
    let source = s.repo().join("app.py");
    let original = fs::read(&source).unwrap();
    let out = s.scan(&["--all-lines", "--patch", source.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("overwrite"));
    assert_eq!(fs::read(source).unwrap(), original);
    let output = s.0.join("report");
    fs::write(&output, "").unwrap();
    let alias = s.0.join("./report");
    let out = s.scan(&["--all-lines", "--patch", output.to_str().unwrap(), "--json", alias.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("distinct paths"));
}

/// Each native provider must produce a checked patch, beyond the required
/// Python/JS fixtures. These fixtures have no external package dependencies.
fn native_patch(name: &str, expected: &str) {
    let s = Scratch::fixture(name);
    let (report, diff) = s.scan_patch();
    assert_eq!(report["patch"]["files"], 1, "{report}");
    assert!(diff.contains(expected), "{diff}");
    assert_eq!(git(&s.repo(), &["status", "--porcelain", "--ignored", "--untracked-files=all"], b"").stdout, Vec::<u8>::new());
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
}

#[test]
fn rust_machine_applicable_patch() {
    native_patch("rust", ".find(");
}

#[test]
fn css_native_fix_patch() {
    native_patch("css", "rgb(1 2 3)");
}

/// stylelint gives one edit per node and pass: the second colour of a
/// declaration and the second feature of a query come without one. The patch
/// holds them all, or the line would keep its finding and the file drop out.
#[test]
fn css_patch_fixes_every_finding_of_one_declaration() {
    let s = Scratch(std::env::temp_dir().join(format!("mt-patch-css-overlap-{}", std::process::id())));
    let file = s.repo().join("a.css");
    fs::create_dir_all(s.repo()).unwrap();
    let old = "a {\n  color: red;\n}\n";
    let new = "\u{feff}/* ğ */\na {\n  box-shadow: 0 1px rgba(1, 2, 3, 0.5), 0 2px rgba(4, 5, 6, 0.25), 0 3px rgba(7, 8, 9, 0.75);\n}\n@media (min-width: 10px) and (max-width: 20px) {\n  a {\n    color: rgba(1, 2, 3, 0.5);\n  }\n}\n";
    fs::write(&file, old).unwrap();
    git(&s.repo(), &["init", "-q", "-b", "main"], b"");
    git(&s.repo(), &["add", "-A"], b"");
    git(&s.repo(), &["commit", "-qm", "base"], b"");
    fs::write(&file, new).unwrap();
    git(&s.repo(), &["commit", "-qam", "change"], b"");
    let (report, diff) = s.scan_patch();
    git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
    let want = "\u{feff}/* ğ */\na {\n  box-shadow: 0 1px rgb(1 2 3 / 0.5), 0 2px rgb(4 5 6 / 0.25), 0 3px rgb(7 8 9 / 0.75);\n}\n@media (width >= 10px) and (width <= 20px) {\n  a {\n    color: rgb(1 2 3 / 0.5);\n  }\n}\n";
    assert_eq!(fs::read_to_string(&file).unwrap(), want, "{diff}{report}");
}

#[test]
fn go_native_suggested_fix_patch() {
    native_patch("go", "v any");
}

#[test]
fn csharp_dotnet_format_patch() {
    native_patch("csharp", "Contains('a')");
}

/// A C# file with fixes that reach beyond their finding's line: a collection
/// expression has its closing bracket below it, a generated regex adds a member
/// and makes its class partial. The patched project still builds, keeps its
/// lines and line ends (a file with LF gets no CRLF from Windows), the
/// finding on an unchanged line stays, and so does the `DllImport`, whose
/// successor needs a setting in the project file.
#[test]
fn csharp_patch_takes_whole_fixes_and_still_builds() {
    for end in ["\n", "\r\n"] {
        let s = Scratch::fixture("csharp");
        let old = [
            "internal static class Old",
            "{",
            "    internal static string[] Kept() => new[] { \"kept\" };",
            "    internal static void Unused() { int unused = 1; }",
        ];
        let new = [
            "",
            "    internal static bool First(string s) => s.IndexOf(\"a\", System.StringComparison.Ordinal) >= 0;",
            "",
            "    internal static string[] Second(bool x, string b) =>",
            "        x",
            "            ? new[]",
            "            {",
            "                \"one\",",
            "                b,",
            "            }",
            "            : new[]",
            "            {",
            "                \"two\",",
            "                b,",
            "            };",
            "}",
            "",
            "internal static class Matcher",
            "{",
            "    internal static bool Third(string s) =>",
            "        System.Text.RegularExpressions.Regex.IsMatch(s, \"^[a-z]+$\");",
            "}",
            "",
            "internal static class Native",
            "{",
            "    [System.Runtime.InteropServices.DllImport(\"kernel32.dll\")]",
            "    internal static extern uint GetTickCount();",
            "}",
            "",
        ];
        let file = s.repo().join("Several.cs");
        fs::write(&file, [&old[..], &["}", ""]].concat().join(end)).unwrap();
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "old"], b"");
        fs::write(&file, [&old[..], &new[..]].concat().join(end)).unwrap();
        // The formatter calls each member it adds to a class in one run `MyRegex`.
        let is_match = |name: &str, pattern: &str| {
            format!("    internal static bool {name}(string s) =>{end}        System.Text.RegularExpressions.Regex.IsMatch(s, \"{pattern}\");{end}")
        };
        for (file, class, members) in [
            ("Split.One.cs", "Split", is_match("One", "^a+$")),
            ("Split.Two.cs", "Split", is_match("Two", "^b+$")),
            ("Twice.cs", "Twice", format!("{}{end}{}", is_match("One", "^a+$"), is_match("Two", "^b+$"))),
        ] {
            fs::write(s.repo().join(file), format!("internal static partial class {class}{end}{{{end}{members}}}{end}")).unwrap();
        }
        git(&s.repo(), &["add", "-A"], b"");
        git(&s.repo(), &["commit", "-qm", "several"], b"");
        let (report, diff) = s.scan_patch();
        let skipped = report["patch"]["skipped"].to_string();
        assert!(skipped.contains("does not compile as before: Split."), "{report}");
        assert!(skipped.contains("SYSLIB1045: the formatter gives the members") && !diff.contains("Twice.cs"), "{report}\n{diff}");
        assert_ne!(diff.contains("Split.One.cs"), diff.contains("Split.Two.cs"), "one of the two members can stay: {diff}");
        assert!(report["patch"]["files"] == 2 && !diff.contains("modern-tara"), "{report}\n{diff}");
        assert!(report["patch"]["skipped"].to_string().contains("App.csproj does not set `AllowUnsafeBlocks`"), "{report}");
        git(&s.repo(), &["apply", s.patch().to_str().unwrap()], b"");
        let after = fs::read_to_string(&file).unwrap();
        assert_eq!(after.matches("\r\n").count(), if end == "\n" { 0 } else { after.matches('\n').count() }, "{after:?}");
        let lines: Vec<&str> = after.lines().map(str::trim).collect();
        for line in [old[2].trim(), "\"one\",", "\"two\",", "b,", "];", "internal static partial class Matcher"] {
            assert!(lines.contains(&line), "{line} in {after}");
        }
        assert!(!after.contains("Ordinal") && !after.contains("Regex.IsMatch(") && after.contains("GeneratedRegex("), "{after}");
        let build = Command::new("dotnet").args(["build", "-nologo", "-v", "q"]).current_dir(s.repo()).output().unwrap();
        assert!(build.status.success(), "{}\n{after}", String::from_utf8_lossy(&build.stdout));
    }
}

/// The compile check of a patch writes into the copy only, wherever the
/// project puts its output, runs nothing hung on the copy of that output, and
/// passes no file of a project the compiler never got to.
#[test]
fn csharp_patch_check_leaves_the_machine_alone_and_passes_nothing_unchecked() {
    let s = Scratch::fixture("csharp");
    let own = s.0.join("own");
    fs::create_dir_all(&own).unwrap();
    for file in ["Out.dll", "Out.xml", "Out.pdb", "Out.sarif"] {
        fs::write(own.join(file), "mine").unwrap();
    }
    let at = |file: &str| own.join(file).display().to_string();
    let project = |rest: &str| {
        format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup>\n{rest}</Project>\n")
    };
    let out = format!(
        "  <PropertyGroup><AppendTargetFrameworkToOutputPath>false</AppendTargetFrameworkToOutputPath><OutputPath>{}</OutputPath><DocumentationFile>{}</DocumentationFile><PdbFile>{}</PdbFile><ErrorLog>{}</ErrorLog></PropertyGroup>
  <Target Name=\"Install\" AfterTargets=\"CopyFilesToOutputDirectory\"><WriteLinesToFile File=\"{}\" Lines=\"installed\" /></Target>\n",
        at(""),
        at("Out.xml"),
        at("Out.pdb"),
        at("Out.sarif"),
        at("installed.txt")
    );
    let far = format!("  <PropertyGroup><IntermediateOutputPath>{}</IntermediateOutputPath></PropertyGroup>\n", at("obj/"));
    let uses = |name: &str, more: &str| project(&format!("  <ItemGroup><ProjectReference Include=\"../{name}/{name}.csproj\" {more}/></ItemGroup>\n"));
    let signed = "  <PropertyGroup><SignAssembly>true</SignAssembly><AssemblyOriginatorKeyFile>gone.snk</AssemblyOriginatorKeyFile></PropertyGroup>\n";
    // `Lost` needs a file only its own build machine has, `Signed` a key.
    for (dir, text) in [
        ("Out", project(&out)),
        ("Far", project(&far)),
        ("Lost", project("")),
        ("Signed", project(signed)),
        ("NeedsLost", uses("Lost", "")),
        ("NeedsOut", uses("Out", "Targets=\"Build\" ")),
    ] {
        fs::create_dir_all(s.repo().join(dir)).unwrap();
        fs::write(s.repo().join(dir).join(format!("{dir}.csproj")), text).unwrap();
    }
    fs::write(s.repo().join("Lost/Lost.cs"), "namespace Lost;\n\npublic class Half\n{\n    public Generated Other { get; set; }\n}\n").unwrap();
    // The project at the root would compile them all.
    fs::write(s.repo().join("App.csproj"), project("  <ItemGroup><Compile Remove=\"*/**\" /></ItemGroup>\n")).unwrap();
    git(&s.repo(), &["add", "-A"], b"");
    git(&s.repo(), &["commit", "-qm", "projects"], b"");
    let dirs = ["Out", "Far", "Lost", "Signed", "NeedsLost", "NeedsOut"];
    for dir in dirs {
        let text = format!("namespace {dir};\n\npublic static class New\n{{\n    public static bool Has(string s) => s.Contains(\"a\");\n}}\n");
        fs::write(s.repo().join(dir).join("New.cs"), text).unwrap();
    }
    git(&s.repo(), &["add", "-A"], b"");
    git(&s.repo(), &["commit", "-qm", "code"], b"");
    let (report, diff) = s.scan_patch();
    let found = |dir: &str| report["findings"].as_array().unwrap().iter().any(|f| f["file"] == format!("{dir}/New.cs") && f["rule"] == "CA1847");
    assert!(dirs.iter().all(|dir| found(dir)), "{report}");
    let taken: Vec<&str> = dirs.into_iter().filter(|dir| diff.contains(&format!("+++ b/{dir}/New.cs"))).collect();
    assert_eq!(taken, ["Out", "NeedsOut"], "{report}\n{diff}");
    let skipped = |dir: &str| {
        let all = report["patch"]["skipped"].as_array().unwrap();
        all.iter().filter(|s| s["file"] == format!("{dir}/New.cs")).map(|s| s["reason"].as_str().unwrap()).collect::<Vec<_>>().join("\n")
    };
    for dir in ["Lost", "NeedsLost"] {
        assert!(
            skipped(dir).contains("no verified fix: ") && skipped(dir).contains("does not compile in the copy") && skipped(dir).contains("CS0246"),
            "{report}"
        );
    }
    assert!(skipped("Signed").contains("does not compile in the copy without the patch either") && skipped("Signed").contains("CS7027"), "{report}");
    assert!(skipped("Far").contains("outside the repository"), "{report}");
    for file in ["Out.dll", "Out.xml", "Out.pdb", "Out.sarif"] {
        assert_eq!(fs::read_to_string(own.join(file)).unwrap(), "mine", "{file}");
    }
    assert!(!own.join("installed.txt").exists() && !own.join("obj/Far.dll").exists());
}

#[test]
fn catalogue_uses_its_fix_field_only_for_definite_findings() {
    let s = Scratch::fixture("ast");
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/patch-ast/home");
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(s.repo())
        .args(["--range", "HEAD~1..HEAD", "--gate", "--patch"])
        .arg(s.patch())
        .env("MODERN_TARA_HOME", home)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(report["patch"]["files"], 1, "{report}");
    let diff = fs::read_to_string(s.patch()).unwrap();
    assert!(diff.contains("+value = 1"), "{diff}");
    assert!(changed_lines(&diff).iter().all(|l| !l.contains("other")), "{diff}");
    git(&s.repo(), &["apply", "--check", s.patch().to_str().unwrap()], b"");
}
