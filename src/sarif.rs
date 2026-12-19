//! SARIF 2.1.0, including waivers and incomplete scans. Source text always
//! comes from `Change` (the scanned revision/index, never a substitute work tree).

use crate::change::{Change, decode_text};
use crate::report::{Extras, Finding, StackReport, Status};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const SCHEMA: &str = "https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json";

pub fn document(version: &str, change: &Change, stacks: &[StackReport], findings: &[Finding], extras: &Extras<'_>) -> Value {
    let all: Vec<Value> = findings.iter().map(Finding::to_json).chain(extras.waived.iter().cloned()).collect();
    let paths: Vec<String> = all.iter().filter_map(|f| f["file"].as_str()).collect::<BTreeSet<_>>().into_iter().map(str::to_string).collect();
    // Failure to read text only changes the fingerprint's input to the message.
    let text: BTreeMap<_, _> = change.read(&paths).unwrap_or_default().into_iter().map(|(p, b)| (p, decode_text(&b))).collect();
    let mut rules = BTreeMap::new();
    let results: Vec<_> = all.iter().map(|f| result(f, &text, &mut rules)).collect();
    let mut notifications = Vec::new();
    for s in stacks {
        if s.status != Status::Ok {
            let reason = s.messages.join(" ");
            let level = if s.status == Status::Error { "error" } else { "warning" };
            notifications.push(notification(s.stack, None, &reason, level));
            for file in s.files.iter().filter(|f| !s.unscanned.contains_key(*f)) {
                notifications.push(notification(s.stack, Some(file), &reason, level));
            }
        }
        for (file, why) in &s.unscanned {
            notifications.push(notification(s.stack, Some(file), why, "warning"));
        }
    }
    for stack in extras.excluded.keys() {
        for file in change.files_of(stack) {
            notifications.push(notification(stack, Some(&file), "left out by --stacks", "warning"));
        }
    }
    // Findings do not fail execution. Even an allowed omission still means
    // incomplete coverage, independently of the gate's acceptance policy.
    let successful = stacks.iter().all(|s| s.status == Status::Ok && s.unscanned.is_empty()) && extras.excluded.is_empty();
    json!({
        "$schema": SCHEMA,
        "version": "2.1.0",
        "runs": [{
            "tool": {"driver": {
                "name": "modern-tara", "version": version,
                "informationUri": "https://github.com/bingoweb/modern-tara",
                "rules": rules.into_values().collect::<Vec<_>>(),
            }},
            "originalUriBaseIds": {"%SRCROOT%": {"uri": directory_uri(&change.root.to_string_lossy())}},
            "invocations": [{"executionSuccessful": successful, "toolExecutionNotifications": notifications}],
            "results": results,
        }],
    })
}

fn result(f: &Value, text: &BTreeMap<String, String>, rules: &mut BTreeMap<String, Value>) -> Value {
    let rule = f["rule"].as_str().unwrap_or_default();
    rules.entry(rule.to_string()).or_insert_with(|| {
        // A stable title, rather than a message containing one occurrence's data.
        let mut descriptor = json!({"id": rule, "shortDescription": {"text": rule}});
        if let Some(uri) = help_uri(f["stack"].as_str().unwrap_or_default(), f["source"].as_str().unwrap_or_default(), rule) {
            descriptor["helpUri"] = uri.into();
        }
        descriptor
    });
    let file = f["file"].as_str().unwrap_or_default();
    let line = f["line"].as_u64().unwrap_or(1).max(1);
    let content = text.get(file).and_then(|t| usize::try_from(line - 1).ok().and_then(|n| t.split('\n').nth(n))).map(str::trim);
    let mut properties = json!({"kind": f["kind"], "confidence": f["confidence"], "stack": f["stack"], "source": f["source"]});
    if !f["upgrade"].is_null() {
        properties["upgrade"] = f["upgrade"].clone();
    }
    let mut result = json!({
        "ruleId": rule,
        "level": if f["kind"] == "modern" && f["confidence"] == "high" { "error" } else { "warning" },
        "message": {"text": f["message"]},
        "locations": [{"physicalLocation": {
            "artifactLocation": {"uri": uri_path(file), "uriBaseId": "%SRCROOT%"},
            "region": {"startLine": line, "startColumn": f["column"].as_u64().unwrap_or(1).max(1)},
        }}],
        "properties": properties,
        "partialFingerprints": {"modernTara/v1": fingerprint(rule, file, content.unwrap_or_else(|| f["message"].as_str().unwrap_or_default()))},
    });
    if let Some(reason) = f.pointer("/waiver/reason") {
        result["suppressions"] = json!([{"kind": "external", "justification": reason}]);
    }
    result
}

