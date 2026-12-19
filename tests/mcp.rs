//! Stdio integration: real client pipes, fixture Git trees, native scan/patch,
//! and request-scoped cancellation (including a sleeping grandchild).

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Repo(PathBuf);
impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Repo {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("mt-mcp-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let repo = Self(root);
        fs::create_dir_all(repo.path()).unwrap();
        repo.git(&["init", "-q", "-b", "main"]);
        repo.write("pyproject.toml", "[project]\nname = 'mcp-fixture'\nversion = '0.0.0'\nrequires-python = '>=3.12'\n");
        repo.write("app.py", "value = 'old'\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "fixture"]);
        repo.write("app.py", "value = str('old')\n");
        repo
    }
    fn path(&self) -> PathBuf {
        self.0.join("repo")
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=test",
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
            .current_dir(self.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    messages: Receiver<Value>,
    errors: Option<JoinHandle<String>>,
}
impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        let until = Instant::now() + Duration::from_secs(15);
        while self.child.try_wait().unwrap().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Client {
    fn new(repo: &Repo, timeout: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_modern-tara"))
            .arg("mcp")
            .current_dir(repo.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("MODERN_TARA_HOME", env!("CARGO_MANIFEST_DIR"))
            .env("MODERN_TARA_CACHE", repo.0.join("cache"))
            .env("MODERN_TARA_MCP_TIMEOUT", timeout)
            .env("MT_MCP_SLOW_DIR", &repo.0)
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            stderr.read_to_string(&mut text).unwrap();
            text
        });
        let (tx, messages) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                // Any log/pretty JSON on stdout fails here.
                let value: Value = serde_json::from_str(&line).expect("stdout must contain one JSON-RPC message per line");
                assert_eq!(value["jsonrpc"], "2.0");
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Self { child, input, messages, errors: Some(errors) }
    }
    fn raw(&mut self, text: &str) {
        let input = self.input.as_mut().unwrap();
        input.write_all(text.as_bytes()).unwrap();
        input.flush().unwrap();
    }
    fn send(&mut self, message: &Value) {
        self.raw(&format!("{message}\n"));
    }
    fn receive(&self) -> Value {
        self.messages.recv_timeout(Duration::from_secs(120)).expect("server reply within test deadline")
    }
    fn request(&mut self, id: impl Into<Value>, method: &str, params: impl Into<Value>) -> Value {
        let id = id.into();
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params.into()}));
        let reply = self.receive();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }
    fn initialize(&mut self, version: &str) -> Value {
        let reply =
            self.request(json!(1), "initialize", json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}}));
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        reply
    }
    fn call(&mut self, id: impl Into<Value>, name: &str, arguments: impl Into<Value>) -> Value {
        let reply = self.request(id, "tools/call", json!({"name": name, "arguments": arguments.into()}));
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }
    fn close(mut self) -> String {
        self.input.take();
        let until = Instant::now() + Duration::from_secs(15);
        while self.child.try_wait().unwrap().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = self.child.try_wait().unwrap().expect("EOF shuts down promptly");
        assert!(status.success(), "{status}");
        self.errors.take().unwrap().join().unwrap()
    }
}

