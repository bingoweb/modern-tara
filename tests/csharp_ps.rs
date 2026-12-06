//! End-to-end runs of the C# and PowerShell stacks on repositories built at
//! test time, for the cases where a tool reports nothing although it did not
//! look (no false green). A stack whose tool is not installed passes with a
//! note, except in CI (env `CI` set), where the tools are installed and a
//! skip fails; a test that needs a second SDK returns early without it.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("mt-cps-{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={}", dir.join(".no-hooks").display()))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A repository of `files`, one commit.
fn repo(name: &str, files: &[(&str, &str)]) -> TempDir {
    let r = temp(name);
    for (path, content) in files {
        let target = r.0.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
    git(&r.0, &["init", "-q", "-b", "main"]);
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "one"]);
    r
}

/// `repo` of `base`, then a second commit that writes `change`.
fn repo_with_change(name: &str, base: &[(&str, &str)], change: &[(String, String)]) -> TempDir {
    let r = repo(name, base);
    for (path, content) in change {
        let target = r.0.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "two"]);
    r
}

fn scan_cmd(dir: &Path, extra: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_modern-tara"));
    cmd.arg("scan").arg("--repo").arg(dir).args(extra).env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"));
    cmd
}

fn run(mut cmd: Command) -> (i32, Value) {
    let out = cmd.output().expect("modern-tara");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap_or(-1), v)
}

fn scan(dir: &Path, extra: &[&str]) -> (i32, Value) {
    run(scan_cmd(dir, extra))
}

/// `name` on PATH, else where the install scripts or cargo put it.
fn installed(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let home = std::env::home_dir().unwrap_or_default();
    let path: Vec<PathBuf> = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect());
    path.into_iter().chain([home.join(".local").join("bin"), home.join(".cargo").join("bin")]).map(|d| d.join(&file)).find(|p| p.is_file())
}

fn stack_of<'a>(v: &'a Value, stack: &str) -> &'a Value {
    v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == stack).unwrap_or_else(|| panic!("no {stack} report: {v}"))
}

/// Whether this run is CI (`CI` set, not `false`/`0`), where dotnet (SDK 10),
/// pwsh, `PSScriptAnalyzer` and ast-grep are installed.
fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
}

/// Ends a test whose tool is missing with a note, and fails it in CI: there a
/// skip would let every assertion go unchecked.
fn not_here(what: &str) {
    assert!(!in_ci(), "{what} in CI, where it is installed: the test would check nothing");
    eprintln!("{what}: test skipped");
}

/// The stack's report, or `None` (with a note) when its tool is missing; in
/// CI a skipped stack fails the test.
fn usable<'a>(v: &'a Value, stack: &str) -> Option<&'a Value> {
    let report = stack_of(v, stack);
    if report["status"] == "skipped" {
        not_here(&format!("{stack} skipped ({})", report["message"]));
        return None;
    }
    Some(report)
}

fn unscanned(v: &Value, stack: &str) -> Vec<(String, String)> {
    stack_of(v, stack)["unscanned"]
        .as_array()
        .map_or_default(|a| a.iter().map(|u| (u["file"].as_str().unwrap().to_string(), u["reason"].as_str().unwrap().to_string())).collect())
}

fn reason_for(v: &Value, stack: &str, file: &str) -> Option<String> {
    unscanned(v, stack).into_iter().find(|(f, _)| f == file).map(|(_, r)| r)
}

/// `(rule, line)` of every finding in `file`.
fn findings_in(v: &Value, file: &str) -> Vec<(String, u64)> {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == file)
        .map(|f| (f["rule"].as_str().unwrap().to_string(), f["line"].as_u64().unwrap()))
        .collect()
}

fn has(v: &Value, file: &str, rule: &str) -> bool {
    findings_in(v, file).iter().any(|(r, _)| r == rule)
}

/// The installed .NET SDK versions (`dotnet --list-sdks`); empty without dotnet.
fn sdks() -> Vec<String> {
    let Some(dotnet) = installed("dotnet") else { return Vec::new() };
    let out = Command::new(dotnet).arg("--list-sdks").current_dir(std::env::temp_dir()).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().next()).map(String::from).collect()
}

/// An installed SDK 10 (`10.0.404`), the one CI has; `None` (with a note) without one.
fn sdk_10() -> Option<String> {
    let found = sdks().into_iter().find(|v| v.starts_with("10.0."));
    if found.is_none() {
        not_here("no .NET 10 SDK installed");
    }
    found
}

