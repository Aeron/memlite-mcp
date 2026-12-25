use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn fixture_command(program: &str) -> Command {
    let mut command = Command::new(program);
    // Keeping user settings out while preserving the runtime environment
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"MEMLITE_") {
            command.env_remove(name);
        }
    }
    command.env("RUST_LOG", "info");
    command
}

struct ServerProcess {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
    log: PathBuf,
}

impl ServerProcess {
    fn start(project: &Path, db_dir: &Path, log: &Path) -> Self {
        Self::start_in(db_dir, Some(project), db_dir, log)
    }

    fn start_in(cwd: &Path, project: Option<&Path>, db_dir: &Path, log: &Path) -> Self {
        Self::spawn(Self::command(cwd, project), db_dir, log)
    }

    fn command(cwd: &Path, project: Option<&Path>) -> Command {
        let mut command = fixture_command(env!("CARGO_BIN_EXE_memlite"));
        command.arg("serve").current_dir(cwd);
        if let Some(project) = project {
            command.arg("--project-path").arg(project);
        }
        command
    }

    fn spawn(mut command: Command, db_dir: &Path, log: &Path) -> Self {
        let mut child = command
            .arg("--db-dir")
            .arg(db_dir)
            .arg("--log-file")
            .arg(log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout: rx,
            log: log.to_path_buf(),
        }
    }

    fn initialize(&mut self) {
        self.initialize_with_capabilities(json!({}));
    }

    fn initialize_mode(&mut self, modern: bool) -> Value {
        if modern {
            json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            })
        } else {
            self.initialize();
            json!({})
        }
    }

    fn begin_initialize(&mut self, capabilities: Value) {
        let response = self.request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": capabilities,
                "clientInfo": { "name": "worker-test", "version": "1" }
            }
        }));
        assert_eq!(
            response["result"]["protocolVersion"], "2025-06-18",
            "{response}"
        );
        assert_eq!(response["result"]["serverInfo"]["name"], "memlite");
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
    }

    fn initialize_with_capabilities(&mut self, capabilities: Value) {
        self.begin_initialize(capabilities);
        self.list_tools(json!({}));
    }

    fn list_tools(&mut self, params: Value) -> Value {
        let response = self.request(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": params
        }));
        assert!(response.get("result").is_some(), "{response}");
        response
    }

    fn call_tool(&mut self, meta: &Value, name: &str, arguments: Value) -> Value {
        self.request(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"_meta": meta, "name": name, "arguments": arguments}
        }))
    }

    fn request(&mut self, request: Value) -> Value {
        let id = request["id"].clone();
        self.send(request);
        loop {
            let response = self.receive();
            assert!(
                response.get("method").is_none(),
                "unexpected server request: {response}"
            );
            if response.get("id") == Some(&id) {
                return response;
            }
        }
    }

    fn assert_project(&self, expected: &Path) {
        let log = fs::read_to_string(&self.log).unwrap();
        assert!(
            log.lines()
                .any(|line| line.contains("connected to shared worker")
                    && line.contains(expected.to_str().unwrap())),
            "{log}"
        );
    }

    fn receive(&self) -> Value {
        let line = self
            .stdout
            .recv_timeout(Duration::from_secs(15))
            .unwrap_or_else(|error| {
                let log = fs::read_to_string(&self.log).unwrap_or_default();
                panic!("failed to receive MCP message: {error}\n{log}")
            });
        serde_json::from_str(&line).unwrap()
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *stdin, &message).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn shutdown(&mut self) {
        self.stdin.take();
        let status = self.wait_for_exit();
        assert!(status.success(), "server exited with {status}");
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        for _ in 0..100 {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                self.child.take();
                return status;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("server did not exit; stdin open: {}", self.stdin.is_some());
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn explicit_project_does_not_request_roots() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("explicit.log");
    let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
    server.initialize_with_capabilities(json!({"roots": {"listChanged": true}}));
}

#[test]
fn legacy_client_selects_advertised_root() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("roots.log");
    let mut server = ServerProcess::start_in(db_dir.path(), None, db_dir.path(), &log);
    server.begin_initialize(json!({"roots": {}}));
    let request = server.receive();
    assert_eq!(request["method"], "roots/list", "{request}");
    server.send(json!({
        "jsonrpc": "2.0", "id": request["id"], "result": {
            "roots": [{"uri": format!("file://{}", project.path().display())}]
        }
    }));
    server.list_tools(json!({}));
    server.assert_project(project.path());
    server.shutdown();
}