fn notification(stack: &str, file: Option<&str>, reason: &str, level: &str) -> Value {
    let mut value = json!({"level": level, "message": {"text": format!("{stack}: {reason}")}, "properties": {"stack": stack}});
    if let Some(file) = file {
        value["locations"] = json!([{"physicalLocation": {"artifactLocation": {"uri": uri_path(file), "uriBaseId": "%SRCROOT%"}}}]);
    }
    value
}

/// Repo paths already use `/`. Encode UTF-8 bytes, including literal `%`,
/// `#`, `?` and `:`, so a file name can never turn into a URI scheme/query.
fn uri_path(path: &str) -> String {
    let mut uri = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            uri.push(char::from(b));
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

/// An absolute source directory, including Windows drives and UNC shares.
/// Only this base is absolute; result and notification paths stay relative.
fn directory_uri(root: &str) -> String {
    let path = root.replace('\\', "/");
    if path.is_empty() {
        return "file:///".into();
    }
    let mut encoded = uri_path(path.trim_end_matches('/'));
    if path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && path.as_bytes().get(1) == Some(&b':') {
        encoded.replace_range(1..4, ":");
    }
    let prefix = if path.starts_with("//") {
        "file:"
    } else if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    };
    format!("{prefix}{encoded}/")
}

/// FNV-1a 64, length-delimited UTF-8 fields. Unlike `DefaultHasher` this is
/// specified across compiler versions. Never includes line/column numbers.
fn fingerprint(rule: &str, file: &str, content: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for part in [rule, file, content] {
        for byte in (part.len() as u64).to_le_bytes().into_iter().chain(part.bytes()) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// Only known documentation routes; catalogue and unknown plugin rules get
/// no speculative link. Ruff uses descriptive slugs rather than rule codes.
pub fn help_uri(stack: &str, source: &str, rule: &str) -> Option<String> {
    if source != "tool" {
        return None;
    }
    let slug = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
    match stack {
        "cargo" => crate::stacks::cargo::RULES.iter().find(|(id, ..)| *id == rule).map(|(.., uri)| (*uri).to_string()),
        "rust" if rule == "rustc::deprecated" => Some("https://doc.rust-lang.org/rustc/lints/listing/warn-by-default.html#deprecated".to_string()),
        "rust" => rule.strip_prefix("clippy::").filter(|r| slug(r)).map(|r| format!("https://rust-lang.github.io/rust-clippy/master/index.html#{r}")),
        "python" => {
            let name = match rule {
                "UP006" => "non-pep585-annotation",
                "UP007" => "non-pep604-annotation-union",
                "UP018" => "unnecessary-literal-constructor",
                "UP035" => "deprecated-import",
                "UP045" => "non-pep604-annotation-optional",
                "PTH118" => "os-path-join",
                _ => return None,
            };
            Some(format!("https://docs.astral.sh/ruff/rules/{name}/"))
        }
        "js" => {
            if let Some(r) = rule.strip_prefix("unicorn/").filter(|r| slug(r)) {
                Some(format!("https://github.com/sindresorhus/eslint-plugin-unicorn/blob/main/docs/rules/{r}.md"))
            } else if let Some(r) = rule.strip_prefix("@typescript-eslint/").filter(|r| slug(r)) {
                Some(format!("https://typescript-eslint.io/rules/{r}/"))
            } else {
                ["prefer-object-has-own", "no-var", "prefer-template", "object-shorthand"]
                    .contains(&rule)
                    .then(|| format!("https://eslint.org/docs/latest/rules/{rule}"))
            }
        }
        "css" => [
            "color-function-notation",
            "media-feature-range-notation",
            "declaration-block-no-redundant-longhand-properties",
            "property-no-vendor-prefix",
            "value-no-vendor-prefix",
            "selector-no-vendor-prefix",
            "at-rule-no-vendor-prefix",
            "media-feature-name-no-vendor-prefix",
        ]
        .contains(&rule)
        .then(|| format!("https://stylelint.io/user-guide/rules/{rule}/")),
        "powershell" => rule
            .strip_prefix("PS")
            .filter(|r| slug(r))
            .map(|r| format!("https://learn.microsoft.com/en-us/powershell/utility-modules/psscriptanalyzer/rules/{}", r.to_ascii_lowercase())),
        "csharp" => {
            let category = if rule.strip_prefix("IDE").is_some_and(|n| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit())) {
                "style-rules"
            } else if rule.strip_prefix("CA").is_some_and(|n| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit())) {
                "quality-rules"
            } else {
                return None;
            };
            Some(format!("https://learn.microsoft.com/en-us/dotnet/fundamentals/code-analysis/{category}/{}", rule.to_ascii_lowercase()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::{Lines, Source};
    use crate::report::{Confidence, Kind, NoStack, Upgrade};

    fn finding() -> Finding {
        Finding {
            stack: "python",
            file: "src/a #?%ü.py".into(),
            line: 2,
            column: 3,
            rule: "UP018".into(),
            message: "use \"literal\" \\ instead\nnext\r\t\0".into(),
            kind: Kind::Modern,
            confidence: Confidence::High,
            source: "tool",
            upgrade: None,
        }
    }

    #[test]
    fn source_root_uris_encode_directories_on_both_platforms() {
        for (path, expected) in [
            ("C:\\repo a\\ç", "file:///C:/repo%20a/%C3%A7/"),
            ("C:\\", "file:///C:/"),
            ("/work/repo#", "file:///work/repo%23/"),
            ("/work/a:b", "file:///work/a%3Ab/"),
            ("\\\\host\\share\\repo", "file://host/share/repo/"),
            ("/", "file:///"),
        ] {
            assert_eq!(directory_uri(path), expected);
        }
    }

    #[test]
    fn results_escape_text_and_uris_keep_properties_and_use_gate_levels() {
        let mut rules = BTreeMap::new();
        let text = BTreeMap::new();
        let mut f = finding();
        let mut waived = f.to_json();
        waived["waiver"] = json!({"reason": "keep \"it\"\n\\"});
        let value = result(&waived, &text, &mut rules);
        let parsed: Value = serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap();
        assert_eq!(parsed["message"]["text"], f.message);
        assert!(parsed["partialFingerprints"]["modernTara/v1"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(parsed["partialFingerprints"].get("primaryLocationLineHash").is_none());
        assert_eq!(parsed["suppressions"], json!([{"kind": "external", "justification": "keep \"it\"\n\\"}]));
        assert_eq!(parsed["locations"][0]["physicalLocation"]["artifactLocation"], json!({"uri": "src/a%20%23%3F%25%C3%BC.py", "uriBaseId": "%SRCROOT%"}));
        assert_eq!(parsed["properties"], json!({"kind": "modern", "confidence": "high", "stack": "python", "source": "tool"}));
        for (kind, confidence, level) in [
            (Kind::Modern, Confidence::High, "error"),
            (Kind::Modern, Confidence::Low, "warning"),
            (Kind::NeedsNewer, Confidence::High, "warning"),
            (Kind::Baseline, Confidence::High, "warning"),
        ] {
            f.kind = kind;
            f.confidence = confidence;
            assert_eq!(result(&f.to_json(), &text, &mut rules)["level"], level);
        }
        f.upgrade = Some(Upgrade { pin: "requires-python".into(), from: ">=3.8".into(), to: "3.12".into(), note: "new syntax".into() });
        assert_eq!(
            result(&f.to_json(), &text, &mut rules)["properties"]["upgrade"],
            json!({"pin": "requires-python", "from": ">=3.8", "to": "3.12", "note": "new syntax"})
        );
        assert_eq!(rules.len(), 1, "one descriptor per id, across kinds and waivers");
    }

    #[test]
    fn fingerprints_trim_line_edges_preserve_literals_and_fall_back_to_message() {
        let mut f = finding();
        let mut rules = BTreeMap::new();
        let text = BTreeMap::from([(f.file.clone(), "# old\n  print(str(\"a  b\"))  \r\n".into())]);
        let before = result(&f.to_json(), &text, &mut rules)["partialFingerprints"].clone();
        f.line = 3;
        f.column = 99;
        f.message = "different diagnostic wording".into();
        let moved = BTreeMap::from([(f.file.clone(), "# new\n\nprint(str(\"a  b\"))\n".into())]);
        assert_eq!(result(&f.to_json(), &moved, &mut rules)["partialFingerprints"], before);
        let changed = BTreeMap::from([(f.file.clone(), "# new\n\nprint(str(\"a b\"))\n".into())]);
        assert_ne!(result(&f.to_json(), &changed, &mut rules)["partialFingerprints"], before);
        let absent = BTreeMap::new();
        let fallback = result(&f.to_json(), &absent, &mut rules)["partialFingerprints"].clone();
        f.line = 42;
        assert_eq!(result(&f.to_json(), &absent, &mut rules)["partialFingerprints"], fallback);
        f.message.push('!');
        assert_ne!(result(&f.to_json(), &absent, &mut rules)["partialFingerprints"], fallback);
        assert_ne!(fingerprint("UP018", "a.py", "x"), fingerprint("UP018", "b.py", "x"));
        assert_ne!(fingerprint("UP018", "a.py", "x"), fingerprint("UP007", "a.py", "x"));
    }

    #[test]
    fn notifications_cover_failed_skipped_partial_and_excluded_scans_even_when_allowed() {
        let mut change = Change::new(std::path::PathBuf::new(), Source::Dir, BTreeMap::from([("src/a.rs".into(), Lines::All)]), json!({}));
        let empty = NoStack::new();
        let excluded = NoStack::from([("rust".into(), 1)]);
        let waivers = json!({});
        let mut extras = Extras { waived: &[], waivers: &waivers, warnings: &[], no_stack: &empty, excluded: &excluded, left_out: &empty };
        let mut stack = StackReport::new("python", vec!["a.py".into()]);
        stack.allowed = true;
        stack.skip("ruff absent");
        let skipped = document("1", &change, &[stack.clone()], &[], &extras);
        let invocation = &skipped["runs"][0]["invocations"][0];
        assert_eq!(invocation["executionSuccessful"], false);
        let notes = invocation["toolExecutionNotifications"].as_array().unwrap();
        assert_eq!(notes.len(), 3, "stack, skipped file, excluded file");
        assert_eq!(notes[1]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "a.py");
        assert_eq!(notes[2]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "src/a.rs");
        extras.excluded = &empty;
        change.files.clear();
        stack.status = Status::Ok;
        assert_eq!(document("1", &change, &[stack.clone()], &[], &extras)["runs"][0]["invocations"][0]["executionSuccessful"], false, "partial scan");
        stack.unscanned.clear();
        stack.fail("tool crashed");
        let failed = document("1", &change, &[stack], &[], &extras);
        assert_eq!(failed["runs"][0]["invocations"][0]["executionSuccessful"], false);
        assert_eq!(failed["runs"][0]["invocations"][0]["toolExecutionNotifications"][0]["level"], "error");
        assert_eq!(
            failed["runs"][0]["invocations"][0]["toolExecutionNotifications"][1]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "a.py",
            "a failed stack must name its uncovered files even without per-file tool diagnostics"
        );
        assert_eq!(document("1", &change, &[], &[], &extras)["runs"][0]["invocations"][0]["executionSuccessful"], true, "empty successful scan");
    }

    /// Manual checks of the emitted subset against the official schema:
    /// <https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json>
    /// No network access or schema-validator runtime dependency is needed.
    #[test]
    fn emitted_subset_meets_schema_required_fields_and_numeric_constraints() {
        let change = Change::new(std::path::PathBuf::new(), Source::Dir, BTreeMap::new(), json!({}));
        let empty = NoStack::new();
        let waivers = json!({});
        let mut f = finding();
        f.line = 0;
        f.column = 0;
        let mut waived = f.to_json();
        waived["waiver"] = json!({"reason": "keep"});
        let extras = Extras { waived: &[waived], waivers: &waivers, warnings: &[], no_stack: &empty, excluded: &empty, left_out: &empty };
        let mut stack = StackReport::new("python", vec!["a.py".into()]);
        stack.skip("no tool");
        let log = document("1", &change, &[stack], &[f], &extras);
        assert_eq!(log["version"], "2.1.0");
        assert!(log["$schema"].is_string());
        for run in log["runs"].as_array().unwrap() {
            assert!(run["originalUriBaseIds"]["%SRCROOT%"]["uri"].as_str().is_some_and(|s| s.starts_with("file:") && s.ends_with('/')));
            let driver = &run["tool"]["driver"];
            assert!(driver["name"].is_string());
            for rule in driver["rules"].as_array().unwrap() {
                assert!(rule["id"].is_string());
                assert!(rule["shortDescription"]["text"].is_string());
            }
            for invocation in run["invocations"].as_array().unwrap() {
                assert!(invocation["executionSuccessful"].is_boolean());
                for note in invocation["toolExecutionNotifications"].as_array().unwrap() {
                    assert!(note["message"]["text"].is_string());
                }
            }
            for result in run["results"].as_array().unwrap() {
                assert!(result["message"]["text"].is_string());
                assert!(["none", "note", "warning", "error"].contains(&result["level"].as_str().unwrap()));
                assert!(driver["rules"].as_array().unwrap().iter().any(|r| r["id"] == result["ruleId"]));
                for location in result["locations"].as_array().unwrap() {
                    let physical = &location["physicalLocation"];
                    assert!(physical["artifactLocation"]["uri"].is_string());
                    assert!(physical["region"]["startLine"].as_u64().unwrap() >= 1);
                    assert!(physical["region"]["startColumn"].as_u64().unwrap() >= 1);
                }
                for suppression in result["suppressions"].as_array().into_iter().flatten() {
                    assert!(["external", "inSource"].contains(&suppression["kind"].as_str().unwrap()));
                }
            }
        }
    }

    #[test]
    fn rule_help_uses_known_routes_and_omits_unknown_or_catalogue_rules() {
        for (stack, rule, uri) in [
            ("python", "UP018", "https://docs.astral.sh/ruff/rules/unnecessary-literal-constructor/"),
            ("rust", "clippy::manual_let_else", "https://rust-lang.github.io/rust-clippy/master/index.html#manual_let_else"),
            ("js", "no-var", "https://eslint.org/docs/latest/rules/no-var"),
            ("js", "unicorn/prefer-module", "https://github.com/sindresorhus/eslint-plugin-unicorn/blob/main/docs/rules/prefer-module.md"),
            ("js", "@typescript-eslint/prefer-for-of", "https://typescript-eslint.io/rules/prefer-for-of/"),
            ("css", "color-function-notation", "https://stylelint.io/user-guide/rules/color-function-notation/"),
            ("powershell", "PSUseCompatibleSyntax", "https://learn.microsoft.com/en-us/powershell/utility-modules/psscriptanalyzer/rules/usecompatiblesyntax"),
            ("csharp", "IDE0090", "https://learn.microsoft.com/en-us/dotnet/fundamentals/code-analysis/style-rules/ide0090"),
            ("csharp", "CA1822", "https://learn.microsoft.com/en-us/dotnet/fundamentals/code-analysis/quality-rules/ca1822"),
        ] {
            assert_eq!(help_uri(stack, "tool", rule).as_deref(), Some(uri));
            assert_eq!(help_uri(stack, "ast-grep", rule), None);
        }
        for (stack, rule) in [
            ("python", "UNKNOWN"),
            ("js", "custom/plugin"),
            ("js", "unknown"),
            ("css", "css/prefer-logical-properties"),
            ("go", "go/inline"),
            ("csharp", "IDE?bad"),
        ] {
            assert_eq!(help_uri(stack, "tool", rule), None);
        }
    }
}
