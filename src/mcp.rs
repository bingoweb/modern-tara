//! Read-only MCP tools over newline-delimited JSON-RPC 2.0.
//! The input loop stays responsive while scans run in process on worker threads.
//! 2026-07-28 uses per-request metadata; initialize negotiates legacy revisions.

use crate::{cli, proc, report, sarif, stacks};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CURRENT: &str = "2026-07-28";
const LEGACY: [&str; 2] = ["2025-11-25", "2025-06-18"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const DEFAULT_TIMEOUT: u64 = 120;
const MAX_MESSAGE: usize = 1024 * 1024;
const MAX_CALLS: usize = 4;

enum Event {
    Line(Vec<u8>),
    Closed,
}

struct Call {
    id: Value,
    control: proc::Control,
    modern: bool,
    /// Cancelled requests get no reply; timed-out ones have already received one.
    silent: bool,
    worker: JoinHandle<()>,
}

#[derive(Default)]
struct Server {
    initialized: bool,
    ready: bool,
    calls: BTreeMap<String, Call>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for call in self.calls.values() {
            call.control.cancel();
        }
        for (_, call) in std::mem::take(&mut self.calls) {
            let _ = call.worker.join();
        }
    }
}

/// The input thread never writes stdout; one dispatcher owns the output stream.
pub fn run() -> i32 {
    match serve() {
        Ok(()) => 0,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            crate::note(&format!("modern-tara mcp: {e}\n"));
            2
        }
    }
}

fn serve() -> std::io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(32);
    let input = tx.clone();
    std::thread::spawn(move || {
        let _ = read_messages(&mut std::io::stdin().lock(), &input);
        let _ = input.send(Event::Closed);
    });
    let (done, finished) = mpsc::channel::<(String, Value)>();
    let mut server = Server::default();
    // Never hold stdout's lock across calls: ordinary CLI utilities also use it.
    loop {
        while let Ok((key, result)) = finished.try_recv() {
            server.finish(&key, result)?;
        }
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Event::Line(line)) => server.message(&line, &done)?,
            Ok(Event::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        for call in server.calls.values_mut() {
            if !call.silent && call.control.expired() {
                call.control.cancel();
                call.silent = true;
                send_result(&call.id, tool_error("call timed out (MODERN_TARA_MCP_TIMEOUT)"), call.modern)?;
            }
        }
    }
}

/// Bound retained input memory and discard an oversized line through its newline.
fn read_messages(input: &mut impl BufRead, tx: &SyncSender<Event>) -> std::io::Result<()> {
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            if !line.is_empty() || oversized {
                let _ = tx.send(Event::Line(if oversized { Vec::new() } else { line }));
            }
            return Ok(());
        }
        let end = buf.iter().position(|b| *b == b'\n').map(|i| i + 1);
        let n = end.unwrap_or(buf.len());
        if line.len().saturating_add(n) > MAX_MESSAGE {
            oversized = true;
            line.clear();
        }
        if !oversized {
            line.extend_from_slice(&buf[..n]);
        }
        input.consume(n);
        if end.is_some() {
            if tx.send(Event::Line(std::mem::take(&mut line))).is_err() {
                return Ok(());
            }
            oversized = false;
        }
    }
}

impl Server {
    fn finish(&mut self, key: &str, result: Value) -> std::io::Result<()> {
        if let Some(call) = self.calls.remove(key) {
            let _ = call.worker.join();
            if !call.silent {
                let result = if call.control.expired() { tool_error("call timed out (MODERN_TARA_MCP_TIMEOUT)") } else { result };
                send_result(&call.id, result, call.modern)?;
            }
        }
        Ok(())
    }