#[test]
fn unanswered_roots_allow_listing_without_forwarding_a_cancelled_call() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log_path = db_dir.path().join("unanswered-roots.log");
    let mut command = ServerProcess::command(project.path(), None);
    command.env("RUST_LOG", "info,rmcp::service=trace");
    let mut server = ServerProcess::spawn(command, db_dir.path(), &log_path);
    server.begin_initialize(json!({"roots": {}}));
    let request = server.receive();
    assert_eq!(request["method"], "roots/list", "{request}");

    server.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "memory_stats", "arguments": {}}
    }));
    server.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 3}
    }));
    server.list_tools(json!({}));
    server.assert_project(&project.path().canonicalize().unwrap());

    // Waiting for the cancelled handler to finish before counting worker calls
    for _ in 0..100 {
        let log = fs::read_to_string(&log_path).unwrap();
        if log.contains("dropping response for cancelled request") {
            let calls = log
                .lines()
                .filter(|line| line.contains("received request") && line.contains("memory_stats"))
                .count();
            assert_eq!(
                calls, 1,
                "only the proxy should receive memory_stats:\n{log}"
            );
            server.shutdown();
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("cancelled handler did not finish");
}

#[test]
fn modern_client_uses_explicit_project_or_cwd_without_roots() {
    let cwd = tempfile::tempdir().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    let project = tempfile::tempdir().unwrap();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {"roots": {}}
    });
    for explicit in [None, Some(project.path())] {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let log = db_dir.path().join("modern.log");
        let mut server = ServerProcess::start_in(cwd.path(), explicit, db_dir.path(), &log);
        if explicit.is_none() {
            let response = server.request(json!({
                "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta}
            }));
            assert!(
                response["result"]["supportedVersions"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("2026-07-28")),
                "{response}"
            );
            assert_eq!(
                response["result"]["instructions"],
                include_str!("../src/mcp/instructions.md")
            );
            assert!(!db_dir.path().join("worker.sock").exists());
        }
        server.list_tools(json!({"_meta": meta}));
        let response = server.request(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"_meta": meta, "name": "memory_stats", "arguments": {}}
        }));
        assert!(
            response["result"]["content"][0]["text"].is_string()
                && response["result"]["isError"] != true,
            "{response}"
        );
        server.assert_project(explicit.unwrap_or(&cwd_path));
        server.shutdown();
    }
}

#[test]
fn mcp_publishes_tool_descriptions_and_schema_docs() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("tool-docs.log");
    let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
    let response = server.list_tools(json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }));
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);
    for tool in tools {
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty() && text.is_ascii()),
            "{tool}"
        );
    }
    let schema_for =
        |name: &str| &tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"];
    let store = schema_for("memory_store");
    assert_eq!(
        store["properties"]["items"]["description"],
        "Memories to store (1-100 per call)."
    );
    assert_eq!(store["properties"]["items"]["minItems"], 1);
    assert_eq!(store["properties"]["items"]["maxItems"], 100);
    assert_eq!(schema_for("memory_list")["additionalProperties"], false);
    assert_eq!(store["$defs"]["StoreItem"]["additionalProperties"], false);
    assert_eq!(store["$defs"]["MemoryAttrs"]["additionalProperties"], false);
    assert_eq!(
        store["$defs"]["MemoryAttrs"]["properties"]["reversible"]["description"],
        "Reversibility for `decision` records."
    );
    let schema = schema_for("memory_traverse");
    assert_eq!(
        schema["properties"]["direction"]["description"],
        "Edge direction: `out` (default, outgoing), `in` (incoming), or `both`."
    );
    let direction = &schema["$defs"]["TraverseDirection"];
    assert_eq!(direction["description"], "BFS traversal direction.");
    assert!(
        direction["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|variant| variant["const"] == "both"
                && variant["description"] == "Incoming and outgoing edges."),
        "{schema}"
    );
    server.shutdown();
}

