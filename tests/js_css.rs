//! End-to-end runs of the js and css stacks on tiny repositories built at
//! test time: component files (`.vue`, `.svelte`, `.astro`) and style
//! dialects (`.scss`, `.less`), the per-file "it really ran" checks, vendor
//! prefixes against Baseline, the TypeScript `lib`/`target`/`module` and
//! browserslist floors, and `[js] classic-scripts`. A stack whose npm set is
//! not installed reports `skipped` and the test passes with a note, except
//! in CI (env `CI` set), where the npm set is installed and a skip fails.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct TempRepo(PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

/// A one-commit repository holding `files`.
fn repo(name: &str, files: &[(&str, &str)]) -> TempRepo {
    let dir = std::env::temp_dir().join(format!("mt-js-css-{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let guard = TempRepo(dir.clone());
    for (path, content) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, content).unwrap();
    }
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "--no-verify", "-m", "one"]);
    guard
}

/// Exit code, report and stderr of one scan with this checkout as the home.
fn scan(dir: &Path, extra: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .arg("scan")
        .arg("--repo")
        .arg(dir)
        .args(extra)
        .env("MODERN_TARA_CACHE", dir.with_extension("cache"))
        .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("modern-tara");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {stderr}"));
    (out.status.code().unwrap_or(-1), v, stderr)
}

fn stack<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["stacks"].as_array().unwrap().iter().find(|s| s["stack"] == name).unwrap_or_else(|| panic!("no {name} report: {v}"))
}

/// Whether this run is CI (`CI` set, not `false`/`0`), where the npm set is installed.
fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
}

/// Whether the stack ran; a skipped one (no npm set) ends the test with a
/// note, and fails it in CI: there a skip would let every assertion go unchecked.
fn ran(v: &Value, name: &str) -> bool {
    let s = stack(v, name);
    if s["status"] == "skipped" {
        assert!(!in_ci(), "{name} was skipped in CI, where the npm set is installed: {}", s["message"]);
        eprintln!("{name}: skipped ({})", s["message"]);
        return false;
    }
    assert_eq!(s["status"], "ok", "{name}: {v}");
    true
}

fn unscanned(v: &Value, name: &str) -> Vec<(String, String)> {
    stack(v, name)["unscanned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["file"].as_str().unwrap().to_string(), u["reason"].as_str().unwrap().to_string()))
        .collect()
}

/// The findings of `rule` in `file`, as (line, kind, confidence).
fn at(v: &Value, file: &str, rule: &str) -> Vec<(u64, String, String)> {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["file"] == file && f["rule"] == rule)
        .map(|f| (f["line"].as_u64().unwrap(), f["kind"].as_str().unwrap().to_string(), f["confidence"].as_str().unwrap().to_string()))
        .collect()
}

/// The one finding of `rule` in `file` on `line`.
fn finding<'a>(v: &'a Value, file: &str, rule: &str, line: u64) -> &'a Value {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["file"] == file && f["rule"] == rule && f["line"] == line)
        .unwrap_or_else(|| panic!("no {rule} at {file}:{line}: {v}"))
}

fn high(line: u64) -> (u64, String, String) {
    (line, "modern".into(), "high".into())
}

fn low(line: u64) -> (u64, String, String) {
    (line, "modern".into(), "low".into())
}

const MODULE_PACKAGE: &str = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=26\" }\n}\n";

const VUE: &str = "<template>\n  <p>{{ msg }}</p>\n</template>\n\n<script>\nvar msg = 'x';\nexport default { data() { return { msg }; } };\n</script>\n\n<style>\np { margin-left: 1px; }\n</style>\n";
const SVELTE: &str = "<script lang=\"ts\">\n  var n: number = 1;\n</script>\n\n<p>{n}</p>\n\n<style lang=\"scss\">\n  $c: red;\n  p { padding-right: 1px; color: $c; }\n</style>\n";
const ASTRO: &str = "---\nvar title = 'x';\n---\n<h1>{title}</h1>\n<script>\nvar clicks = 0;\n</script>\n<style lang=\"less\">\n@c: red;\nh1 { margin-right: 1px; color: @c; }\n</style>\n";
const SCSS: &str = "// a comment\n$gap: 1px;\n.a {\n  &:hover { margin-left: $gap; }\n  color: rgba(0, 0, 0, 0.5);\n}\n";
const LESS: &str = "@gap: 1px;\n.b { .mixin(); padding-left: @gap; }\n";