    fn message(&mut self, line: &[u8], tx: &mpsc::Sender<(String, Value)>) -> std::io::Result<()> {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return send_error(&Value::Null, -32700, "Parse error", None);
        };
        let id = message.get("id").cloned();
        let valid_id = id.as_ref().is_none_or(|id| id.is_string() || id.as_i64().is_some() || id.as_u64().is_some());
        let method = message.get("method").and_then(Value::as_str);
        if !message.is_object() || message["jsonrpc"] != "2.0" || method.is_none() || !valid_id {
            let id = id.filter(|_| valid_id).unwrap_or(Value::Null);
            return send_error(&id, -32600, "Invalid Request", None);
        }
        let method = method.unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        if id.is_none() {
            match method {
                "notifications/initialized" if self.initialized => self.ready = true,
                "notifications/cancelled" => {
                    if let Some(id) = params.get("requestId")
                        && let Some(call) = self.calls.get_mut(&id.to_string())
                    {
                        call.silent = true;
                        call.control.cancel();
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        let id = id.unwrap_or(Value::Null);
        if !params.is_object() {
            return send_error(&id, -32602, "params must be an object", None);
        }
        if self.calls.contains_key(&id.to_string()) {
            return send_error(&id, -32600, "request id is already in flight", None);
        }
        // Modern requests are independent of any legacy initialization on this pipe.
        let meta = &params["_meta"];
        let modern = meta.get(VERSION_KEY).is_some() || meta.get(CAPABILITIES_KEY).is_some();
        if modern {
            let requested = &meta[VERSION_KEY];
            if !requested.is_string() || !meta[CAPABILITIES_KEY].is_object() {
                return send_error(&id, -32602, "modern requests require protocolVersion and clientCapabilities in _meta", None);
            }
            if requested != CURRENT {
                return send_error(&id, -32022, "Unsupported protocol version", Some(json!({"supported": [CURRENT], "requested": requested})));
            }
        }
        match method {
            "initialize" => {
                if self.initialized || modern {
                    return send_error(&id, -32600, "initialize already completed or used with modern metadata", None);
                }
                let Some(requested) = params["protocolVersion"].as_str() else {
                    return send_error(&id, -32602, "initialize requires protocolVersion", None);
                };
                if !params["capabilities"].is_object() || !params["clientInfo"]["name"].is_string() || !params["clientInfo"]["version"].is_string() {
                    return send_error(&id, -32602, "initialize requires capabilities and clientInfo {name, version}", None);
                }
                let version = if LEGACY.contains(&requested) { requested } else { LEGACY[0] };
                self.initialized = true;
                send_result(&id, json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": info()}), false)
            }
            "server/discover" if modern => send_result(
                &id,
                json!({
                    "supportedVersions": [CURRENT, LEGACY[0], LEGACY[1]], "capabilities": {"tools": {}}
                }),
                true,
            ),
            "ping" => send_result(&id, json!({}), modern),
            "server/discover" => send_error(&id, -32602, "server/discover requires modern request metadata", None),
            "tools/list" | "tools/call" if !modern && !self.ready => send_error(&id, -32600, "initialize and notifications/initialized are required", None),
            "tools/list" => send_result(&id, json!({"tools": tools()}), modern),
            "tools/call" => {
                let Some(name) = params["name"].as_str().filter(|n| ["scan", "patch", "baseline_compare", "explain_rule"].contains(n)) else {
                    return send_error(&id, -32602, "unknown or missing tool name", None);
                };
                if self.calls.len() >= MAX_CALLS {
                    return send_result(&id, tool_error("too many active calls; retry after a call finishes"), modern);
                }
                let name = name.to_string();
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let key = id.to_string();
                let control = proc::Control::new(budget());
                let scope = control.clone();
                let tx = tx.clone();
                let done_key = key.clone();
                let worker = std::thread::Builder::new().name("modern-tara-mcp".into()).spawn(move || {
                    let result =
                        std::panic::catch_unwind(|| scope.run(|| execute(&name, &arguments))).unwrap_or_else(|_| Err("internal error (panic) in tool".into()));
                    let _ = tx.send((done_key, result.unwrap_or_else(|e| tool_error(&e))));
                });
                match worker {
                    Ok(worker) => {
                        self.calls.insert(key, Call { id, control, modern, silent: false, worker });
                        Ok(())
                    }
                    Err(e) => send_result(&id, tool_error(&format!("cannot start tool worker: {e}")), modern),
                }
            }
            _ => send_error(&id, -32601, "Method not found", None),
        }
    }
}

fn info() -> Value {
    json!({"name": "modern-tara", "version": crate::VERSION})
}

fn send_result(id: &Value, mut result: Value, modern: bool) -> std::io::Result<()> {
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({INFO_KEY: info()});
    }
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn send_error(id: &Value, code: i32, message: &str, data: Option<Value>) -> std::io::Result<()> {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data;
    }
    send(&json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

fn send(value: &Value) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()
}

fn tool_error(message: &str) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

fn budget() -> Duration {
    let raw = std::env::var_os("MODERN_TARA_MCP_TIMEOUT");
    let secs = raw.as_deref().and_then(|v| v.to_str()).and_then(|v| v.trim().parse::<u64>().ok());
    if raw.is_some() && secs.is_none() {
        crate::note("modern-tara mcp: invalid MODERN_TARA_MCP_TIMEOUT; using 120 seconds\n");
    }
    Duration::from_secs(secs.unwrap_or(DEFAULT_TIMEOUT).clamp(1, cli::MAX_TIMEOUT_SECS))
}

fn tools() -> Vec<Value> {
    let stacks = json!({"type": "array", "minItems": 1, "items": {"type": "string", "enum": stacks::ALL},
        "description": "Explicitly selected stacks. Rust/C#/C++ build or compile repository code; Go may compile cgo. Omit for build-free defaults."});
    let repo = json!({"type": "string", "minLength": 1, "description": "Absolute path to a local Git working tree (or a folder within it)."});
    let scan_schema = json!({
        "type": "object", "additionalProperties": false, "required": ["repo"],
        "properties": {
            "repo": repo,
            "range": {"type": "string", "description": "A..B or A...B; incompatible with staged. Omit to compare the working tree with HEAD."},
            "staged": {"type": "boolean", "default": false},
            "files": {"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Paths/globs relative to repo, as with scan --files."},
            "all_lines": {"type": "boolean", "default": false},
            "stacks": stacks
        }
    });
    let safety = "Runs on temporary copies; never writes to the repository. By default: Python, JS/TS, CSS, PowerShell, cargo's own files and build-free ast-grep catalogues for Rust/Go/C#. Rust/C#/C++ build or compile repository code; Go may compile cgo, only with explicit stacks. Tools run with your user rights.";
    [
        ("scan", format!("Scan changed lines and return a summary plus the JSON report (findings, upgrades, coverage). No gate. {safety}"), scan_schema.clone()),
        ("patch", format!("Return a verified unified diff for high-confidence modern findings, with patch coverage. Never applies it. {safety}"), scan_schema),
        ("baseline_compare", format!("Compare all tracked files against a baseline inventory; return debt totals, regressions and improvements without updating the file. {safety}"),
            json!({"type": "object", "additionalProperties": false, "required": ["repo", "baseline"],
                "properties": {"repo": repo, "baseline": {"type": "string", "minLength": 1, "description": "Inventory file path; relative paths resolve against repo."}, "stacks": stacks}})),
        ("explain_rule", "Explain a rule ID and link to its documentation; no scan or build.".to_string(),
            json!({"type": "object", "additionalProperties": false, "required": ["rule"],
                "properties": {"rule": {"type": "string", "minLength": 1, "description": "Exact rule ID, for example UP018, clippy::manual_let_else or rust-oncelock-static-lazylock."}}})),
    ].into_iter().map(|(name, description, input)| json!({
        "name": name, "description": description, "inputSchema": input,
        "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": name != "explain_rule"}
    })).collect()
}

fn execute(name: &str, arguments: &Value) -> Result<Value, String> {
    let args = arguments.as_object().ok_or("arguments must be an object")?;
    let allowed: &[&str] = match name {
        "explain_rule" => &["rule"],
        "baseline_compare" => &["repo", "baseline", "stacks"],
        _ => &["repo", "range", "staged", "files", "all_lines", "stacks"],
    };
    if let Some(key) = args.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("unknown argument: {key}"));
    }
    if name == "explain_rule" {
        let (description, uri) = explain_rule(required_string(args, "rule")?)?;
        return Ok(json!({"content": [{"type": "text", "text": format!("{description}\n{uri}")}],
            "structuredContent": {"rule": args["rule"], "description": description, "helpUri": uri}, "isError": false}));
    }
    let opts = scan_options(name, args)?;
    let exe = crate::git_exe().ok_or("git not found")?;
    if !opts.repo.is_dir() || crate::git::Git::toplevel(&exe, &opts.repo, false)?.is_none() {
        return Err(format!("{}: repo must be a Git working tree", opts.repo.display()));
    }
    let started = Instant::now();
    let scanned = crate::run_scan(&opts)?;
    let extras = scanned.extras();
    let mut doc = report::document(crate::VERSION, &scanned.repo, &scanned.describe, &scanned.reports, &scanned.findings, &extras);
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut text = report::summary(&scanned.reports, &scanned.findings, &extras, ms, None);
    if let Some(debt) = &scanned.baseline {
        doc["baseline"] = debt.json.clone();
        text.push_str(&debt.summary());
    }
    if let Some(patch) = &scanned.patch {
        doc["patch"] = patch.summary(Path::new("-"));
        doc["diff"] = json!(patch.diff);
        text = if patch.diff.is_empty() { format!("No verified patch.\n{text}") } else { patch.diff.clone() };
    }
    // Findings and regressions are successful reports, including partial coverage.
    let failed = scanned.reports.iter().any(|r| r.status == report::Status::Error);
    Ok(json!({"content": [{"type": "text", "text": text}], "structuredContent": doc, "isError": failed}))
}

fn required_string<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| format!("{key} must be a non-empty string"))
}