fn fixture_db_path(project: &Path, db_dir: &Path) -> PathBuf {
    let digest = Sha256::digest(project.to_str().unwrap().as_bytes());
    let hash = u64::from_be_bytes(digest[..8].try_into().unwrap());
    db_dir.join(format!("fixture-{hash:016x}.db"))
}

#[test]
fn concurrent_modern_requests_share_the_worker_acquisition_deadline() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let lock = fs::File::create(db_dir.path().join("worker.lock")).unwrap();
    lock.try_lock().unwrap();
    let log = db_dir.path().join("acquisition.log");
    let mut server = ServerProcess::start(root.path(), db_dir.path(), &log);
    let meta = server.initialize_mode(true);
    let started = Instant::now();
    for id in [10, 11, 12] {
        server.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"_meta": meta, "name": "memory_stats", "arguments": {}}
        }));
    }
    let mut ids = Vec::new();
    for _ in 0..3 {
        let budget = Duration::from_secs(14).saturating_sub(started.elapsed());
        let line = server
            .stdout
            .recv_timeout(budget)
            .expect("request waited for a second acquisition window");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("shared worker"),
            "{response}"
        );
        ids.push(response["id"].as_u64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, [10, 11, 12]);
    drop(lock);
    let response = server.call_tool(&meta, "memory_stats", json!({}));
    assert_eq!(response["result"]["isError"], false, "{response}");
    server.shutdown();
}

#[test]
fn stdio_creates_private_database_directory_for_colocated_log() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let db_dir = root.path().join("db");
    let log = db_dir.join("memlite.log");
    let mut command = fixture_command("/bin/sh");
    command
        .args([
            "-c",
            "umask 0002; exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_memlite"),
            "serve",
            "--project-path",
        ])
        .arg(root.path());
    let mut server = ServerProcess::spawn(command, &db_dir, &log);
    let meta = server.initialize_mode(true);
    let response = server.call_tool(&meta, "memory_stats", json!({}));
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(
        fs::metadata(&db_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(log.is_file());
    server.shutdown();
}

#[tokio::test]
async fn invalid_relations_fail_before_inference_and_preserve_links() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    let log = db_dir.path().join("validation.log");
    let cli = |args: &[&str]| {
        let output = fixture_command(env!("CARGO_BIN_EXE_memlite"))
            .arg("tool")
            .args(args)
            .arg("--project-path")
            .arg(&project)
            .arg("--db-dir")
            .arg(db_dir.path())
            .arg("--embedding-cache-dir")
            .arg(root.path().join("cli-cache"))
            .env_remove("HF_HOME")
            .env("HF_ENDPOINT", "invalid://memlite-test")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let cli_store = |extra: &[&str]| {
        let mut args = vec![
            "store",
            "text",
            "--memory-type",
            "issue",
            "--summary",
            "summary",
        ];
        args.extend_from_slice(extra);
        cli(&args)
    };
    let mut command = ServerProcess::command(db_dir.path(), Some(&project));
    command
        .arg("--embedding-cache-dir")
        .arg(root.path().join("server-cache"))
        .env_remove("HF_HOME")
        .env("HF_ENDPOINT", "invalid://memlite-test");
    let mut server = ServerProcess::spawn(command, db_dir.path(), &log);
    let meta = server.initialize_mode(true);
    let mut call = |name, arguments| server.call_tool(&meta, name, arguments);
    let store_args = |relations| {
        json!({"items": [{
            "content": "text", "summary": "summary", "memory_type": "issue", "relations": relations
        }]})
    };
    let assert_tool_error = |response: Value, expected| {
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{response}"
        );
    };

    assert!(cli_store(&["--relation", "7:blocks"]).contains("the project has no database"));
    for flag in ["--confidence", "--decay-rate"] {
        let score = format!("{flag}=NaN");
        assert!(cli_store(&[&score]).contains("must be finite"));
        assert!(
            cli(&["update", "2", "--content", "replacement", &score]).contains("must be finite")
        );
    }
    assert_tool_error(
        call("memory_store", store_args(json!({"7": "blocks"}))),
        "the project has no database",
    );
    assert!(!db_path.exists());

    // Seeding an existing relation without embedding
    fs::File::create(&db_path).unwrap();
    let stats = call("memory_stats", json!({}));
    assert_eq!(stats["result"]["isError"], false, "{stats}");
    let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "insert into memories (content, summary, created_at, updated_at, type, relations)
        values ('target', 'target', 1, 1, 'issue', '{}'),
               ('source', 'source', 1, 1, 'issue', '{\"1\":\"original\"}');
        insert into memory_relations (from_id, to_id, kind) values (2, 1, 'original');",
    )
    .await
    .unwrap();
    let before = call("memory_neighbors", json!({"id": 2}));
    let before_stats = call("memory_stats", json!({}));
    assert!(
        before["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("original")
    );
    let duplicate = "duplicate relation target: 1";
    let cli_relations = ["--relation", "1:blocks", "--relation", "01:depends_on"];
    assert!(cli_store(&cli_relations).contains(duplicate));
    let mut update = vec!["update", "2", "--content", "replacement"];
    update.extend(cli_relations);
    assert!(cli(&update).contains(duplicate));
    let relations = json!({"1": "blocks", "01": "depends_on"});
    assert_tool_error(
        call("memory_store", store_args(relations.clone())),
        duplicate,
    );
    assert_tool_error(
        call(
            "memory_update",
            json!({"id": 2, "content": "replacement", "relations": relations}),
        ),
        duplicate,
    );
    assert_eq!(call("memory_neighbors", json!({"id": 2})), before);
    assert_eq!(call("memory_stats", json!({})), before_stats);
    assert!(!root.path().join("cli-cache").exists());
    assert!(
        !fs::read_to_string(log)
            .unwrap()
            .contains("loading embedding model")
    );
    server.shutdown();
}