/// Whether `name` is installed; when not, the test ends with a note (and fails in CI).
fn have(name: &str) -> bool {
    let found = installed(name).is_some();
    if !found {
        not_here(&format!("{name} not found"));
    }
    found
}

const NET10_PROJECT: &str =
    "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n  </PropertyGroup>\n</Project>\n";

/// A block-scoped namespace (IDE0161) and a hand-written null check (CA1510).
fn old_code(class: &str) -> String {
    format!(
        "namespace App\n{{\n    public class {class}\n    {{\n        public void M(string s)\n        {{\n            if (s == null) throw new System.ArgumentNullException(nameof(s));\n        }}\n    }}\n}}\n"
    )
}

// ---------- C# ----------

/// A failed restore leaves no `project.assets.json`; `dotnet format
/// --no-restore` then skips the project ("Required references did not load")
/// and exits 0 with an empty report. The project's files are unscanned, never
/// clean. Trigger: a `net11.0` project on SDK 10 (what CI runs).
#[test]
fn csharp_project_whose_restore_fails_is_unscanned() {
    let Some(_) = sdk_10() else { return };
    let r = repo(
        "cs-norestore",
        &[
            ("App.csproj", &NET10_PROJECT.replace("net10.0", "net11.0")),
            ("global.json", "{ \"sdk\": { \"version\": \"10.0.100\", \"rollForward\": \"latestFeature\" } }\n"),
            ("Old.cs", &old_code("Old")),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    let reason = reason_for(&v, "csharp", "Old.cs").unwrap_or_else(|| panic!("Old.cs must be unscanned: {v}"));
    assert!(reason.contains("restore") && reason.contains("App.csproj"), "{reason}");
    assert_eq!(findings_in(&v, "Old.cs"), vec![], "{v}");
    assert_eq!(code, 2, "an unscanned file is no pass: {report}");
}

/// The SDK takes the global.json nearest to where it runs, and a pinned
/// version without `rollForward` rolls forward to the latest patch of its
/// feature band. A nested `src/global.json` pinning the SDK 10 band must
/// therefore run SDK 10 (here: a `net11.0` project that cannot restore).
#[test]
fn csharp_nearest_global_json_with_default_roll_forward_is_honoured() {
    let Some(v10) = sdk_10() else { return };
    let patch: u32 = v10.split('.').nth(2).and_then(|p| p.split('-').next()).and_then(|p| p.parse().ok()).unwrap();
    let band = format!("10.0.{}", patch / 100 * 100);
    let r = repo(
        "cs-globaljson",
        &[
            // A comment is fine for the .NET host; a trailing comma would make it ignore the file.
            ("src/global.json", &format!("{{\n  \"sdk\": {{\n    \"version\": \"{band}\" // pinned band\n  }}\n}}\n")),
            ("src/App/App.csproj", &NET10_PROJECT.replace("net10.0", "net11.0")),
            ("src/App/Old.cs", &old_code("Old")),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    assert_eq!(report["pins"]["global.json"]["sdk.version"], band.as_str(), "{report}");
    let message = report["message"].as_str().unwrap();
    assert!(!message.contains("not installed"), "the pin resolves to {v10}: {message}");
    assert!(reason_for(&v, "csharp", "src/App/Old.cs").is_some_and(|r| r.contains("restore")), "SDK {v10} cannot restore net11.0: {v}");
    assert_eq!(code, 2, "{v}");
}

/// The tool's options and severities live in a tool-owned global config, so
/// a nested `.editorconfig` with `root = true` does not cut them off, and an
/// `.editorconfig` severity of `none` does not switch a reported rule off.
#[test]
fn csharp_nested_root_editorconfig_keeps_the_tool_rules() {
    let r = repo(
        "cs-editorconfig",
        &[
            ("App.csproj", NET10_PROJECT),
            (".editorconfig", "root = true\n\n[*.cs]\nindent_style = space\n"),
            ("Sub/.editorconfig", "root = true\n\n[*.cs]\ndotnet_diagnostic.CA1510.severity = none\ndotnet_analyzer_diagnostic.severity = none\n"),
            ("Sub/Nested.cs", &old_code("Nested")),
            ("Top.cs", &old_code("Top")),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    if usable(&v, "csharp").is_none() {
        return;
    }
    for file in ["Top.cs", "Sub/Nested.cs"] {
        for rule in ["IDE0161", "CA1510"] {
            assert!(has(&v, file, rule), "{file}: {rule} missing: {:?}\n{v}", findings_in(&v, file));
        }
    }
    assert_eq!(code, 1, "{v}");
}

/// `NoWarn`, `EnableNETAnalyzers=false`, `RunAnalyzers=false`, `WarningLevel 0`
/// and a ruleset do not hide the tool's rules; the user's own
/// Directory.Build.targets still applies (its `Compile Remove` holds), and a
/// file no project compiles is unscanned, not clean. `#pragma warning
/// disable` is honoured (documented).
#[test]
fn csharp_msbuild_suppressions_do_not_hide_rules() {
    let ruleset = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<RuleSet Name=\"x\" ToolsVersion=\"17.0\">\n  <Rules AnalyzerId=\"Microsoft.CodeAnalysis.NetAnalyzers\" RuleNamespace=\"Microsoft.CodeAnalysis.NetAnalyzers\">\n    <Rule Id=\"CA1510\" Action=\"None\" />\n  </Rules>\n</RuleSet>\n";
    let r = repo(
        "cs-suppress",
        &[
            (
                "Directory.Build.props",
                "<Project>\n  <PropertyGroup>\n    <NoWarn>$(NoWarn);ca1510,IDE0161</NoWarn>\n    <EnableNETAnalyzers>false</EnableNETAnalyzers>\n  </PropertyGroup>\n</Project>\n",
            ),
            ("Directory.Build.targets", "<Project>\n  <ItemGroup>\n    <Compile Remove=\"Gen/**\" />\n  </ItemGroup>\n</Project>\n"),
            (
                "App.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n    <RunAnalyzers>false</RunAnalyzers>\n    <WarningLevel>0</WarningLevel>\n    <CodeAnalysisRuleSet>off.ruleset</CodeAnalysisRuleSet>\n  </PropertyGroup>\n  <ItemGroup>\n    <Compile Remove=\"Legacy/**\" />\n  </ItemGroup>\n</Project>\n",
            ),
            ("off.ruleset", ruleset),
            ("Top.cs", &old_code("Top")),
            ("Pragma.cs", &format!("#pragma warning disable CA1510\n{}", old_code("Pragma"))),
            ("Legacy/L.cs", &old_code("L")),
            ("Gen/G.cs", &old_code("G")),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    for rule in ["IDE0161", "CA1510"] {
        assert!(has(&v, "Top.cs", rule), "Top.cs: {rule} missing: {:?}\n{v}", findings_in(&v, "Top.cs"));
    }
    assert!(has(&v, "Pragma.cs", "IDE0161") && !has(&v, "Pragma.cs", "CA1510"), "#pragma is honoured: {:?}", findings_in(&v, "Pragma.cs"));
    for file in ["Legacy/L.cs", "Gen/G.cs"] {
        let reason = reason_for(&v, "csharp", file).unwrap_or_else(|| panic!("{file} is compiled by no project: {report}"));
        assert!(reason.contains("not compiled"), "{file}: {reason}");
        assert!(findings_in(&v, file).iter().all(|(r, _)| r.starts_with("csharp-")), "{file}: {:?}", findings_in(&v, file));
    }
    assert_eq!(code, 1, "{v}");
}

/// Without ast-grep the C# catalogue rules did not run: every C# file is
/// unscanned (the gate fails), never a note on a passing stack.
#[test]
fn csharp_without_ast_grep_is_unscanned() {
    let (Some(dotnet), Some(git_exe)) = (installed("dotnet"), installed("git")) else {
        not_here("dotnet or git not found");
        return;
    };
    let r = repo("cs-noastgrep", &[("App.csproj", NET10_PROJECT), ("Top.cs", &old_code("Top"))]);
    let fake_home = temp("cs-noastgrep-home");
    let dirs = [dotnet.parent().unwrap().to_path_buf(), git_exe.parent().unwrap().to_path_buf()];
    let mut cmd = scan_cmd(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    cmd.env("PATH", std::env::join_paths(dirs).unwrap()).env("HOME", &fake_home.0).env("USERPROFILE", &fake_home.0).env("CARGO_HOME", &fake_home.0);
    // The NuGet cache stays the real one, so nothing is downloaded again.
    if let Some(home) = std::env::home_dir() {
        cmd.env("NUGET_PACKAGES", home.join(".nuget").join("packages"));
    }
    let (code, v) = run(cmd);
    let Some(report) = usable(&v, "csharp") else { return };
    if report["rules"].as_array().unwrap().iter().any(|r| r == "csharp-new-random") {
        eprintln!("ast-grep sits next to dotnet or git here: test skipped");
        return;
    }
    let reason = reason_for(&v, "csharp", "Top.cs").unwrap_or_else(|| panic!("Top.cs: catalogue rules did not run: {v}"));
    assert!(reason.contains("ast-grep"), "{reason}");
    assert_eq!(code, 1, "the tool findings still count first: {v}");
}

/// A tool home without `rules/csharp.yml` has no C# catalogue: the stack is an
/// error, never clean.
#[test]
fn csharp_missing_catalogue_rules_fail_the_stack() {
    if !have("dotnet") || !have("ast-grep") {
        return;
    }
    let home = temp("cs-home");
    let own = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::copy(own.join("sgconfig.yml"), home.0.join("sgconfig.yml")).unwrap();
    fs::create_dir_all(home.0.join("rules")).unwrap();
    fs::create_dir_all(home.0.join("js")).unwrap();
    fs::copy(own.join("rules").join("python.yml"), home.0.join("rules").join("python.yml")).unwrap();
    let r = repo("cs-norules", &[("a.cs", "class A { void M() { var r = new System.Random(); } }\n")]);
    let (code, v) = run({
        let mut cmd = scan_cmd(&r.0, &["--all-lines", "--stacks", "csharp", "--quiet"]);
        cmd.env("MODERN_TARA_HOME", &home.0);
        cmd
    });
    let Some(report) = usable(&v, "csharp") else { return };
    assert_eq!(report["status"], "error", "{report}");
    assert!(report["message"].as_str().unwrap().contains("catalogue"), "{report}");
    assert_eq!(code, 2, "{v}");
}

/// The findings of `rule` in `file` at `line`.
fn at<'a>(v: &'a Value, file: &str, line: u64, rule: &str) -> Vec<&'a Value> {
    v["findings"].as_array().unwrap().iter().filter(|f| f["file"] == file && f["line"] == line && f["rule"] == rule).collect()
}

/// `netstandard2.0;net10.0`: dotnet format analyses a shared file once per
/// framework. `ArgumentNullException.ThrowIfNull` is not in netstandard2.0,
/// so only net10.0 reports CA1510, and its fix would break the netstandard2.0
/// build: `needs-newer` from netstandard2.0, never a high `modern` finding.
/// IDE0161 (both report it) stays `modern`, once; a line under `#if` (maybe
/// compiled for some frameworks only) stays `modern` but `low`.
#[test]
fn csharp_finding_a_target_framework_lacks_needs_newer() {
    let project = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFrameworks>netstandard2.0;net10.0</TargetFrameworks>\n    <LangVersion>latest</LangVersion>\n  </PropertyGroup>\n</Project>\n";
    let null_check = "        {\n            if (s == null) throw new System.ArgumentNullException(nameof(s));\n        }\n";
    let code = format!(
        "namespace App\n{{\n    public class Shared\n    {{\n        public void M(string s)\n{null_check}#if NET6_0_OR_GREATER\n        public void N(string s)\n{null_check}#endif\n    }}\n}}\n"
    );
    let r = repo("cs-tfms", &[("App.csproj", project), ("Shared.cs", &code)]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    if usable(&v, "csharp").is_none() {
        return;
    }
    assert_eq!(unscanned(&v, "csharp"), vec![], "{v}");
    let shared = at(&v, "Shared.cs", 7, "CA1510");
    assert_eq!(shared.len(), 1, "{v}");
    assert_eq!((shared[0]["kind"].as_str(), shared[0]["upgrade"]["pin"].as_str()), (Some("needs-newer"), Some("TargetFramework")), "{v}");
    assert_eq!((shared[0]["upgrade"]["from"].as_str(), shared[0]["upgrade"]["to"].as_str()), (Some("netstandard2.0"), Some("net10.0")), "{v}");
    let guarded = at(&v, "Shared.cs", 12, "CA1510");
    assert_eq!(guarded.iter().map(|f| (f["kind"].as_str(), f["confidence"].as_str())).collect::<Vec<_>>(), vec![(Some("modern"), Some("low"))], "{v}");
    let namespace = at(&v, "Shared.cs", 1, "IDE0161");
    assert_eq!(namespace.iter().map(|f| f["kind"].as_str()).collect::<Vec<_>>(), vec![Some("modern")], "once, for both frameworks: {v}");
    assert_eq!(code, 1, "{v}");
}

/// Without `LangVersion`, netstandard2.0 compiles C# 7.3 and net10.0 C# 14:
/// only net10.0 offers the file-scoped namespace (C# 10). The fix needs no
/// API, only the language version, so the pin is `LangVersion`, not
/// `TargetFramework`; CA1510 (an API) still pins `TargetFramework`.
#[test]
fn csharp_syntax_rule_a_target_framework_lacks_pins_lang_version() {
    let project = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFrameworks>netstandard2.0;net10.0</TargetFrameworks>\n  </PropertyGroup>\n</Project>\n";
    let r = repo("cs-langversion", &[("App.csproj", project), ("Old.cs", &old_code("Old"))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    if usable(&v, "csharp").is_none() {
        return;
    }
    assert_eq!(unscanned(&v, "csharp"), vec![], "{v}");
    let upgrade = |line: u64, rule: &str| {
        let found = at(&v, "Old.cs", line, rule);
        assert_eq!(found.len(), 1, "{rule}: {v}");
        let f = found[0];
        (
            f["kind"].as_str().map(String::from),
            f["upgrade"]["pin"].as_str().map(String::from),
            f["upgrade"]["from"].as_str().map(String::from),
            f["upgrade"]["to"].as_str().map(String::from),
        )
    };
    let some = |s: &str| Some(s.to_string());
    assert_eq!(upgrade(1, "IDE0161"), (some("needs-newer"), some("LangVersion"), some("default (7.3 for netstandard2.0)"), some("10")), "{v}");
    assert_eq!(upgrade(7, "CA1510"), (some("needs-newer"), some("TargetFramework"), some("netstandard2.0"), some("net10.0")), "{v}");
    assert_eq!(code, 0, "needs-newer only: {v}");
}

/// A pinned SDK that is not installed: only the `sdk` section leaves the
/// copy's global.json; its `msbuild-sdks` still gives the version of a
/// project SDK (MSTest.Sdk), which would not resolve without it. Its
/// packages carry `cs` and other satellite resources: under the copy's
/// invariant globalization they must not make the file unscanned.
#[test]
fn csharp_missing_sdk_pin_keeps_msbuild_sdks() {
    let installed = sdks();
    if installed.is_empty() {
        not_here("dotnet not found");
        return;
    }
    if installed.iter().any(|s| s == "9.0.100") {
        eprintln!("SDK 9.0.100 is installed: test skipped");
        return;
    }
    let global =
        "{\n  // pinned\n  \"sdk\": { \"version\": \"9.0.100\", \"rollForward\": \"disable\" },\n  \"msbuild-sdks\": { \"MSTest.Sdk\": \"4.4.0\" }\n}\n";
    let project = "<Project Sdk=\"MSTest.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n  </PropertyGroup>\n</Project>\n";
    let r = repo("cs-msbuild-sdks", &[("global.json", global), ("Tests/Tests.csproj", project), ("Tests/Old.cs", &old_code("Old"))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    assert!(report["message"].as_str().unwrap().contains("pins SDK 9.0.100 which is not installed"), "{report}");
    assert_eq!(unscanned(&v, "csharp"), vec![], "MSTest.Sdk resolved from msbuild-sdks: {v}");
    for rule in ["IDE0161", "CA1510"] {
        assert!(has(&v, "Tests/Old.cs", rule), "{rule}: {v}");
    }
    assert_eq!(code, 1, "{v}");
}

/// A real run, not the constant: CA1866 swaps a culture-aware comparison for
/// an ordinal one, so its finding is `low`. Collection expressions only where
/// the types match exactly: `IEnumerable<int> e = new List<int> { 1 }` would
/// build another runtime type, so it is not reported; `List<int>` is.
#[test]
fn csharp_ca1866_is_low_and_loose_collection_types_are_left_alone() {
    let code = "using System.Collections.Generic;\n\nnamespace App;\n\npublic class C\n{\n    public bool S(string t) => t.StartsWith(\"a\");\n    public IEnumerable<int> E() { IEnumerable<int> e = new List<int> { 1 }; return e; }\n    public List<int> L() { List<int> l = new List<int> { 1 }; return l; }\n}\n";
    let r = repo("cs-low", &[("App.csproj", NET10_PROJECT), ("C.cs", code)]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    if usable(&v, "csharp").is_none() {
        return;
    }
    let ca1866 = at(&v, "C.cs", 7, "CA1866");
    assert_eq!(ca1866.iter().map(|f| (f["kind"].as_str(), f["confidence"].as_str())).collect::<Vec<_>>(), vec![(Some("modern"), Some("low"))], "{v}");
    assert_eq!(findings_in(&v, "C.cs").iter().filter(|(_, l)| *l == 8).count(), 0, "a loose type match is not a collection expression: {v}");
    assert!(has(&v, "C.cs", "IDE0028") && !at(&v, "C.cs", 9, "IDE0028").is_empty(), "the exact match still is: {v}");
    assert_eq!(code, 1, "{v}");
}

/// A pinned SDK no installed one satisfies is left out of the copy wherever
/// it was copied: the `MSBuild` SDK resolver reads the global.json nearest the
/// project, so a nested one left behind failed the restore.
#[test]
fn csharp_unsatisfied_global_json_is_left_out_of_the_copy() {
    let installed = sdks();
    if installed.is_empty() {
        not_here("dotnet not found");
        return;
    }
    if installed.iter().any(|s| s == "9.0.100") {
        eprintln!("SDK 9.0.100 is installed: test skipped");
        return;
    }
    let r = repo(
        "cs-pin-missing",
        &[
            ("src/global.json", "{ \"sdk\": { \"version\": \"9.0.100\", \"rollForward\": \"disable\" } }\n"),
            ("src/App/App.csproj", NET10_PROJECT),
            ("src/App/Old.cs", &old_code("Old")),
        ],
    );
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    assert!(report["message"].as_str().unwrap().contains("pins SDK 9.0.100 which is not installed"), "{report}");
    assert_eq!(unscanned(&v, "csharp"), vec![], "{v}");
    for rule in ["IDE0161", "CA1510"] {
        assert!(has(&v, "src/App/Old.cs", rule), "{rule}: {v}");
    }
    assert_eq!(code, 1, "{v}");
}

/// Changed files too many for one command line: dotnet format runs on the
/// whole solution (no `--include`); the changed file is still analysed and an
/// unchanged file's findings stay out.
#[test]
fn csharp_change_too_long_for_one_command_line_formats_the_whole_solution() {
    if !have("dotnet") {
        return;
    }
    let mut change: Vec<(String, String)> =
        (0..200).map(|i| (format!("Generated/Part{i:03}_{}.cs", "x".repeat(105)), format!("namespace App;\n\npublic class Part{i:03} {{ }}\n"))).collect();
    change.push(("Changed.cs".into(), old_code("Changed")));
    let r = repo_with_change("cs-noinclude", &[("App.csproj", NET10_PROJECT), ("Other.cs", &old_code("Other"))], &change);
    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    assert!(report["message"].as_str().unwrap().contains("do not fit on one command line, so it ran on the whole solution"), "{report}");
    assert_eq!(unscanned(&v, "csharp"), vec![], "{report}");
    for rule in ["IDE0161", "CA1510"] {
        assert!(has(&v, "Changed.cs", rule), "{rule}: {:?}", findings_in(&v, "Changed.cs"));
    }
    assert_eq!(findings_in(&v, "Other.cs"), vec![], "an unchanged file is not reported");
    assert_eq!(code, 1, "{report}");
}

/// A project whose design-time build fails (here an `<Error>` before
/// reference resolution) still loads in dotnet format, which prints only
/// "Warnings were encountered" and exits as if clean; such a load can lack
/// references or documents. Its changed files are unscanned (conservatively:
/// this one is still analysed), never a silent pass.
#[test]
fn csharp_project_whose_design_time_build_fails_is_unscanned() {
    let project = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net10.0</TargetFramework>\n  </PropertyGroup>\n  <Target Name=\"Boom\" BeforeTargets=\"ResolveReferences\">\n    <Error Text=\"boom in the design-time build\" />\n  </Target>\n</Project>\n";
    let r = repo("cs-dtb", &[("App.csproj", project), ("Old.cs", &old_code("Old"))]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "csharp", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "csharp") else { return };
    let reason = reason_for(&v, "csharp", "Old.cs").unwrap_or_else(|| panic!("Old.cs must be unscanned: {report}"));
    assert!(reason.contains("MSBuild failed on App.csproj") && reason.contains("boom in the design-time build"), "{reason}");
    assert_ne!(code, 0, "{v}");
}

// ---------- PowerShell ----------

/// `Invoke-ScriptAnalyzer -Path` takes a wildcard: `a[1].ps1` used to match
/// nothing and report nothing. The runner escapes the path.
#[test]
fn powershell_file_with_wildcard_characters_is_analysed() {
    if !have("pwsh") {
        return;
    }
    let r = repo("ps-wildcard", &[("a[1].ps1", "Get-WmiObject Win32_OperatingSystem\n"), ("ok.ps1", "Get-WmiObject Win32_BIOS\n")]);
    let (code, v) = scan(&r.0, &["--all-lines", "--stacks", "powershell", "--gate", "--quiet"]);
    if usable(&v, "powershell").is_none() {
        return;
    }
    for file in ["a[1].ps1", "ok.ps1"] {
        assert!(has(&v, file, "PSAvoidUsingWMICmdlet"), "{file}: {v}");
    }
    assert_eq!(unscanned(&v, "powershell"), vec![], "{v}");
    // WMI → CIM changes the objects returned and the remoting transport: a warning only.
    assert!(v["findings"].as_array().unwrap().iter().all(|f| f["rule"] != "PSAvoidUsingWMICmdlet" || f["confidence"] == "low"), "{v}");
    assert_eq!(code, 0, "{v}");
}

/// A tool home without `ps/run-pssa.ps1`: the stack fails and every script
/// is unscanned, never clean.
#[test]
fn powershell_without_its_runner_fails_and_leaves_files_unscanned() {
    if !have("pwsh") {
        return;
    }
    let home = temp("ps-norunner-home");
    let own = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::copy(own.join("sgconfig.yml"), home.0.join("sgconfig.yml")).unwrap();
    for dir in ["rules", "js", "ps"] {
        fs::create_dir_all(home.0.join(dir)).unwrap();
    }
    let r = repo("ps-norunner", &[("a.ps1", "Get-WmiObject Win32_OperatingSystem\n")]);
    let (code, v) = run({
        let mut cmd = scan_cmd(&r.0, &["--all-lines", "--stacks", "powershell", "--gate", "--quiet"]);
        cmd.env("MODERN_TARA_HOME", &home.0);
        cmd
    });
    let Some(report) = usable(&v, "powershell") else { return };
    assert_eq!(report["status"], "error", "{report}");
    assert!(report["message"].as_str().unwrap().contains("run-pssa.ps1 is missing"), "{report}");
    let reason = reason_for(&v, "powershell", "a.ps1").unwrap_or_else(|| panic!("a.ps1 must be unscanned: {v}"));
    assert!(reason.contains("run-pssa.ps1 is missing"), "{reason}");
    assert_eq!(code, 2, "{v}");
}

/// The runner itself, under pwsh 7 and (where it exists with the module)
/// Windows PowerShell 5.1: a file it cannot find is `failed`, a name with
/// wildcard characters is analysed under its literal name.
#[test]
fn pssa_runner_fails_closed_on_paths_it_cannot_resolve() {
    let Some(pwsh) = installed("pwsh") else {
        not_here("pwsh not found");
        return;
    };
    let module_base = Command::new(&pwsh)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Module -ListAvailable PSScriptAnalyzer | Sort-Object Version -Descending | Select-Object -First 1).ModuleBase",
        ])
        .output()
        .ok()
        .map_or_default(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if module_base.is_empty() {
        eprintln!("PSScriptAnalyzer not installed: test skipped");
        return;
    }
    let dir = temp("pssa-runner");
    let settings = dir.0.join("s.psd1");
    fs::write(&settings, "@{ IncludeRules = @('PSAvoidUsingWMICmdlet') }\n").unwrap();
    let files = ["b[1].ps1", "c`d.ps1", "e*f.ps1"];
    for f in files.iter().filter(|f| cfg!(unix) || !f.contains('*')) {
        fs::write(dir.0.join(f), "Get-WmiObject Win32_OperatingSystem\n").unwrap();
    }
    if cfg!(unix) {
        // `e?f.ps1` would match `e*f.ps1` if the name were a pattern.
        fs::write(dir.0.join("e?f.ps1"), "Get-WmiObject Win32_BIOS\n").unwrap();
    }
    let present: Vec<PathBuf> = files.iter().map(|f| dir.0.join(f)).filter(|p| p.is_file()).collect();
    let missing = dir.0.join("gone[1].ps1");
    let mut list: Vec<String> = present.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    list.push(missing.to_string_lossy().into_owned());
    let job = dir.0.join("job.json");
    fs::write(&job, serde_json::json!({"groups": [{"settings": settings.to_string_lossy(), "files": list, "host": "x"}]}).to_string()).unwrap();
    let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("ps").join("run-pssa.ps1");
    let mut hosts: Vec<(String, Command)> = vec![("pwsh".into(), Command::new(&pwsh))];
    if cfg!(windows)
        && let Some(windir) = std::env::var_os("SystemRoot")
    {
        let desktop = PathBuf::from(windir).join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
        if desktop.is_file() {
            let mut cmd = Command::new(desktop);
            // 5.1 does not search the pwsh module folder; hand it the module's.
            let parent = Path::new(&module_base).parent().and_then(Path::parent).unwrap().to_path_buf();
            let paths = std::env::var_os("PSModulePath").map_or_default(|p| std::env::split_paths(&p).collect::<Vec<_>>());
            cmd.env("PSModulePath", std::env::join_paths(std::iter::once(parent).chain(paths)).unwrap());
            hosts.push(("powershell 5.1".into(), cmd));
        }
    }
    for (host, mut cmd) in hosts {
        let out_file = dir.0.join(format!("out-{}.json", host.replace(' ', "-")));
        let out = cmd
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&runner)
            .arg("-Job")
            .arg(&job)
            .arg("-Out")
            .arg(&out_file)
            .output()
            .unwrap();
        let text = fs::read_to_string(&out_file).unwrap_or_else(|e| panic!("{host}: no output ({e}): {}", String::from_utf8_lossy(&out.stderr)));
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
        if v["missing"] == true {
            eprintln!("{host}: PSScriptAnalyzer not loadable: skipped");
            continue;
        }
        let failed: Vec<&str> = v["failed"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(failed, vec![missing.to_string_lossy()], "{host}: {v}");
        let results = match &v["results"] {
            Value::Array(a) => a.clone(),
            o @ Value::Object(_) => vec![o.clone()],
            _ => Vec::new(),
        };
        for p in &present {
            let name = p.file_name().unwrap().to_string_lossy();
            let hits = results.iter().filter(|r| r["ScriptPath"].as_str().is_some_and(|s| s.ends_with(name.as_ref()))).count();
            assert_eq!(hits, 1, "{host}: {name} analysed once under its own name: {v}");
        }
    }
}

/// A changed file the temp copy cannot hold (`x:y.ps1` on Windows, from a
/// tree another OS made) is unscanned, never left out silently. Where the
/// name is legal (Linux) it is copied and scanned like any other file.
#[test]
fn powershell_file_the_copy_cannot_hold_is_unscanned() {
    if !have("pwsh") {
        return;
    }
    let r = repo("ps-colon", &[("README", "x\n")]);
    let script = git_stdin(&r.0, &["hash-object", "-w", "--stdin"], b"Get-WmiObject Win32_OperatingSystem\n");
    let readme = git_stdin(&r.0, &["rev-parse", "HEAD:README"], b"");
    // git refuses the name in a Windows index; a tree from another OS can hold it.
    let tree = git_stdin(&r.0, &["mktree"], format!("100644 blob {readme}\tREADME\n100644 blob {script}\tx:y.ps1\n").as_bytes());
    let commit = git_stdin(&r.0, &["commit-tree", "-p", "HEAD", "-m", "two", &tree], b"");
    git(&r.0, &["update-ref", "refs/heads/main", &commit]);
    let (code, v) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "powershell", "--gate", "--quiet"]);
    let Some(report) = usable(&v, "powershell") else { return };
    assert_eq!(report["files"], serde_json::json!(["x:y.ps1"]), "{v}");
    let reason = reason_for(&v, "powershell", "x:y.ps1");
    if cfg!(windows) {
        assert!(reason.is_some(), "{v}");
        assert!(findings_in(&v, "x:y.ps1").is_empty(), "no finding on a file that was not copied: {v}");
        assert_eq!(code, 2, "{v}");
    } else {
        assert_eq!(reason, None, "{v}");
        assert!(findings_in(&v, "x:y.ps1").contains(&("PSAvoidUsingWMICmdlet".to_string(), 1)), "{v}");
        let high = v["findings"].as_array().unwrap().iter().any(|f| f["kind"] == "modern" && f["confidence"] == "high");
        assert_eq!(code, i32::from(high), "{v}");
    }
}

/// Runs git in `dir` with `input` on stdin; its trimmed stdout.
fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("git");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