fn assert_scan(result: &Value) {
    assert_eq!(result["isError"], false, "{result}");
    let doc = &result["structuredContent"];
    assert!(doc["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "UP018"), "{doc}");
    assert!(doc["upgrades"].is_array());
    assert!(result["content"][0]["text"].as_str().unwrap().contains("findings"));
    assert!(!result["content"][0]["text"].as_str().unwrap().contains("gate "));
}

#[test]
fn initialize_list_scan_and_protocol_errors_over_stdio() {
    let repo = Repo::new();
    let mut client = Client::new(&repo, "120");
    let init = client.initialize("2025-11-25");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["capabilities"], json!({"tools": {}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "modern-tara");
    assert_eq!(init["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    let list = client.request(json!("list"), "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["scan", "patch", "baseline_compare", "explain_rule"]);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
    }
    assert!(tools[0]["description"].as_str().unwrap().contains("build or compile"));
    let result = client.call(json!(3), "scan", json!({"repo": repo.path(), "files": ["app.py"]}));
    assert_scan(&result);
    client.raw("{broken JSON\n");
    assert_eq!(client.receive()["error"]["code"], -32700);
    assert_eq!(client.request(json!(5), "missing/method", json!({}))["error"]["code"], -32601);
    assert_eq!(client.request(json!(6), "ping", json!({}))["result"], json!({}));
    assert_eq!(client.close(), "");
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                visit(root, &entry.path(), files);
            } else {
                files.insert(entry.path().strip_prefix(root).unwrap().to_path_buf(), fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn scan_patch_and_baseline_never_write_to_the_repository() {
    let repo = Repo::new();
    let baseline = repo.0.join("debt.json");
    let commit = repo.git(&["rev-parse", "HEAD"]);
    fs::write(&baseline, json!({"schema_version": 1, "version": "0.9.1", "date": "2026-12-13", "commit": commit, "counts": []}).to_string()).unwrap();
    let before = snapshot(&repo.path());
    let debt_before = fs::read(&baseline).unwrap();
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-06-18");
    assert_scan(&client.call(json!(2), "scan", json!({"repo": repo.path()})));
    let patch = client.call(json!(3), "patch", json!({"repo": repo.path()}));
    assert_eq!(patch["isError"], false, "{patch}");
    let diff = patch["content"][0]["text"].as_str().unwrap();
    assert!(diff.starts_with("diff --git a/app.py b/app.py\n"), "{patch}");
    assert!(diff.contains("-value = str('old')") && diff.contains("+value = 'old'"), "{diff}");
    assert_eq!(patch["structuredContent"]["diff"], diff);
    let mut check = Command::new("git")
        .args(["apply", "--check", "-"])
        .current_dir(repo.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    check.stdin.take().unwrap().write_all(diff.as_bytes()).unwrap();
    let checked = check.wait_with_output().unwrap();
    assert!(checked.status.success(), "{}", String::from_utf8_lossy(&checked.stderr));
    let comparison = client.call(json!(4), "baseline_compare", json!({"repo": repo.path(), "baseline": "../debt.json"}));
    assert_eq!(comparison["isError"], false, "{comparison}");
    assert_eq!(comparison["structuredContent"]["baseline"]["total_before"], 0);
    assert!(!comparison["structuredContent"]["baseline"]["regressions"].as_array().unwrap().is_empty(), "{comparison}");
    assert!(comparison["content"][0]["text"].as_str().unwrap().contains("debt:"));
    assert_eq!(client.close(), "");
    assert_eq!(snapshot(&repo.path()), before, "including Git metadata, ignored files and new outputs");
    assert_eq!(fs::read(&baseline).unwrap(), debt_before);
}

#[test]
fn builds_require_explicit_stacks_but_catalogues_still_run() {
    let repo = Repo::new();
    let marker = repo.0.join("build-ran");
    repo.write("Cargo.toml", "[package]\nname = 'mcp-build-fixture'\nversion = '0.0.0'\nedition = '2024'\nrust-version = '1.100'\n");
    repo.write("build.rs", &format!("fn main() {{ std::fs::write({:?}, b\"ran\").unwrap(); }}", marker.to_str().unwrap()));
    repo.write("src/lib.rs", "pub fn value() -> u32 { 1 }\n");
    repo.write("main.go", "package main\nfunc main() {}\n");
    repo.write("go.mod", "module example.invalid/mcp\n\ngo 1.27\n");
    repo.write("App.csproj", "<Project><PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>");
    repo.write("Program.cs", "class P {}\n");
    repo.write("main.cpp", "int *p = 0;\n");
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    let result = client.call(json!(2), "scan", json!({"repo": repo.path(), "all_lines": true}));
    assert_eq!(result["isError"], false, "{result}");
    assert!(!marker.exists(), "default must not run build.rs");
    let doc = &result["structuredContent"];
    assert_eq!(doc["excluded"]["stacks"]["cpp"], 1);
    let reports = doc["stacks"].as_array().unwrap();
    for stack in ["rust", "go", "csharp"] {
        let report = reports.iter().find(|r| r["stack"] == stack).unwrap();
        assert!(report["message"].as_str().unwrap().contains("catalogue only"), "{report}");
        assert!(!report["tool"].as_str().unwrap().contains("clippy"));
    }
    repo.git(&["add", "Cargo.toml", "build.rs", "src/lib.rs", "main.go", "go.mod", "App.csproj", "Program.cs", "main.cpp"]);
    repo.git(&["commit", "-qm", "build fixtures"]);
    let baseline = repo.0.join("compiler-debt.json");
    fs::write(
        &baseline,
        json!({"schema_version": 1, "version": "0.9.1", "date": "2026-12-13",
        "commit": repo.git(&["rev-parse", "HEAD"]), "counts": [{"stack": "rust", "rule": "clippy::manual_let_else",
        "file": "src/lib.rs", "count": 1, "high_modern": 1}]})
        .to_string(),
    )
    .unwrap();
    let comparison = client.call(json!(4), "baseline_compare", json!({"repo": repo.path(), "baseline": baseline}));
    assert_eq!(comparison["isError"], false, "{comparison}");
    assert_eq!(comparison["structuredContent"]["baseline"]["improved"], json!([]), "unrun compiler rules cannot claim improvement");
    assert!(!marker.exists());
    let explicit = client.call(json!(3), "scan", json!({"repo": repo.path(), "files": ["src/lib.rs"], "all_lines": true, "stacks": ["rust"]}));
    assert_eq!(explicit["isError"], false, "{explicit}");
    assert!(marker.exists(), "explicit Rust stacks must use the native scanner");
    assert_eq!(client.close(), "");
}

#[test]
fn modern_requests_are_stateless_and_legacy_versions_are_negotiated() {
    let repo = Repo::new();
    let mut client = Client::new(&repo, "120");
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}});
    let discovery = client.request(json!(1), "server/discover", json!({"_meta": meta}));
    assert_eq!(discovery["result"]["supportedVersions"][0], "2026-07-28");
    assert_eq!(discovery["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "modern-tara");
    let list = client.request(json!(2), "tools/list", json!({"_meta": meta}));
    assert_eq!(list["result"]["resultType"], "complete");
    let result = client.request(json!(3), "tools/call", json!({"_meta": meta, "name": "scan", "arguments": {"repo": repo.path()}}));
    assert_scan(&result["result"]);
    let bad = client.request(
        json!(4),
        "tools/list",
        json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2099-01-01", "io.modelcontextprotocol/clientCapabilities": {}}}),
    );
    assert_eq!(bad["error"]["code"], -32022);
    let bad = client.request(json!(5), "tools/list", json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}));
    assert_eq!(bad["error"]["code"], -32602);
    let init = client.initialize("2099-01-01");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(client.close(), "");
}

#[test]
fn invalid_tools_paths_and_arguments_are_errors_without_writes() {
    let repo = Repo::new();
    let outside = repo.0.join("plain");
    fs::create_dir_all(&outside).unwrap();
    let before = snapshot(&repo.path());
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    for args in [
        json!({"repo": "."}),
        json!({"repo": outside, "all_lines": true}),
        json!({"repo": repo.path(), "gate": true}),
        json!({"repo": repo.path(), "json": "report.json"}),
        json!({"repo": repo.path(), "staged": "true"}),
        json!({"repo": repo.path(), "stacks": []}),
        json!({"repo": repo.path(), "stacks": ["bogus"]}),
        json!({"repo": repo.path(), "range": "bad"}),
        json!({"repo": repo.path(), "range": "HEAD..HEAD", "staged": true}),
    ] {
        let result = client.call(json!(2), "scan", args);
        assert_eq!(result["isError"], true, "{result}");
    }
    let literal = client.call(json!(2), "scan", json!({"repo": repo.path(), "files": ["--gate"]}));
    assert_eq!(literal["isError"], true, "{literal}");
    assert!(literal["content"][0]["text"].as_str().unwrap().contains("--files --gate"), "{literal}");
    let missing = client.request(json!(3), "tools/call", json!({"name": "unknown", "arguments": {}}));
    assert_eq!(missing["error"]["code"], -32602);
    client.raw("[]\n");
    assert_eq!(client.receive()["error"]["code"], -32600);
    client.send(&json!({"jsonrpc": "2.0", "method": "unknown/notification"}));
    assert_eq!(client.request(json!(4), "ping", json!({}))["id"], 4, "notifications have no reply");
    assert_eq!(client.close(), "");
    assert_eq!(snapshot(&repo.path()), before);
}

#[test]
fn explain_rule_reuses_native_links_and_catalogue_messages() {
    let repo = Repo::new();
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    for (rule, link, text) in [
        ("UP018", "https://docs.astral.sh/ruff/rules/unnecessary-literal-constructor/", "literal"),
        ("UP004", "https://docs.astral.sh/ruff/rules/useless-object-inheritance/", "object"),
        ("modernize-use-nullptr", "https://clang.llvm.org/extra/clang-tidy/checks/modernize/use-nullptr.html", "nullptr"),
        ("clippy::manual_let_else", "https://rust-lang.github.io/rust-clippy/master/index.html#manual_let_else", "let ... else"),
        ("rustc::deprecated", "https://doc.rust-lang.org/rustc/lints/listing/warn-by-default.html#deprecated", "#[deprecated]"),
        ("cargo/resolver", "https://doc.rust-lang.org/cargo/reference/resolver.html#resolver-versions", "resolver 3"),
        ("IDE0330", "https://learn.microsoft.com/en-us/dotnet/fundamentals/code-analysis/style-rules/ide0330", "System.Threading.Lock"),
        ("python-asyncio-gather", "https://github.com/bingoweb/modern-tara/blob/main/rules/python.yml", "TaskGroup"),
    ] {
        let result = client.call(json!(2), "explain_rule", json!({"rule": rule}));
        assert_eq!(result["isError"], false, "{result}");
        assert_eq!(result["structuredContent"]["helpUri"], link);
        assert!(result["content"][0]["text"].as_str().unwrap().contains(text), "{result}");
    }
    assert_eq!(client.call(json!(3), "explain_rule", json!({"rule": "../missing"}))["isError"], true);
    assert_eq!(client.close(), "");
}

/// The `cargo` stack builds nothing, so it belongs to the default set.
#[test]
fn cargo_files_are_scanned_by_default() {
    let repo = Repo::new();
    repo.write("Cargo.toml", "[package]\nname = \"a\"\nedition = \"2021\"\nrust-version = \"1.100\"\n\n[dev_dependencies]\n");
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    let result = client.call(json!(2), "scan", json!({"repo": repo.path(), "files": ["Cargo.toml"]}));
    let rules: Vec<&str> = result["structuredContent"]["findings"].as_array().unwrap().iter().filter_map(|f| f["rule"].as_str()).collect();
    assert!(rules.contains(&"cargo/deprecated-key") && rules.contains(&"cargo/edition"), "{result}");
    assert_eq!(client.close(), "");
}

#[test]
fn staged_and_range_scans_use_the_requested_source() {
    let repo = Repo::new();
    repo.git(&["add", "app.py"]);
    repo.write("app.py", "value = 'clean work tree'\n");
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    assert_scan(&client.call(json!(2), "scan", json!({"repo": repo.path(), "staged": true})));
    let head = client.call(json!(3), "scan", json!({"repo": repo.path(), "range": "HEAD..HEAD"}));
    assert_eq!(head["structuredContent"]["findings"], json!([]));
    let normal = client.call(json!(4), "scan", json!({"repo": repo.path()}));
    assert_eq!(normal["structuredContent"]["findings"], json!([]));
    assert_eq!(client.close(), "");
}

fn slow_repo() -> Repo {
    let repo = Repo::new();
    repo.write(".gitattributes", "*.py filter=mcp-slow\n");
    // Git's clean filter is a real child of the scanner's git process, even
    // on Windows where Git for Windows runs it via sh.
    let exe = std::env::current_exe().unwrap().to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
    repo.git(&["config", "filter.mcp-slow.clean", &format!("'{exe}' --exact slow_filter_helper --nocapture")]);
    repo
}

#[test]
fn slow_filter_helper() {
    let Some(dir) = std::env::var_os("MT_MCP_SLOW_DIR") else { return };
    let dir = PathBuf::from(dir);
    let mut child =
        Command::new(std::env::current_exe().unwrap()).args(["--exact", "slow_child_helper", "--nocapture"]).env("MT_MCP_SLOW_DIR", &dir).spawn().unwrap();
    fs::write(dir.join("parent.pid"), std::process::id().to_string()).unwrap();
    child.wait().unwrap();
}

#[test]
fn slow_child_helper() {
    let Some(dir) = std::env::var_os("MT_MCP_SLOW_DIR") else { return };
    let dir = PathBuf::from(dir);
    fs::write(dir.join("child.pid"), std::process::id().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(60));
    fs::write(dir.join("outlived-call"), b"ran").unwrap();
}

fn wait_for_child(repo: &Repo) {
    let until = Instant::now() + Duration::from_secs(15);
    while !repo.0.join("child.pid").exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(repo.0.join("child.pid").exists(), "filter grandchild started before cancelling");
}

fn alive(pid: &str) -> bool {
    if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let out = Command::new(system.join("System32/tasklist.exe")).args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!(",\"{pid}\","))
    } else {
        Command::new("kill").args(["-0", pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }
}

fn assert_children_stopped(repo: &Repo) {
    for name in ["parent.pid", "child.pid"] {
        let pid = fs::read_to_string(repo.0.join(name)).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let survived = alive(&pid);
        if survived {
            if cfg!(windows) {
                let _ = Command::new("taskkill").args(["/PID", &pid, "/T", "/F"]).output();
            } else {
                let _ = Command::new("kill").args(["-KILL", &pid]).output();
            }
        }
        assert!(!survived, "{name} ({pid}) outlived the request");
    }
    assert!(!repo.0.join("outlived-call").exists());
}

#[test]
fn cancellation_stops_descendants_and_the_server_remains_usable() {
    let repo = slow_repo();
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    client.send(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "scan", "arguments": {"repo": repo.path()}}}));
    wait_for_child(&repo);
    // A string id must not cancel the numeric one.
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "7"}}));
    assert_eq!(client.request(json!(8), "ping", json!({}))["id"], 8);
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7, "reason": "fixture"}}));
    let healthy = Repo::new();
    assert_scan(&client.call(json!(9), "scan", json!({"repo": healthy.path()})));
    assert_children_stopped(&repo);
    assert!(client.messages.try_recv().is_err(), "cancelled requests get no reply");
    assert_eq!(client.close(), "");
}