fn scan_options(name: &str, args: &Map<String, Value>) -> Result<Box<cli::Opts>, String> {
    let repo = PathBuf::from(required_string(args, "repo")?);
    if !repo.is_absolute() {
        return Err("repo must be an absolute path".into());
    }
    // Reuse CLI validation (range syntax, conflicts, stack names). Every value
    // is attached with '=' so user strings cannot become extra CLI switches.
    let mut command = vec!["scan".to_string(), format!("--repo={}", repo.display()), "--format=none".into()];
    for (key, flag) in [("range", "--range"), ("baseline", "--baseline")] {
        if args.contains_key(key) {
            let value = required_string(args, key)?;
            let value = if key == "baseline" { repo.join(value).to_string_lossy().into_owned() } else { value.to_string() };
            command.push(format!("{flag}={value}"));
        }
    }
    for (key, flag) in [("staged", "--staged"), ("all_lines", "--all-lines")] {
        if let Some(value) = args.get(key) {
            if !value.is_boolean() {
                return Err(format!("{key} must be a boolean"));
            }
            if value == true {
                command.push(flag.into());
            }
        }
    }
    for (key, flag) in [("files", "--files"), ("stacks", "--stacks")] {
        if let Some(values) = args.get(key) {
            let values = values.as_array().ok_or_else(|| format!("{key} must be an array of strings"))?;
            if key == "stacks" && values.is_empty() {
                return Err("stacks must not be empty".into());
            }
            let values: Vec<_> = values
                .iter()
                .map(|v| v.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| format!("{key} must contain non-empty strings")))
                .collect::<Result<_, _>>()?;
            if key == "stacks" {
                if values.iter().any(|s| !stacks::ALL.contains(s)) {
                    return Err("unknown stack; see tools/list".into());
                }
                command.push(format!("{flag}={}", values.join(",")));
            } else {
                command.extend(values.iter().map(|v| format!("{flag}={v}")));
            }
        }
    }
    if name == "baseline_compare" {
        required_string(args, "baseline")?;
    }
    if name == "patch" {
        command.push("--patch=-".into());
    }
    let cli::Command::Scan(mut opts) = cli::parse(&command).map_err(|e| e.to_string())? else {
        return Err("internal error: expected scan options".into());
    };
    if !args.contains_key("stacks") {
        opts.stacks = Some(stacks::ALL.iter().filter(|s| **s != "cpp").map(ToString::to_string).collect());
        opts.catalog_only = true;
    }
    Ok(opts)
}

