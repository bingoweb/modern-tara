//! JS/TS (`ESLint`) and CSS (stylelint), both through `js/modern-tara.mjs`
//! with tool-owned configs from `js/`. Never reads a config from the repo.
//! Component files (`.vue`, `.svelte`, `.astro`) are in both stacks: their
//! `<script>` blocks are linted here as JS/TS, their `<style>` blocks by the
//! css stack.

use super::{Ctx, astgrep};
use crate::change::{self, Change};
use crate::pins::{self, NEWEST_ECMASCRIPT, NEWEST_NODE};
use crate::proc::Cmd;
use crate::report::{Confidence, Finding, Kind, StackReport, Upgrade};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// What a TypeScript file's tsconfig must allow for a rule's suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Es {
    /// Nothing tsc checks: syntax it lowers to any target, or an API outside the ES libs.
    Any,
    /// An ES API: the tsconfig `lib` (else the default lib of `target`) must reach this edition; below it tsc says TS2550.
    Lib(u32),
    /// Iteration syntax tsc lowers only from this `target` on (below it, iterables need `downlevelIteration`).
    Target(u32),
}

/// A rule that suggests a newer construct, and what the construct needs.
pub struct Rule {
    pub id: &'static str,
    /// The first Node release with it.
    pub node: (u32, u32),
    /// Syntax TypeScript compiles down: `engines.node` and browserslist do not limit a TS file.
    pub syntax: bool,
    pub es: Es,
    /// BCD keys (web-features `by_compat_key`) of what it suggests: every
    /// browserslist target must support all of them. Empty: Node only.
    pub bcd: &'static [&'static str],
    pub construct: &'static str,
}