#[test]
fn timeout_stops_descendants_and_later_calls_have_a_fresh_budget() {
    let repo = slow_repo();
    let mut client = Client::new(&repo, "10");
    client.initialize("2025-11-25");
    let started = Instant::now();
    client.send(&json!({"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": {"name": "scan", "arguments": {"repo": repo.path()}}}));
    wait_for_child(&repo);
    let result = client.receive();
    assert_eq!(result["id"], "slow");
    assert_eq!(result["result"]["isError"], true);
    assert!(result["result"]["content"][0]["text"].as_str().unwrap().contains("timed out"), "{result}");
    assert!(started.elapsed() < Duration::from_secs(20));
    let rule = client.call(json!(3), "explain_rule", json!({"rule": "UP018"}));
    assert_eq!(rule["isError"], false);
    assert_children_stopped(&repo);
    assert_eq!(client.close(), "");
}

#[test]
fn closing_stdin_cancels_an_active_call_and_its_children() {
    let repo = slow_repo();
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    client.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "scan", "arguments": {"repo": repo.path()}}}));
    wait_for_child(&repo);
    let shutdown = Instant::now();
    assert_eq!(client.close(), "");
    assert!(shutdown.elapsed() < Duration::from_secs(5), "EOF must not wait for the filter to finish");
    assert_children_stopped(&repo);
}