#[test]
fn stdio_store_defers_creation_and_rejects_model_mismatch_before_inference() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    let log = db_dir.path().join("store.log");
    let mut command = ServerProcess::command(db_dir.path(), Some(&project));
    command
        .args(["--embedding-model", "bge-m3", "--embedding-cache-dir"])
        .arg(root.path().join("cache"))
        .env_remove("HF_HOME")
        .env("HF_ENDPOINT", "invalid://memlite-test");
    let mut server = ServerProcess::spawn(command, db_dir.path(), &log);
    server.initialize();
    let call_store =
        |server: &mut ServerProcess| {
            server.call_tool(&json!({}), "memory_store", json!({"items": [{
            "content": "fixture content", "summary": "fixture summary", "memory_type": "project"
        }]}))
        };
    let response = call_store(&mut server);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("embedding failed"),
        "{response}"
    );
    assert!(!db_path.try_exists().unwrap());

    // Initializing the same project with the default model without running inference
    fs::File::create(&db_path).unwrap();
    let output = fixture_command(env!("CARGO_BIN_EXE_memlite"))
        .args([
            "tool",
            "stats",
            "--embedding-model",
            "bge-small-en-v1.5",
            "--project-path",
        ])
        .arg(&project)
        .arg("--db-dir")
        .arg(db_dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = call_store(&mut server);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("embedding model mismatch"),
        "{response}"
    );
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .matches("loading embedding model")
            .count(),
        1
    );
    server.shutdown();
}

