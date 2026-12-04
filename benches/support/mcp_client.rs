use std::{
    io::{BufRead, BufReader, BufWriter, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

/// Calls MCP tools over newline-delimited JSON-RPC on a local child process.
pub(super) struct McpClient {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    pub(super) fn spawn(mut command: Command, project: &str, db_dir: &Path) -> Self {
        let mut child = command
            .args(["serve", "--project-path", project, "--db-dir"])
            .arg(db_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("could not spawn {command:?}: {error}"));
        let stdin = Some(BufWriter::new(child.stdin.take().unwrap()));
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        client.handshake();
        client
    }

    fn handshake(&mut self) {
        let initialize = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "bench", "version": "0.1.0"}
            }),
        );
        assert!(initialize.get("result").is_some(), "{initialize}");
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

        // Waiting for the asynchronous project initialization
        for _ in 0..50 {
            let ready = self.request(
                "tools/call",
                json!({"name": "memory_list", "arguments": {"limit": 1}}),
            );
            if ready.get("result").is_some() && ready["result"]["isError"] != true {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("memlite did not become ready within 5 s");
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        serde_json::to_writer(&mut *stdin, message).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "MCP stdout closed"
            );
            let response: Value = serde_json::from_str(&line).expect("invalid MCP JSON");
            if response["id"].as_u64() == Some(id) {
                return response;
            }
        }
    }

    pub(super) fn call_tool(&mut self, name: &str, args: Value) -> Value {
        let mut response = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert!(response.get("result").is_some(), "tool {name}: {response}");
        assert_ne!(
            response["result"]["isError"], true,
            "tool {name}: {response}"
        );
        response["result"].take()
    }

    pub(super) fn store_items(&mut self, items: &[Value]) -> Vec<i64> {
        let result = self.call_tool("memory_store", json!({"items": items}));
        let text = result["content"][0]["text"].as_str().unwrap();
        serde_toon::from_str::<Value>(text).unwrap()["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_i64().unwrap())
            .collect()
    }

    #[allow(dead_code)]
    pub(super) fn close(mut self) {
        self.stdin.take();
        for _ in 0..100 {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "memlite exited with {status}");
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("memlite did not exit after stdin closed");
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