#[test]
fn bounded_lines_and_invalid_envelopes_recover_without_stdout_noise() {
    let repo = Repo::new();
    let mut client = Client::new(&repo, "invalid");
    assert_eq!(client.request(json!(0), "tools/list", json!({}))["error"]["code"], -32600);
    client.initialize("2025-11-25");
    for message in [
        json!({"jsonrpc": "1.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
    ] {
        client.send(&message);
        assert_eq!(client.receive()["error"]["code"], -32600);
    }
    client.raw(&format!("{}\n", "x".repeat(1024 * 1024 + 100)));
    assert_eq!(client.receive()["error"]["code"], -32700);
    assert_eq!(client.request(json!(3), "tools/list", json!({"_meta": {"io.modelcontextprotocol/clientCapabilities": {}}}))["error"]["code"], -32602);
    assert_eq!(client.request(json!(4), "ping", json!({}))["result"], json!({}));
    assert_eq!(client.call(json!(5), "explain_rule", json!({"rule": "UP018"}))["isError"], false);
    assert!(client.close().contains("invalid MODERN_TARA_MCP_TIMEOUT"));
}

#[test]
fn csharp_catalogue_pins_use_revision_project_names() {
    let repo = Repo::new();
    repo.write("App.csproj", "<Project><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>\n");
    repo.write("Program.cs", "class App { System.DateTime Now() => System.DateTime.Now; }\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-qm", "csharp catalogue fixture"]);
    // The target revision still has a project; the working tree has none.
    fs::remove_file(repo.path().join("App.csproj")).unwrap();
    let mut client = Client::new(&repo, "120");
    client.initialize("2025-11-25");
    let result = client.call(json!(2), "scan", json!({"repo": repo.path(), "range": "HEAD~1..HEAD", "files": ["Program.cs"]}));
    assert_eq!(result["isError"], false, "{result}");
    assert!(result["structuredContent"]["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "csharp-datetime-now"), "{result}");
    assert_eq!(client.close(), "");
}
