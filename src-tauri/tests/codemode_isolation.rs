//! #759: exercise the shipped gateway/worker boundary, not an in-process Boa harness.
use conduit_lib::http_client::{RequestHeaderExt as _, ResponseResultExt as _};

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use conduit_lib::registry::{self, Registry};
use serde_json::{json, Value};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Gateway {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Value>,
    reader: Option<std::thread::JoinHandle<()>>,
    dir: PathBuf,
    next_id: u64,
    http_port: Option<u16>,
}

impl Gateway {
    fn start() -> Self {
        Self::configured(|_, _| {}, None)
    }

    fn configured(configure: impl FnOnce(&mut Registry, &Path), http_token: Option<&str>) -> Self {
        Self::configured_with_code_mode(configure, http_token, true)
    }

    fn configured_with_code_mode(
        configure: impl FnOnce(&mut Registry, &Path),
        http_token: Option<&str>,
        force_code_mode: bool,
    ) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "toolport-759-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut reg = Registry::default();
        configure(&mut reg, &dir);
        registry::save_to(&dir.join("registry.json"), &reg).unwrap();
        // Allow a cross-compiled harness to run in a VM whose paths differ from
        // the build host. Native cargo test keeps using Cargo's exact binary.
        let gateway_binary = std::env::var_os("TOOLPORT_TEST_GATEWAY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_toolport-gateway").into());
        // Reuse the immutable build artifact. Copying executables while other
        // tests spawn processes can leave inherited write handles (ETXTBSY).
        // The registry and data directory still belong to this fixture alone.
        let mut command = Command::new(gateway_binary);
        command
            .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
            .env("TOOLPORT_DATA_DIR", &dir)
            .env("TOOLPORT_CLIENT_ID", "code-mode-isolation-test")
            .env_remove("TOOLPORT_CODE_MODE")
            .env_remove("CONDUIT_CODE_MODE")
            .env("TOOLPORT_RESULT_BUDGET", "49152")
            .env_remove("TOOLPORT_HTTP")
            .env_remove("CONDUIT_HTTP")
            .env_remove("TOOLPORT_HTTP_TOKEN")
            .env_remove("CONDUIT_HTTP_TOKEN")
            .env_remove("TOOLPORT_PROFILE")
            .env_remove("CONDUIT_PROFILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if force_code_mode {
            command.env("TOOLPORT_CODE_MODE", "1");
        }
        let http_port = http_token.map(|_| {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().port()
        });
        if let Some(port) = http_port {
            command
                .arg("--http")
                .arg(port.to_string())
                .env("TOOLPORT_HTTP_HOST", "127.0.0.1");
        }
        let mut child = command.spawn().expect("start gateway");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        let mut gateway = Self {
            child,
            stdin,
            replies,
            reader: Some(reader),
            dir,
            next_id: 0,
            http_port,
        };
        if let (Some(port), Some(token)) = (http_port, http_token) {
            let deadline = Instant::now() + Duration::from_secs(20);
            let agent = conduit_lib::http_client::agent();
            loop {
                assert!(
                    gateway.child.try_wait().unwrap().is_none(),
                    "HTTP gateway exited"
                );
                // Wait for the authenticated gateway response before sending
                // scripts: a successful TCP connect alone can report readiness
                // before this child has actually bound its HTTP listener.
                let ready = agent
                    .get(&format!("http://127.0.0.1:{port}/"))
                    .config()
                    .timeout_global(Some(Duration::from_millis(500)))
                    .build()
                    .set_header("Authorization", &format!("Bearer {token}"))
                    .call()
                    .retain_status_body()
                    .ok()
                    .and_then(|response| response.into_body().read_to_string().ok())
                    .is_some_and(|body| body.starts_with("Toolport gateway (HTTP mode)."));
                if ready {
                    return gateway;
                }
                assert!(Instant::now() < deadline, "HTTP gateway failed to listen");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        let initialized = gateway.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "isolation-test", "version": "1" }
            }),
        );
        assert!(
            initialized.get("result").is_some(),
            "initialize: {initialized}"
        );
        gateway
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        serde_json::to_writer(&mut self.stdin, &request).unwrap();
        writeln!(&mut self.stdin).unwrap();
        self.stdin.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(75);
        loop {
            let reply = self
                .replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("gateway must answer without exiting or hanging");
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn run(&mut self, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({ "name": "toolport_run_script", "arguments": arguments }),
        );
        assert!(
            response["result"].is_object(),
            "code mode RPC failed: {response}"
        );
        response["result"].clone()
    }

    fn assert_alive(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "parent gateway exited"
        );
        let response = self.request(
            "tools/call",
            json!({ "name": "toolport_status", "arguments": {} }),
        );
        assert_ne!(
            response["result"]["isError"], true,
            "status failed: {response}"
        );
        assert!(
            response["result"].is_object(),
            "missing status response: {response}"
        );
    }

    fn http_call(&self, token: &str, name: &str, args: Value) -> Value {
        let agent = conduit_lib::http_client::agent();
        let response = agent
            .post(&format!(
                "http://127.0.0.1:{}/{name}",
                self.http_port.unwrap()
            ))
            .config()
            .timeout_global(Some(Duration::from_secs(75)))
            .build()
            .set_header("Authorization", &format!("Bearer {token}"))
            .send_json(args)
            .retain_status_body();
        let response = match response {
            Ok(response) | Err(conduit_lib::http_client::Error::Status(_, response)) => response,
            Err(error) => panic!("HTTP gateway failed: {error}"),
        };
        response
            .into_body()
            .with_config()
            .limit(u64::MAX)
            .read_json()
            .expect("JSON HTTP result")
    }

    /// Wait until the lazy fixture server has published `tool`. A call that
    /// arrives during its first connect gets "try again shortly" after a short
    /// bound, and a busy Windows runner can take longer than that to start the
    /// mock. Searching starts the server without running a downstream tool,
    /// so transcripts and rate limits stay untouched.
    fn wait_for_tool(&mut self, http_token: Option<&str>, tool: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let args = json!({ "query": tool });
            let found = match http_token {
                Some(token) => self.http_call(token, "toolport_search_tools", args),
                None => self.request(
                    "tools/call",
                    json!({ "name": "toolport_search_tools", "arguments": args }),
                ),
            };
            let text = found.to_string();
            if !text.contains("No tools matched") && text.contains(tool) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "fixture server never published {tool}: {found}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn audit(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The audit log, polled until `ready` holds or a short deadline passes.
    ///
    /// The gateway now queues audit lines on a background writer (P1.6), so a row
    /// can land up to one flush interval (250 ms) after the response that produced
    /// it. Tests that read the file the instant a call returns must tolerate that.
    fn audit_until(&self, mut ready: impl FnMut(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let entries = self.audit();
            if ready(&entries) || Instant::now() >= deadline {
                return entries;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The default stdio path is an adapter. Killing it does not kill its
        // detached host daemon, so stop that fixture daemon before removing the
        // descriptor that identifies it. On Windows the daemon can retain an
        // inherited pipe handle, so joining the reader first waits for idle exit.
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("daemon-") || !name.ends_with(".json") {
                    continue;
                }
                let Some(descriptor) = conduit_lib::daemon::read_descriptor(&entry.path()) else {
                    continue;
                };
                let _ = conduit_lib::daemon::request_shutdown_if_idle(&descriptor);
                let deadline = Instant::now() + Duration::from_secs(3);
                while conduit_lib::gateway_publish::pid_is_running(descriptor.pid)
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if conduit_lib::gateway_publish::pid_is_running(descriptor.pid) {
                    #[cfg(unix)]
                    let _ = Command::new("kill")
                        .args(["-TERM", &descriptor.pid.to_string()])
                        .status();
                    #[cfg(windows)]
                    let _ = Command::new("taskkill")
                        .args(["/PID", &descriptor.pid.to_string(), "/F"])
                        .status();
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn fixture_stops_its_daemon_before_joining_the_pipe_reader() {
    use std::sync::{atomic::AtomicBool, Arc};

    let mut gateway = Gateway::start();
    let dir = gateway.dir.clone();
    let descriptor = std::fs::read_dir(&gateway.dir)
        .unwrap()
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            (name.starts_with("daemon-") && name.ends_with(".json"))
                .then(|| conduit_lib::daemon::read_descriptor(&entry.path()))
                .flatten()
        })
        .expect("stdio adapter published its fixture daemon");
    let pid = descriptor.pid;
    let reader = gateway.reader.take().unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let reader_stopped = Arc::clone(&stopped);
    // Model a reader whose pipe stays open while the detached daemon lives.
    // This also exercises the Windows teardown order on Unix, without relying
    // on a race during OS pipe-handle inheritance to reproduce the delay.
    gateway.reader = Some(std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while conduit_lib::gateway_publish::pid_is_running(descriptor.pid) {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        reader_stopped.store(true, Ordering::Release);
    }));
    drop(gateway);
    reader.join().unwrap();
    assert!(
        stopped.load(Ordering::Acquire),
        "fixture must stop its daemon before waiting for pipe EOF"
    );
    assert!(!dir.exists(), "fixture data must be removed");
    assert!(
        !conduit_lib::gateway_publish::pid_is_running(pid),
        "fixture daemon must exit before cleanup finishes"
    );
}

#[test]
fn allocating_scripts_fail_without_killing_stdio_gateway() {
    let mut gateway = Gateway::start();
    let normal = gateway.run(json!({
        "script": "const buffer = new ArrayBuffer(32 * 1024 * 1024); return { answer: data.value + 1, bytes: buffer.byteLength };",
        "data": { "value": 41 }
    }));
    assert_eq!(normal["isError"], false, "normal script failed: {normal}");
    assert_eq!(normal["structuredContent"]["result"]["answer"], 42);
    assert_eq!(
        normal["structuredContent"]["result"]["bytes"],
        32 * 1024 * 1024
    );

    for validate in [false, true] {
        let failure = gateway.run(json!({
            "script": "const buffers = []; for (let i = 0; i < 32; i++) buffers.push(new ArrayBuffer(32 * 1024 * 1024)); return buffers.length;",
            "validate": validate
        }));
        assert_eq!(
            failure["isError"], true,
            "allocating script succeeded: {failure}"
        );
        let field = if validate {
            "toolportValidate"
        } else {
            "toolportScript"
        };
        let error = failure["structuredContent"][field]["error"]
            .as_str()
            .unwrap_or_default();
        assert!(error.contains("memory budget"), "wrong failure: {failure}");
        gateway.assert_alive();
        let recovery = gateway.run(json!({ "script": "return 7;" }));
        assert_eq!(recovery["isError"], false, "next worker failed: {recovery}");
    }
    let memory_failures = gateway.audit_until(|entries| {
        entries
            .iter()
            .filter(|entry| {
                entry["server"] == "toolport"
                    && entry["tool"] == "run_script"
                    && entry["failureKind"] == "memory_limit"
            })
            .count()
            == 2
    });
    assert_eq!(
        memory_failures
            .iter()
            .filter(|entry| entry["server"] == "toolport"
                && entry["tool"] == "run_script"
                && entry["failureKind"] == "memory_limit")
            .count(),
        2
    );
}

#[test]
fn script_error_text_cannot_impersonate_memory_exhaustion() {
    let mut gateway = Gateway::start();
    for (constructor, message) in [
        ("Error", "out of memory from a downstream service"),
        ("Error", "memory allocation failed in the remote tool"),
        (
            "RangeError",
            "invalid layout Layout { size: 33554432, align: 64 (1 << 6) } while allocating data block",
        ),
        ("Error", "code mode script exceeded its memory budget (512 MiB)"),
    ] {
        let failure = gateway.run(json!({
            "script": format!("toolport.checkpoint({{step:1}}); throw new {constructor}(data.message);"),
            "data": { "message": message }
        }));
        assert_eq!(failure["isError"], true, "{failure}");
        let metadata = &failure["structuredContent"]["toolportScript"];
        let error = metadata["error"].as_str().unwrap();
        assert!(error.ends_with(message), "script error was replaced: {failure}");
        assert!(
            !error.starts_with("code mode script exceeded its memory budget"),
            "script error was classified as an allocation failure: {failure}"
        );
        assert_eq!(metadata["checkpoint"]["step"], 1, "{failure}");
    }
    let run_scripts = gateway.audit_until(|entries| {
        entries
            .iter()
            .filter(|entry| entry["server"] == "toolport" && entry["tool"] == "run_script")
            .count()
            == 4
    });
    let failures: Vec<Value> = run_scripts
        .into_iter()
        .filter(|entry| entry["server"] == "toolport" && entry["tool"] == "run_script")
        .collect();
    assert_eq!(failures.len(), 4, "{failures:?}");
    assert!(
        failures
            .iter()
            .all(|entry| entry["failureKind"] == "script_exception"),
        "script text changed the audit category: {failures:?}"
    );
    for entry in &failures {
        assert!(entry.get("error").is_none(), "{entry}");
        let run_id = entry["runId"].as_str().expect("opaque run ID");
        assert_eq!(run_id.len(), 32, "{entry}");
        assert!(
            run_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{entry}"
        );
        let recorded = entry.to_string();
        for private_text in [
            "data.message",
            "out of memory from a downstream service",
            "memory allocation failed in the remote tool",
            "invalid layout Layout",
            "code mode script exceeded its memory budget",
        ] {
            assert!(!recorded.contains(private_text), "{entry}");
        }
    }
    gateway.assert_alive();
}

#[test]
fn stdio_rejects_oversized_source_data_input_and_schema() {
    use conduit_lib::codemode_worker::{MAX_SCHEMA_BYTES, MAX_SCRIPT_BYTES, MAX_VALUE_BYTES};
    let mut gateway = Gateway::start();
    for (arguments, expected) in [
        (
            json!({ "script": "x".repeat(MAX_SCRIPT_BYTES + 1) }),
            "source limit",
        ),
        (
            json!({ "script": "return 1;", "data": "x".repeat(MAX_VALUE_BYTES) }),
            "value limit",
        ),
        (
            json!({ "script": "return 1;", "input": { "x": "x".repeat(MAX_VALUE_BYTES) }, "inputSchema": { "type": "object" } }),
            "value limit",
        ),
        (
            json!({ "script": "return 1;", "input": {}, "inputSchema": { "description": "x".repeat(MAX_SCHEMA_BYTES) } }),
            "schema limit",
        ),
    ] {
        let result = gateway.run(arguments);
        assert_eq!(result["isError"], true, "payload was accepted: {result}");
        assert!(
            result.to_string().contains(expected),
            "wrong error: {result}"
        );
    }
    gateway.assert_alive();
}

fn mock_registry(reg: &mut Registry, dir: &Path) {
    let mock = PathBuf::from(
        std::env::var_os("TOOLPORT_TEST_MOCK")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_mock-mcp-server").into()),
    );
    let catalog = dir.join("tools.json");
    std::fs::write(&catalog, json!([
        {"name":"echo", "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}, "annotations":{"destructiveHint":false}},
        {"name":"delete_item", "inputSchema":{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"number"}}}, "annotations":{"destructiveHint":true}}
    ]).to_string()).unwrap();
    reg.servers.push(serde_json::from_value(json!({
        "id": "s", "name": "Fixture", "transport": "stdio", "command": mock, "enabled": true,
        "env": [
            { "key": "MOCK_MCP_TRANSCRIPT", "value": dir.join("downstream.jsonl"), "secret": false },
            { "key": "MOCK_MCP_TOOLS_FILE", "value": catalog, "secret": false }
        ]
    })).unwrap());
    reg.profiles[0].enabled_server_ids.push("s".into());
}

#[test]
fn host_calls_remain_ordered_and_completed_work_survives_worker_failure() {
    let mut gateway = Gateway::configured(mock_registry, None);
    gateway.wait_for_tool(None, "s__echo");
    let normal = gateway.run(json!({
        "script": "const r = await toolport.callAll(Array.from({ length: 8 }, (_, i) => ({ name: 's__echo', args: { text: String(i) } }))); toolport.checkpoint({ page: 8 }); throw new Error('stop');"
    }));
    assert_eq!(normal["isError"], true, "{normal}");
    let metadata = &normal["structuredContent"]["toolportScript"];
    assert_eq!(metadata["calls"], 8, "{normal}");
    assert_eq!(metadata["checkpoint"]["page"], 8);
    for (index, entry) in metadata["progress"].as_array().unwrap().iter().enumerate() {
        assert_eq!(entry["index"], index);
        assert_eq!(entry["name"], "s__echo");
        assert_eq!(entry["ok"], true);
    }
    assert_eq!(metadata["progress"].as_array().unwrap().len(), 8);
    let failure = gateway.run(json!({
        "script": "toolport.call('s__echo', {text: 'committed'}); toolport.checkpoint({ page: 1 }); const buffers = []; for (let i = 0; i < 32; i++) buffers.push(new ArrayBuffer(32 * 1024 * 1024)); return 1;"
    }));
    let metadata = &failure["structuredContent"]["toolportScript"];
    assert_eq!(failure["isError"], true, "{failure}");
    assert!(metadata["error"]
        .as_str()
        .unwrap()
        .contains("memory budget"));
    assert_eq!(metadata["progress"][0]["name"], "s__echo");
    assert_eq!(metadata["progress"][0]["ok"], true);
    assert_eq!(metadata["checkpoint"]["page"], 1);
    gateway.assert_alive();
}

/// `toolport.describe` crosses the worker boundary as its own frame, costs no call
/// budget and leaves the progress ledger empty, in execution and in a dry run.
#[test]
fn isolated_describe_returns_signature_and_schema() {
    let mut gateway = Gateway::configured(mock_registry, None);
    gateway.wait_for_tool(None, "s__echo");
    let script = "const d = toolport.describe(servers.s.echo); \
        const missing = toolport.describe('s__nope'); \
        toolport.checkpoint({ sig: d.signature, props: Object.keys(d.inputSchema.properties), missing }); \
        throw new Error('sig=' + d.signature);";
    for validate in [false, true] {
        let result = gateway.run(json!({ "script": script, "validate": validate }));
        let text = result.to_string();
        assert!(
            text.contains("servers.s.echo(args?: {text?: string}): ToolResult"),
            "validate={validate}: {text}"
        );
        if !validate {
            let metadata = &result["structuredContent"]["toolportScript"];
            assert_eq!(metadata["checkpoint"]["props"], json!(["text"]), "{result}");
            assert_eq!(metadata["checkpoint"]["missing"], Value::Null, "{result}");
            assert_eq!(metadata["calls"], 0, "{result}");
            assert_eq!(metadata["progress"], json!([]), "{result}");
        }
    }
    gateway.assert_alive();
}

/// A describe reply larger than one worker frame comes back to the script as an
/// error object for that call (name, size, limit); the script keeps running.
#[test]
fn isolated_oversized_describe_is_an_error_for_that_call_only() {
    let mut gateway = Gateway::configured(
        |reg, dir| {
            mock_registry(reg, dir);
            // About 6 MiB of enum literals (the signature) and 5 MiB of description
            // text (schema only): each fits, the reply with both does not.
            let values: Vec<String> = (0..6_000).map(|i| format!("{i:01024}")).collect();
            let tools = json!([
                {"name":"echo", "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}, "annotations":{"destructiveHint":false}},
                {"name":"big", "inputSchema":{"type":"object","properties":{
                    "mode":{"enum": values, "description": "d".repeat(5 * 1024 * 1024)}
                }}, "annotations":{"destructiveHint":false}}
            ]);
            std::fs::write(dir.join("tools.json"), tools.to_string()).unwrap();
        },
        None,
    );
    // The exact-name reply for `s__big` is trimmed; its sibling shows the server is up.
    gateway.wait_for_tool(None, "s__echo");
    let script = "const big = toolport.describe('s__big'); \
        const echo = toolport.describe(servers.s.echo); \
        toolport.checkpoint({ error: typeof big.error, name: big.name, size: big.size, limit: big.limit, echo: echo.signature }); \
        throw new Error('stop');";
    let result = gateway.run(json!({ "script": script }));
    let checkpoint = &result["structuredContent"]["toolportScript"]["checkpoint"];
    assert_eq!(checkpoint["error"], "string", "{checkpoint}");
    assert_eq!(checkpoint["name"], "s__big", "{checkpoint}");
    assert!(
        checkpoint["size"].as_u64().unwrap() > checkpoint["limit"].as_u64().unwrap(),
        "{checkpoint}"
    );
    assert_eq!(
        checkpoint["echo"], "servers.s.echo(args?: {text?: string}): ToolResult",
        "{checkpoint}"
    );
    gateway.assert_alive();
}

#[test]
fn isolated_host_calls_preserve_confirmation_pii_and_rate_limits() {
    let mut gateway = Gateway::configured(
        |reg, dir| {
            mock_registry(reg, dir);
            reg.set_safety_level(conduit_lib::registry::SafetyLevel::Ask);
            reg.pii_redaction = true;
            reg.team = Some(serde_json::from_value(json!({
            "serverUrl": "https://example.invalid", "teamId": "test", "role": "member",
            "rateLimits": [{ "id": "echo-cap", "window": "day", "maxCalls": 1, "tool": "s/echo" }]
        })).unwrap());
        },
        None,
    );
    gateway.wait_for_tool(None, "s__echo");
    let result = gateway.run(json!({ "script": "const a = toolport.call('s__echo', {text: 'ada@example.com'}); const b = toolport.call('s__echo', {text: 'second'}); const c = toolport.call('s__delete_item', {a:1,b:2}); return {a,b,c};" }));
    assert_eq!(result["isError"], false, "{result}");
    let values = &result["structuredContent"]["result"];
    assert_eq!(values["a"]["isError"], false, "{result}");
    assert!(
        !values["a"].to_string().contains("ada@example.com"),
        "{result}"
    );
    assert_eq!(values["b"]["isError"], true, "{result}");
    assert!(
        values["b"].to_string().to_lowercase().contains("limit"),
        "{result}"
    );
    assert_eq!(values["c"]["isError"], true, "{result}");
    assert!(
        values["c"]
            .to_string()
            .contains("approval service was unreachable"),
        "{result}"
    );
    let transcript = std::fs::read_to_string(gateway.dir.join("downstream.jsonl")).unwrap();
    let executed: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|req| req["method"] == "tools/call")
        .collect();
    assert_eq!(executed.len(), 1, "{executed:?}");
    assert_eq!(executed[0]["params"]["name"], "echo");
}

#[test]
fn isolated_host_call_cannot_skip_human_approval() {
    let mut gateway = Gateway::configured(
        |reg, dir| {
            mock_registry(reg, dir);
            reg.human_approval = true;
        },
        None,
    );
    gateway.wait_for_tool(None, "s__delete_item");
    let result =
        gateway.run(json!({ "script": "return toolport.call('s__delete_item', {a:1,b:2});" }));
    let value = &result["structuredContent"]["result"];
    assert_eq!(value["isError"], true, "{result}");
    assert!(value.to_string().contains("unreachable"), "{result}");
    let transcript = std::fs::read_to_string(gateway.dir.join("downstream.jsonl")).unwrap();
    assert!(!transcript
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .any(|req| req["method"] == "tools/call"));
    let audit = gateway.audit_until(|entries| {
        entries
            .iter()
            .any(|entry| entry["server"] == "s" && entry["decision"] == "unreachable")
    });
    assert!(audit
        .iter()
        .any(|entry| entry["server"] == "s" && entry["decision"] == "unreachable"));
}

#[test]
fn isolated_fetch_reads_parent_cache_and_oversized_output_fails_cleanly() {
    let mut gateway = Gateway::start();
    let shaped = gateway.run(json!({ "script": "return 'x'.repeat(100000);" }));
    let text = shaped["content"][0]["text"].as_str().unwrap();
    let cursor = text
        .split("\"cursor\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let fetched = gateway.run(json!({
        "script": "return toolport.fetchResult({cursor:data.cursor, offset:0, len:16});",
        "data": { "cursor": cursor }
    }));
    assert_eq!(fetched["isError"], false, "{fetched}");
    assert_eq!(
        fetched["structuredContent"]["result"]["isError"], false,
        "{fetched}"
    );
    assert!(fetched["structuredContent"]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("xxxxxxxx"));

    let result = gateway.run(
        json!({ "script": "toolport.checkpoint({page:2}); return 'x'.repeat(17 * 1024 * 1024);" }),
    );
    assert_eq!(result["isError"], true, "{result}");
    assert!(result.to_string().contains("IPC limit"), "{result}");
    assert!(!result.to_string().contains("memory budget"), "{result}");
    assert_eq!(
        result["structuredContent"]["toolportScript"]["checkpoint"]["page"],
        2
    );
    gateway.assert_alive();
}