#[test]
fn zero_limit_search_checks_storage_without_inference() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    let log = db_dir.path().join("search.log");
    let cache = root.path().join("cache");
    let cli_search = |format| {
        fixture_command(env!("CARGO_BIN_EXE_memlite"))
            .args([
                "tool", "search", "fixture", "--limit", "0", "--format", format,
            ])
            .arg("--project-path")
            .arg(&project)
            .arg("--db-dir")
            .arg(db_dir.path())
            .arg("--embedding-cache-dir")
            .arg(&cache)
            .env_remove("HF_HOME")
            .env("HF_ENDPOINT", "invalid://memlite-test")
            .output()
            .unwrap()
    };
    let mut command = ServerProcess::command(db_dir.path(), Some(&project));
    command
        .arg("--embedding-cache-dir")
        .arg(&cache)
        .env_remove("HF_HOME")
        .env("HF_ENDPOINT", "invalid://memlite-test");
    let mut server = ServerProcess::spawn(command, db_dir.path(), &log);
    let meta = server.initialize_mode(true);
    let mut mcp_search = || {
        server.call_tool(
            &meta,
            "memory_search",
            json!({"query": "fixture", "limit": 0}),
        )
    };

    symlink(db_dir.path().join("missing.db"), &db_path).unwrap();
    let output = cli_search("text");
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("expected a regular file"));
    let response = mcp_search();
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected a regular file"),
        "{response}"
    );
    fs::remove_file(&db_path).unwrap();

    fs::File::create(&db_path).unwrap();
    for (format, expected) in [("text", "memories: 0\n"), ("json", "[]\n")] {
        let output = cli_search(format);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
    }
    let response = mcp_search();
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(response["result"]["content"][0]["text"], "memories: 0");
    server.shutdown();
}

#[test]
fn stdio_stats_rejects_dangling_database_symlink() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    let target = db_dir.path().join("missing.db");
    symlink(&target, &db_path).unwrap();
    let log = db_dir.path().join("dangling.log");
    let mut server = ServerProcess::start(&project, db_dir.path(), &log);
    server.initialize();
    let response = server.call_tool(&json!({}), "memory_stats", json!({}));
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected a regular file"),
        "{response}"
    );
    assert_eq!(fs::read_link(&db_path).unwrap(), target);
    assert!(!target.exists());
    server.shutdown();
}

#[tokio::test]
async fn cli_and_mcp_report_graph_truncation() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    let log = db_dir.path().join("graph-truncation.log");
    let mut server = ServerProcess::start(&project, db_dir.path(), &log);
    server.initialize();
    let cli = |args: &[&str]| -> Value {
        let output = fixture_command(env!("CARGO_BIN_EXE_memlite"))
            .args(["tool", "--format", "json", "--project-path"])
            .arg(&project)
            .arg("--db-dir")
            .arg(db_dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let mut check = |args: &[&str], tool, params| -> Value {
        let response = server.call_tool(&json!({}), tool, params);
        assert_eq!(response["result"]["isError"], false, "{response}");
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let result: Value = serde_toon::from_str(text).unwrap();
        let expected = cli(args);
        let mut compact = expected.as_object().unwrap().clone();
        compact.retain(|_, value| value.as_array().is_none_or(|rows| !rows.is_empty()));
        assert_eq!(Value::Object(compact), result);
        expected
    };
    let neighbors = ["neighbors", "1"];
    let traverse = ["traverse", "1", "--depth", "1"];
    assert_eq!(
        check(&neighbors, "memory_neighbors", json!({"id": 1})),
        json!({"outgoing": [], "incoming": [], "outgoing_truncated": false, "incoming_truncated": false}),
    );
    assert_eq!(
        check(
            &traverse,
            "memory_traverse",
            json!({"start_id": 1, "depth": 1})
        ),
        json!({"start_id": 1, "nodes": [], "edges": [], "truncated": false}),
    );
    assert!(!db_path.exists());

    // Seeding both sides of the row limit without loading an embedding model
    fs::File::create(&db_path).unwrap();
    assert_eq!(cli(&["stats"])["total_memories"], 0);
    let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "with recursive series(n) as (
                 values (1) union all select n + 1 from series where n < 252
             )
             insert into memories (id, content, summary, created_at, updated_at, type)
             select n, '', 'node ' || n, 0, 0, 'issue' from series;
             insert into memory_relations (from_id, to_id, kind)
             select 1, id, case when id <= 250 then 'link' else 'other' end from memories where id >= 2;
             insert into memory_relations (from_id, to_id, kind)
             select id, 1, 'link' from memories where id >= 3;",
        )
        .await
        .unwrap();

    let result = check(&neighbors, "memory_neighbors", json!({"id": 1}));
    assert_eq!(result["outgoing"].as_array().unwrap().len(), 250);
    assert_eq!(result["outgoing"][249]["id"], 251);
    assert_eq!(result["incoming"].as_array().unwrap().len(), 250);
    assert_eq!(result["outgoing_truncated"], true);
    assert_eq!(result["incoming_truncated"], false);
    let result = check(
        &["neighbors", "1", "--kind", "other"],
        "memory_neighbors",
        json!({"id": 1, "kind": "other"}),
    );
    assert_eq!(result["outgoing"][1]["id"], 252);
    assert_eq!(result["outgoing_truncated"], false);
    assert_eq!(result["incoming"], json!([]));

    for (kind, truncated) in [(None, true), (Some("link"), false)] {
        let mut args = traverse.to_vec();
        let mut params = json!({"start_id": 1, "depth": 1});
        if let Some(kind) = kind {
            args.extend(["--kind", kind]);
            params["kind"] = json!(kind);
        }
        let result = check(&args, "memory_traverse", params);
        assert_eq!(result["nodes"].as_array().unwrap().len(), 250);
        assert_eq!(result["nodes"][0]["id"], 1);
        assert_eq!(result["nodes"][249]["id"], 250);
        assert_eq!(result["edges"].as_array().unwrap().len(), 249);
        assert_eq!(result["truncated"], truncated);
    }
    server.shutdown();
}