const fn rule(id: &'static str, node: (u32, u32), syntax: bool, es: Es, bcd: &'static [&'static str], construct: &'static str) -> Rule {
    Rule { id, node, syntax, es, bcd, construct }
}

const SET_METHODS: [&str; 7] = [
    "javascript.builtins.Set.union",
    "javascript.builtins.Set.intersection",
    "javascript.builtins.Set.difference",
    "javascript.builtins.Set.symmetricDifference",
    "javascript.builtins.Set.isSubsetOf",
    "javascript.builtins.Set.isSupersetOf",
    "javascript.builtins.Set.isDisjointFrom",
];
const ITERATOR_HELPERS: [&str; 6] = [
    "javascript.builtins.Iterator.map",
    "javascript.builtins.Iterator.filter",
    "javascript.builtins.Iterator.take",
    "javascript.builtins.Iterator.drop",
    "javascript.builtins.Iterator.flatMap",
    "javascript.builtins.Iterator.toArray",
];
const FOR_OF: [&str; 1] = ["javascript.statements.for_of"];
const INCLUDES: [&str; 2] = ["javascript.builtins.Array.includes", "javascript.builtins.String.includes"];
const STARTS_ENDS: [&str; 2] = ["javascript.builtins.String.startsWith", "javascript.builtins.String.endsWith"];

/// Every rule that suggests a newer construct: the first Node release with
/// it, whether TypeScript compiles it down, what tsc needs for it, its BCD
/// keys, and the construct.
pub const RULES: [Rule; 43] = [
    rule("unicorn/prefer-at", (16, 6), false, Es::Lib(2022), &["javascript.builtins.Array.at", "javascript.builtins.String.at"], "Array/String .at(), ES2022"),
    rule("unicorn/prefer-structured-clone", (17, 0), false, Es::Any, &["api.structuredClone"], "structuredClone()"),
    rule("unicorn/prefer-node-protocol", (16, 0), false, Es::Any, &[], "`node:` specifiers"),
    rule("unicorn/prefer-string-replace-all", (15, 0), false, Es::Lib(2021), &["javascript.builtins.String.replaceAll"], "String#replaceAll(), ES2021"),
    rule("unicorn/prefer-array-find", (4, 0), false, Es::Lib(2015), &["javascript.builtins.Array.find"], "Array#find(), ES2015"),
    rule("unicorn/prefer-array-flat-map", (11, 0), false, Es::Lib(2019), &["javascript.builtins.Array.flatMap"], "Array#flatMap(), ES2019"),
    rule("unicorn/prefer-array-some", (0, 10), false, Es::Any, &["javascript.builtins.Array.some"], "Array#some()"),
    rule("unicorn/prefer-includes", (6, 0), false, Es::Lib(2016), &INCLUDES, "includes(), ES2016"),
    rule(
        "unicorn/prefer-number-properties",
        (4, 0),
        false,
        Es::Lib(2015),
        &[
            "javascript.builtins.Number.isNaN",
            "javascript.builtins.Number.isFinite",
            "javascript.builtins.Number.parseInt",
            "javascript.builtins.Number.parseFloat",
        ],
        "Number.isNaN() and friends, ES2015",
    ),
    rule(GLOBAL_THIS, (12, 0), false, Es::Any, &["javascript.builtins.globalThis"], "globalThis, ES2020"),
    rule("unicorn/prefer-module", (14, 0), false, Es::Any, &["javascript.statements.import", "javascript.statements.export"], "ES modules"),
    rule("unicorn/prefer-top-level-await", (14, 8), false, Es::Any, &["javascript.operators.await.top_level"], "top-level await, ES2022"),
    rule("unicorn/prefer-abort-signal-timeout", (17, 3), false, Es::Any, &["api.AbortSignal.timeout_static"], "AbortSignal.timeout()"),
    rule("unicorn/prefer-url-can-parse", (19, 9), false, Es::Any, &["api.URL.canParse_static"], "URL.canParse()"),
    rule("unicorn/prefer-set-methods", (22, 0), false, Es::Lib(2025), &SET_METHODS, "Set methods, ES2025"),
    rule("unicorn/prefer-iterator-helpers", (22, 0), false, Es::Lib(2025), &ITERATOR_HELPERS, "iterator helpers, ES2025"),
    rule(
        "unicorn/prefer-promise-with-resolvers",
        (22, 0),
        false,
        Es::Lib(2024),
        &["javascript.builtins.Promise.withResolvers"],
        "Promise.withResolvers(), ES2024",
    ),
    rule("unicorn/prefer-import-meta-properties", (20, 11), false, Es::Any, &[], "import.meta.dirname/filename"),
    rule("unicorn/prefer-string-starts-ends-with", (4, 0), false, Es::Lib(2015), &STARTS_ENDS, "startsWith()/endsWith(), ES2015"),
    rule("unicorn/prefer-spread", (5, 0), true, Es::Target(2015), &["javascript.operators.spread.spread_in_arrays"], "spread syntax, ES2015"),
    rule(
        "unicorn/prefer-modern-dom-apis",
        (0, 10),
        false,
        Es::Any,
        &["api.Element.after", "api.Element.before", "api.Element.append", "api.Element.prepend", "api.Element.replaceWith"],
        "modern DOM APIs",
    ),
    rule(
        "unicorn/prefer-modern-math-apis",
        (4, 0),
        false,
        Es::Lib(2015),
        &[
            "javascript.builtins.Math.hypot",
            "javascript.builtins.Math.log10",
            "javascript.builtins.Math.log2",
            "javascript.builtins.Math.trunc",
            "javascript.builtins.Math.sign",
        ],
        "Math.hypot()/log10() and friends, ES2015",
    ),
    rule("unicorn/prefer-object-from-entries", (12, 0), false, Es::Lib(2019), &["javascript.builtins.Object.fromEntries"], "Object.fromEntries(), ES2019"),
    rule(
        "unicorn/prefer-optional-catch-binding",
        (10, 0),
        true,
        Es::Any,
        &["javascript.statements.try_catch.optional_catch_binding"],
        "optional catch binding, ES2019",
    ),
    rule("unicorn/no-for-each", (0, 10), false, Es::Target(2015), &FOR_OF, "for-of instead of forEach"),
    rule(
        "unicorn/prefer-group-by",
        (21, 0),
        false,
        Es::Lib(2024),
        &["javascript.builtins.Object.groupBy", "javascript.builtins.Map.groupBy"],
        "Object.groupBy()/Map.groupBy(), ES2024",
    ),
    rule("unicorn/prefer-array-from-async", (22, 0), false, Es::Lib(2026), &["javascript.builtins.Array.fromAsync"], "Array.fromAsync(), ES2026"),
    rule("unicorn/prefer-regexp-escape", (24, 0), false, Es::Lib(2025), &["javascript.builtins.RegExp.escape"], "RegExp.escape(), ES2025"),
    rule("unicorn/no-for-loop", (0, 12), false, Es::Target(2015), &FOR_OF, "for-of instead of an index loop, ES2015"),
    rule("unicorn/no-useless-spread", (0, 10), false, Es::Any, &[], "no spread where the value is already a copy"),
    rule("unicorn/prefer-negative-index", (0, 10), false, Es::Any, &[], "negative index instead of length minus index"),
    rule("unicorn/prefer-string-slice", (0, 10), false, Es::Any, &[], "String#slice() instead of substr()/substring()"),
    rule("unicorn/no-array-sort", (20, 0), false, Es::Lib(2023), &["javascript.builtins.Array.toSorted"], "Array#toSorted(), ES2023"),
    rule("unicorn/no-array-reverse", (20, 0), false, Es::Lib(2023), &["javascript.builtins.Array.toReversed"], "Array#toReversed(), ES2023"),
    rule("@typescript-eslint/prefer-optional-chain", (14, 0), true, Es::Any, &["javascript.operators.optional_chaining"], "optional chaining, ES2020"),
    rule(NULLISH, (14, 0), true, Es::Any, &["javascript.operators.nullish_coalescing"], "nullish coalescing, ES2020"),
    rule("@typescript-eslint/prefer-includes", (6, 0), false, Es::Lib(2016), &INCLUDES, "includes(), ES2016"),
    rule("@typescript-eslint/prefer-string-starts-ends-with", (4, 0), false, Es::Lib(2015), &STARTS_ENDS, "startsWith()/endsWith(), ES2015"),
    rule("@typescript-eslint/prefer-for-of", (0, 12), true, Es::Target(2015), &FOR_OF, "for-of, ES2015"),
    rule("prefer-object-has-own", (16, 9), false, Es::Lib(2022), &["javascript.builtins.Object.hasOwn"], "Object.hasOwn(), ES2022"),
    rule("no-var", (6, 0), true, Es::Any, &["javascript.statements.let", "javascript.statements.const"], "let/const, ES2015"),
    rule("prefer-template", (4, 0), true, Es::Any, &["javascript.grammar.template_literals"], "template literals, ES2015"),
    rule(
        "object-shorthand",
        (4, 0),
        true,
        Es::Any,
        &["javascript.operators.object_initializer.shorthand_property_names", "javascript.operators.object_initializer.shorthand_method_names"],
        "shorthand properties, ES2015",
    ),
];

/// TypeScript 6.0's newest named edition; a newer one is only in `ESNext`.
const TS_NEWEST_EDITION: u32 = 2025;
const TOP_LEVEL_AWAIT: &str = "unicorn/prefer-top-level-await";
const IMPORT_META: &str = "unicorn/prefer-import-meta-properties";

/// Always `low`: `no-for-loop`'s for-of fix changes behaviour on strings
/// (UTF-16 units against code points) and unicorn cannot tell strings from arrays.
const NO_FOR_LOOP: &str = "unicorn/no-for-loop";
/// ES2023 copy methods: no autofix (the mutation may be intended), so always `low`.
const ES2023_COPY_RULES: [&str; 2] = ["unicorn/no-array-sort", "unicorn/no-array-reverse"];

/// Rules whose autofix is known to change behaviour on the values they are
/// meant for, which the rule cannot tell apart: always `low`.
/// - `prefer-includes` (unicorn's and typescript-eslint's): `indexOf(x) !== -1`
///   never finds `NaN`, `includes(x)` does (unicorn skips only a `NaN` it can
///   see, typescript-eslint none), and `includes` finds `undefined` in an
///   array hole where `indexOf` skips it.
/// - `prefer-array-find`: `filter(f)[0]` skips array holes, `find(f)` calls
///   `f` on them (`[, 5].filter((x) => x !== 1)[0]` is 5, `find` gives `undefined`).
/// - `prefer-spread`: `s.slice()` becomes `[...s]`, an array where `s` is a
///   string; on an array, `slice()` keeps holes and the subclass, spread does not.
/// - `prefer-group-by`: a `{}` accumulator becomes `Object.groupBy()`, whose
///   result has no prototype (`hasOwnProperty`, `toString` are gone) and
///   keeps a `__proto__` key as its own.
/// - `prefer-array-some`: `findIndex(f) !== -1` calls `f` on array holes,
///   `some(f)` skips them (`[, 1].findIndex((x) => x === undefined) !== -1` is true).
/// - `no-for-each`: unicorn fixes a receiver it knows is an array, `Array(n)`
///   and `[1, , 3]` included, where `forEach` skips the holes and `for…of`
///   visits them as `undefined`.
const BEHAVIOUR_CHANGING_FIX: [&str; 7] = [
    "unicorn/prefer-includes",
    "@typescript-eslint/prefer-includes",
    "unicorn/prefer-array-find",
    "unicorn/prefer-spread",
    "unicorn/prefer-group-by",
    "unicorn/prefer-array-some",
    "unicorn/no-for-each",
];

/// `window` and `self` are the global object only in a real browser window or
/// worker: a test that runs the script on Node with a `window` of its own (a
/// `vm` context, `global.window = dom.window`) gives it another object than
/// `globalThis`. Those findings are `low`; Node's `global` is `globalThis`.
const GLOBAL_THIS: &str = "unicorn/prefer-global-this";

/// `??` keeps `''`, `0`, `0n`, `false` and `NaN` where `||` replaces them: `high`
/// only where the driver marks the finding `nullishSafe` (`NULLISH` in `js/modern-tara.eslint.mjs`).
const NULLISH: &str = "@typescript-eslint/prefer-nullish-coalescing";

/// `high` only when the finding carries `ESLint`'s own autofix (the driver's
/// `fixable`; a suggestion alone does not count): `ESLint`, typescript-eslint
/// and unicorn attach an autofix where they take it to keep the behaviour and
/// leave the rest to a suggestion. No rule is `high` without one: those that
/// only suggest (`prefer-for-of`, `prefer-module`, `prefer-top-level-await`,
/// the typescript-eslint rules where they suggest) leave a choice the types
/// or the program around them decide. A rule whose autofix is known to
/// change behaviour anyway is listed `low`: `no-for-loop`,
/// [`BEHAVIOUR_CHANGING_FIX`], the ES2023 copy rules, [`GLOBAL_THIS`] over
/// `window` or `self`, and a `substring()`
/// finding of `prefer-string-slice` (its fix `s.slice(Math.max(0, start))` is
/// longer and `substring` is not deprecated). `NULLISH` has only a
/// suggestion: `high` exactly where the driver marks it `nullishSafe` (`??`
/// keeps the result). `result` is the driver's record of the finding.
fn confidence_for(rule: &str, result: &Value) -> Confidence {
    let flag = |k: &str| result.get(k).and_then(Value::as_bool).unwrap_or(false);
    let message = result.get("message").and_then(Value::as_str).unwrap_or("");
    let substring = rule == "unicorn/prefer-string-slice" && message.contains("`String#substring()`");
    let page_global = rule == GLOBAL_THIS && !message.contains("over `global`");
    let always_low = rule == NO_FOR_LOOP || ES2023_COPY_RULES.contains(&rule) || BEHAVIOUR_CHANGING_FIX.contains(&rule) || substring || page_global;
    let high = if rule == NULLISH { flag("nullishSafe") } else { !always_low && flag("fixable") };
    if high { Confidence::High } else { Confidence::Low }
}

const JS_EXT: [&str; 4] = ["js", "mjs", "cjs", "jsx"];
const TS_EXT: [&str; 4] = ["ts", "mts", "cts", "tsx"];
/// Component files: `<script>` blocks linted like JS/TS, `<style>` blocks by the css stack.
const COMPONENT_EXT: [&str; 3] = ["vue", "svelte", "astro"];

/// The npm packages each driver mode loads; the first missing one skips the stack.
const JS_PACKAGES: [&str; 12] = [
    "eslint",
    "eslint-plugin-unicorn",
    "eslint-plugin-es-x",
    "typescript",
    "typescript-eslint",
    "vue-eslint-parser",
    "svelte-eslint-parser",
    "svelte",
    "astro-eslint-parser",
    "browserslist",
    "web-features",
    "baseline-browser-mapping",
];
const CSS_PACKAGES: [&str; 11] = [
    "stylelint",
    "stylelint-plugin-use-baseline",
    "eslint",
    "@eslint/css",
    "postcss",
    "postcss-scss",
    "postcss-less",
    "postcss-html",
    "browserslist",
    "web-features",
    "baseline-browser-mapping",
];

/// es-x rules enabled (ES2022+ features only) and the first Node release
/// that ships each feature unflagged. A JS file gets the rule only when its
/// `engines.node` minimum is below that release; findings are `baseline`.
/// Features unicorn also suggests must agree with `RULES` (tested).
pub const ES_X: [(&str, (u32, u32)); 54] = [
    // ES2022
    ("es-x/no-array-prototype-at", (16, 6)),
    ("es-x/no-string-prototype-at", (16, 6)),
    ("es-x/no-class-instance-fields", (12, 0)),
    ("es-x/no-class-private-fields", (12, 0)),
    ("es-x/no-class-static-fields", (12, 0)),
    ("es-x/no-class-private-methods", (14, 6)),
    ("es-x/no-class-static-block", (16, 11)),
    ("es-x/no-error-cause", (16, 9)),
    ("es-x/no-object-hasown", (16, 9)),
    ("es-x/no-private-in", (16, 4)),
    ("es-x/no-regexp-d-flag", (16, 0)),
    ("es-x/no-arbitrary-module-namespace-names", (16, 0)),
    ("es-x/no-top-level-await", (14, 8)),
    // ES2023
    ("es-x/no-array-prototype-findlast-findlastindex", (18, 0)),
    ("es-x/no-array-prototype-toreversed", (20, 0)),
    ("es-x/no-array-prototype-tosorted", (20, 0)),
    ("es-x/no-array-prototype-tospliced", (20, 0)),
    ("es-x/no-array-prototype-with", (20, 0)),
    ("es-x/no-hashbang", (12, 0)),
    // ES2024
    ("es-x/no-object-groupby", (21, 0)),
    ("es-x/no-map-groupby", (21, 0)),
    ("es-x/no-promise-withresolvers", (22, 0)),
    ("es-x/no-regexp-v-flag", (20, 0)),
    ("es-x/no-arraybuffer-prototype-transfer", (21, 0)),
    ("es-x/no-resizable-and-growable-arraybuffers", (20, 0)),
    ("es-x/no-string-prototype-iswellformed", (20, 0)),
    ("es-x/no-string-prototype-towellformed", (20, 0)),
    ("es-x/no-atomics-waitasync", (16, 0)),
    // ES2025
    ("es-x/no-set-prototype-union", (22, 0)),
    ("es-x/no-set-prototype-intersection", (22, 0)),
    ("es-x/no-set-prototype-difference", (22, 0)),
    ("es-x/no-set-prototype-symmetricdifference", (22, 0)),
    ("es-x/no-set-prototype-issubsetof", (22, 0)),
    ("es-x/no-set-prototype-issupersetof", (22, 0)),
    ("es-x/no-set-prototype-isdisjointfrom", (22, 0)),
    ("es-x/no-iterator", (22, 0)),
    ("es-x/no-iterator-prototype-map", (22, 0)),
    ("es-x/no-iterator-prototype-filter", (22, 0)),
    ("es-x/no-iterator-prototype-take", (22, 0)),
    ("es-x/no-iterator-prototype-drop", (22, 0)),
    ("es-x/no-iterator-prototype-flatmap", (22, 0)),
    ("es-x/no-iterator-prototype-reduce", (22, 0)),
    ("es-x/no-iterator-prototype-toarray", (22, 0)),
    ("es-x/no-iterator-prototype-foreach", (22, 0)),
    ("es-x/no-iterator-prototype-some", (22, 0)),
    ("es-x/no-iterator-prototype-every", (22, 0)),
    ("es-x/no-iterator-prototype-find", (22, 0)),
    ("es-x/no-import-attributes", (18, 20)),
    ("es-x/no-promise-try", (23, 0)),
    ("es-x/no-regexp-modifiers", (23, 0)),
    ("es-x/no-regexp-duplicate-named-capturing-groups", (23, 0)),
    ("es-x/no-regexp-escape", (24, 0)),
    ("es-x/no-float16array", (24, 0)),
    // ES2026
    ("es-x/no-array-fromasync", (22, 0)),
];

/// The same feature in both tables: (es-x rule, `RULES` rule).
#[cfg(test)]
pub const SAME_FEATURE: [(&str, &str); 14] = [
    ("es-x/no-array-prototype-tosorted", "unicorn/no-array-sort"),
    ("es-x/no-array-prototype-toreversed", "unicorn/no-array-reverse"),
    ("es-x/no-array-prototype-at", "unicorn/prefer-at"),
    ("es-x/no-object-hasown", "prefer-object-has-own"),
    ("es-x/no-top-level-await", "unicorn/prefer-top-level-await"),
    ("es-x/no-set-prototype-union", "unicorn/prefer-set-methods"),
    ("es-x/no-iterator-prototype-map", "unicorn/prefer-iterator-helpers"),
    ("es-x/no-promise-withresolvers", "unicorn/prefer-promise-with-resolvers"),
    ("es-x/no-string-prototype-at", "unicorn/prefer-at"),
    ("es-x/no-set-prototype-intersection", "unicorn/prefer-set-methods"),
    ("es-x/no-object-groupby", "unicorn/prefer-group-by"),
    ("es-x/no-map-groupby", "unicorn/prefer-group-by"),
    ("es-x/no-array-fromasync", "unicorn/prefer-array-from-async"),
    ("es-x/no-regexp-escape", "unicorn/prefer-regexp-escape"),
];

/// es-x rules a file with this `engines.node` minimum needs.
pub fn esx_rules_for(floor: (u32, u32, u32)) -> Vec<&'static str> {
    ES_X.iter().filter(|(_, min)| (floor.0, floor.1) < *min).map(|(id, _)| *id).collect()
}