/// Item 1: `var` in App.vue used to pass the gate (the file matched no stack).
/// Every component kind and style dialect is scanned by its own parser, and
/// the findings sit on the file's own lines.
#[test]
fn component_and_style_dialect_files_are_scanned_on_their_own_lines() {
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("src/App.vue", VUE),
        ("src/Card.svelte", SVELTE),
        ("src/pages/index.astro", ASTRO),
        ("src/theme.scss", SCSS),
        ("src/theme.less", LESS),
    ];
    let r = repo("components", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--gate"]);
    assert_eq!(v["no_stack"]["extensions"], serde_json::json!({"json": 1}), "only package.json is left without a stack: {v}");
    if !ran(&v, "js") || !ran(&v, "css") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(unscanned(&v, "css"), vec![], "{v}");
    assert_eq!(at(&v, "src/App.vue", "no-var"), vec![high(6)], "{v}");
    assert_eq!(at(&v, "src/Card.svelte", "no-var"), vec![low(2)], "lang=\"ts\" goes to typescript-eslint's parser: {v}");
    assert_eq!(at(&v, "src/pages/index.astro", "no-var"), vec![high(2), high(6)], "frontmatter and client script: {v}");
    let logical = "css/prefer-logical-properties";
    assert_eq!(at(&v, "src/App.vue", logical), vec![low(11)], "{v}");
    assert_eq!(at(&v, "src/Card.svelte", logical), vec![low(9)], "<style lang=\"scss\">: {v}");
    assert_eq!(at(&v, "src/pages/index.astro", logical), vec![low(10)], "<style lang=\"less\">: {v}");
    assert_eq!(at(&v, "src/theme.scss", logical), vec![low(4)], "{v}");
    assert_eq!(at(&v, "src/theme.scss", "color-function-notation"), vec![high(5)], "{v}");
    assert_eq!(at(&v, "src/theme.less", logical), vec![low(2)], "{v}");
    for name in ["js", "css"] {
        let files = stack(&v, name)["files"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect::<Vec<_>>();
        for f in ["src/App.vue", "src/Card.svelte", "src/pages/index.astro"] {
            assert!(files.iter().any(|x| x == f), "{name} takes {f}: {files:?}");
        }
    }
    assert_eq!(code, 1, "{stderr}");
}

/// A `<style>` block no installed syntax parses is never silently empty.
#[test]
fn a_style_block_in_an_unsupported_language_is_unscanned() {
    let old = "<template><p>x</p></template>\n<style lang=\"stylus\">\np\n  margin-left 1px\n</style>\n";
    let r = repo("stylus", &[("package.json", MODULE_PACKAGE), ("Old.vue", old)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--gate", "--stacks", "css"]);
    if !ran(&v, "css") {
        return;
    }
    let list = unscanned(&v, "css");
    assert!(list.len() == 1 && list[0].0 == "Old.vue" && list[0].1.contains("stylus"), "{list:?}");
    assert_eq!(code, 2, "{stderr}");
}

/// Item 2: a `.css` file under a `node_modules` folder and an upper-case
/// `.CSS` were scanned by nothing (exit 0); a `.js` under `node_modules` was
/// unscanned for "no result". All three are linted now.
#[test]
fn files_under_node_modules_and_upper_case_extensions_are_linted() {
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("st/MAIN.CSS", "a { margin-left: 1px; }\n"),
        ("vendor/node_modules/pkg/a.css", "a { color: rgba(0, 0, 0, 0.5); }\n"),
        ("vendor/node_modules/pkg/b.js", "var x = 1;\nexport { x };\n"),
    ];
    let r = repo("nodemodules", &files);
    let (code, v, stderr) = scan(&r.0, &["--files", "st/MAIN.CSS", "vendor/node_modules/pkg/a.css", "vendor/node_modules/pkg/b.js", "--all-lines", "--gate"]);
    if !ran(&v, "js") || !ran(&v, "css") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(unscanned(&v, "css"), vec![], "{v}");
    assert_eq!(at(&v, "st/MAIN.CSS", "css/prefer-logical-properties"), vec![low(1)], "{v}");
    assert_eq!(at(&v, "vendor/node_modules/pkg/a.css", "color-function-notation"), vec![high(1)], "{v}");
    assert_eq!(at(&v, "vendor/node_modules/pkg/b.js", "no-var"), vec![high(1)], "{v}");
    assert_eq!(code, 1, "{stderr}");
}

/// stylelint keeps the edit of only the first fix that touches a node: the
/// second feature of one `@media`, and the `@media` around a fixed
/// declaration, came back without one and fell to `low` though `--fix`
/// rewrites them all.
#[test]
fn fixes_that_share_a_node_all_count_as_fixes() {
    let css = "@media (min-width: 600px) and (max-width: 899px) {\n  a { color: rgba(0, 0, 0, 0.5); }\n}\n";
    let bom = format!("\u{feff}{css}");
    let r = repo("sharednode", &[("package.json", MODULE_PACKAGE), ("web/style.css", css), ("web/bom.css", &bom)]);
    let (_, v, _) = scan(&r.0, &["--files", "web/style.css", "web/bom.css", "--all-lines"]);
    if !ran(&v, "css") {
        return;
    }
    for file in ["web/style.css", "web/bom.css"] {
        assert_eq!(at(&v, file, "media-feature-range-notation"), vec![high(1), high(1)], "{v}");
        assert_eq!(at(&v, file, "color-function-notation"), vec![high(2)], "{v}");
    }
}

/// Item 3: a vendor prefix is `high` only when the unprefixed form is Baseline
/// at the file's `available` level; else removing it breaks a browser (Safari
/// still needs `-webkit-user-select` and friends).
#[test]
fn a_vendor_prefix_is_high_only_when_the_unprefixed_form_is_baseline() {
    let css = "a { -webkit-user-select: none; }\n\
               b { -webkit-backdrop-filter: blur(1px); }\n\
               c { -webkit-text-size-adjust: 100%; }\n\
               d { -webkit-box-decoration-break: clone; }\n\
               e { -webkit-transition: color 1s; }\n\
               f { position: -webkit-sticky; }\n\
               g { background: -webkit-linear-gradient(top, red, blue); }\n\
               @-webkit-keyframes spin { from { color: red; } }\n\
               i { -webkit-background-clip: text; }\n";
    let only_needed = "a { -webkit-user-select: none; }\nb { -webkit-backdrop-filter: blur(1px); }\n";
    let r = repo("vendor", &[("site.css", css), ("kiosk.css", only_needed)]);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "css"]);
    if !ran(&v, "css") {
        return;
    }
    let property = "property-no-vendor-prefix";
    assert_eq!(at(&v, "site.css", property), vec![low(1), low(2), low(3), low(4), high(5), low(9)], "{v}");
    assert_eq!(at(&v, "site.css", "value-no-vendor-prefix"), vec![high(6), low(7)], "the old gradient syntax is not the standard one: {v}");
    assert_eq!(at(&v, "site.css", "at-rule-no-vendor-prefix"), vec![high(8)], "{v}");
    let (code, v, stderr) = scan(&r.0, &["--files", "kiosk.css", "--all-lines", "--stacks", "css", "--gate"]);
    assert_eq!(at(&v, "kiosk.css", property), vec![low(1), low(2)], "{v}");
    assert_eq!(code, 0, "prefixes the browsers still need never stop the gate: {stderr}");
}

/// Regression: 0.6.0 rated every vendor prefix `high`, this one included.
#[test]
fn a_vendor_prefix_next_to_its_unprefixed_twin_is_rated_by_itself() {
    let css = ".k-paste-field {\n  \
               height: auto; min-height: 120px; padding: 10px 14px; line-height: 24px; cursor: text; caret-color: var(--tp-blue);\n  \
               border-style: dashed; border-color: var(--tp-blue);\n  \
               -webkit-user-select: text; user-select: text;\n\
               }\n\
               b { -webkit-transition: color 1s; color: red; }\n";
    let r = repo("vendor-twin", &[("field.css", css)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "css", "--gate"]);
    if !ran(&v, "css") {
        return;
    }
    assert_eq!(at(&v, "field.css", "property-no-vendor-prefix"), vec![low(4), high(6)], "{v}");
    assert_eq!(code, 1, "only the transition prefix stops the gate: {stderr}");
}

const API_TS: &str = "export const last = (xs: number[]) => xs[xs.length - 1];\n\
                      export const own = (o: object) => Object.prototype.hasOwnProperty.call(o, 'k');\n\
                      export const swap = (s: string) => s.replace(/a/g, 'b');\n";