fn explain_rule(rule: &str) -> Result<(String, String), String> {
    // Catalogue messages are already the explanations used in scan findings.
    // Read only fixed tool-owned paths, never paths constructed from rule IDs.
    for stack in ["python", "js", "rust", "go", "csharp"] {
        let path = crate::home().join("rules").join(format!("{stack}.yml"));
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        for doc in text.split("\n---") {
            let Ok(value) = serde_yaml_ng::from_str::<Value>(doc) else { continue };
            if value["id"] == rule
                && let Some(message) = value["message"].as_str()
            {
                return Ok((message.to_string(), format!("https://github.com/bingoweb/modern-tara/blob/main/rules/{stack}.yml")));
            }
        }
    }
    let description = match rule {
        "UP006" => "Use built-in generic types such as list[str] instead of typing.List.",
        "UP007" | "UP045" => "Use the | union operator instead of typing.Union or typing.Optional.",
        "UP018" => "Use a literal instead of an unnecessary str, bytes, int or float constructor.",
        "UP035" => "Replace a deprecated typing import with its current equivalent.",
        "PTH118" => "Use pathlib.Path joins instead of os.path.join.",
        "rustc::deprecated" => "Replace a call to an item its author marked #[deprecated]; the finding carries the author's note.",
        "clippy::manual_let_else" => "Use let ... else for a pattern match whose other branch exits.",
        "clippy::manual_is_multiple_of" => "Use is_multiple_of instead of a remainder comparison.",
        "PSAvoidUsingWMICmdlet" => "Use CIM cmdlets instead of deprecated WMI cmdlets.",
        "PSUseCompatibleSyntax" => "Check whether syntax is supported by the targeted PowerShell versions.",
        "prefer-object-has-own" => "Use Object.hasOwn instead of calling hasOwnProperty indirectly.",
        "no-var" => "Use block-scoped let or const instead of var.",
        "prefer-template" => "Use template literals instead of string concatenation.",
        "object-shorthand" => "Use shorthand properties and methods in object literals.",
        "color-function-notation" => "Use modern space-separated color function notation.",
        "media-feature-range-notation" => "Use range comparisons in media queries.",
        "modernize-use-nullptr" => "Use nullptr instead of null pointer constants such as 0 or NULL.",
        "modernize-use-override" => "Mark overriding virtual methods with override.",
        "go/rangeint" => "Range over an integer instead of an index loop with a fixed upper bound.",
        _ => "",
    };
    let own = stacks::csharp::STYLE
        .iter()
        .find(|(id, ..)| *id == rule)
        .map(|(_, description, _)| *description)
        .or_else(|| stacks::csharp::ANALYZERS.iter().find(|(id, _)| *id == rule).map(|(_, description)| *description))
        .or_else(|| stacks::cargo::RULES.iter().find(|(id, ..)| *id == rule).map(|(_, description, _)| *description));
    for stack in stacks::ALL {
        if let Some(uri) = sarif::help_uri(stack, "tool", rule) {
            let description = own.filter(|_| matches!(stack, "csharp" | "cargo")).unwrap_or(description);
            let text = if description.is_empty() {
                format!("{stack} rule: {}. See the linked rule's rationale, examples and version requirements.", rule.replace(['_', '-'], " "))
            } else {
                description.to_string()
            };
            return Ok((text, uri));
        }
    }
    if let Some(check) = rule.strip_prefix("modernize-").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')) {
        let text = if description.is_empty() {
            format!("Clang modernization: {}. See the linked check for examples and constraints.", check.replace('-', " "))
        } else {
            description.to_string()
        };
        return Ok((text, format!("https://clang.llvm.org/extra/clang-tidy/checks/modernize/{check}.html")));
    }
    if rule.strip_prefix("go/").is_some_and(|r| stacks::go::ANALYZERS.contains(&r)) {
        return Ok((
            if description.is_empty() {
                format!("Go fix modernizer {}: rewrites old language or library constructs. See the Go stack catalogue.", &rule[3..])
            } else {
                description.to_string()
            },
            "https://github.com/bingoweb/modern-tara/blob/main/docs/USAGE.md#stacks".into(),
        ));
    }
    if let Some(description) = own {
        return Ok((description.into(), "https://github.com/bingoweb/modern-tara/blob/main/docs/USAGE.md#stacks".into()));
    }
    // Ruff supplies the canonical slug and a short explanation for rule codes
    // outside SARIF's small static map; this does not scan repository code.
    let code = rule.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) && rule.bytes().any(|b| b.is_ascii_digit());
    if code && let Some(ruff) = stacks::Tools::find().ruff {
        let out = proc::Cmd::new(ruff).args(["rule", rule, "--output-format", "json"]).cwd(&std::env::temp_dir()).run()?;
        if out.ok()
            && let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout)
        {
            let slug = doc["name"].as_str().filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-' || b.is_ascii_digit()));
            if let Some(slug) = slug
                && let Some(summary) = doc["summary"].as_str()
            {
                return Ok((summary.to_string(), format!("https://docs.astral.sh/ruff/rules/{slug}/")));
            }
        }
    }
    Err(format!("no explanation or documented rule link for {rule}"))
}