/// Only `.js` and `.jsx` can be classic scripts; `.mjs`, `.cjs` and
/// TypeScript keep their own module kind.
fn is_classic_ext(ext: &str) -> bool {
    matches!(ext, "js" | "jsx")
}

/// Files the driver needs next to the scanned ones: the pins (package.json,
/// tsconfig, jsconfig) and every browserslist config the driver may read.
fn is_config(path: &str) -> bool {
    let n = change::file_name(path).to_ascii_lowercase();
    matches!(n.as_str(), "package.json" | "jsconfig.json" | ".browserslistrc" | "browserslist")
        || (n.starts_with("tsconfig") && change::extension(&n) == "json")
}

/// Whether TypeScript may read sources from outside the folders `dirs`: a
/// file of theirs names one by its path, or some tsconfig names folders.
fn reaches_out(change: &Change, dirs: &BTreeSet<String>, listing: &[String]) -> bool {
    let inside = |p: &str| dirs.iter().any(|d| d.is_empty() || p.strip_prefix(d.as_str()).is_some_and(|rest| rest.starts_with('/')));
    let is = |p: &str, kinds: &[&str]| kinds.contains(&change::extension(p).as_str());
    if listing.iter().filter(|p| is(p, &TS_EXT)).all(|p| inside(p)) {
        return false;
    }
    let configs: Vec<String> = listing.iter().filter(|p| is_config(p) && change::file_name(p).to_ascii_lowercase().contains("sconfig")).cloned().collect();
    let sources: Vec<String> = listing.iter().filter(|p| inside(p) && (is(p, &TS_EXT) || is(p, &JS_EXT))).cloned().collect();
    // What cannot be read may name anything.
    let read = |files: &[String]| {
        let texts = change.read(files).ok()?;
        (texts.len() == files.len())
            .then(|| texts.into_iter().map(|(path, text)| (path, String::from_utf8_lossy(&text).into_owned())).collect::<BTreeMap<_, _>>())
    };
    read(&configs).is_none_or(|texts| configs_name_folders(&texts, &inside))
        || sources.chunks(1000).any(|some| read(some).is_none_or(|texts| texts.iter().any(|(path, text)| names_outside(path, text, &inside))))
}

/// Whether the tsconfig files `texts` name folders other than through
/// `extends`, or one that is not `inside` and that those inside extend says
/// what they compile: its paths start from its own folder.
fn configs_name_folders(texts: &BTreeMap<String, String>, inside: &dyn Fn(&str) -> bool) -> bool {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = texts.keys().filter(|p| inside(p)).cloned().collect();
    while let Some(path) = queue.pop() {
        let Some(text) = texts.get(&path) else { continue };
        if !seen.insert(path.clone()) {
            continue;
        }
        if !inside(&path) && ["\"include\"", "\"files\"", "\"baseUrl\""].iter().any(|key| text.contains(key)) {
            return true;
        }
        let bases = extended(text).into_iter().filter(|name| name.starts_with('.'));
        queue.extend(bases.filter_map(|name| change::normalize(&change::join(change::parent(&path), name))).flat_map(|p| [format!("{p}.json"), p]));
    }
    texts.values().any(|text| config_names_folders(text))
}

/// Whether a tsconfig names folders other than through `extends`.
fn config_names_folders(text: &str) -> bool {
    let bases = extended(text);
    ["\"paths\"", "\"references\"", "\"rootDirs\"", "\"typeRoots\""].iter().any(|key| text.contains(key))
        || strings(text).any(|s| s.split(['/', '\\']).any(|part| part == "..") && !bases.contains(&s))
}

/// What a tsconfig `extends`: one name or a list.
fn extended(text: &str) -> Vec<&str> {
    let Some((_, rest)) = text.split_once("\"extends\"") else { return Vec::new() };
    let value = rest.trim_start().strip_prefix(':').unwrap_or(rest).trim_start();
    match value.strip_prefix('[') {
        Some(list) => strings(list.split_once(']').map_or(list, |(items, _)| items)).collect(),
        None => strings(value).take(1).collect(),
    }
}

/// The strings of a JSON text, as written.
fn strings(text: &str) -> impl Iterator<Item = &str> {
    text.split('"').skip(1).step_by(2)
}

/// Whether the source `text` of `path` has a string that is a relative path
/// to a place of the repository that is not `inside`.
fn names_outside(path: &str, text: &str, inside: &dyn Fn(&str) -> bool) -> bool {
    ['"', '\'', '`'].iter().any(|quote| {
        let starts = ["..", "./."].map(|start| format!("{quote}{start}"));
        starts.iter().flat_map(|start| text.match_indices(start.as_str())).any(|(at, _)| {
            let rest = &text[at + 1..];
            let name = &rest[..rest.find([*quote, '\n']).unwrap_or(rest.len())];
            change::normalize(&change::join(change::parent(path), name)).is_some_and(|p| !inside(&p))
        })
    })
}

/// Frameworks that render `.vue`/`.svelte` components on the server (Node)
/// by default or at build time: Nuxt and `SvelteKit` (server rendering is
/// their default), Astro (framework components render on the server), Vike
/// (and its old name vite-plugin-ssr), and the static site generators that
/// pre-render every page in Node: `VitePress`, `VuePress` (its `vuepress`
/// package, or `@vuepress/core` used on its own) and vite-ssg. Each name is
/// the npm package a project lists.
const SSR_FRAMEWORKS: [&str; 9] = ["nuxt", "@sveltejs/kit", "astro", "vike", "vite-plugin-ssr", "vitepress", "vuepress", "@vuepress/core", "vite-ssg"];

/// The dependency lists a framework can sit in.
const DEPENDENCY_LISTS: [&str; 4] = ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];

struct PackageInfo {
    path: Option<String>,
    engines: Option<String>,
    module: bool,
    /// An [`SSR_FRAMEWORKS`] entry the package depends on: its components also run on Node.
    ssr: Option<&'static str>,
}

/// The first [`SSR_FRAMEWORKS`] entry a package.json lists as a dependency.
fn ssr_framework(package: &Value) -> Option<&'static str> {
    SSR_FRAMEWORKS.into_iter().find(|name| DEPENDENCY_LISTS.iter().any(|list| package.get(*list).and_then(|d| d.get(*name)).is_some()))
}

fn package_for(change: &Change, file: &str) -> PackageInfo {
    for dir in change::ancestors(change::parent(file)) {
        let pj = change::join(&dir, "package.json");
        if change.exists(&pj)
            && let Some(text) = change.read_text(&pj)
            && let Ok(v) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        {
            return PackageInfo {
                path: Some(pj),
                engines: v.pointer("/engines/node").and_then(Value::as_str).map(String::from),
                module: v.get("type").and_then(Value::as_str) == Some("module"),
                ssr: ssr_framework(&v),
            };
        }
    }
    PackageInfo { path: None, engines: None, module: false, ssr: None }
}

fn driver_ready(ctx: &Ctx, report: &mut StackReport, packages: &[&str]) -> Option<PathBuf> {
    let Some(node) = ctx.tools.node.clone() else {
        report.skip("node not found: install Node.js.");
        return None;
    };
    let js = ctx.home.join("js");
    if let Some(missing) = packages.iter().find(|p| !js.join("node_modules").join(p).join("package.json").is_file()) {
        report.skip(format!("{missing} is not installed: run `npm ci` in {}.", js.display()));
        return None;
    }
    if !js.join("modern-tara.mjs").is_file() {
        report.fail(format!("{} is missing", js.join("modern-tara.mjs").display()));
        return None;
    }
    Some(node)
}

/// The JS catalogue (`rules/js.yml`) must be there with its `engines.node`
/// rules: without it ast-grep would run and find nothing, silently.
fn catalogue_ready(home: &Path) -> Result<(), String> {
    let file = home.join("rules").join("js.yml");
    if !file.is_file() {
        return Err(format!("{} is missing: the JS catalogue rules cannot run", file.display()));
    }
    if astgrep::rule_ids(home, "engines.node").is_empty() {
        return Err(format!("{} has no rule with `gate: engines.node`", file.display()));
    }
    Ok(())
}

/// The `files` the temp copy at `dir` lacks (not readable, or not written).
fn missing_in_copy(dir: &Path, files: &[String]) -> Vec<String> {
    files.iter().filter(|f| change::safe_join(dir, f).is_none_or(|p| !p.is_file())).cloned().collect()
}

/// Copies `copy` into `dir`: a scanned file that did not arrive is
/// unscanned, a config file that did not arrive fails the stack (its pins
/// would be wrong), and of any other the types are missing, which is noted.
/// `false` when the stack cannot go on.
fn materialize(change: &Change, dir: &Path, copy: &[String], scanned: &[String], report: &mut StackReport) -> bool {
    if let Err(e) = change.materialize(dir, copy) {
        report.fail(e);
        return false;
    }
    let missing = missing_in_copy(dir, copy);
    for f in missing.iter().filter(|f| scanned.contains(f)) {
        report.unscanned(f.clone(), "not copied to the temp folder (unreadable or too large)");
    }
    if let Some(config) = missing.iter().find(|f| !scanned.contains(f) && is_config(f)) {
        report.fail(format!("{config}: could not be copied to the temp folder, so the pins it holds are unknown"));
        return false;
    }
    let others: Vec<&str> = missing.iter().filter(|f| !scanned.contains(f)).map(String::as_str).collect();
    if let Some(first) = others.first() {
        report.note(format!(
            "{} file(s) could not be copied to the temp folder (unreadable or too large), so the type-aware rules know no types from there: {first}{}",
            others.len(),
            if others.len() > 1 { ", ..." } else { "" }
        ));
    }
    true
}