#[test]
fn http_client_memory_failure_does_not_stop_other_clients_and_scope_stays_enforced() {
    let mut gateway = Gateway::configured(
        |reg, dir| {
            mock_registry(reg, dir);
            reg.profiles.push(
                serde_json::from_value(
                    json!({ "id": "empty", "name": "Empty", "enabledServerIds": [] }),
                )
                .unwrap(),
            );
            for (id, profile) in [("client-a", "Empty"), ("client-b", "Default")] {
                reg.http_clients.push(registry::HttpClient {
                    id: id.into(),
                    label: id.into(),
                    token_sha256: registry::sha256_hex(id),
                    profile: profile.into(),
                    unknown_fields: Default::default(),
                });
            }
        },
        Some("client-a"),
    );
    gateway.wait_for_tool(Some("client-b"), "s__echo");
    let failure = gateway.http_call("client-a", "toolport_run_script", json!({
        "script": "const buffers = []; for (let i = 0; i < 32; i++) buffers.push(new ArrayBuffer(32 * 1024 * 1024)); return 1;"
    }));
    assert!(failure.to_string().contains("memory budget"), "{failure}");
    assert!(gateway.child.try_wait().unwrap().is_none());
    let status = gateway.http_call("client-b", "toolport_status", json!({}));
    assert!(status.is_string(), "status failed: {status}");
    let scoped = gateway.http_call(
        "client-a",
        "toolport_run_script",
        json!({
            "script": "return toolport.call('s__echo', { text: 'denied' });"
        }),
    );
    assert!(scoped.to_string().contains("Unknown tool:"), "{scoped}");
    assert!(
        scoped.to_string().contains("toolport_search_tools"),
        "{scoped}"
    );
    let normal = gateway.http_call(
        "client-b",
        "toolport_run_script",
        json!({
            "script": "return toolport.call('s__echo', { text: 'allowed' });"
        }),
    );
    assert!(normal.to_string().contains("allowed"), "{normal}");
}