/// Item 4: with tsconfig `target: ES2020` (or a `lib` below the API) `.at()`,
/// `Object.hasOwn` and `replaceAll` are TS2550 errors, so they are
/// `needs-newer` with the tsconfig as the pin, never a gate stop.
#[test]
fn typescript_lib_and_target_keep_api_rules_below_them_needs_newer() {
    let cases = [
        (
            "{ \"compilerOptions\": { \"target\": \"ES2020\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"strict\": true, \"noEmit\": true } }\n",
            "tsconfig target",
            "ES2020",
        ),
        (
            "{ \"compilerOptions\": { \"target\": \"ESNext\", \"lib\": [\"ES2020\", \"DOM\"], \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"strict\": true, \"noEmit\": true } }\n",
            "tsconfig lib",
            "es2020, dom",
        ),
        ("{ \"extends\": \"./tsconfig.base.json\" }\n", "tsconfig target", "ES2020"),
    ];
    let base =
        "{ \"compilerOptions\": { \"target\": \"ES2020\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"strict\": true, \"noEmit\": true } }\n";
    for (tsconfig, pin, from) in cases {
        let r = repo("tslib", &[("package.json", MODULE_PACKAGE), ("tsconfig.json", tsconfig), ("tsconfig.base.json", base), ("src/api.ts", API_TS)]);
        let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
        if !ran(&v, "js") {
            return;
        }
        for (rule, line, to) in [("unicorn/prefer-at", 1, "ES2022"), ("prefer-object-has-own", 2, "ES2022"), ("unicorn/prefer-string-replace-all", 3, "ES2021")]
        {
            let f = finding(&v, "src/api.ts", rule, line);
            assert_eq!(f["kind"], "needs-newer", "{tsconfig}: {f}");
            assert_eq!(
                (f["upgrade"]["pin"].as_str(), f["upgrade"]["from"].as_str(), f["upgrade"]["to"].as_str()),
                (Some(pin), Some(from), Some(to)),
                "{tsconfig}: {f}"
            );
        }
        assert_eq!(code, 0, "{tsconfig}: {stderr}");
    }
    // ES2022: all three are plain `modern` findings.
    let es2022 =
        "{ \"compilerOptions\": { \"target\": \"ES2022\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"strict\": true, \"noEmit\": true } }\n";
    let r = repo("tslib22", &[("package.json", MODULE_PACKAGE), ("tsconfig.json", es2022), ("src/api.ts", API_TS)]);
    let (code, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    assert_eq!(at(&v, "src/api.ts", "unicorn/prefer-at"), vec![high(1)], "{v}");
    assert_eq!(at(&v, "src/api.ts", "unicorn/prefer-string-replace-all"), vec![high(3)], "{v}");
    assert_eq!(code, 1);
}

/// `??` keeps `''`, `0`, `0n`, `false` and `NaN` where `||` replaces them: a
/// prefer-nullish-coalescing finding is `high` only where the left side can
/// be none of them (or the test is an explicit null/undefined check), else
/// `low`. The same for `||`, `||=`, the ternary and the if statement.
#[test]
fn nullish_coalescing_is_high_only_where_it_keeps_the_behaviour() {
    let tsconfig =
        "{ \"compilerOptions\": { \"target\": \"ES2022\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"strict\": true, \"noEmit\": true } }\n";
    let code = "type Entry = { name?: string; count?: number; tags?: string[] };\n\
                export const label = (e: Entry) => e.name || 'shared';\n\
                export const n = (e: Entry) => e.count || 1;\n\
                export const tags = (e: Entry) => e.tags || [];\n\
                export const pick = (e: Entry) => (e.name ? e.name : 'shared');\n\
                export const list = (e: Entry) => (e.tags ? e.tags : []);\n\
                export const named = (e: Entry) => (e.name !== undefined ? e.name : 'shared');\n\
                export const raw = (x: any) => x || 1;\n\
                export function fill(e: Entry) {\n  \
                  e.name ||= 'shared';\n  \
                  e.tags ||= [];\n\
                }\n\
                export function reset(e: Entry) {\n  \
                  if (!e.count) e.count = 1;\n  \
                  if (!e.tags) e.tags = [];\n\
                }\n\
                export function or<T>(v: T | undefined, d: T) { return v || d; }\n\
                export const str = <T extends string>(v: T | undefined, d: T) => v || d;\n\
                export const empty = (x: {} | undefined) => x || 1;\n\
                export const boxed = (x: Object | undefined) => (x ? x : 1);\n\
                export const sized = (x: { length: number } | undefined) => x || [];\n\
                export const objs = <T extends object>(v: T | undefined, d: T) => v || d;\n\
                export const lists = <T extends string[]>(v: T | undefined, d: T) => (v ? v : d);\n\
                export function setT<T>(e: { v?: T }, d: T) { e.v ||= d; }\n\
                export function fillT<T>(e: { v?: T }, d: T) { if (!e.v) e.v = d; }\n\
                export function nonNull<T>(e: { v?: NonNullable<T> }, d: NonNullable<T>) { return e.v || d; }\n\
                export const checked = (x: {} | undefined) => (x !== undefined ? x : 1);\n";
    let r = repo("nullish", &[("package.json", MODULE_PACKAGE), ("tsconfig.json", tsconfig), ("src/entry.ts", code)]);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    // A type parameter counts by its constraint (none: anything), and `{}`,
    // `Object` and `{ length: number }` take `''` and `0` too.
    let mut want = vec![low(2), low(3), high(4), low(5), high(6), high(7), low(8), low(10), high(11), low(14), high(15)];
    want.extend([low(17), low(18), low(19), low(20), low(21), high(22), high(23), low(24), low(25), low(26), high(27)]);
    assert_eq!(at(&v, "src/entry.ts", "@typescript-eslint/prefer-nullish-coalescing"), want, "{v}");
    let rules = stack(&v, "js")["rules"].to_string();
    assert!(!rules.contains("modern-tara-safe") && !v["findings"].to_string().contains("modern-tara-safe"), "the probe rule stays private: {v}");
}

const API_JS: &str = "export const last = (xs) => xs[xs.length - 1];\nexport const own = (o) => Object.prototype.hasOwnProperty.call(o, 'k');\n";
const RANGE_CSS: &str = "@media (min-width: 600px) { a { color: red; } }\n";

/// Item 5: browserslist (package.json key, `.browserslistrc` with env
/// sections) is the floor for JS APIs and CSS features: `safari 14` lacks
/// `.at()`, `Object.hasOwn` (15.4) and media range syntax (16.4).
#[test]
fn browserslist_targets_are_a_floor_for_js_and_css() {
    let old_safari = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=26\" },\n  \"browserslist\": [\"safari 14\"]\n}\n";
    let rc = "# targets\n[production]\nsafari 14\n\n[development]\nlast 1 chrome version\n";
    let files = [
        ("package.json", old_safari),
        ("web/app.js", API_JS),
        ("web/style.css", RANGE_CSS),
        ("kiosk/package.json", MODULE_PACKAGE),
        ("kiosk/.browserslistrc", rc),
        ("kiosk/app.js", API_JS),
        ("kiosk/style.css", RANGE_CSS),
    ];
    let r = repo("browsers", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--gate"]);
    if !ran(&v, "js") || !ran(&v, "css") {
        return;
    }
    for dir in ["web", "kiosk"] {
        for (rule, line) in [("unicorn/prefer-at", 1), ("prefer-object-has-own", 2)] {
            let f = finding(&v, &format!("{dir}/app.js"), rule, line);
            assert_eq!((f["kind"].as_str(), f["upgrade"]["pin"].as_str()), (Some("needs-newer"), Some("browserslist")), "{f}");
            assert!(f["upgrade"]["to"].as_str().unwrap().contains("safari 15.4"), "{f}");
        }
        let f = finding(&v, &format!("{dir}/style.css"), "media-feature-range-notation", 1);
        assert_eq!((f["kind"].as_str(), f["upgrade"]["pin"].as_str()), (Some("needs-newer"), Some("browserslist")), "{f}");
        assert!(f["upgrade"]["to"].as_str().unwrap().contains("safari 16.4"), "{f}");
    }
    let pins = &stack(&v, "js")["pins"]["files"]["kiosk/app.js"]["browserslist"];
    assert_eq!((pins["config"].as_str(), pins["queries"][0].as_str()), (Some("kiosk/.browserslistrc"), Some("safari 14")), "the production section: {v}");
    assert!(!v["warnings"].to_string().contains("web-features has no support data"), "{v}");
    assert_eq!(code, 0, "{stderr}");
    // A floor that has them: plain `modern` findings again.
    let new_safari = old_safari.replace("safari 14", "safari 17");
    let r = repo("browsers17", &[("package.json", new_safari.as_str()), ("web/app.js", API_JS), ("web/style.css", RANGE_CSS)]);
    let (code, v, _) = scan(&r.0, &["--all-lines", "--gate"]);
    assert_eq!(at(&v, "web/app.js", "unicorn/prefer-at"), vec![high(1)], "{v}");
    assert_eq!(at(&v, "web/style.css", "media-feature-range-notation"), vec![high(1)], "{v}");
    assert_eq!(code, 1);
}

/// A target no feature data covers (`op_mini all` in `defaults`, IE) is not
/// evaluated: it neither lowers the floor nor hides the gate, and the stack
/// message names it once. The targets with data still form the floor.
#[test]
fn browserslist_targets_without_feature_data_are_not_evaluated() {
    let package = |queries: &str| format!("{{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"browserslist\": {queries}\n}}\n");
    let app = "var v = 1;\nexport { v };\n";
    let defaults = package("[\"defaults\"]");
    let r = repo("nodata", &[("package.json", defaults.as_str()), ("web/app.js", app)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(at(&v, "web/app.js", "no-var"), vec![high(1)], "op_mini does not make let/const needs-newer: {v}");
    let message = stack(&v, "js")["message"].as_str().unwrap().to_string();
    assert_eq!(message.matches("no feature data, not evaluated: ").count(), 1, "{message}");
    assert!(message.contains("op_mini all"), "{message}");
    assert_eq!(code, 1, "{stderr}");
    // With data next to it: Safari 14 still is the floor for `.at()`, and the upgrade does not name Opera Mini or IE.
    let mixed = package("[\"op_mini all\", \"ie 11\", \"safari 14\"]");
    let r = repo("nodata-mixed", &[("package.json", mixed.as_str()), ("web/app.js", API_JS)]);
    let (code, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    let f = finding(&v, "web/app.js", "unicorn/prefer-at", 1);
    assert_eq!((f["kind"].as_str(), f["upgrade"]["to"].as_str()), (Some("needs-newer"), Some("safari 15.4")), "{f}");
    assert!(!f["upgrade"]["note"].as_str().unwrap().contains("op_mini"), "{f}");
    let message = stack(&v, "js")["message"].as_str().unwrap().to_string();
    assert!(message.contains("ie 11") && message.contains("op_mini all"), "{message}");
    assert_eq!(code, 0);
}

const TLA: &str = "fetch('/x').then((r) => r.json());\nexport {};\n";

/// Item 6: tsc rejects top-level await in `CommonJS` output (TS1309): a `.cts`
/// file, or a `.ts` under `module: node16` without `"type": "module"` or
/// under `module: commonjs`, gets no module rules; ES-module output does.
#[test]
fn commonjs_output_gets_no_module_rules() {
    let package = "{\n  \"name\": \"svc\",\n  \"private\": true,\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    let node16 = "{ \"compilerOptions\": { \"module\": \"node16\", \"target\": \"ES2022\", \"strict\": true, \"noEmit\": true } }\n";
    let files = [
        ("package.json", package),
        ("tsconfig.json", node16),
        ("src/a.cts", TLA),
        ("src/b.ts", TLA),
        ("esm/package.json", "{ \"type\": \"module\" }\n"),
        ("esm/c.ts", TLA),
        ("cjs/tsconfig.json", "{ \"compilerOptions\": { \"module\": \"commonjs\", \"target\": \"ES2022\", \"strict\": true, \"noEmit\": true } }\n"),
        ("cjs/d.ts", TLA),
    ];
    let r = repo("cjs", &files);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    let tla = "unicorn/prefer-top-level-await";
    for file in ["src/a.cts", "src/b.ts", "cjs/d.ts"] {
        assert_eq!(at(&v, file, tla), vec![], "{file} is CommonJS output: {v}");
    }
    assert_eq!(at(&v, "esm/c.ts", tla), vec![low(1)], "{v}");
    assert_eq!(stack(&v, "js")["pins"]["files"]["src/b.ts"]["ts"]["cjs"], true, "{v}");
}

const NODE_SCRIPT: &str = "const fs = require('node:fs');\n\nmodule.exports = fs.readFileSync('x', 'utf8');\n";
const BROWSER_SCRIPT: &str = "'use strict';\n\nvar items = [1, 2, 3];\nconsole.log(items);\n";

/// Item 7: `classic-scripts = ["**/*.js"]` hid a `CommonJS` file's
/// prefer-module finding, even with `--no-waivers`. A classic-listed file
/// that uses require/module keeps it (with a warning), `--no-waivers` keeps
/// the list (it says what the files are; it is no waiver), and the applied
/// entries are in the report.
#[test]
fn classic_scripts_never_hide_commonjs() {
    let package = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"engines\": { \"node\": \">=26\" }\n}\n";
    let files = [
        ("package.json", package),
        ("modern-tara.toml", "[js]\nclassic-scripts = [\"**/*.js\"]\n"),
        ("server.js", NODE_SCRIPT),
        ("public/app.js", BROWSER_SCRIPT),
    ];
    let r = repo("classic", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    let module = "unicorn/prefer-module";
    assert_eq!(at(&v, "server.js", module), vec![low(1)], "{v}");
    assert_eq!(at(&v, "public/app.js", module), vec![], "'use strict' alone is a classic script: {v}");
    let warnings = v["warnings"].to_string();
    assert!(warnings.contains("server.js is in classic-scripts but uses require/module/exports/__dirname"), "{warnings}");
    let applied = &stack(&v, "js")["pins"]["classic-scripts"];
    assert_eq!(applied["entries"][0]["pattern"], "**/*.js", "{v}");
    assert_eq!(applied["entries"][0]["files"], serde_json::json!(["public/app.js", "server.js"]), "{v}");
    assert_eq!(code, 0, "{stderr}");
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate", "--no-waivers"]);
    assert_eq!(stack(&v, "js")["pins"]["files"]["public/app.js"]["sourceType"], "script", "--no-waivers keeps classic-scripts: {v}");
    assert_eq!(at(&v, "server.js", module), vec![low(1)], "{v}");
    assert_eq!(stack(&v, "js")["pins"]["classic-scripts"]["entries"][0]["files"], serde_json::json!(["public/app.js", "server.js"]), "{v}");
    assert_eq!(code, 0, "{stderr}");
}

/// A Vue file's `<script>` and `<script setup>` are both linted; `lang="ts"`
/// goes to typescript-eslint's parser (espree would not parse the types).
#[test]
fn vue_script_and_script_setup_and_lang_ts_are_linted() {
    let both = "<script>\nvar a = 1;\nexport default { name: 'B' };\n</script>\n<script setup>\nvar b = a;\n</script>\n<template><p>{{ b }}</p></template>\n";
    let typed = "<script setup lang=\"ts\">\nconst xs: number[] = [1];\nvar n: number = xs.length;\n</script>\n<template><p>{{ n }}</p></template>\n";
    let r = repo("vue-scripts", &[("package.json", MODULE_PACKAGE), ("src/Both.vue", both), ("src/Typed.vue", typed)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(at(&v, "src/Both.vue", "no-var"), vec![high(2), high(6)], "{v}");
    assert_eq!(at(&v, "src/Typed.vue", "no-var"), vec![high(3)], "{v}");
    assert_eq!(code, 1, "{stderr}");
}

/// Svelte's module script (Svelte 5 `module`, older `context="module"`) is linted like the instance script.
#[test]
fn svelte_module_scripts_are_linted() {
    let module = "<script module>\nvar shared = 1;\n</script>\n<script>\nvar local = shared;\n</script>\n<p>{local}</p>\n";
    let legacy = "<script context=\"module\">\nvar shared = 1;\n</script>\n<p>{shared}</p>\n";
    let r = repo("svelte-module", &[("package.json", MODULE_PACKAGE), ("Module.svelte", module), ("Legacy.svelte", legacy)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(at(&v, "Module.svelte", "no-var"), vec![low(2), low(5)], "{v}");
    assert_eq!(at(&v, "Legacy.svelte", "no-var"), vec![low(2)], "{v}");
    assert_eq!(code, 2, "{stderr}");
}

const ASTRO_SCRIPTS: &str = "---\nconst t = 1;\n---\n<h1>{t}</h1>\n\
    <script src=\"/x.js\"></script>\n\
    <script type=\"application/ld+json\">{\"a\": 1}</script>\n\
    <!-- <script>var hidden = 1;</script> -->\n\
    <script is:inline>\nfetch('/a').then((r) => r.json());\nvar inline = 1;\n</script>\n\
    <script define:vars={{ t }}>\nfetch('/b').then((r) => r.json());\n</script>\n\
    <script is:inline type=\"module\">\nfetch('/c').then((r) => r.json());\n</script>\n\
    <script>\nfetch('/d').then((r) => r.json());\n</script>\n";

/// Astro: `src=` scripts, non-JS `type`s and commented-out scripts are not
/// code; an `is:inline` or `define:vars` script is a classic script (Astro
/// leaves it as written; `define:vars` wraps it in a function), so module-only
/// suggestions (top-level await) are not made there, but are in an inline
/// `type="module"` script and in a bundled one.
#[test]
fn astro_scripts_are_linted_as_what_astro_makes_of_them() {
    let r = repo("astro-scripts", &[("package.json", MODULE_PACKAGE), ("src/a.astro", ASTRO_SCRIPTS)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "the JSON-LD block is not parsed as JavaScript: {v}");
    assert_eq!(at(&v, "src/a.astro", "unicorn/prefer-top-level-await"), vec![low(16), low(19)], "{v}");
    assert_eq!(at(&v, "src/a.astro", "no-var"), vec![low(10)], "the commented-out script on line 7 is not code: {v}");
    assert_eq!(code, 2, "{stderr}");
}

/// Astro processes only a `<script>` with no attribute but `src`: any other
/// attribute (`type="module"`, `defer`) leaves it as written, an ES module
/// only with `type="module"`. A `define:vars` object nested two levels deep
/// (a `}` in a string too) is still read to its end, so its block is linted.
#[test]
fn astro_script_attributes_and_nested_define_vars_are_read() {
    let astro = "---\nconst t = 1;\n---\n\
        <script define:vars={{ cfg: { a: t, b: { c: '}' } } }}>\nvar nested = cfg;\n</script>\n\
        <script type=\"module\">\nfetch('/m').then((r) => r.json());\n</script>\n\
        <script defer>\nfetch('/d').then((r) => r.json());\nvar deferred = 1;\n</script>\n";
    let r = repo("astro-attributes", &[("package.json", MODULE_PACKAGE), ("src/b.astro", astro)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(at(&v, "src/b.astro", "no-var"), vec![low(5), low(12)], "the define:vars block is linted: {v}");
    assert_eq!(at(&v, "src/b.astro", "unicorn/prefer-top-level-await"), vec![low(8)], "a `defer` script is a classic one: {v}");
    assert_eq!(code, 2, "{stderr}");
}

/// A template the Astro compiler cannot read (a `define:vars` brace left
/// open), a `<script>` whose `type` is an expression and a mixed-case
/// `<sCript>` the compiler does not read as a script, a template whose
/// reading stops early (a stray `</div>` ends it without an error) and a
/// `<script>` inside an `is:raw` element (written out as it is, read as text)
/// leave their code unlinted: each file is unscanned and `--gate` exits 2,
/// never a silent pass.
#[test]
fn an_astro_script_tag_that_cannot_be_read_is_unscanned() {
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("src/c.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<script define:vars={{ a: t }>\nvar lost = 1;\n</script>\n"),
        ("src/d.astro", "---\nconst t = 'module';\n---\n<p>{t}</p>\n<script type={t}>\nvar lost = 1;\n</script>\n"),
        ("src/e.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<sCript>\nvar lost = 1;\n</sCript>\n"),
        ("src/g.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n</div>\n<script>\nvar lost = 1;\n</script>\n"),
        ("src/h.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<div is:raw>\n<script>var lost = 1;</script>\n</div>\n"),
        ("src/k.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<!-- c -->\n</div>\n<script>\nvar lost = 1;\n</script>\n"),
    ];
    let r = repo("astro-unread", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    let list = unscanned(&v, "js");
    let has = |file: &str, text: &str| list.iter().any(|(f, why)| f == file && why.contains(text));
    assert!(has("src/c.astro", "its template could not be read (line 6: "), "{list:?}");
    assert!(has("src/d.astro", "<script> tag on line 5 could not be read (its type is an expression"), "{list:?}");
    assert!(has("src/e.astro", "<script> tag on line 5 could not be read (its tag name is not lower-case"), "{list:?}");
    assert!(has("src/g.astro", "its template could not be read (line 5: the parser stopped reading here)"), "{list:?}");
    assert!(has("src/h.astro", "<script> tag on line 6 could not be read (it is inside an is:raw element"), "{list:?}");
    // A closed comment before the stray tag must not excuse the text after it.
    assert!(has("src/k.astro", "its template could not be read ("), "{list:?}");
    assert_eq!(code, 2, "{stderr}");
}

/// A BOM is set aside before the template is read, so the processor (which
/// gets the file with it) and the driver (without it) find the same script on
/// the same line. A `<!--` left open in the markup runs to the end of the
/// file, as in HTML: the template scan takes what follows as a comment, not
/// as text it failed to read; astro-eslint-parser 3.2.0 cannot parse such a
/// file at all, so it stays unscanned with the parser's own reason.
#[test]
fn astro_files_with_a_bom_or_an_open_comment_at_the_end() {
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("src/i.astro", "\u{feff}---\nif (t) { x(); }\n---\n<script>\nvar a = 1;\n</script>\n"),
        ("src/j.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<script>\nvar seen = 1;\n</script>\n<!-- open\n<script>var hidden = 1;</script>\n"),
    ];
    let r = repo("astro-bom-comment", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    let list = unscanned(&v, "js");
    assert_eq!(at(&v, "src/i.astro", "no-var"), vec![high(5)], "{v}");
    assert!(list.iter().all(|(f, _)| f != "src/i.astro"), "{list:?}");
    assert!(list.iter().any(|(f, why)| f == "src/j.astro" && why.starts_with("not parsed: ")), "{list:?}");
    assert_eq!(code, 1, "a finding comes first; the unscanned file would stop the gate too: {stderr}");
}

/// The Astro compiler's own template parser finds the scripts: a `<!--` left
/// open or a `<script>` inside an expression string is text, not markup, so
/// the real script after it is linted (a hand-written tokenizer once skipped
/// it and passed the file); a capitalised `<Script>` is a component, not a
/// script. Characters outside the BMP before the scripts keep their offsets
/// right (the compiler counts UTF-16 units, as JavaScript strings do).
#[test]
fn astro_scripts_are_found_by_the_compilers_parser() {
    let astro = "---\nconst t = 1;\n---\n<p>\u{11f}\u{fc} \u{1f600}\u{1f600}</p>\n\
        <code>{'<!--'}</code>\n<script>\nvar afterComment = 1;\n</script>\n\
        <p>{'<script>'}</p>\n<script>\nvar afterString = 1;\n</script>\n\
        <Script>\nvar component = 1;\n</Script>\n";
    let r = repo("astro-parser", &[("package.json", MODULE_PACKAGE), ("src/f.astro", astro)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(at(&v, "src/f.astro", "no-var"), vec![high(7), high(11)], "the <Script> component on line 14 is not a script: {v}");
    assert_eq!(code, 1, "{stderr}");
}

const SET_INTERSECTION: &str = "const a = new Set([1]);\nconst b = new Set([2]);\nexport const c = new Set([...a].filter((x) => b.has(x)));\n";

/// `engines.node` is the Node floor of server code: an `.astro` frontmatter
/// below Node 22 makes Set methods needs-newer; an `.astro` client script is
/// browser code, and so is a `.vue` script in a package that lists no
/// server-rendering framework, so it does not limit them.
#[test]
fn engines_node_limits_astro_frontmatter_but_not_browser_code() {
    let package = "{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": { \"node\": \">=18\" }\n}\n";
    let astro = format!("---\n{SET_INTERSECTION}---\n<p>{{c.size}}</p><script>\n{SET_INTERSECTION}</script>\n");
    let vue = format!("<script>\n{SET_INTERSECTION}</script>\n<template><p>x</p></template>\n");
    let r = repo("engines-components", &[("package.json", package), ("src/b.astro", &astro), ("src/A.vue", &vue)]);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    let sets = "unicorn/prefer-set-methods";
    let front = finding(&v, "src/b.astro", sets, 4);
    assert_eq!((front["kind"].as_str(), front["upgrade"]["pin"].as_str()), (Some("needs-newer"), Some("engines.node")), "{front}");
    assert_eq!(at(&v, "src/b.astro", sets)[1], low(9), "the client script: {v}");
    assert_eq!(at(&v, "src/A.vue", sets), vec![low(4)], "{v}");
}

/// Nuxt, `SvelteKit` and Astro render `.vue`/`.svelte` components on the
/// server too: in a package that depends on one, `engines.node` limits them.
/// An `.astro` client script stays browser code even there.
#[test]
fn engines_node_limits_components_a_server_framework_renders() {
    let package = |framework: &str| {
        format!(
            "{{\n  \"name\": \"site\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"engines\": {{ \"node\": \">=18\" }},\n  \"devDependencies\": {{ \"{framework}\": \"*\" }}\n}}\n"
        )
    };
    let (nuxt, kit, astro_pkg) = (package("nuxt"), package("@sveltejs/kit"), package("astro"));
    let vue = format!("<script>\n{SET_INTERSECTION}</script>\n<template><p>x</p></template>\n");
    let svelte = format!("<script>\n{SET_INTERSECTION}</script>\n<p>x</p>\n");
    let client = format!("---\n---\n<p>x</p><script>\n{SET_INTERSECTION}</script>\n");
    let files = [
        ("nuxt/package.json", nuxt.as_str()),
        ("nuxt/A.vue", vue.as_str()),
        ("kit/package.json", kit.as_str()),
        ("kit/B.svelte", svelte.as_str()),
        ("site/package.json", astro_pkg.as_str()),
        ("site/C.vue", vue.as_str()),
        ("site/d.astro", client.as_str()),
    ];
    let r = repo("engines-ssr", &files);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    let sets = "unicorn/prefer-set-methods";
    for file in ["nuxt/A.vue", "kit/B.svelte", "site/C.vue"] {
        let f = finding(&v, file, sets, 4);
        assert_eq!(
            (f["kind"].as_str(), f["upgrade"]["pin"].as_str(), f["upgrade"]["from"].as_str()),
            (Some("needs-newer"), Some("engines.node"), Some(">=18")),
            "{file}: {f}"
        );
    }
    assert_eq!(at(&v, "site/d.astro", sets), vec![low(6)], "an Astro client script runs in the browser only: {v}");
}

/// A component whose script does not parse (an `.astro` inline script too) is
/// unscanned, and `--gate` exits 2: never a silent pass.
#[test]
fn a_component_that_does_not_parse_is_unscanned() {
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("Broken.vue", "<script>\nconst = ;\n</script>\n<template><p>x</p></template>\n"),
        ("Broken.astro", "---\nconst t = 1;\n---\n<p>{t}</p>\n<script is:inline>\nconst = ;\n</script>\n"),
    ];
    let r = repo("broken-components", &files);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "js", "--gate"]);
    if !ran(&v, "js") {
        return;
    }
    let list = unscanned(&v, "js");
    // The Astro compiler parses each script too, so the template scan already fails there.
    for (file, why_part) in [("Broken.vue", "not parsed"), ("Broken.astro", "its template could not be read (line 6: ")] {
        assert!(list.iter().any(|(f, why)| f == file && why.contains(why_part)), "{file}: {list:?}");
    }
    assert_eq!(code, 2, "{stderr}");
}

/// Findings sit on git's lines in components with CRLF line ends, and with a
/// lone CR or a form feed before them (vue-eslint-parser and `PostCSS` end a line
/// at LF alone, postcss-html also at a lone CR, `@eslint/css` and `ESLint` at both).
#[test]
fn component_findings_sit_on_git_lines_whatever_the_line_ends() {
    let crlf = |s: &str| s.replace('\n', "\r\n");
    let vue = crlf(VUE);
    let svelte = crlf(SVELTE);
    let astro = crlf(ASTRO);
    let lone_cr = "<template><p>a\rb</p></template>\n<script>\nvar x = 1;\nexport default { x };\n</script>\n<style>\np { margin-left: 1px; color: rgba(0, 0, 0, 0.5); }\n</style>\n";
    let form_feed = "<template><p>x</p></template>\n<style lang=\"scss\">\n/* a\u{c}b\rc */\np { margin-left: 1px; }\n</style>\n";
    let scss = "/* a\u{c}b\rc */\n.a {\n  margin-left: 1px;\n}\n";
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("crlf/App.vue", vue.as_str()),
        ("crlf/Card.svelte", svelte.as_str()),
        ("crlf/index.astro", astro.as_str()),
        ("LoneCr.vue", lone_cr),
        ("FormFeed.vue", form_feed),
        ("ff.scss", scss),
    ];
    let r = repo("line-ends", &files);
    let (_, v, _) = scan(&r.0, &["--all-lines"]);
    if !ran(&v, "js") || !ran(&v, "css") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(unscanned(&v, "css"), vec![], "{v}");
    let logical = "css/prefer-logical-properties";
    assert_eq!(at(&v, "crlf/App.vue", "no-var"), vec![high(6)], "{v}");
    assert_eq!(at(&v, "crlf/App.vue", logical), vec![low(11)], "{v}");
    assert_eq!(at(&v, "crlf/Card.svelte", "no-var"), vec![low(2)], "{v}");
    assert_eq!(at(&v, "crlf/Card.svelte", logical), vec![low(9)], "{v}");
    assert_eq!(at(&v, "crlf/index.astro", "no-var"), vec![high(2), high(6)], "{v}");
    assert_eq!(at(&v, "crlf/index.astro", logical), vec![low(10)], "{v}");
    assert_eq!(at(&v, "LoneCr.vue", "no-var"), vec![high(3)], "{v}");
    assert_eq!(at(&v, "LoneCr.vue", logical), vec![low(7)], "{v}");
    assert_eq!(at(&v, "LoneCr.vue", "color-function-notation"), vec![high(7)], "{v}");
    assert_eq!(at(&v, "FormFeed.vue", logical), vec![low(4)], "{v}");
    assert_eq!(at(&v, "ff.scss", logical), vec![low(3)], "{v}");
}

/// Without `--all-lines` only the changed lines of a component count: the
/// old `var` and the old declaration stay out, the new ones are in.
#[test]
fn only_the_changed_lines_of_a_component_count() {
    let before = "<script>\nvar a = 1;\nexport default { a };\n</script>\n<template><p>x</p></template>\n<style>\np { margin-left: 1px; }\n</style>\n";
    let after = "<script>\nvar a = 1;\nvar b = 2;\nexport default { a, b };\n</script>\n<template><p>x</p></template>\n<style>\np { margin-left: 1px; }\nq { padding-right: 1px; }\n</style>\n";
    let r = repo("changed-lines", &[("package.json", MODULE_PACKAGE), ("App.vue", before)]);
    fs::write(r.0.join("App.vue"), after).unwrap();
    git(&r.0, &["add", "-A"]);
    git(&r.0, &["commit", "-q", "--no-verify", "-m", "two"]);
    let (code, v, stderr) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--gate"]);
    if !ran(&v, "js") || !ran(&v, "css") {
        return;
    }
    assert_eq!(at(&v, "App.vue", "no-var"), vec![high(3)], "{v}");
    assert_eq!(at(&v, "App.vue", "css/prefer-logical-properties"), vec![low(9)], "{v}");
    assert_eq!(code, 1, "{stderr}");
}

/// A component's `style="..."` attributes are linted, never counted as a
/// `<style>` block: a block postcss-html skips (`postcss-disable`) is
/// unscanned even next to an attribute, an empty `<style src>` is no code,
/// and a Svelte attribute with `{expressions}` parses.
#[test]
fn style_attributes_neither_hide_nor_fake_a_style_block() {
    let disabled = "<div style=\"color: red\">x</div>\n<!-- postcss-disable -->\n<style>\np { margin-left: 1px; }\n</style>\n";
    let external = "<template><p style=\"margin-left: 1px\">x</p></template>\n<style src=\"./a.css\"></style>\n";
    let dynamic = "<script>\n  let w = 1;\n</script>\n<div style=\"width: {w}px; margin-left: 2px\">x</div>\n<i style=\"--x: {w ? 1 : 2}; color: {w}\">y</i>\n";
    let r = repo("style-attrs", &[("package.json", MODULE_PACKAGE), ("Disabled.svelte", disabled), ("External.vue", external), ("Dynamic.svelte", dynamic)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--stacks", "css", "--gate"]);
    if !ran(&v, "css") {
        return;
    }
    let list = unscanned(&v, "css");
    assert!(list.len() == 1 && list[0].0 == "Disabled.svelte" && list[0].1.contains("not parsed"), "{list:?}");
    assert_eq!(at(&v, "External.vue", "css/prefer-logical-properties"), vec![low(1)], "{v}");
    assert_eq!(at(&v, "Dynamic.svelte", "css/prefer-logical-properties"), vec![low(4)], "{v}");
    assert_eq!(code, 2, "no high finding: the unscanned file decides: {stderr}");
    let (code, v, stderr) = scan(&r.0, &["--files", "Disabled.svelte", "--all-lines", "--stacks", "css", "--gate"]);
    assert_eq!(unscanned(&v, "css").len(), 1, "{v}");
    assert_eq!(code, 2, "{stderr}");
}

/// A create-vite tsconfig (`files: []` with `references`) compiles nothing
/// itself: each file's pins come from the referenced config that takes it
/// (`.vue` files too), not from the solution config's defaults.
#[test]
fn tsconfig_references_give_each_file_its_own_config() {
    let solution = "{\n  \"files\": [],\n  \"references\": [{ \"path\": \"./tsconfig.app.json\" }, { \"path\": \"./tsconfig.node.json\" }]\n}\n";
    let app = "{\n  \"compilerOptions\": { \"target\": \"ES2020\", \"lib\": [\"ES2020\", \"DOM\"], \"module\": \"ESNext\", \"moduleResolution\": \"bundler\", \"strict\": true, \"noEmit\": true },\n  \"include\": [\"src/**/*.ts\", \"src/**/*.vue\"]\n}\n";
    let node = "{\n  \"compilerOptions\": { \"target\": \"ES2023\", \"lib\": [\"ES2023\"], \"module\": \"ESNext\", \"moduleResolution\": \"bundler\", \"strict\": true, \"noEmit\": true },\n  \"include\": [\"vite.config.ts\"]\n}\n";
    let last = "export const last = (xs: number[]) => xs[xs.length - 1];\n";
    let vue = "<script setup lang=\"ts\">\nconst xs = [1, 2];\nconst y = xs[xs.length - 1];\n</script>\n<template><p>{{ y }}</p></template>\n";
    let files = [
        ("package.json", MODULE_PACKAGE),
        ("tsconfig.json", solution),
        ("tsconfig.app.json", app),
        ("tsconfig.node.json", node),
        ("src/api.ts", last),
        ("src/A.vue", vue),
        ("vite.config.ts", last),
    ];
    let r = repo("ts-references", &files);
    let (_, v, _) = scan(&r.0, &["--all-lines", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    let pins = &stack(&v, "js")["pins"]["files"];
    for (file, config, line) in [("src/api.ts", "tsconfig.app.json", 1), ("src/A.vue", "tsconfig.app.json", 3), ("vite.config.ts", "tsconfig.node.json", 1)] {
        assert_eq!(pins[file]["ts"]["config"], config, "{file}: {v}");
        let f = finding(&v, file, "unicorn/prefer-at", line);
        let want = if config == "tsconfig.app.json" { "needs-newer" } else { "modern" };
        assert_eq!(f["kind"], want, "{file}: {f}");
    }
}

/// The type-aware rules are silent about a value whose type is not known: a
/// source from outside the tsconfig's folder is in the copy, also one only the
/// config it extends includes, and a module that is not found is named.
#[test]
fn types_from_a_sibling_package_are_known_and_a_missing_module_is_named() {
    let types = "export interface Opts { name?: string; tags: string[]; id: string }\nexport declare function load(): Opts;\n";
    let uses = |from: &str| {
        format!(
            "import './side-effect.css';\nimport {{ load }} from '{from}';\nconst o = load();\nexport const a = o.tags.indexOf('q') !== -1;\nexport const b = o.id[0] === 'k';\n"
        )
    };
    let tsconfig = r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"bundler","noEmit":true},"include":["src"]}"#;
    let base = tsconfig.replace(r#"["src"]"#, r#"["../ambient", "../app"]"#);
    let r = repo(
        "sibling-types",
        &[
            ("shared/src/types.ts", types),
            ("web/tsconfig.json", tsconfig),
            ("web/src/main.ts", ""),
            ("web/src/lost.ts", ""),
            ("config/base.json", &base),
            ("ambient/globals.d.ts", "declare function current(): { id: string };\n"),
            ("app/tsconfig.json", r#"{"extends":"../config/base.json"}"#),
            ("app/main.ts", ""),
        ],
    );
    fs::write(r.0.join("app/main.ts"), "const o = current();\nexport const b = o.id[0] === 'k';\n").unwrap();
    fs::write(r.0.join("web/src/main.ts"), uses("../../shared/src/types")).unwrap();
    fs::write(r.0.join("web/src/lost.ts"), uses("@nope/pkg")).unwrap();
    git(&r.0, &["commit", "-qam", "two"]);
    let (_, v, _) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "js", "--quiet"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(at(&v, "web/src/main.ts", "@typescript-eslint/prefer-includes"), [low(4)], "{v}");
    assert_eq!(at(&v, "web/src/main.ts", "@typescript-eslint/prefer-string-starts-ends-with"), [high(5)], "{v}");
    assert_eq!(at(&v, "app/main.ts", "@typescript-eslint/prefer-string-starts-ends-with"), [high(2)], "{v}");
    let message = stack(&v, "js")["message"].as_str().unwrap();
    assert!(message.contains("no types were found for 1 module(s) that 1 TypeScript file(s) import (@nope/pkg)"), "{message}");
}

/// Types come from every folder, but one source too large to copy takes only
/// its own types away, not the whole stack.
#[test]
fn a_large_declaration_file_elsewhere_fails_nothing() {
    let large = format!("export declare const words: string[];\n// {}\n", "x".repeat(9 * 1024 * 1024));
    let tsconfig = r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"bundler","noEmit":true}}"#;
    let r = repo(
        "large-types",
        &[("vendor/large.d.ts", &large), ("web/tsconfig.json", tsconfig), ("web/a.ts", "export const f = (id: string) => id[0] === 'k';\n"), ("web/b.ts", "")],
    );
    fs::write(r.0.join("web/a.ts"), "export const f = (id: string) => id[0] === 'q';\n").unwrap();
    git(&r.0, &["commit", "-qam", "two"]);
    let (_, v, _) = scan(&r.0, &["--range", "HEAD~1..HEAD", "--stacks", "js", "--quiet"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(at(&v, "web/a.ts", "@typescript-eslint/prefer-string-starts-ends-with"), [high(1)], "{v}");
    let message = stack(&v, "js")["message"].as_str().unwrap();
    assert!(message.contains("vendor/large.d.ts"), "{message}");
}

/// The js stack skips (it never half-runs) when a component parser is not
/// installed, and `--gate` exits 2 for the touched stack it skipped.
#[test]
fn a_missing_component_parser_skips_the_stack() {
    let home = std::env::temp_dir().join(format!("mt-js-css-home-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&home);
    let _guard = TempRepo(home.clone());
    // Only `package.json` files: the stack checks each package's before it runs anything.
    for p in ["eslint", "eslint-plugin-unicorn", "eslint-plugin-es-x", "typescript", "typescript-eslint"] {
        let dir = home.join("js").join("node_modules").join(p);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), "{}\n").unwrap();
    }
    let r = repo("no-vue-parser", &[("package.json", MODULE_PACKAGE), ("App.vue", VUE)]);
    let out = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
        .args(["scan", "--all-lines", "--stacks", "js", "--gate", "--repo"])
        .arg(&r.0)
        .env("MODERN_TARA_CACHE", r.0.with_extension("cache"))
        .env("MODERN_TARA_HOME", &home)
        .output()
        .expect("modern-tara");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("bad JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    let js = stack(&v, "js");
    assert_eq!(js["status"], "skipped", "{v}");
    assert!(js["message"].as_str().unwrap().contains("vue-eslint-parser is not installed"), "{v}");
    assert_eq!(out.status.code(), Some(2), "{v}");
}

/// The hook's time on one file is mostly imports: typescript-eslint (with
/// TypeScript) loads only for TypeScript and component files, es-x only for a
/// file with es-x rules to run. Asked of the config module itself, in Node.
#[test]
fn heavy_eslint_modules_load_only_for_the_files_that_need_them() {
    let js = Path::new(env!("CARGO_MANIFEST_DIR")).join("js");
    if !js.join("node_modules").join("typescript-eslint").is_dir() {
        assert!(!in_ci(), "the npm set is not installed in js/");
        eprintln!("npm set not installed: skipped");
        return;
    }
    let probe = r"
import { createRequire } from 'node:module';
import path from 'node:path';
const require = createRequire(import.meta.url);
const loaded = (name) => Object.keys(require.cache).some((k) => k.includes(`${path.sep}node_modules${path.sep}${name}${path.sep}`));
const m = await import('./modern-tara.eslint.mjs');
const plain = [{ path: 'a.js', kind: 'js', ts: false, sourceType: 'module', typeAware: false, esx: [] }];
await m.loadFor(plain);
const out = { plain: [loaded('typescript'), loaded('typescript-eslint'), m.buildConfig('/r', plain).some((c) => c.plugins?.['es-x'])] };
const old = [{ path: 'b.js', kind: 'js', ts: false, sourceType: 'module', typeAware: false, esx: ['es-x/no-regexp-v-flag'] }];
let threw = false;
try { m.buildConfig('/r', old); } catch { threw = true; }
await m.loadFor(old);
out.esx = [threw, m.buildConfig('/r', old).some((c) => c.plugins?.['es-x'])];
await m.loadFor([{ path: 'c.ts', kind: 'ts', ts: true, sourceType: 'module', typeAware: false, esx: [] }]);
out.ts = [loaded('typescript'), loaded('typescript-eslint')];
console.log(JSON.stringify(out));
";
    let out = match Command::new("node").args(["--no-warnings", "--input-type=module", "-e", probe]).current_dir(&js).output() {
        Ok(out) => out,
        Err(e) => {
            assert!(!in_ci(), "node did not start: {e}");
            eprintln!("node did not start ({e}): skipped");
            return;
        }
    };
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).expect("probe JSON");
    assert_eq!(v["plain"], serde_json::json!([false, false, false]), "a .js file with no es-x rules loads neither module: {v}");
    assert_eq!(
        v["esx"],
        serde_json::json!([true, true]),
        "loadFor for the plain file left es-x unloaded (buildConfig throws), loadFor for es-x rules loads it: {v}"
    );
    assert_eq!(v["ts"], serde_json::json!([true, true]), "a .ts file loads typescript-eslint and TypeScript: {v}");
    // The driver requires TypeScript itself (for tsconfig files): never for every run.
    let driver = fs::read_to_string(js.join("modern-tara.mjs")).unwrap();
    assert!(!driver.contains("const ts = require('typescript');"), "the driver loads TypeScript for every run");
    assert!(driver.contains("f.tsconfig || f.ts || COMPONENT_KINDS.has(f.kind)) ? require('typescript')"), "the driver's TypeScript condition changed");
}

/// A `.js` file is the only file of the job under a tsconfig: TypeScript is
/// still loaded for its `allowJs` view (no `.ts` file asks for it).
#[test]
fn a_js_file_alone_under_a_tsconfig_is_linted() {
    let r = repo(
        "js-tsconfig",
        &[
            ("package.json", MODULE_PACKAGE),
            ("tsconfig.json", "{ \"compilerOptions\": { \"allowJs\": true, \"checkJs\": true, \"module\": \"nodenext\" } }\n"),
            ("vite.config.js", "var port = 1;\nexport default { port };\n"),
        ],
    );
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--gate", "--stacks", "js"]);
    if !ran(&v, "js") {
        return;
    }
    assert_eq!(unscanned(&v, "js"), vec![], "{v}");
    assert_eq!(at(&v, "vite.config.js", "no-var"), vec![high(1)], "{v}");
    assert_eq!(code, 1, "{stderr}");
}

/// A plain `.css` file is never read as markup, also when no markup file is
/// in the job: a comment naming `<style lang="stylus">` is CSS text, not an
/// unscanned block.
#[test]
fn a_css_file_alone_is_not_read_as_markup() {
    let css = "/* moved from <style lang=\"stylus\"> */\np { color: rgba(0, 0, 0, 0.5); }\n";
    let r = repo("css-alone", &[("package.json", MODULE_PACKAGE), ("a.css", css)]);
    let (code, v, stderr) = scan(&r.0, &["--all-lines", "--gate", "--stacks", "css"]);
    if !ran(&v, "css") {
        return;
    }
    assert_eq!(unscanned(&v, "css"), vec![], "{v}");
    assert_eq!(at(&v, "a.css", "color-function-notation"), vec![high(2)], "{v}");
    assert_eq!(code, 1, "{stderr}");
}