#[tokio::test]
async fn cli_and_mcp_list_open_tasks_by_updated_at() {
    let root = tempfile::tempdir().unwrap();
    let project_path = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project_path).unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let db_path = fixture_db_path(&project_path, db_dir.path());
    let log = db_dir.path().join("list-order.log");
    let mut server = ServerProcess::start(&project_path, db_dir.path(), &log);
    server.initialize();
    let mut call = |name: &str, args| server.call_tool(&json!({}), name, args);

    // Seeding tied timestamps without loading an embedding model
    fs::File::create(&db_path).unwrap();
    let stats = call("memory_stats", json!({}));
    assert_eq!(stats["result"]["isError"], false, "{stats}");
    let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
    db.connect()
        .unwrap()
        .execute(
            "insert into memories (id, content, summary, created_at, updated_at, type, attrs)
             values (1, 'old task', 'old task', 1, 1, 'task', ?1),
                    (2, 'new task', 'new task', 2, 2, 'task', ?1),
                    (3, 'tied task', 'tied task', 2, 2, 'task', ?1),
                    (4, 'closed task', 'closed task', 3, 3, 'task', ?2)",
            [r#"{"status":"open"}"#, r#"{"status":"resolved"}"#],
        )
        .await
        .unwrap();
    let updated = call("memory_update", json!({"id": 1, "summary": "handoff"}));
    assert_eq!(updated["result"]["isError"], false, "{updated}");

    let mut list = |args| {
        let response = call("memory_list", args);
        assert_eq!(response["result"]["isError"], false, "{response}");
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("# "))
            .map(|header| {
                header
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<i64>()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let filter = json!({"memory_type": "task", "status": "open"});
    assert_eq!(list(filter.clone()), [3, 2, 1]);
    for include_content in [true, false] {
        let mut args = filter.clone();
        args["include_content"] = json!(include_content);
        args["order_by"] = json!("updated_at");
        assert_eq!(list(args.clone()), [1, 3, 2]);
        args["limit"] = json!(1);
        args["offset"] = json!(1);
        assert_eq!(list(args), [3]);
    }

    let output = fixture_command(env!("CARGO_BIN_EXE_memlite"))
        .args([
            "tool",
            "list",
            "--format",
            "json",
            "--order-by",
            "updated_at",
        ])
        .args(["--memory-type", "task", "--status", "open"])
        .arg("--project-path")
        .arg(&project_path)
        .arg("--db-dir")
        .arg(db_dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let ids: Vec<_> = rows.iter().map(|row| row["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [1, 3, 2]);
    server.shutdown();
}

#[test]
fn stdio_rejects_invalid_graph_bounds_and_enums_with_or_without_database() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();

    for modern in [false, true] {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let db_path = fixture_db_path(&project, db_dir.path());
        let log = db_dir.path().join("graph-validation.log");
        let mut server = ServerProcess::start(&project, db_dir.path(), &log);
        let meta = server.initialize_mode(modern);
        for present in [false, true] {
            if present {
                fs::File::create(&db_path).unwrap();
                let stats = server.call_tool(&meta, "memory_stats", json!({}));
                assert!(stats["result"]["content"][0]["text"].is_string(), "{stats}");
                assert_ne!(stats["result"]["isError"], true, "{stats}");
            }
            for (tool, field, upper, args) in [
                ("memory_traverse", "depth", 5, json!({"start_id": 1})),
                (
                    "memory_path",
                    "max_hops",
                    10,
                    json!({"from_id": 1, "to_id": 2}),
                ),
                ("memory_hubs", "top_n", 50, json!({})),
            ] {
                for bound in [0, 1, upper, upper + 1] {
                    let mut args = args.clone();
                    args[field] = json!(bound);
                    let response = server.call_tool(&meta, tool, args);
                    let result = &response["result"];
                    let text = result["content"][0]["text"].as_str().unwrap();
                    if (1..=upper).contains(&bound) {
                        assert_ne!(result["isError"], true, "{response}");
                    } else {
                        assert_eq!(result["isError"], true, "{response}");
                        assert!(
                            text.contains(&format!("{field} must be between 1 and {upper}")),
                            "{response}"
                        );
                    }
                }
            }
            for (tool, args) in [
                (
                    "memory_traverse",
                    json!({"start_id": 1, "direction": "sideways"}),
                ),
                ("memory_list", json!({"memory_type": "invalid"})),
                ("memory_list", json!({"status": "invalid"})),
                ("memory_list", json!({"order_by": "invalid"})),
            ] {
                let response = server.call_tool(&meta, tool, args);
                assert_eq!(response["result"]["isError"], true, "{response}");
                let text = response["result"]["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("unknown variant"), "{response}");
            }
            assert_eq!(db_path.try_exists().unwrap(), present);
        }
        server.shutdown();
    }
}

#[tokio::test]
async fn stdio_rejects_unknown_arguments_without_changing_attrs() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    for modern in [false, true] {
        let db_dir = tempfile::tempdir_in("/tmp").unwrap();
        let db_path = fixture_db_path(&project, db_dir.path());
        let log = db_dir.path().join("validation.log");
        let mut server = ServerProcess::start(&project, db_dir.path(), &log);
        let meta = server.initialize_mode(modern);
        let mut call = |name: &str, arguments: Value| server.call_tool(&meta, name, arguments);

        // Initializing the schema and seeding old metadata without model inference
        fs::File::create(&db_path).unwrap();
        let stats = call("memory_stats", json!({}));
        assert!(stats["result"]["content"][0]["text"].is_string(), "{stats}");
        let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
        db.connect()
            .unwrap()
            .execute(
                "insert into memories (content, summary, created_at, updated_at, type, attrs)
                 values ('fixture content', 'fixture summary', 1, 1, 'issue', ?)",
                [r#"{"status":"open","severity":"high","priority":"urgent","legacy":true}"#],
            )
            .await
            .unwrap();

        let list = json!({"ids": [1]});
        let before = call("memory_list", list.clone());
        let text = before["result"]["content"][0]["text"].as_str().unwrap();
        for attr in ["status=open", "severity=high", "priority=urgent"] {
            assert!(text.contains(attr), "{before}");
        }
        for (tool, input, key) in [
            ("memory_list", json!({"id": 1}), "id"),
            (
                "memory_update",
                json!({"id": 1, "attrs": {"stauts": "resolved"}}),
                "stauts",
            ),
            (
                "memory_store",
                json!({"items": [{"content": "", "summary": "fixture", "memory_type": "issue", "tagz": []}]}),
                "tagz",
            ),
            (
                "memory_store",
                json!({"items": [{"content": "", "summary": "fixture", "memory_type": "issue", "attrs": {"stauts": "open"}}]}),
                "stauts",
            ),
        ] {
            let response = call(tool, input);
            assert_eq!(response["result"]["isError"], true, "{response}");
            assert!(
                response["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("unknown field `{key}`")),
                "{response}"
            );
        }
        assert_eq!(call("memory_list", list.clone()), before);

        let cleared = call("memory_update", json!({"id": 1, "attrs": {}}));
        assert!(
            cleared["result"]["content"][0]["text"].is_string()
                && cleared["result"]["isError"] != true,
            "{cleared}"
        );
        let after = call("memory_list", list);
        assert_eq!(after["result"]["isError"], false, "{after}");
        let text = after["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("fixture content"), "{after}");
        for attr in ["status=", "severity=", "priority="] {
            assert!(!text.contains(attr), "{after}");
        }
        server.shutdown();
    }
}

#[test]
fn rejected_project_exits_without_stdin_eof() {
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("rejected.log");
    let mut server = ServerProcess::start(Path::new("/"), db_dir.path(), &log);
    server.begin_initialize(json!({}));
    let message = server.receive();
    assert_eq!(message["method"], "notifications/message", "{message}");
    assert!(
        message["params"]["data"]
            .as_str()
            .unwrap()
            .contains("filesystem root"),
        "{message}"
    );
    assert_eq!(server.wait_for_exit().code(), Some(1));
}

#[test]
fn shutdown_removes_socket_and_allows_restart() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log = db_dir.path().join("shutdown.log");
    let socket = db_dir.path().join("worker.sock");
    let lock = db_dir.path().join("worker.lock");

    for _ in 0..2 {
        let mut server = ServerProcess::start(project.path(), db_dir.path(), &log);
        server.initialize();
        assert!(socket.exists());
        assert!(lock.exists());

        server.shutdown();
        assert!(!socket.exists(), "worker left its socket after shutdown");
        assert!(lock.exists(), "removing lock path breaks election safety");
    }

    let path = db_dir.path().to_path_buf();
    db_dir.close().unwrap();
    assert!(!path.exists(), "test left its database directory behind");
}

#[test]
fn proxies_share_worker_and_promote_after_worker_exit() {
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir_in("/tmp").unwrap();
    let log_a = db_dir.path().join("a.log");
    let log_b = db_dir.path().join("b.log");

    let mut first = ServerProcess::start(project_a.path(), db_dir.path(), &log_a);
    first.initialize();
    let mut second = ServerProcess::start(project_b.path(), db_dir.path(), &log_b);
    second.initialize();
    let is_successful_stats = |response: &Value| {
        response["result"]["isError"] == false
            && response["result"]["content"][0]["text"].is_string()
    };
    let stats = second.request(json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "memory_stats", "arguments": {}}
    }));
    assert!(is_successful_stats(&stats), "{stats}");

    let first_log = fs::read_to_string(&log_a).unwrap();
    let second_log = fs::read_to_string(&log_b).unwrap();
    assert_eq!(first_log.matches("shared worker elected").count(), 1);
    assert_eq!(first_log.matches("shared project opened").count(), 2);
    assert_eq!(second_log.matches("shared worker elected").count(), 0);
    assert_eq!(second_log.matches("shared project opened").count(), 0);

    first.kill();
    let mut response = Value::Null;
    for id in 10..15 {
        response = second.request(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "memory_stats", "arguments": {} }
        }));
        if is_successful_stats(&response) {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert!(
        is_successful_stats(&response),
        "proxy never recovered after worker exit: {response}"
    );

    let second_log = fs::read_to_string(&log_b).unwrap();
    assert_eq!(second_log.matches("shared worker elected").count(), 1);
    let database_count = fs::read_dir(db_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "db")
        })
        .count();
    assert_eq!(database_count, 0, "read-only sessions created databases");
}