#[test]
fn code_mode_default_lists_and_executes_without_override() {
    let mut gateway = Gateway::configured_with_code_mode(|_, _| {}, None, false);
    let listed = gateway.request("tools/list", json!({}));
    assert!(listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "toolport_run_script"));
    let allowed = gateway.run(json!({"script": "return 42;"}));
    assert_eq!(allowed["isError"], false, "{allowed}");
    assert_eq!(allowed["structuredContent"]["result"], 42);
}

#[test]
fn code_mode_opt_out_is_hidden_and_refused_without_override() {
    let mut gateway =
        Gateway::configured_with_code_mode(|reg, _| reg.code_mode = false, None, false);
    let listed = gateway.request("tools/list", json!({}));
    assert!(!listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "toolport_run_script"));
    let refused = gateway.run(json!({"script": "return 42;"}));
    assert_eq!(refused["isError"], true);
    assert!(refused.to_string().contains("code mode is disabled"));
}

#[test]
fn code_mode_env_override_lists_and_executes_with_registry_off() {
    let mut gateway = Gateway::configured(|reg, _| reg.code_mode = false, None);
    let listed = gateway.request("tools/list", json!({}));
    assert!(listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "toolport_run_script"));
    let allowed = gateway.run(json!({"script": "return 42;"}));
    assert_eq!(allowed["isError"], false);
    assert_eq!(allowed["structuredContent"]["result"], 42);
}

#[test]
fn worker_allows_small_replacement_serialization_of_large_primitive() {
    let mut gateway = Gateway::start();
    let result = gateway
        .run(json!({"script":"JSON.stringify = () => '0'; return 'x'.repeat(16 * 1024 * 1024);"}));
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"]["result"], 0);
}