fn run_driver(ctx: &Ctx, node: &Path, job: &Value, name: &str, default_timeout: u64) -> Result<Value, String> {
    let job_file = ctx.temp.path().join(format!("{name}-job.json"));
    fs::write(&job_file, serde_json::to_vec(job).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let script = ctx.home.join("js").join("modern-tara.mjs");
    let out = Cmd::new(node)
        .arg("--no-warnings")
        .arg(&script)
        .arg(&job_file)
        .cwd(&ctx.home.join("js"))
        .env("NODE_OPTIONS", "")
        .env("NO_COLOR", "1")
        .env("BROWSERSLIST_IGNORE_OLD_DATA", "1")
        .timeout(ctx.timeout_or(default_timeout))
        .run()?;
    if out.timed_out {
        return Err(format!("{name} timed out after {}s (raise --timeout)", out.ms / 1000));
    }
    if !out.ok() {
        return Err(format!("{name} driver failed: {}", out.tail(4)));
    }
    driver_report(name, &out.stdout).map_err(|e| format!("{e}: {}", out.tail(2)))
}

/// The driver's report, which always has its `results` list: anything else is
/// no report, and must not pass for a clean one.
fn driver_report(name: &str, stdout: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(stdout).map_err(|e| format!("{name} driver output: {e}"))?;
    if v.get("results").is_some_and(Value::is_array) { Ok(v) } else { Err(format!("{name} driver output has no results list")) }
}

/// The driver's `unscanned` files, `rules`, `notes` and `warnings`, and its
/// per-file `pins` merged into `pins` (`browserslist`, `ts`, `available`).
fn driver_lists(report: &mut StackReport, out: &Value, pins: &mut serde_json::Map<String, Value>) {
    for r in out.get("results").and_then(Value::as_array).into_iter().flatten() {
        let Some(file) = r.get("file").and_then(Value::as_str).and_then(change::normalize) else { continue };
        let num = |k: &str| r.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        let finding = Finding {
            stack: report.stack,
            file,
            line: num("line"),
            column: num("column"),
            rule: r.get("rule").and_then(Value::as_str).unwrap_or("").into(),
            message: String::new(),
            kind: Kind::Modern,
            confidence: Confidence::High,
            source: "tool",
            upgrade: None,
        };
        if let Some(fix) = crate::patch::Fix::driver(&finding, r) {
            report.fixes.push(fix);
        }
    }
    for u in out.get("unscanned").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(file), Some(why)) = (u.get("file").and_then(Value::as_str).and_then(change::normalize), u.get("reason").and_then(Value::as_str)) {
            report.unscanned(file, why);
        }
    }
    report.ran(out.get("rules").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str));
    for n in out.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        report.note(n);
    }
    for w in out.get("warnings").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        report.warn(w);
    }
    for (file, extra) in out.get("pins").and_then(Value::as_object).into_iter().flatten() {
        let pin = pins.entry(file.clone()).or_insert_with(|| json!({}));
        if let (Some(pin), Some(extra)) = (pin.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                pin.insert(k.clone(), v.clone());
            }
        }
    }
}

/// What the scan knows about one JS/TS/component file when it judges a finding.
struct FileFacts<'a> {
    ext: &'a str,
    engines: Option<&'a str>,
    is_ts: bool,
    component: bool,
    /// Browser-only code: an `.astro` client script, or a `.vue`/`.svelte`
    /// script whose package lists no [`SSR_FRAMEWORKS`] entry. `engines.node`
    /// does not limit it (an `.astro` frontmatter and a component a server
    /// framework renders run on Node and stay limited).
    browser: bool,
    /// The kind the file finally parsed as (`module`, `commonjs`, `script`).
    source_type: &'a str,
    /// The driver's tsconfig view, when tsc checks the file.
    ts: Option<&'a Value>,
    /// The driver's browserslist resolution for the file.
    browserslist: Option<&'a Value>,
    /// The driver's verdict on this finding against those targets.
    browsers: Option<&'a Value>,
}

fn edition(year: u32) -> String {
    if year > TS_NEWEST_EDITION { "ESNext".into() } else { format!("ES{year}") }
}

fn texts(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

/// The first pin a finding needs raised (`engines.node`, the tsconfig, the
/// module kind, browserslist) for its suggestion to be safe, and why it
/// cannot be judged (a tsconfig or browserslist config that did not resolve:
/// the finding is then `low`).
fn upgrade_for(rule: &Rule, f: &FileFacts) -> (Option<Upgrade>, Option<String>) {
    let syntax_lowered = f.is_ts && rule.syntax;
    let floor = f.engines.and_then(pins::node_min).filter(|_| !f.browser);
    if floor.is_some_and(|(a, b, _)| (a, b) < rule.node) && !syntax_lowered {
        let note = format!("{} needs Node {}.{}+", rule.construct, rule.node.0, rule.node.1);
        return (Some(Upgrade { pin: "engines.node".into(), from: f.engines.unwrap_or_default().into(), to: NEWEST_NODE.into(), note }), None);
    }
    if let Some(ts) = f.ts {
        if let Some(error) = ts.get("error").and_then(Value::as_str) {
            let config = ts.get("config").and_then(Value::as_str).unwrap_or("tsconfig");
            return (None, Some(format!("{config} did not resolve ({error}): findings that depend on it are low")));
        }
        let num = |k: &str| ts.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        let text = |k: &str| ts.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let target = || Upgrade { pin: "tsconfig target".into(), from: text("target"), to: String::new(), note: String::new() };
        let up = match rule.es {
            Es::Lib(year) if num("libYear") < year => {
                let lib = texts(ts.get("lib"));
                let note = format!("{} needs the {} lib (tsc reports TS2550 below it)", rule.construct, edition(year));
                Some(if lib.is_empty() && ts.get("lib").is_none_or(Value::is_null) {
                    Upgrade { to: edition(year), note, ..target() }
                } else {
                    Upgrade { pin: "tsconfig lib".into(), from: lib.join(", "), to: edition(year), note }
                })
            }
            Es::Target(year) if num("targetYear") < year => {
                Some(Upgrade { to: edition(year), note: format!("{} needs target {} or newer", rule.construct, edition(year)), ..target() })
            }
            _ if rule.id == TOP_LEVEL_AWAIT && ts.get("topLevelAwait") == Some(&Value::Bool(false)) => Some(if num("targetYear") < 2017 {
                Upgrade { to: "ES2017".into(), note: "top-level await needs target ES2017 or newer (TS1378)".into(), ..target() }
            } else {
                Upgrade {
                    pin: "tsconfig module".into(),
                    from: text("module"),
                    to: "ESNext".into(),
                    note: "top-level await needs module es2022/esnext/node16+/preserve (TS1378)".into(),
                }
            }),
            _ if rule.id == IMPORT_META && ts.get("importMeta") == Some(&Value::Bool(false)) => Some(Upgrade {
                pin: "tsconfig module".into(),
                from: text("module"),
                to: "ESNext".into(),
                note: "import.meta needs module es2020 or newer (TS1343)".into(),
            }),
            _ => None,
        };
        if up.is_some() {
            return (up, None);
        }
    }
    // Plain CommonJS JS: top-level await and import.meta are syntax errors there until the file is an ES module.
    if !f.is_ts && !f.component && f.source_type == "commonjs" && (rule.id == TOP_LEVEL_AWAIT || rule.id == IMPORT_META) {
        let note = format!("{} needs an ES module", rule.construct);
        let up = if f.ext == "cjs" {
            Upgrade { pin: "file extension".into(), from: ".cjs".into(), to: ".mjs".into(), note }
        } else {
            Upgrade { pin: "package.json type".into(), from: "commonjs".into(), to: "module".into(), note }
        };
        return (Some(up), None);
    }
    if syntax_lowered {
        return (None, None);
    }
    if let Some(b) = f.browsers {
        if let Some(error) = b.get("error").and_then(Value::as_str) {
            return (None, Some(format!("browserslist did not resolve ({error}): findings that depend on it are low")));
        }
        let missing = texts(b.get("missing"));
        if !missing.is_empty() {
            let queries = texts(f.browserslist.and_then(|x| x.get("queries")));
            let note = format!("{} is missing in {}", rule.construct, missing.join(", "));
            return (Some(Upgrade { pin: "browserslist".into(), from: queries.join(", "), to: texts(b.get("need")).join(", "), note }), None);
        }
    }
    (None, None)
}

#[expect(clippy::too_many_lines, reason = "one linear pipeline: pins, copy, run, parse")]
pub fn run_js(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("js", files.to_vec());
    report.newest("node", NEWEST_NODE);
    report.newest("ecmascript", NEWEST_ECMASCRIPT);
    let Some(node) = driver_ready(ctx, &mut report, &JS_PACKAGES) else { return report };
    if let Err(e) = catalogue_ready(&ctx.home) {
        report.fail(e);
        return report;
    }
    let change = ctx.change;
    let listing = match change.listing() {
        Ok(l) => l,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    let mut copy: BTreeSet<String> = files.iter().cloned().collect();
    copy.extend(listing.iter().filter(|p| is_config(p)).cloned());

    let mut entries = Vec::new();
    let mut pins_json = serde_json::Map::new();
    let mut untyped = 0usize;
    let mut kept_kind = 0usize;
    let mut ts_dirs: BTreeSet<String> = BTreeSet::new();
    let mut infos = Vec::new();
    let mut classic_hits: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for f in files {
        let ext = change::extension(f);
        let info = package_for(change, f);
        let is_ts = TS_EXT.contains(&ext.as_str());
        let component = COMPONENT_EXT.contains(&ext.as_str());
        let tsconfig = change.nearest(change::parent(f), "tsconfig.json");
        if is_ts && tsconfig.is_none() {
            untyped += 1;
        }
        let type_aware = ctx.type_info && is_ts && tsconfig.is_some();
        if type_aware && let Some(t) = &tsconfig {
            ts_dirs.insert(change::parent(t).to_string());
        }
        let classic_at = ctx.classic_scripts.iter().position(|g| g.matches(f));
        if classic_at.is_some() && !is_classic_ext(&ext) {
            kept_kind += 1;
        }
        let classic = classic_at.is_some() && is_classic_ext(&ext);
        if let Some(i) = classic_at.filter(|_| classic) {
            classic_hits.entry(i).or_default().push(f.clone());
        }
        let source_type = match ext.as_str() {
            _ if classic => "script",
            "mjs" | "mts" => "module",
            "cjs" | "cts" => "commonjs",
            _ if is_ts || component || info.module => "module",
            _ => "commonjs",
        };
        let kind = if is_ts {
            "ts"
        } else if component {
            ext.as_str()
        } else {
            "js"
        };
        // es-x checks JS against the Node floor; components are browser code.
        let esx: Vec<&str> = if is_ts || component { Vec::new() } else { info.engines.as_deref().and_then(pins::node_min).map_or_default(esx_rules_for) };
        entries.push(json!({"path": f, "kind": kind, "sourceType": source_type, "typeAware": type_aware, "ts": is_ts, "esx": esx, "tsconfig": tsconfig}));
        pins_json.insert(
            f.clone(),
            json!({
                "package.json": info.path,
                "engines.node": info.engines,
                "type": if info.module { "module" } else { "commonjs" },
                // The kind used for the parse (the requested one until the driver says otherwise).
                "sourceType": source_type,
                "tsconfig": tsconfig,
            }),
        );
        infos.push((f.clone(), ext, info, is_ts, component));
    }
    for d in &ts_dirs {
        copy.extend(change.under(d, |p| {
            let e = change::extension(p);
            JS_EXT.contains(&e.as_str()) || TS_EXT.contains(&e.as_str()) || e == "json"
        }));
    }
    // A type may come from any folder (a sibling package, a tsconfig `paths`
    // entry). Without its source the type-aware rules say nothing.
    // Only in a large repository is it first asked whether any can.
    let small = listing.len() <= change::WHOLE;
    if !ts_dirs.is_empty() && (small || reaches_out(change, &ts_dirs, listing)) {
        let kinds = |e: &str| TS_EXT.contains(&e) || small && (JS_EXT.contains(&e) || e == "json");
        copy.extend(listing.iter().filter(|p| kinds(&change::extension(p))).cloned());
    }
    if !classic_hits.is_empty() {
        // Like waivers, the entries that applied are in the report.
        let patterns = change.read_text(crate::waiver::FILE).map_or_default(|t| crate::waiver::classic_script_patterns(&t));
        let applied: Vec<Value> = classic_hits.iter().map(|(i, hit)| json!({"entry": i + 1, "pattern": patterns.get(*i), "files": hit})).collect();
        report.pin("classic-scripts", json!({"file": crate::waiver::FILE, "entries": applied}));
    }
    report.pin("files", Value::Object(pins_json.clone()));
    if kept_kind > 0 {
        report.note(format!("{kept_kind} file(s) in classic-scripts keep their own module kind (.mjs/.cjs/TS)"));
    }
    if untyped > 0 {
        report.note(format!("{untyped} TypeScript file(s) have no tsconfig.json: type-aware rules (prefer-optional-chain, prefer-nullish-coalescing, prefer-includes, prefer-string-starts-ends-with) skipped there."));
    }

    let dir = match ctx.temp.sub("js") {
        Ok(d) => d,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    let copy: Vec<String> = copy.into_iter().collect();
    if !materialize(change, &dir, &copy, files, &mut report) {
        return report;
    }
    let bcd: serde_json::Map<String, Value> = RULES.iter().filter(|r| !r.bcd.is_empty()).map(|r| (r.id.to_string(), json!(r.bcd))).collect();
    let node_min: serde_json::Map<String, Value> = RULES.iter().map(|r| (r.id.to_string(), json!(format!("{}.{}", r.node.0, r.node.1)))).collect();
    let job = json!({
        "mode": "eslint",
        "patch": ctx.patch,
        "root": dir.to_string_lossy(),
        "repo": change.root.to_string_lossy(),
        "files": entries,
        "bcd": bcd,
        "nodeMin": node_min,
    });
    let out = match run_driver(ctx, &node, &job, "eslint", 300) {
        Ok(v) => v,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    report.tool = out.get("tool").and_then(Value::as_str).unwrap_or("eslint").to_string();
    driver_lists(&mut report, &out, &mut pins_json);
    // The kind each file finally parsed as (a classic script that is really a module was re-linted as one).
    for (file, kind) in out.get("kinds").and_then(Value::as_object).into_iter().flatten() {
        if let Some(pin) = pins_json.get_mut(file).and_then(Value::as_object_mut) {
            pin.insert("sourceType".into(), kind.clone());
        }
    }
    let mut unsure_notes = BTreeSet::new();
    for r in out.get("results").and_then(Value::as_array).into_iter().flatten() {
        let Some(file) = r.get("file").and_then(Value::as_str).and_then(change::normalize) else { continue };
        let rule = r.get("rule").and_then(Value::as_str).unwrap_or("").to_string();
        let Some((_, ext, info, is_ts, component)) = infos.iter().find(|(f, ..)| *f == file) else { continue };
        let num = |k: &str| r.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        if rule.starts_with("es-x/") {
            let engines = info.engines.clone().unwrap_or_default();
            let Some((_, (major, minor))) = ES_X.iter().find(|(id, _)| *id == rule) else { continue };
            let text = r.get("message").and_then(Value::as_str).unwrap_or("");
            report.findings.push(Finding {
                stack: "js",
                file,
                line: num("line"),
                column: num("column"),
                rule,
                message: format!("{text} (engines.node {engines}; Node ships it from {major}.{minor})"),
                kind: Kind::Baseline,
                source: "tool",
                confidence: Confidence::High,
                upgrade: None,
            });
            continue;
        }
        let Some(def) = RULES.iter().find(|d| d.id == rule) else { continue };
        let pin = pins_json.get(&file);
        let facts = FileFacts {
            ext,
            engines: info.engines.as_deref(),
            is_ts: *is_ts,
            component: *component,
            // An `.astro` client script never runs on the server; a `.vue`/`.svelte`
            // script does when the package uses a server-rendering framework.
            browser: *component && if ext.as_str() == "astro" { r.get("client") == Some(&Value::Bool(true)) } else { info.ssr.is_none() },
            source_type: pin.and_then(|p| p.get("sourceType")).and_then(Value::as_str).unwrap_or("module"),
            // Only a file tsc checks (TS, a `lang="ts"` component, `checkJs`) is limited by its tsconfig.
            ts: pin.and_then(|p| p.get("ts")).filter(|t| t.get("checked") == Some(&Value::Bool(true))),
            browserslist: pin.and_then(|p| p.get("browserslist")).filter(|b| !b.is_null()),
            browsers: r.get("browsers"),
        };
        let (upgrade, unsure) = upgrade_for(def, &facts);
        let message = r.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        let confidence = if unsure.is_some() { Confidence::Low } else { confidence_for(&rule, r) };
        unsure_notes.extend(unsure);
        report.findings.push(Finding {
            stack: "js",
            file,
            line: num("line"),
            column: num("column"),
            confidence,
            rule,
            message,
            kind: if upgrade.is_some() { Kind::NeedsNewer } else { Kind::Modern },
            source: "tool",
            upgrade,
        });
    }
    for n in unsure_notes {
        report.note(n);
    }
    report.pin("files", Value::Object(pins_json));

    collapse_prefer_module(change, &mut report.findings);

    // ast-grep has no grammar for component files.
    let catalogue: Vec<String> = files.iter().filter(|f| !COMPONENT_EXT.contains(&change::extension(f).as_str())).cloned().collect();
    match astgrep::scan(ctx, &dir, &catalogue) {
        Ok(Some(matches)) => {
            report.ran(astgrep::rule_ids(&ctx.home, "engines.node"));
            for m in matches.into_iter().filter(|m| m.gate == "engines.node") {
                if ctx.patch {
                    astgrep::record_fix(&mut report, &m);
                }
                let info = infos.iter().find(|(f, ..)| *f == m.file).map(|(_, _, i, ..)| i);
                let engines = info.and_then(|i| i.engines.clone());
                let floor = engines.as_deref().and_then(pins::node_min);
                let need = pins::major_minor(&m.min);
                let below = matches!((floor, need), (Some((a, b, _)), Some(n)) if (a, b) < n);
                let why = format!("needs Node {}+", m.min);
                let mut f = astgrep::to_finding("js", m, engines.as_deref(), below, &why);
                if let Some(u) = &mut f.upgrade {
                    u.to = NEWEST_NODE.into();
                }
                report.findings.push(f);
            }
        }
        // The catalogue did not run: those files are not fully scanned.
        Ok(None) => {
            for f in &catalogue {
                report.unscanned(f.clone(), "ast-grep not found: the catalogue rules (rules/js.yml) did not run; install it (scripts/install-tools)");
            }
        }
        Err(e) => report.fail(e),
    }
    report
}

/// `unicorn/prefer-module` flags every `require`/`module`/`__dirname`; one
/// finding per file (its first use on a changed line) says the same thing.
fn collapse_prefer_module(change: &Change, findings: &mut Vec<Finding>) {
    const RULE: &str = "unicorn/prefer-module";
    let mut per_file: BTreeMap<String, (u32, u32, usize)> = BTreeMap::new();
    for f in findings.iter().filter(|f| f.rule == RULE) {
        let on_change = change.files.get(&f.file).is_some_and(|l| l.contains(f.line));
        let e = per_file.entry(f.file.clone()).or_insert((0, 0, 0));
        e.2 += 1;
        if on_change && (e.0 == 0 || (f.line, f.column) < (e.0, e.1)) {
            e.0 = f.line;
            e.1 = f.column;
        }
    }
    findings.retain(|f| f.rule != RULE || per_file.get(&f.file).is_some_and(|&(l, c, _)| (f.line, f.column) == (l, c)));
    for f in findings.iter_mut().filter(|f| f.rule == RULE) {
        let uses = per_file.get(&f.file).map_or(1, |e| e.2);
        f.message =
            format!("CommonJS module ({uses} use(s) of require/module/exports/__dirname in this file): migrate the file to ES modules (ESM: import/export).");
    }
}

/// stylelint's five vendor-prefix rules; `high` only when the driver found
/// the unprefixed form Baseline at the file's `available` level.
const VENDOR_RULES: [&str; 5] =
    ["property-no-vendor-prefix", "value-no-vendor-prefix", "selector-no-vendor-prefix", "at-rule-no-vendor-prefix", "media-feature-name-no-vendor-prefix"];

pub fn run_css(ctx: &Ctx, files: &[String]) -> StackReport {
    let mut report = StackReport::new("css", files.to_vec());
    report.newest("baseline", "newly");
    let Some(node) = driver_ready(ctx, &mut report, &CSS_PACKAGES) else { return report };
    let change = ctx.change;
    let listing = match change.listing() {
        Ok(l) => l,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    let mut copy: BTreeSet<String> = files.iter().cloned().collect();
    // browserslist configs (package.json, .browserslistrc, browserslist): the driver resolves them.
    copy.extend(listing.iter().filter(|p| is_config(p) && !change::file_name(p).to_ascii_lowercase().starts_with("tsconfig")).cloned());
    let entries: Vec<Value> = files.iter().map(|f| json!({"path": f})).collect();
    let mut pins_json: serde_json::Map<String, Value> = files.iter().map(|f| (f.clone(), json!({}))).collect();
    let dir = match ctx.temp.sub("css") {
        Ok(d) => d,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    let copy: Vec<String> = copy.into_iter().collect();
    if !materialize(change, &dir, &copy, files, &mut report) {
        report.pin("files", Value::Object(pins_json));
        return report;
    }
    let job = json!({"mode": "stylelint",
        "patch": ctx.patch, "root": dir.to_string_lossy(), "files": entries, "logicalProperties": LOGICAL_PROPERTIES});
    let out = match run_driver(ctx, &node, &job, "stylelint", 120) {
        Ok(v) => v,
        Err(e) => {
            report.fail(e);
            return report;
        }
    };
    report.tool = out.get("tool").and_then(Value::as_str).unwrap_or("stylelint").to_string();
    driver_lists(&mut report, &out, &mut pins_json);
    let mut unsure_notes = BTreeSet::new();
    for r in out.get("results").and_then(Value::as_array).into_iter().flatten() {
        let Some(file) = r.get("file").and_then(Value::as_str).and_then(change::normalize) else { continue };
        let rule = r.get("rule").and_then(Value::as_str).unwrap_or("").to_string();
        let num = |k: &str| r.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        let text = r.get("message").and_then(Value::as_str).unwrap_or("");
        let message = text.trim_suffix(format!(" ({rule})").as_str()).to_string();
        let vendor = VENDOR_RULES.contains(&rule.as_str());
        let Some((kind, mut confidence)) = css_verdict(&rule, &message, r) else { continue };
        let mut upgrade = None;
        if kind == Kind::Modern
            && let Some(b) = r.get("browsers")
        {
            let missing = texts(b.get("missing"));
            if let Some(error) = b.get("error").and_then(Value::as_str) {
                confidence = Confidence::Low;
                unsure_notes.insert(format!("browserslist did not resolve ({error}): findings that depend on it are low"));
            } else if !missing.is_empty() && vendor {
                // The prefixed form is still what those browsers need.
                confidence = Confidence::Low;
            } else if !missing.is_empty() {
                let queries = texts(pins_json.get(&file).and_then(|p| p.pointer("/browserslist/queries")));
                upgrade = Some(Upgrade {
                    pin: "browserslist".into(),
                    from: queries.join(", "),
                    to: texts(b.get("need")).join(", "),
                    note: format!("{rule}'s suggestion is missing in {}", missing.join(", ")),
                });
            }
        }
        report.findings.push(Finding {
            stack: "css",
            file,
            line: num("line"),
            column: num("column"),
            kind: if upgrade.is_some() { Kind::NeedsNewer } else { kind },
            rule,
            message,
            source: "tool",
            confidence,
            upgrade,
        });
    }
    for n in unsure_notes {
        report.note(n);
    }
    report.pin("files", Value::Object(pins_json));
    report
}

/// The kind and confidence of a stylelint or @eslint/css finding (`r`, the
/// driver's record), `None` to drop it. A `modern` finding is `high` only
/// with the tool's own fix (`fixable`: stylelint's edit info, `ESLint`'s
/// `fix`), and then only where its rule's own check allows it (a vendor
/// prefix whose unprefixed form is Baseline). A logical property is always
/// `low`, fix or not: the logical form is the physical one only in a
/// left-to-right, horizontal writing mode. A `baseline` finding names a
/// feature the targets may lack: there is no fix to rate, so it stays `high`.
fn css_verdict(rule: &str, message: &str, r: &Value) -> Option<(Kind, Confidence)> {
    let flag = |k: &str| r.get(k).and_then(Value::as_bool).unwrap_or(false);
    let fix = if flag("fixable") { Confidence::High } else { Confidence::Low };
    Some(match rule {
        "plugin/use-baseline" => (Kind::Baseline, Confidence::High),
        LONGHAND_RULE if !names_newer_shorthand(message) => return None,
        LOGICAL_RULE if !logical_kept(message) => return None,
        LONGHAND_RULE | LOGICAL_RULE => (Kind::Modern, Confidence::Low),
        _ if VENDOR_RULES.contains(&rule) => (Kind::Modern, if flag("vendorHigh") { fix } else { Confidence::Low }),
        _ => (Kind::Modern, fix),
    })
}

/// The logical-properties rule: @eslint/css's for plain `.css`, and the
/// stylelint rule of the same name and messages (`js/modern-tara.stylelint.mjs`)
/// for scss, less and `<style>` blocks. Its options (from the driver)
/// keep only `LOGICAL_PROPERTIES` and no units; see [`logical_kept`].
const LOGICAL_RULE: &str = "css/prefer-logical-properties";

/// The physical properties of the horizontal direction the CSS catalogue
/// names; every other property (`width`, `top`, ...) and every unit (`vh`)
/// is left out. Their findings are all `low` ([`css_verdict`]).
pub const LOGICAL_PROPERTIES: [&str; 14] = [
    "margin-left",
    "margin-right",
    "padding-left",
    "padding-right",
    "border-left",
    "border-left-color",
    "border-left-style",
    "border-left-width",
    "border-right",
    "border-right-color",
    "border-right-style",
    "border-right-width",
    "left",
    "right",
];

/// Whether a logical-properties message is kept: a `LOGICAL_PROPERTIES`
/// property and every value (`text-align`, `float`, `clear`, `resize`, ...);
/// any other property or a unit is dropped.
fn logical_kept(message: &str) -> bool {
    if message.starts_with("Expected logical property") {
        message.split('\'').nth(3).is_some_and(|p| LOGICAL_PROPERTIES.contains(&p))
    } else {
        message.starts_with("Expected logical value")
    }
}

/// stylelint's redundant-longhand rule. Its findings are kept only for
/// shorthands newer than their longhands, as `low`: the rest is style.
const LONGHAND_RULE: &str = "declaration-block-no-redundant-longhand-properties";
const NEWER_SHORTHANDS: [&str; 12] = [
    "inset",
    "inset-block",
    "inset-inline",
    "margin-block",
    "margin-inline",
    "padding-block",
    "padding-inline",
    "gap",
    "place-items",
    "place-content",
    "place-self",
    "overflow",
];

/// Whether a redundant-longhand message (`Expected shorthand property "inset"`)
/// names one of `NEWER_SHORTHANDS`.
fn names_newer_shorthand(message: &str) -> bool {
    message.split('"').nth(1).is_some_and(|name| NEWER_SHORTHANDS.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sources from outside a project's folder are copied only when it names some.
    #[test]
    fn a_typescript_project_that_stays_in_its_folder_takes_no_other() {
        let inside = |p: &str| p.starts_with("web/");
        for (text, out) in [
            ("import a from '../lib/a';", false),
            ("import a from '../../shared/a';", true),
            ("export * from \"../../../a\";", false),
            ("const t = await import(`../../shared/a`);", true),
            ("/// <reference path=\"../../types/a.d.ts\" />", true),
            ("const dots = '...';", false),
            ("import './../../shared/a';", true),
            ("import './../lib/a';", false),
        ] {
            assert_eq!(names_outside("web/src/a.ts", text, &inside), out, "{text}");
        }
        for (text, out) in [
            (r#"{"extends": "../tsconfig.base.json", "include": ["src"]}"#, false),
            (r#"{"extends": ["../a.json", "../b.json"]}"#, false),
            (r#"{"include": ["src", "../types"]}"#, true),
            (r#"{"include": ["./../types"]}"#, true),
            (r#"{"include": ["${configDir}/../types"]}"#, true),
            (r#"{"compilerOptions": {"paths": {"@a/*": ["libs/*"]}}}"#, true),
            (r#"{"references": [{"path": "./app"}]}"#, true),
        ] {
            assert_eq!(config_names_folders(text), out, "{text}");
        }
        // What a config says for those that extend it counts from its own folder.
        let base = |text: &str, web: &str| {
            let texts =
                [("web/tsconfig.json", web), ("a.json", r#"{"extends": "./cfg/b"}"#), ("cfg/b.json", text), ("tsconfig.json", r#"{"include": ["all"]}"#)];
            configs_name_folders(&texts.map(|(p, t)| (p.to_string(), t.to_string())).into(), &inside)
        };
        let web = r#"{"extends": ["../a.json"]}"#;
        assert!(
            base(r#"{"include": ["../types"]}"#, web) && base(r#"{"files": ["globals.d.ts"]}"#, web) && base(r#"{"compilerOptions": {"baseUrl": "."}}"#, web)
        );
        assert!(!base(r#"{"compilerOptions": {"strict": true}}"#, web) && !base(r#"{"files": ["globals.d.ts"]}"#, "{}"));
    }

    /// Shortening rules: no browser API of their own (no BCD keys). Like every
    /// unicorn rule, `high` only when the `ESLint` message carries a fix.
    const FIX_GATED: [&str; 3] = ["unicorn/no-useless-spread", "unicorn/prefer-negative-index", "unicorn/prefer-string-slice"];

    fn rule_def(id: &str) -> &'static Rule {
        RULES.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id}"))
    }

    fn facts<'a>(ts: Option<&'a Value>, browserslist: Option<&'a Value>, browsers: Option<&'a Value>) -> FileFacts<'a> {
        FileFacts { ext: "ts", engines: Some(">=26"), is_ts: true, component: false, browser: false, source_type: "module", ts, browserslist, browsers }
    }

    #[test]
    fn esx_table_follows_the_engines_minimum() {
        let n22 = esx_rules_for((22, 0, 0));
        assert!(!n22.contains(&"es-x/no-set-prototype-union") && !n22.contains(&"es-x/no-array-fromasync"));
        assert!(!n22.contains(&"es-x/no-iterator-prototype-map") && n22.contains(&"es-x/no-promise-try"));
        let n16_9 = esx_rules_for((16, 9, 0));
        assert!(!n16_9.contains(&"es-x/no-object-hasown") && n16_9.contains(&"es-x/no-class-static-block"));
        assert!(esx_rules_for((18, 0, 0)).contains(&"es-x/no-regexp-v-flag"));
        assert!(!esx_rules_for((18, 0, 0)).contains(&"es-x/no-array-prototype-findlast-findlastindex"));
        assert_eq!(esx_rules_for((26, 0, 0)), Vec::<&str>::new());
    }

    #[test]
    fn shortening_rules_are_high_only_with_an_autofix() {
        let c = |rule: &str, fixable: bool, message: &str| confidence_for(rule, &json!({"fixable": fixable, "message": message}));
        assert_eq!(c("unicorn/no-for-loop", true, ""), Confidence::Low);
        assert_eq!(c("unicorn/no-useless-spread", true, ""), Confidence::High);
        assert_eq!(c("unicorn/no-useless-spread", false, ""), Confidence::Low);
        assert_eq!(c("unicorn/no-array-sort", true, ""), Confidence::Low);
        assert_eq!(c("unicorn/no-array-reverse", false, ""), Confidence::Low);
        // Every unicorn rule: no autofix, nothing mechanical to apply, so `low`.
        assert_eq!(c("unicorn/prefer-at", true, ""), Confidence::High);
        assert_eq!(c("unicorn/prefer-at", false, ""), Confidence::Low);
        for r in RULES.iter().filter(|r| r.id.starts_with("unicorn/")) {
            assert_eq!(c(r.id, false, ""), Confidence::Low, "{}", r.id);
        }
        let (substr, substring) = ("Prefer `String#slice()` over `String#substr()`.", "Prefer `String#slice()` over `String#substring()`.");
        assert_eq!(c("unicorn/prefer-string-slice", true, substr), Confidence::High);
        assert_eq!(c("unicorn/prefer-string-slice", false, substr), Confidence::Low);
        assert_eq!(c("unicorn/prefer-string-slice", true, substring), Confidence::Low);
        assert_eq!(c(GLOBAL_THIS, true, "Prefer `globalThis` over `global`."), Confidence::High);
        assert_eq!(c(GLOBAL_THIS, true, "Prefer `globalThis` over `window`."), Confidence::Low);
        assert_eq!(c(GLOBAL_THIS, true, "Prefer `globalThis` over `self`."), Confidence::Low);
        assert_eq!(c(NULLISH, true, ""), Confidence::Low);
        assert_eq!(confidence_for(NULLISH, &json!({"nullishSafe": true})), Confidence::High);
        // Every other ESLint rule too: ESLint's own rules offer an autofix
        // only where it is safe (`no-var` keeps `var` where a binding would
        // change), typescript-eslint gives a suggestion where it is not.
        for r in RULES.iter().filter(|r| r.id != NULLISH) {
            assert_eq!(c(r.id, false, ""), Confidence::Low, "{} without an autofix", r.id);
        }
        for rule in ["no-var", "prefer-template", "object-shorthand", "prefer-object-has-own", "@typescript-eslint/prefer-optional-chain"] {
            assert_eq!(c(rule, true, ""), Confidence::High, "{rule}");
        }
        let eslint = include_str!("../../js/modern-tara.eslint.mjs");
        for rule in FIX_GATED.iter().chain(&ES2023_COPY_RULES).chain(&[NO_FOR_LOOP]) {
            let name = rule.trim_start_matches("unicorn/");
            assert!(eslint.contains(&format!("'{name}'")), "{name}");
            assert!(RULES.iter().any(|r| r.id == *rule), "{rule}");
        }
    }

    /// An autofix known to change behaviour is no `high` finding: each rule
    /// is `low` with its fix, and is a rule the driver runs.
    #[test]
    fn autofixes_that_change_behaviour_are_low() {
        let fixed = |rule: &str| confidence_for(rule, &json!({"fixable": true, "message": "m"}));
        // `[NaN].indexOf(NaN) !== -1` is false, `[NaN].includes(NaN)` true.
        assert_eq!(fixed("unicorn/prefer-includes"), Confidence::Low);
        // The same rewrite with types: a `number[]` may hold `NaN`.
        assert_eq!(fixed("@typescript-eslint/prefer-includes"), Confidence::Low);
        // `[, 5].filter((x) => x !== 1)[0]` is 5, `[, 5].find((x) => x !== 1)` undefined.
        assert_eq!(fixed("unicorn/prefer-array-find"), Confidence::Low);
        // `'ab'.slice()` is `'ab'`, `[...'ab']` is `['a', 'b']`.
        assert_eq!(fixed("unicorn/prefer-spread"), Confidence::Low);
        // `Object.groupBy()` has no prototype: `groups.hasOwnProperty` is gone.
        assert_eq!(fixed("unicorn/prefer-group-by"), Confidence::Low);
        // `[, 1].findIndex((x) => x === undefined) !== -1` is true (findIndex visits the hole), `[, 1].some(...)` false.
        assert_eq!(fixed("unicorn/prefer-array-some"), Confidence::Low);
        // `Array(3).forEach(f)` never calls `f`, `for (const x of Array(3)) f(x)` calls it 3 times
        // (unicorn fixes a receiver it knows is an array, `Array(n)` and `[1, , 3]` included).
        assert_eq!(fixed("unicorn/no-for-each"), Confidence::Low);
        let eslint = include_str!("../../js/modern-tara.eslint.mjs");
        for rule in BEHAVIOUR_CHANGING_FIX {
            assert!(RULES.iter().any(|r| r.id == rule), "{rule}");
            let name = rule.rsplit('/').next().unwrap();
            assert!(eslint.contains(&format!("'{name}'")), "{name}");
        }
        // A rule whose autofix keeps the behaviour stays `high` with it.
        assert_eq!(fixed("unicorn/prefer-at"), Confidence::High);
    }

    #[test]
    fn esx_and_unicorn_tables_agree() {
        for (esx, rule) in SAME_FEATURE {
            let a = ES_X.iter().find(|(id, _)| *id == esx).map(|(_, v)| *v);
            let b = RULES.iter().find(|r| r.id == rule).map(|r| r.node);
            assert!(a.is_some() && a == b, "{esx} {a:?} vs {rule} {b:?}");
        }
    }

    /// Item 4 (audit): every rule whose suggestion is an ES API names the lib
    /// edition tsc needs; only syntax tsc lowers, non-ES APIs (DOM, Node) and
    /// the shortening rules need none.
    #[test]
    fn api_rules_name_the_es_lib_they_need() {
        let lib = |id: &str| rule_def(id).es;
        for (id, year) in [
            ("unicorn/prefer-at", 2022),
            ("prefer-object-has-own", 2022),
            ("unicorn/prefer-string-replace-all", 2021),
            ("unicorn/prefer-array-flat-map", 2019),
            ("unicorn/prefer-object-from-entries", 2019),
            ("unicorn/prefer-includes", 2016),
            ("@typescript-eslint/prefer-includes", 2016),
            ("unicorn/no-array-sort", 2023),
            ("unicorn/prefer-promise-with-resolvers", 2024),
            ("unicorn/prefer-group-by", 2024),
            ("unicorn/prefer-set-methods", 2025),
            ("unicorn/prefer-iterator-helpers", 2025),
            ("unicorn/prefer-regexp-escape", 2025),
            ("unicorn/prefer-array-from-async", 2026),
        ] {
            assert_eq!(lib(id), Es::Lib(year), "{id}");
        }
        for id in ["no-var", "prefer-template", "object-shorthand", "@typescript-eslint/prefer-optional-chain", "unicorn/prefer-optional-catch-binding"] {
            assert!(rule_def(id).syntax && lib(id) == Es::Any, "{id}");
        }
        assert_eq!(lib("unicorn/prefer-spread"), Es::Target(2015));
        // Node-only suggestions have no browser data; every other one has BCD keys.
        for r in &RULES {
            let node_only = ["unicorn/prefer-node-protocol", "unicorn/prefer-import-meta-properties"].contains(&r.id) || FIX_GATED.contains(&r.id);
            assert_eq!(r.bcd.is_empty(), node_only, "{}", r.id);
        }
        assert_eq!(edition(2022), "ES2022");
        assert_eq!(edition(2026), "ESNext");
    }

    #[test]
    fn a_ts_lib_or_target_below_the_api_is_needs_newer() {
        let target_2020 = json!({"config": "tsconfig.json", "target": "ES2020", "targetYear": 2020, "lib": null, "libYear": 2020, "module": "ESNext", "topLevelAwait": true, "importMeta": true, "checked": true});
        let (up, unsure) = upgrade_for(rule_def("unicorn/prefer-at"), &facts(Some(&target_2020), None, None));
        let up = up.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str(), unsure), ("tsconfig target", "ES2020", "ES2022", None));
        let up = upgrade_for(rule_def("unicorn/prefer-string-replace-all"), &facts(Some(&target_2020), None, None)).0.unwrap();
        assert_eq!(up.to, "ES2021");
        let lib = json!({"target": "ESNext", "targetYear": 9999, "lib": ["es2020", "dom"], "libYear": 2020, "module": "ESNext", "topLevelAwait": true, "importMeta": true, "checked": true});
        let up = upgrade_for(rule_def("prefer-object-has-own"), &facts(Some(&lib), None, None)).0.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("tsconfig lib", "es2020, dom", "ES2022"));
        // Syntax tsc lowers: no pin, whatever the target.
        assert!(upgrade_for(rule_def("no-var"), &facts(Some(&target_2020), None, None)).0.is_none());
        // ES2022 lib: `.at()` is fine.
        let es2022 = json!({"target": "ES2022", "targetYear": 2022, "lib": null, "libYear": 2022, "module": "ESNext", "topLevelAwait": true, "importMeta": true, "checked": true});
        assert!(upgrade_for(rule_def("unicorn/prefer-at"), &facts(Some(&es2022), None, None)).0.is_none());
        // Top-level await with an ES2020 module and import.meta with ES2015: the module pin.
        let old_module =
            json!({"target": "ES2022", "targetYear": 2022, "libYear": 2022, "module": "ES2020", "topLevelAwait": false, "importMeta": true, "checked": true});
        let up = upgrade_for(rule_def(TOP_LEVEL_AWAIT), &facts(Some(&old_module), None, None)).0.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("tsconfig module", "ES2020", "ESNext"));
        // A tsconfig that did not resolve: no pin, low confidence.
        let broken = json!({"config": "tsconfig.json", "error": "File '@tsconfig/x' not found."});
        let (up, unsure) = upgrade_for(rule_def("unicorn/prefer-at"), &facts(Some(&broken), None, None));
        assert!(up.is_none() && unsure.unwrap().contains("@tsconfig/x"));
    }

    #[test]
    fn browserslist_targets_that_lack_a_suggestion_make_it_needs_newer() {
        let config = json!({"config": "package.json", "queries": ["safari 14"], "targets": ["safari 14"]});
        let lacking = json!({"missing": ["safari 14"], "need": ["safari 15.4"]});
        let mut js = facts(None, Some(&config), Some(&lacking));
        js.is_ts = false;
        js.ext = "js";
        let up = upgrade_for(rule_def("unicorn/prefer-at"), &js).0.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("browserslist", "safari 14", "safari 15.4"));
        // tsc lowers syntax to its target: browserslist does not limit it in a TS file.
        assert!(upgrade_for(rule_def("no-var"), &facts(None, Some(&config), Some(&lacking))).0.is_none());
        // Every target has it: no pin.
        let fine = json!({"missing": [], "need": []});
        assert!(upgrade_for(rule_def("unicorn/prefer-at"), &facts(None, Some(&config), Some(&fine))).0.is_none());
        let broken = json!({"error": "Unknown browser query `nope`"});
        let (up, unsure) = upgrade_for(rule_def("unicorn/prefer-at"), &facts(None, Some(&config), Some(&broken)));
        assert!(up.is_none() && unsure.unwrap().contains("nope"));
    }

    /// Item 6 (plain JS): top-level await and import.meta are syntax errors in
    /// `CommonJS`, so they are needs-newer there with the module kind as the pin.
    #[test]
    fn module_only_suggestions_in_commonjs_js_are_needs_newer() {
        let mut cjs = facts(None, None, None);
        (cjs.is_ts, cjs.ext, cjs.source_type) = (false, "js", "commonjs");
        let up = upgrade_for(rule_def(TOP_LEVEL_AWAIT), &cjs).0.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str(), up.to.as_str()), ("package.json type", "commonjs", "module"));
        cjs.ext = "cjs";
        assert_eq!(upgrade_for(rule_def(IMPORT_META), &cjs).0.unwrap().pin, "file extension");
        assert!(upgrade_for(rule_def("unicorn/prefer-module"), &cjs).0.is_none(), "prefer-module is the migration itself");
        cjs.source_type = "module";
        assert!(upgrade_for(rule_def(TOP_LEVEL_AWAIT), &cjs).0.is_none());
    }

    /// `engines.node` is the Node floor of server code only: a `.vue`/`.svelte`
    /// script or an `.astro` client script runs in the browser.
    #[test]
    fn engines_node_does_not_limit_browser_code() {
        let mut js = facts(None, None, None);
        (js.is_ts, js.ext, js.engines) = (false, "js", Some(">=18"));
        let up = upgrade_for(rule_def("unicorn/prefer-set-methods"), &js).0.unwrap();
        assert_eq!((up.pin.as_str(), up.from.as_str()), ("engines.node", ">=18"));
        (js.ext, js.component) = ("astro", true);
        assert_eq!(upgrade_for(rule_def("unicorn/prefer-set-methods"), &js).0.unwrap().pin, "engines.node", "an .astro frontmatter runs on Node");
        js.browser = true;
        assert!(upgrade_for(rule_def("unicorn/prefer-set-methods"), &js).0.is_none(), "browser code");
    }

    /// A package that depends on a server-rendering framework (any dependency
    /// list) renders its components on Node; a look-alike name does not count.
    #[test]
    fn ssr_frameworks_come_from_the_dependency_lists() {
        let pkg = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(ssr_framework(&pkg(r#"{"devDependencies": {"nuxt": "^4.0.0"}}"#)), Some("nuxt"));
        assert_eq!(ssr_framework(&pkg(r#"{"dependencies": {"vue": "^3"}, "devDependencies": {"@sveltejs/kit": "^2"}}"#)), Some("@sveltejs/kit"));
        assert_eq!(ssr_framework(&pkg(r#"{"peerDependencies": {"astro": "^5"}}"#)), Some("astro"));
        assert_eq!(ssr_framework(&pkg(r#"{"optionalDependencies": {"vike": "*"}}"#)), Some("vike"));
        for name in ["vuepress", "@vuepress/core", "vite-ssg"] {
            assert_eq!(ssr_framework(&pkg(&format!(r#"{{"devDependencies": {{"vue": "^3", "{name}": "*"}}}}"#))), Some(name), "{name}");
        }
        assert_eq!(ssr_framework(&pkg(r#"{"dependencies": {"vue": "^3", "nuxt-icon": "1", "@nuxt/kit": "3"}, "keywords": ["nuxt"]}"#)), None);
        assert_eq!(ssr_framework(&pkg(r#"{"name": "astro"}"#)), None, "the package's own name is not a dependency");
    }

    /// Item 9: no silent catalogue, no silent copy.
    #[test]
    fn a_missing_catalogue_or_copy_fails_closed() {
        let home = std::env::temp_dir().join(format!("mt-js-catalogue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("rules")).unwrap();
        assert!(catalogue_ready(&home).unwrap_err().contains("js.yml is missing"));
        fs::write(home.join("rules").join("js.yml"), "id: x\nlanguage: javascript\nrule:\n  pattern: a\n").unwrap();
        assert!(catalogue_ready(&home).unwrap_err().contains("gate: engines.node"));
        assert!(catalogue_ready(Path::new(env!("CARGO_MANIFEST_DIR"))).is_ok());
        fs::write(home.join("a.js"), "x").unwrap();
        assert_eq!(missing_in_copy(&home, &["a.js".into(), "b.js".into(), "../a.js".into()]), vec!["b.js".to_string(), "../a.js".to_string()]);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_files_include_browserslist() {
        for p in ["package.json", "a/tsconfig.base.json", "web/.browserslistrc", "web/browserslist", "jsconfig.json"] {
            assert!(is_config(p), "{p}");
        }
        assert!(!is_config("src/browserslist.js") && !is_config("tsconfig.ts"));
    }

    #[test]
    fn style_only_rules_are_not_run() {
        assert!(!RULES.iter().any(|r| r.id == "prefer-const"));
        let eslint = include_str!("../../js/modern-tara.eslint.mjs");
        let core = eslint.lines().find(|l| l.starts_with("export const CORE")).unwrap();
        assert!(!core.contains("'prefer-const'") && core.contains("'no-var'"), "{core}");
        let stylelint = include_str!("../../js/modern-tara.stylelint.mjs");
        for dropped in ["'alpha-value-notation'", "'shorthand-property-no-redundant-values'"] {
            assert!(!stylelint.contains(dropped), "{dropped}");
        }
        assert!(stylelint.contains(&format!("'{LONGHAND_RULE}'")));
        assert!(stylelint.contains("'color-function-notation'") && stylelint.contains("'media-feature-range-notation'"));
        for rule in VENDOR_RULES {
            assert!(stylelint.contains(&format!("'{rule}'")), "{rule}");
        }
    }

    /// A stylelint or @eslint/css `modern` finding is `high` only with the
    /// tool's own fix (the driver's `fixable`); logical properties have none
    /// (`margin-left` and `margin-inline-start` differ in a right-to-left or
    /// vertical writing mode), so they are `low` whatever the message.
    #[test]
    fn css_findings_are_high_only_with_a_fix() {
        let v = |rule: &str, message: &str, extra: Value| {
            let mut r = json!({"rule": rule, "message": message});
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            css_verdict(rule, message, &r)
        };
        let modern = |c| Some((Kind::Modern, c));
        assert_eq!(v("color-function-notation", "m", json!({"fixable": true})), modern(Confidence::High));
        assert_eq!(v("color-function-notation", "m", json!({"fixable": false})), modern(Confidence::Low));
        assert_eq!(v("media-feature-range-notation", "m", json!({})), modern(Confidence::Low));
        let property = "Expected logical property 'margin-inline-start' instead of 'margin-left'.";
        assert_eq!(v(LOGICAL_RULE, property, json!({"fixable": false})), modern(Confidence::Low));
        assert_eq!(v(LOGICAL_RULE, property, json!({"fixable": true})), modern(Confidence::Low), "a fix does not make it high");
        assert_eq!(v(LOGICAL_RULE, "Expected logical property 'inline-size' instead of 'width'.", json!({"fixable": true})), None);
        assert_eq!(v("property-no-vendor-prefix", "m", json!({"fixable": true, "vendorHigh": true})), modern(Confidence::High));
        assert_eq!(v("property-no-vendor-prefix", "m", json!({"fixable": false, "vendorHigh": true})), modern(Confidence::Low));
        assert_eq!(v("property-no-vendor-prefix", "m", json!({"fixable": true, "vendorHigh": false})), modern(Confidence::Low));
        // Support findings are no fix at all: their confidence is not about one.
        assert_eq!(v("plugin/use-baseline", "m", json!({})), Some((Kind::Baseline, Confidence::High)));
    }

    /// Every logical-properties finding the catalogue names is kept as `low`,
    /// with or without a fix: `margin-left` and `margin-inline-start` differ
    /// in a right-to-left or vertical writing mode, and a positioned box's
    /// `left`/`right` is often physical on purpose. Other properties and the
    /// units are dropped.
    #[test]
    fn logical_properties_are_always_low() {
        let v = |message: &str, fixable: bool| css_verdict(LOGICAL_RULE, message, &json!({"rule": LOGICAL_RULE, "message": message, "fixable": fixable}));
        let low = Some((Kind::Modern, Confidence::Low));
        for message in [
            "Expected logical property 'margin-inline-start' instead of 'margin-left'.",
            "Expected logical property 'inset-inline-end' instead of 'right'.",
            "Expected logical property 'inset-inline-start' instead of 'left'.",
            "Expected logical property 'border-inline-start-width' instead of 'border-left-width'.",
            "Expected logical value 'end' instead of 'right'.",
            "Expected logical value 'inline-start' instead of 'left'.",
        ] {
            assert_eq!(v(message, true), low, "{message} with a fix");
            assert_eq!(v(message, false), low, "{message}");
        }
        for message in [
            "Expected logical property 'inline-size' instead of 'width'.",
            "Expected logical property 'inset-block-start' instead of 'top'.",
            "Expected logical unit 'vb' instead of 'vh'.",
        ] {
            assert_eq!(v(message, true), None, "{message}");
        }
    }

    #[test]
    fn redundant_longhands_count_only_for_newer_shorthands() {
        assert!(names_newer_shorthand("Expected shorthand property \"inset\""));
        assert!(names_newer_shorthand("Expected shorthand property \"place-items\""));
        assert!(!names_newer_shorthand("Expected shorthand property \"margin\""));
        assert!(!names_newer_shorthand("Expected shorthand property \"list-style\""));
        assert!(!names_newer_shorthand("Expected shorthand property"));
    }

    #[test]
    fn output_without_results_is_an_error_not_clean() {
        assert!(driver_report("eslint", b"{\"results\":[]}").is_ok());
        for text in ["", "[]", "{}", "null", "{\"results\":null}"] {
            assert!(driver_report("eslint", text.as_bytes()).is_err(), "{text}");
        }
    }
}
