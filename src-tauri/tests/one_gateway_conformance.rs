//! Conformance harness for the verification matrix in
//! `docs/design/one-gateway-per-host.md`, tracked in issue #910.
//!
//! Every row of the matrix is a named case here, so the daemon phases land
//! against an executable checklist instead of a prose table. The mapping to the
//! plan's acceptance notes: the rendezvous rows are the cold-start and
//! partitioning cases below; the P2.3 lifecycle rows are the EOF and
//! stale-descriptor cases plus the crash/no-replay rows already pinned in
//! `tests/stdio_adapter.rs` and `tests/daemon_idle_exit.rs`; and the Phase 3
//! rows target behavior that does not exist yet.
//!
//! Phase 3 cases are `#[ignore]`d acceptance criteria rather than absent: they
//! run (and fail loudly) with `cargo test ... -- --ignored`, and the attribute
//! comes off in the same PR that lands the phase — the pattern
//! `tests/spec_conformance.rs` used while the dual-era work was in flight. The
//! case table with per-case commands lives in
//! `docs/design/one-gateway-per-host-plan.md`.
//!
//! Everything drives real processes: the real gateway binary in `--daemon` and
//! `--stdio-adapter` roles, the real rendezvous files, and the real
//! `mock-mcp-server` fixture as the downstream. Every wait is bounded, so a
//! case that hangs fails its own deadline rather than the CI job.
use conduit_lib::http_client::{RequestHeaderExt as _, ResponseResultExt as _};

mod discovery_support;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use conduit_lib::approval::{self, BrokerChallenge, BrokerProof, EndpointDescriptor};
use conduit_lib::daemon::{descriptor_path, election_lock_base};
use conduit_lib::registry::{self, EnvVar, FolderProfile, Profile, Registry, ServerEntry};
use conduit_lib::topology::CompatKey;
use serde_json::{json, Value};

/// The matrix races processes and then counts them, so the cases in this file
/// run one at a time. Cargo already serializes separate test binaries; this
/// lock covers the test threads inside this one.
static CASE_LOCK: Mutex<()> = Mutex::new(());

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Generous on purpose: a cold-start daemon on a loaded CI runner can take tens
/// of seconds to publish its descriptor, and the adapter blocks on that.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A scratch data directory per case, plus cleanup that kills every daemon the
/// case left a descriptor for. Daemons are detached process-group leaders, so
/// killing the adapters alone would leave them idling for the full grace.
struct Fixture {
    dirs: Vec<PathBuf>,
}

impl Fixture {
    fn new(tag: &str) -> (Self, PathBuf) {
        let dir = scratch_dir(tag);
        (
            Self {
                dirs: vec![dir.clone()],
            },
            dir,
        )
    }

    /// Add one more scratch directory to the same case (partitioning needs two).
    fn add(&mut self, tag: &str) -> PathBuf {
        let dir = scratch_dir(tag);
        self.dirs.push(dir.clone());
        dir
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for dir in &self.dirs {
            kill_daemons(dir);
            if std::thread::panicking() {
                if let Some(output) = std::env::var_os("TOOLPORT_TEST_FAILURE_LOG_DIR") {
                    let output = PathBuf::from(output).join(dir.file_name().unwrap());
                    let _ = std::fs::create_dir_all(&output);
                    if let Ok(entries) = std::fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.file_name().is_some_and(|name| name == "gateway.log")
                                || path.extension().is_some_and(|ext| ext == "jsonl")
                            {
                                let _ = std::fs::copy(&path, output.join(entry.file_name()));
                            }
                        }
                    }
                    eprintln!("conformance failure logs: {}", output.display());
                }
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct HttpProxyChild(Child);

impl Drop for HttpProxyChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "toolport-matrix-{tag}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch data dir");
    dir
}

/// One AI client session: a real `--stdio-adapter` process with a line-based
/// MCP client on its stdin/stdout. Server-initiated requests (the daemon asking
/// for `roots/list`) are answered by the reader thread, because this harness
/// is the whole client.
struct AdapterClient {
    child: Child,
    /// Shared with the reader thread, which answers the daemon's
    /// server-initiated requests on the same pipe. `None` means the client
    /// side closed: dropping the handle is what delivers EOF.
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    lines: mpsc::Receiver<String>,
    pending_notifications: Mutex<VecDeque<Value>>,
    next_id: i64,
    /// Whether `initialize` will declare the roots capability. Kept beside the
    /// reader thread that answers `roots/list`, so the two cannot disagree.
    declares_roots: bool,
    roots: Arc<Mutex<Vec<PathBuf>>>,
    roots_queries: Arc<AtomicUsize>,
    declares_elicitation: bool,
    elicitation_queries: Arc<AtomicUsize>,
    /// This client's data directory, for the gateway log a failure has to quote.
    dir: PathBuf,
    /// The adapter's stderr, captured rather than discarded: an adapter that exits
    /// answers nothing on stdout, and its own lines are the only place that says why.
    stderr: Arc<Mutex<String>>,
}

#[derive(Default)]
struct AdapterOptions<'a> {
    /// Exercise the registry-selected role with no explicit gateway flag.
    default_role: bool,
    /// Test-only startup publication control for the two notification rows.
    startup_catalog_servers: &'a [&'a str],
    topology_override: Option<&'a str>,
    client_id: Option<&'a str>,
    /// Named registry profile this client runs under (the per-principal row).
    profile: Option<&'a str>,
    /// Process cwd, which may differ from the client's declared MCP root.
    cwd: Option<&'a Path>,
    /// Idle grace the daemon inherits through the adapter's environment.
    grace_ms: Option<u64>,
    /// Project roots this client declares, for the `${ROOT}` rows.
    roots: Vec<PathBuf>,
    /// Whether this client can answer legacy form elicitation requests.
    elicitation: bool,
    /// The gateway executable the client launches, when not the test build's own
    /// (an installed copy a test can upgrade or remove).
    exe: Option<&'a Path>,
    /// The Toolport version the adapter and the daemon it starts pose as.
    build_version: Option<&'a str>,
}

fn spawn_adapter(dir: &Path, options: &AdapterOptions) -> AdapterClient {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let client_id = options
        .client_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("matrix-{index}"));
    discovery_support::select_full(dir, &client_id);
    spawn_configured_adapter(dir, options, &client_id)
}

fn spawn_configured_adapter(
    dir: &Path,
    options: &AdapterOptions,
    client_id: &str,
) -> AdapterClient {
    let mut command = Command::new(
        options
            .exe
            .unwrap_or(Path::new(env!("CARGO_BIN_EXE_toolport-gateway"))),
    );
    if !options.default_role {
        command.arg("--stdio-adapter");
    }
    command
        .env("TOOLPORT_DATA_DIR", dir)
        .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
        .env_remove("TOOLPORT_GATEWAY_TOPOLOGY")
        .env_remove("CONDUIT_GATEWAY_TOPOLOGY")
        .env("TOOLPORT_CLIENT_ID", client_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !options.startup_catalog_servers.is_empty() {
        command.env(
            "TOOLPORT_TEST_STARTUP_CATALOG_SERVERS",
            serde_json::to_string(options.startup_catalog_servers).unwrap(),
        );
    }
    if let Some(topology) = options.topology_override {
        command.env("TOOLPORT_GATEWAY_TOPOLOGY", topology);
    }
    if let Some(profile) = options.profile {
        command.env("TOOLPORT_PROFILE", profile);
    }
    if let Some(cwd) = options.cwd {
        command.current_dir(cwd);
    }
    if let Some(grace_ms) = options.grace_ms {
        command.env("TOOLPORT_DAEMON_IDLE_GRACE_MS", grace_ms.to_string());
    }
    if let Some(version) = options.build_version {
        command.env("TOOLPORT_TEST_BUILD_VERSION", version);
    }
    let mut child = command.spawn().expect("spawn the stdio adapter");
    let stdin = child.stdin.take().expect("adapter stdin");
    let stdout = child.stdout.take().expect("adapter stdout");
    let stderr = child.stderr.take().expect("adapter stderr");
    let stderr_text = Arc::new(Mutex::new(String::new()));
    {
        let stderr_text = Arc::clone(&stderr_text);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let Ok(mut text) = stderr_text.lock() else {
                    return;
                };
                text.push_str(&line);
                text.push('\n');
                // Keep the last 4 KiB, including when one line is longer than the
                // limit. Move to a UTF-8 boundary before trimming.
                if text.len() > 4 * 1024 {
                    let mut from = text.len() - 4 * 1024;
                    while !text.is_char_boundary(from) {
                        from += 1;
                    }
                    text.drain(..from);
                }
            }
        });
    }

    let roots = Arc::new(Mutex::new(options.roots.clone()));
    let roots_reader = Arc::clone(&roots);
    let declares_roots = !options.roots.is_empty();
    let roots_queries = Arc::new(AtomicUsize::new(0));
    let roots_queries_reader = Arc::clone(&roots_queries);
    let elicitation_queries = Arc::new(AtomicUsize::new(0));
    let elicitation_queries_reader = Arc::clone(&elicitation_queries);
    let stdin = Arc::new(Mutex::new(Some(stdin)));
    let responder = Arc::clone(&stdin);
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("method").is_some() && value.get("id").is_some() {
                let id = value["id"].clone();
                let reply = match value["method"].as_str() {
                    Some("roots/list") => {
                        roots_queries_reader.fetch_add(1, Ordering::Relaxed);
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "roots": roots_reader
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .map(|root| json!({
                                        "uri": file_uri(root),
                                        "name": "project",
                                    }))
                                    .collect::<Vec<_>>()
                            }
                        })
                    }
                    Some("elicitation/create") => {
                        elicitation_queries_reader.fetch_add(1, Ordering::Relaxed);
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "action": "accept",
                                "content": {"approved": true}
                            }
                        })
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": "harness client answers roots/list and elicitation/create only"
                        }
                    }),
                };
                if let Some(handle) = responder.lock().unwrap().as_mut() {
                    let _ = writeln!(handle, "{reply}");
                    let _ = handle.flush();
                }
                continue;
            }
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    AdapterClient {
        child,
        stdin,
        lines,
        pending_notifications: Mutex::new(VecDeque::new()),
        next_id: 0,
        declares_roots,
        roots,
        roots_queries,
        declares_elicitation: options.elicitation,
        elicitation_queries,
        dir: dir.to_path_buf(),
        stderr: stderr_text,
    }
}

/// The tail of the gateway log this suite's data directory collects. Both the
/// adapters and the daemon they rendezvous with append to it.
fn gateway_log_tail(dir: &Path) -> String {
    let log = std::fs::read_to_string(dir.join("gateway.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    format!(
        "gateway.log (last 20 lines):\n{}",
        if tail.trim().is_empty() {
            "<empty>"
        } else {
            &tail
        }
    )
}

/// The `file://` root URI form the gateway decodes back into a path.
fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .expect("absolute project root has a file URI")
        .to_string()
}

impl AdapterClient {
    fn set_roots(&mut self, roots: Vec<PathBuf>) {
        *self.roots.lock().unwrap() = roots;
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/roots/list_changed"
        }));
    }

    fn send(&mut self, message: Value) {
        let result = {
            let mut guard = self.stdin.lock().unwrap();
            let stdin = guard.as_mut().expect("adapter stdin still open");
            writeln!(stdin, "{message}").and_then(|()| stdin.flush())
        };
        result.unwrap_or_else(|error| {
            panic!(
                "could not write to the adapter ({error})\n{}",
                self.diagnostics()
            )
        });
    }

    fn next_message(&self) -> Value {
        let line = match self.lines.recv_timeout(RESPONSE_TIMEOUT) {
            Ok(line) => line,
            Err(error) => panic!(
                "no message before the deadline ({error})\n{}",
                self.diagnostics()
            ),
        };
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON ({e}): {line}"))
    }

    /// Everything a failure needs to explain itself: this adapter's stderr plus the
    /// gateway log the data directory collects. An adapter that exits mid-run
    /// answers nothing, so a bare \"no message\" panic says nothing about why.
    fn diagnostics(&self) -> String {
        let stderr = self
            .stderr
            .lock()
            .map(|text| text.trim().to_string())
            .unwrap_or_default();
        format!(
            "adapter stderr:\n{}\n{}",
            if stderr.is_empty() {
                "<empty>"
            } else {
                &stderr
            },
            gateway_log_tail(&self.dir)
        )
    }

    /// The response to `id`, skipping whatever notifications arrive first.
    fn response_to(&self, id: i64) -> Value {
        loop {
            let message = self.next_message();
            if message["id"] == id {
                return message;
            }
            assert!(
                message.get("method").is_some() && message.get("id").is_none(),
                "unexpected message before the answer to {id}: {message}\n{}",
                self.diagnostics()
            );
            self.pending_notifications
                .lock()
                .unwrap()
                .push_back(message);
        }
    }

    fn observed_message(&self, within: Duration) -> Option<Value> {
        if let Some(message) = self.pending_notifications.lock().unwrap().pop_front() {
            return Some(message);
        }
        let line = self.lines.recv_timeout(within).ok()?;
        Some(
            serde_json::from_str(&line)
                .unwrap_or_else(|error| panic!("invalid JSON ({error}): {line}")),
        )
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        self.response_to(id)
    }

    fn initialize(&mut self, name: &str) -> Value {
        let mut capabilities = serde_json::Map::new();
        if self.declares_roots {
            capabilities.insert("roots".to_string(), json!({}));
        }
        if self.declares_elicitation {
            capabilities.insert("elicitation".to_string(), json!({}));
        }
        let reply = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": capabilities,
                "clientInfo": { "name": name, "version": "1" }
            }),
        );
        assert!(reply.get("result").is_some(), "initialize failed: {reply}");
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        reply
    }

    fn tool_names(&mut self) -> Vec<String> {
        let reply = self.request("tools/list", json!({}));
        assert!(
            reply["result"]["tools"].is_array(),
            "tools/list did not return an array: {reply}"
        );
        reply["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_string))
            .collect()
    }

    /// Poll tools/list until some tool name matches.
    ///
    /// The daemon publishes its descriptor and serves immediately while its
    /// router builds on a background thread, so the first list can
    /// legitimately show only the gateway built-ins. A real client learns the
    /// finished catalog from notifications/tools/list_changed; a conformance
    /// case polls instead, bounded, so a catalog that never lands still fails
    /// the row rather than hanging it.
    fn wait_for_tool_where(
        &mut self,
        label: &str,
        matches: impl Fn(&str) -> bool,
        within: Duration,
    ) -> String {
        let deadline = Instant::now() + within;
        loop {
            let names = self.tool_names();
            if let Some(found) = names.iter().find(|name| matches(name.as_str())).cloned() {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "no tool matching {label} was exposed within {within:?}: {names:?}\n{}",
                self.diagnostics()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_tool(&mut self, suffix: &str, within: Duration) -> String {
        self.wait_for_tool_where(
            &format!("the suffix {suffix}"),
            |name| name.ends_with(suffix),
            within,
        )
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        assert!(
            reply.get("result").is_some(),
            "tools/call {name} failed: {reply}"
        );
        reply["result"].clone()
    }

    /// Close the client side of the stdio session (an AI client shutting down)
    /// without killing the adapter, so EOF cleanup can be observed.
    fn close_stdin(&mut self) {
        self.stdin.lock().unwrap().take();
    }

    fn wait_exit(&mut self, within: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().expect("adapter status") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the adapter did not exit within the deadline"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The next notification with this method, proving it reached this session.
    fn next_notification(&self, method: &str, within: Duration) -> Value {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .observed_message(remaining.max(Duration::from_millis(1)))
                .unwrap_or_else(|| {
                    panic!(
                        "no {method} notification before the deadline\n{}",
                        self.diagnostics()
                    )
                });
            if message.get("method").is_some() && message.get("id").is_none() {
                assert_eq!(
                    message["method"], method,
                    "expected a {method} notification, got another"
                );
                return message;
            }
        }
    }

    fn assert_no_notification(&self, within: Duration, label: &str) {
        if let Some(message) = self.observed_message(within) {
            panic!(
                "{label}: unexpected message {message}\n{}",
                self.diagnostics()
            );
        }
    }
}

impl Drop for AdapterClient {
    fn drop(&mut self) {
        self.stdin
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A downstream `mock-mcp-server` registry entry with a transcript, so cases
/// can count real downstream launches by counting `initialize` lines.
///
/// The transcript path is also passed as the one argument. `mock-mcp-server`
/// ignores argv, but the path puts this case's scratch directory into every
/// child's command line, which is what lets [`mock_child_process_count`] count
/// only the children this case launched. Without it the count is machine-wide
/// and a concurrent run in another worktree (or a leaked child from an earlier
/// test binary) shifts it out from under the delta assertion.
fn mock_server_entry(id: &str, transcript: &Path, cwd: Option<&str>) -> ServerEntry {
    ServerEntry {
        enabled: true,
        inherit_env: false,
        id: id.to_string(),
        name: format!("Mock {id}"),
        transport: "stdio".to_string(),
        command: Some(env!("CARGO_BIN_EXE_mock-mcp-server").to_string()),
        args: vec![transcript.display().to_string()],
        env: vec![EnvVar {
            key: "MOCK_MCP_TRANSCRIPT".to_string(),
            value: Some(transcript.display().to_string()),
            secret: false,
            unknown_fields: Default::default(),
        }],
        url: None,
        source: Some("manual".to_string()),
        disabled_tools: vec![],
        hide_prompts: false,
        prefer_modern: false,
        cwd: cwd.map(str::to_string),
        client_credentials: None,
        request_timeout_ms: None,
        initialize_timeout_ms: None,
        launch: None,
        unknown_fields: serde_json::Map::new(),
    }
}

/// [`mock_server_entry`] with `MOCK_MCP_WIRE_TRACE` set, so every child logs a
/// `started` event with its pid and working directory. A rooted launch-count
/// failure can then say which root an extra `initialize` came from (#925).
fn traced_mock_server_entry(
    id: &str,
    transcript: &Path,
    trace: &Path,
    cwd: Option<&str>,
) -> ServerEntry {
    let mut entry = mock_server_entry(id, transcript, cwd);
    entry.env.push(EnvVar {
        key: "MOCK_MCP_WIRE_TRACE".to_string(),
        value: Some(trace.display().to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    entry
}

/// The transcript and wire trace a rooted launch-count assertion prints.
fn launch_evidence(transcript: &Path, trace: &Path) -> String {
    format!(
        "transcript:\n{}\nwire trace:\n{}",
        std::fs::read_to_string(transcript).unwrap_or_default(),
        std::fs::read_to_string(trace).unwrap_or_default()
    )
}

fn profile(id: &str, enabled: &[&str]) -> Profile {
    Profile {
        id: id.to_string(),
        name: id.to_string(),
        enabled_server_ids: enabled.iter().map(|s| s.to_string()).collect(),
        tool_scope: std::collections::HashMap::new(),
        instructions: None,
        unknown_fields: Default::default(),
    }
}

fn write_registry(dir: &Path, servers: Vec<ServerEntry>, profiles: Vec<Profile>) {
    let mut registry_value = Registry::default();
    // Registry::default() runs lazy discovery, where tools/list serves only
    // the gateway's meta-tools. The matrix rows are full-catalog rows, so the
    // fixture opts out the way a user's full-discovery install would.
    registry_value.set_lazy_discovery(false);
    // The active default profile gates what a session sees, and it starts
    // empty, so every fixture server must be enabled there or tools/list
    // answers with only the gateway's built-ins. Scoped profiles opt in to
    // their own subsets via TOOLPORT_PROFILE.
    let server_ids: Vec<String> = servers.iter().map(|s| s.id.clone()).collect();
    registry_value.servers = servers;
    if let Some(active) = registry_value.active_profile_id.clone() {
        if let Some(profile) = registry_value.profiles.iter_mut().find(|p| p.id == active) {
            profile.enabled_server_ids = server_ids;
        }
    }
    if !profiles.is_empty() {
        registry_value.profiles = profiles;
    }
    registry::save_to(&dir.join("registry.json"), &registry_value).expect("write registry");
}

fn approval_broker(
    dir: &Path,
    expected_server: &str,
    expected_tool: &str,
) -> std::thread::JoinHandle<()> {
    let serving = approval_broker_serving(dir, expected_server, 1);
    let expected_tool = expected_tool.to_string();
    std::thread::spawn(move || {
        assert_eq!(
            serving.join().expect("approval broker"),
            vec![expected_tool]
        );
    })
}

/// Approve `count` requests for `expected_server`, one connection at a time, and
/// return the tools that were approved in arrival order.
fn approval_broker_serving(
    dir: &Path,
    expected_server: &str,
    count: usize,
) -> std::thread::JoinHandle<Vec<String>> {
    let listener = TcpListener::bind("127.0.0.1:0").expect("approval listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let token = "matrix-approval-token".to_string();
    let descriptor = EndpointDescriptor {
        endpoint: listener.local_addr().unwrap().to_string(),
        unix_endpoint: None,
        token: token.clone(),
    };
    std::fs::write(
        dir.join(approval::ENDPOINT_FILE),
        serde_json::to_vec(&descriptor).unwrap(),
    )
    .expect("approval descriptor");
    let expected_server = expected_server.to_string();
    std::thread::spawn(move || {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let mut approved = Vec::new();
        while approved.len() < count {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // BSD may inherit nonblocking mode from the listener.
                    stream
                        .set_nonblocking(false)
                        .expect("blocking approval socket");
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("approval challenge");
                    let challenge: BrokerChallenge =
                        serde_json::from_str(&line).expect("valid challenge");
                    let proof = BrokerProof {
                        toolport_approval_proof: approval::challenge_proof(
                            &token,
                            &challenge.toolport_approval_challenge,
                        ),
                    };
                    writeln!(stream, "{}", serde_json::to_string(&proof).unwrap())
                        .expect("approval proof");
                    line.clear();
                    reader.read_line(&mut line).expect("approval request");
                    let request: approval::ApprovalRequest =
                        serde_json::from_str(&line).expect("valid approval request");
                    assert_eq!(request.server, expected_server);
                    writeln!(stream, "\"approved\"").expect("approval decision");
                    approved.push(request.tool);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no approval request");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("approval accept failed: {error}"),
            }
        }
        approved
    })
}

// ---------------------------------------------------------------------------
// Daemon observation
// ---------------------------------------------------------------------------

fn descriptor_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "json")
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("daemon-"))
        })
        .collect();
    paths.sort();
    paths
}

fn read_descriptor(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn first_descriptor(dir: &Path) -> Option<Value> {
    descriptor_files(dir)
        .iter()
        .find_map(|p| read_descriptor(p))
}

fn wait_for_descriptor(dir: &Path, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        if let Some(descriptor) = first_descriptor(dir) {
            return descriptor;
        }
        assert!(
            Instant::now() < deadline,
            "no daemon descriptor within the deadline"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A JSON-RPC response body, whether the server answered with `application/json`
/// or a one-shot `text/event-stream` frame (mirrors `tests/daemon_cold_start.rs`).
fn json_body(response: ureq::http::Response<ureq::Body>) -> Value {
    let content_type = response
        .headers()
        .get("Content-Type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = response
        .into_body()
        .read_to_string()
        .expect("response body");
    if content_type.contains("text/event-stream") {
        body.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .and_then(|line| serde_json::from_str(line).ok())
            .unwrap_or_else(|| panic!("no JSON-RPC payload in SSE body: {body:?}"))
    } else {
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("invalid JSON body ({e}): {body:?}"))
    }
}

/// The authenticated identity handshake. `Err` covers transport failure, HTTP
/// errors, and a wrong bearer alike: from a caller's point of view none of them
/// is a daemon it may talk to.
fn probe_identity(endpoint: &str, token: &str) -> Result<Value, String> {
    let response = conduit_lib::http_client::agent()
        .get(&format!("http://{endpoint}/host/identity"))
        .set_header("Authorization", &format!("Bearer {token}"))
        .config()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()
        .retain_status_body()
        .map_err(|e| format!("identity probe failed: {e}"))?;
    Ok(json_body(response))
}

/// The compat domain a gateway process computes for this data directory: the
/// build version plus the directory exactly as the environment spells it (the
/// gateway never canonicalizes). The descriptor filename follows from it, so
/// cases that plant a descriptor use the gateway's own path computation.
fn compat_for(dir: &Path) -> CompatKey {
    CompatKey::new(env!("CARGO_PKG_VERSION"), dir.display().to_string())
}

/// Live daemons started for `dir`. The daemon inherits `TOOLPORT_DATA_DIR` from
/// the adapter that spawned it, so scoping the count to that value keeps a
/// concurrent suite in another worktree, or a leaked daemon from an earlier
/// binary, from shifting a case's delta assertion.
#[cfg(target_os = "linux")]
fn daemon_process_count(dir: &Path) -> usize {
    fixture_daemon_rows(dir).len()
}

/// Whether `pid` was started with `TOOLPORT_DATA_DIR` set to exactly `dir`. The
/// daemon is spawned with the adapter's environment, so this is what pins a
/// process to this case's fixture rather than any other run's.
#[cfg(target_os = "linux")]
fn process_data_dir_is(pid: u32, dir: &Path) -> bool {
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let wanted = format!("TOOLPORT_DATA_DIR={}", dir.display());
    environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == wanted.as_bytes())
}

/// Live `--daemon` processes whose environment names this case's data dir.
#[cfg(target_os = "linux")]
fn fixture_daemon_rows(dir: &Path) -> Vec<(u32, String)> {
    process_rows()
        .into_iter()
        .filter(|(pid, command)| {
            command.contains("toolport-gateway")
                && command.contains("--daemon")
                && process_data_dir_is(*pid, dir)
        })
        .collect()
}

/// Daemon process-table lines for `dir`, for the panic message a failed
/// election writes.
#[cfg(target_os = "linux")]
fn daemon_process_report(dir: &Path) -> Vec<String> {
    fixture_daemon_rows(dir)
        .into_iter()
        .map(|(pid, command)| format!("pid={pid} command={command}"))
        .collect()
}

/// Platforms without `/proc` cannot scope by environment, so the report stays
/// machine-wide as it was before.
#[cfg(not(target_os = "linux"))]
fn daemon_process_report(_dir: &Path) -> Vec<String> {
    process_report("--daemon")
}

/// Pids paired with their command lines, for a `/proc` lookup of the
/// environment each was started with.
#[cfg(target_os = "linux")]
fn process_rows() -> Vec<(u32, String)> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, command.trim_start().to_string()))
        })
        .collect()
}

/// Live daemon processes for this build. Platforms without `/proc` keep the
/// machine-wide count as it was before; Linux scopes it to `dir`.
#[cfg(not(target_os = "linux"))]
fn daemon_process_count(_dir: &Path) -> usize {
    process_command_lines()
        .iter()
        .filter(|line| line.contains("toolport-gateway") && line.contains("--daemon"))
        .count()
}

/// Live `mock-mcp-server` children launched for THIS case, recognized by the
/// scratch directory in their command line (see [`mock_server_entry`]).
///
/// Counting every `mock-mcp-server` on the machine also sees children from a
/// concurrent run in another worktree and children leaked by an earlier test
/// binary that are still exiting. A delta assertion on that count then fails
/// for processes the case never launched, which is what made the pooling rows
/// flake under load.
fn mock_child_process_count(dir: &Path) -> usize {
    let needle = dir.to_string_lossy();
    process_command_lines()
        .iter()
        .filter(|line| line.contains("mock-mcp-server") && line.contains(needle.as_ref()))
        .count()
}

/// Full process-table lines (pid, parent, age, command) matching `needle`.
/// A process-count assertion that fails on a loaded runner is evidence about
/// a race, so its panic message carries every matching process: which ones,
/// whose children, how old, with which full command line.
#[cfg(unix)]
fn process_report(needle: &str) -> Vec<String> {
    let output = Command::new("ps")
        .args(["-ww", "-axo", "pid=,ppid=,etime=,command="])
        .output()
        .expect("run ps for the process report");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_string)
        .collect()
}

#[cfg(windows)]
fn process_report(needle: &str) -> Vec<String> {
    let script = format!(
        "Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -like '*{needle}*' }} | \
         ForEach-Object {{ \"pid=$($_.ProcessId) ppid=$($_.ParentProcessId) created=$($_.CreationDate) command=$($_.CommandLine)\" }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .expect("run powershell for the process report");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
fn process_command_lines() -> Vec<String> {
    // `-ww` is load-bearing, not cosmetic: without it `ps` truncates the command
    // to the inherited `COLUMNS` width, which cuts the scratch directory off the
    // tail of `mock-mcp-server <data-dir>/downstream.jsonl`. The per-case child
    // count then reads zero and the pooling rows flake on any machine whose
    // environment exports COLUMNS (a terminal, a CI runner). `process_report`
    // already asks for unlimited width for the same reason.
    let output = Command::new("ps")
        .args(["-ww", "-axo", "command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(windows)]
fn process_command_lines() -> Vec<String> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_Process | Where-Object { $_.CommandLine } | ForEach-Object { $_.CommandLine }",
        ])
        .output()
        .expect("run powershell for process command lines");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// Regression: the process table is machine-wide, so a per-case count is only
/// right when the case's scratch directory survives into the `ps` output. `ps`
/// clips `command=` to the inherited `COLUMNS` width, so a probe whose marker
/// sits at the end of a long command line must still be visible.
#[cfg(unix)]
#[test]
fn process_command_lines_are_not_truncated_by_columns() {
    // Serialized with the matrix rows so the global COLUMNS set below cannot race
    // a case that is counting processes.
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var_os("COLUMNS");
    struct RestoreColumns(Option<std::ffi::OsString>);
    impl Drop for RestoreColumns {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("COLUMNS", value),
                None => std::env::remove_var("COLUMNS"),
            }
        }
    }
    // Restore even on failure, so a regression cannot leak the narrow width.
    let _restore = RestoreColumns(previous);
    std::env::set_var("COLUMNS", "40");

    let marker = format!(
        "toolport-columns-probe-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let pad = "x".repeat(240);
    // `read` is a shell builtin, so the shell stays in the process table with
    // this exact argv. A `sh -c "sleep 30"` probe execs the lone command
    // instead, and the kernel replaces the argv with `sleep 30`, dropping the
    // marker. bash does that exec (it is macOS `/bin/sh`), dash does not (it is
    // the Linux CI `/bin/sh`), so the exec version only tested the width on
    // Linux. stdin stays open in the guard below, so `read` blocks until the
    // probe is killed.
    let child = Command::new("sh")
        .arg("-c")
        .arg("read _line")
        .arg(&pad)
        .arg(&marker)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn a long-command probe");
    struct ProbeGuard(std::process::Child);
    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _probe = ProbeGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if process_command_lines()
            .iter()
            .any(|line| line.contains(marker.as_str()))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "COLUMNS truncated the probe's long command line out of the process table"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill_daemons(dir: &Path) {
    for path in descriptor_files(dir) {
        let Some(descriptor) = read_descriptor(&path) else {
            continue;
        };
        let Some(pid) = descriptor["pid"].as_u64() else {
            continue;
        };
        #[cfg(unix)]
        let _ = Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Windows reuses a pid within seconds, so a descriptor left by a daemon that already
        // ended could name another test's process. Only a listening endpoint proves it's ours.
        #[cfg(windows)]
        {
            let listening = descriptor["endpoint"]
                .as_str()
                .and_then(|endpoint| endpoint.parse().ok())
                .is_some_and(|address| {
                    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).is_ok()
                });
            if listening {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .status();
            }
        }
    }
}

/// Whether a pid still has a process. The daemon is a detached process-group
/// leader, so this (not parenthood) is what "the daemon exited" means.
#[cfg(unix)]
fn pid_alive(pid: u64) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
fn pid_alive(pid: u64) -> bool {
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}")])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
        .unwrap_or(false)
}

fn transcript_method_count(path: &Path, method: &str) -> usize {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return 0;
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry.get("method").is_some_and(|m| m == method))
        .count()
}

/// One `initialize` line per spawned downstream child.
fn transcript_initialize_count(path: &Path) -> usize {
    transcript_method_count(path, "initialize")
}

fn demand_root_replacement(
    client: &mut AdapterClient,
    transcript: &Path,
    tool: &str,
    completed_method: &str,
    failure: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "{failure}");
        // Demand once even if the watcher has already started the replacement.
        // Its initialize frame precedes catalog and subscription restoration.
        client.call_tool(tool, json!({}));
        // A successful demand can outlive this scheduling deadline. Observe its
        // completion before deciding whether to start another RPC.
        if transcript_method_count(transcript, completed_method) >= 2 {
            break;
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, label: &str, within: Duration) {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {label}");
}

/// Only completed publication markers count, including timestamped gateway logs.
fn initial_catalog_announced(log: &str, servers: &[&str]) -> bool {
    let startup = log.lines().find_map(|line| {
        let (_, ids) = line.split_once("background build: initial catalog announced; servers=")?;
        serde_json::from_str::<Vec<String>>(ids).ok()
    });
    startup.is_some()
        && servers.iter().all(|server| {
            startup.as_ref().unwrap().iter().any(|id| id == server)
                || log.lines().any(|line| {
                    line.split_once("catalog_publish reason=reconnect_adoption servers=")
                        .and_then(|(_, rest)| rest.split_once(" tools="))
                        .is_some_and(|(ids, _)| ids.split(", ").any(|id| id == *server))
                })
        })
}

#[test]
fn initial_catalog_barrier_accepts_startup_reconnect_and_mixed_publications() {
    let startup = "2026-10-07T00:00:00Z pid=1 role=daemon background build: initial catalog announced; servers=[\"one\"]\n";
    let reconnect = "2026-10-07T00:00:01Z pid=1 role=daemon catalog_publish reason=reconnect_adoption servers=two tools=8; scoped notification delivery is recorded per session\n";
    assert!(initial_catalog_announced(startup, &["one"]));
    assert!(!initial_catalog_announced(startup, &["two"]));
    assert!(!initial_catalog_announced(reconnect, &["two"]));
    assert!(initial_catalog_announced(
        &format!("{startup}{reconnect}"),
        &["one", "two"]
    ));
    let empty = "background build: initial catalog announced; servers=[]\n";
    assert!(initial_catalog_announced(
        &format!("{empty}{reconnect}"),
        &["two"]
    ));
    assert!(!initial_catalog_announced(
        "background build: 8 tools from 1 servers\nconnected 'one' (8 tools)\n",
        &["one"],
    ));
}

/// Finish startup and each server's first publication before opening the
/// sessions whose later notifications a case attributes to one scoped change.
/// Seeing a tool in tools/list is insufficient: persistence and SSE fanout can
/// still be running, and a quiet period cannot prove they finished.
fn warm_initial_catalog(dir: &Path, servers: &[&str]) -> AdapterClient {
    let mode = std::env::var("TOOLPORT_TEST_INITIAL_CATALOG_PATH").unwrap_or_default();
    assert!(
        matches!(mode.as_str(), "" | "fast" | "slow"),
        "unknown catalog path: {mode}"
    );
    if mode == "slow" {
        let path = dir.join("registry.json");
        let mut reg = registry::load_from(&path).expect("load warmup registry");
        for server in &mut reg.servers {
            server.env.push(EnvVar {
                key: "MOCK_MCP_START_DELAY_MS".to_string(),
                value: Some("250".to_string()),
                secret: false,
                unknown_fields: Default::default(),
            });
        }
        registry::save_to(&path, &reg).expect("delay fixture startups");
    }
    let mut warmup = spawn_adapter(
        dir,
        &AdapterOptions {
            profile: Some(registry::ALL_ENABLED_ACCESS),
            startup_catalog_servers: if mode == "fast" { servers } else { &[] },
            ..AdapterOptions::default()
        },
    );
    warmup.initialize("matrix-catalog-warmup");
    for server in servers {
        let prefix = format!("{server}__");
        warmup.wait_for_tool_where(&prefix, |name| name.starts_with(&prefix), RESPONSE_TIMEOUT);
    }
    wait_until(
        || {
            let log = std::fs::read_to_string(dir.join("gateway.log")).unwrap_or_default();
            initial_catalog_announced(&log, servers)
        },
        "the startup and first-server catalog announcements",
        RESPONSE_TIMEOUT,
    );
    if !mode.is_empty() {
        let log = std::fs::read_to_string(dir.join("gateway.log")).unwrap();
        let startup = log
            .lines()
            .find_map(|line| {
                let (_, ids) =
                    line.split_once("background build: initial catalog announced; servers=")?;
                serde_json::from_str::<Vec<String>>(ids).ok()
            })
            .unwrap();
        for server in servers {
            assert_eq!(
                startup.iter().any(|id| id == server),
                mode == "fast",
                "wrong startup path for {server}: {log}"
            );
        }
        eprintln!("confirmed {mode} initial catalog path for {servers:?}");
    }
    warmup
}

fn tool_publication_count(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("gateway.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.ends_with("downstream tool catalog publication completed"))
        .count()
}

/// Start the delivery deadline after this refresh has published and fanned out.
/// The tool-call reply precedes persistence, which can take longer under load.
fn wait_for_tool_publication(dir: &Path, previous: usize) {
    wait_until(
        || tool_publication_count(dir) > previous,
        "the downstream tool catalog publication",
        RESPONSE_TIMEOUT,
    );
}

fn text_of(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

// ---------------------------------------------------------------------------
// Family 1: cold-start dedupe
// ---------------------------------------------------------------------------

/// The startup trace lines one process wrote to the shared gateway log.
fn startup_lines(dir: &Path, pid: u32) -> Vec<String> {
    let marker = format!(" pid={pid}");
    std::fs::read_to_string(dir.join("gateway.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("startup: ") && line.ends_with(&marker))
        .map(str::to_string)
        .collect()
}

#[test]
fn matrix_startup_logs_identify_a_blocked_election_and_keep_rpc_output_clean() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("startup-stage-log");
    write_registry(&dir, vec![], vec![]);
    let election = registry::lock_at(&election_lock_base(&dir, &compat_for(&dir)))
        .expect("hold the real election lock");
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    let pid = client.child.id().to_string();
    let events = |pid: &str| {
        std::fs::read_to_string(dir.join("gateway.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once("startup: ").map(|(_, event)| event))
            .map(|event| {
                event
                    .split_whitespace()
                    .filter_map(|field| field.split_once('='))
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect::<std::collections::BTreeMap<_, _>>()
            })
            .filter(|event| event.get("pid").is_some_and(|value| value == pid))
            .collect::<Vec<_>>()
    };
    let matches = |event: &std::collections::BTreeMap<String, String>, stage: &str, phase: &str| {
        event.get("stage").is_some_and(|value| value == stage)
            && event.get("event").is_some_and(|value| value == phase)
    };
    wait_until(
        || {
            events(&pid)
                .iter()
                .any(|event| matches(event, "election_lock", "start"))
        },
        "a persisted start event while the election is blocked",
        RESPONSE_TIMEOUT,
    );
    assert!(
        !events(&pid)
            .iter()
            .any(|event| matches(event, "election_lock", "end")),
        "the contended stage must remain open until its lock is released"
    );
    drop(election);

    let private_name = "startup-log-must-not-record-client-contents";
    client.initialize(private_name);
    wait_until(
        || {
            events(&pid)
                .iter()
                .any(|event| matches(event, "initialize_response", "end"))
        },
        "the completed initialization trace",
        RESPONSE_TIMEOUT,
    );
    let startup = events(&pid);
    let trace = startup[0].get("trace").expect("correlation ID").clone();
    assert!(trace.parse::<u128>().is_ok());
    for stage in [
        "adapter_start",
        "discovery",
        "election_lock",
        "descriptor_lock",
        "spawn",
        "readiness",
        "tcp_connect",
        "lifetime_open",
        "first_input",
        "initialize_headers",
        "initialize_response",
    ] {
        let end = startup
            .iter()
            .find(|event| matches(event, stage, "end"))
            .unwrap_or_else(|| panic!("missing completed {stage} stage"));
        assert_eq!(end.get("trace"), Some(&trace));
        assert_eq!(end.get("result").map(String::as_str), Some("ok"));
        assert!(end.get("elapsed_ms").unwrap().parse::<u128>().is_ok());
        assert!(startup.iter().any(|start| {
            matches(start, stage, "start") && start.get("span") == end.get("span")
        }));
    }
    let descriptor = first_descriptor(&dir).expect("published daemon descriptor");
    let token = descriptor["token"].as_str().expect("daemon bearer");
    for event in &startup {
        assert_eq!(event.get("trace"), Some(&trace));
        assert!(!event.values().any(|value| value.contains(private_name)));
        assert!(!event.values().any(|value| value.contains(token)));
    }
    let startup_count = startup.len();
    for _ in 0..2 {
        let reply = client.request("tools/list", json!({}));
        assert!(reply["result"]["tools"].is_array());
    }
    assert_eq!(
        events(&pid).len(),
        startup_count,
        "ordinary RPCs stay quiet"
    );

    let mut warm = spawn_adapter(&dir, &AdapterOptions::default());
    warm.initialize("startup-log-warm-client");
    let warm_pid = warm.child.id().to_string();
    wait_until(
        || {
            events(&warm_pid)
                .iter()
                .any(|event| matches(event, "initialize_response", "end"))
        },
        "a warm connection's initialization trace",
        RESPONSE_TIMEOUT,
    );
    let warm_events = events(&warm_pid);
    let warm_trace = warm_events[0].get("trace").expect("warm correlation ID");
    assert_ne!(warm_trace, &trace);
    assert!(warm_events
        .iter()
        .all(|event| event.get("trace") == Some(warm_trace)));
    assert!(!warm_events.iter().any(|event| {
        matches(event, "election_lock", "start") || matches(event, "spawn", "start")
    }));
    client.close_stdin();
    warm.close_stdin();
    assert!(client.wait_exit(RESPONSE_TIMEOUT).success());
    assert!(warm.wait_exit(RESPONSE_TIMEOUT).success());
    // Graceful exit flushes the existing asynchronous logger before this check.
    assert_eq!(
        events(&pid).len(),
        startup_count,
        "ordinary RPCs stay quiet"
    );
    assert_eq!(events(&warm_pid).len(), warm_events.len());
}

#[test]
fn matrix_cold_start_twenty_simultaneous_adapters_elect_exactly_one_daemon() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("cold-start");
    let before = daemon_process_count(&dir);

    // Spawn every adapter first, then drive them: the rendezvous race happens
    // at process start, before any of them reads stdin, so this is the
    // simultaneous cold start the matrix row is about.
    let mut clients: Vec<AdapterClient> = (0..20)
        .map(|_| spawn_adapter(&dir, &AdapterOptions::default()))
        .collect();
    std::thread::scope(|scope| {
        for client in &mut clients {
            scope.spawn(move || {
                let name = "matrix-cold-start";
                client.initialize(name);
                let reply = client.request("tools/list", json!({}));
                assert!(
                    reply["result"]["tools"].is_array(),
                    "session did not serve tools/list: {reply}\n{}",
                    client.diagnostics()
                );
            });
        }
    });

    // Exactly one daemon-<fingerprint>.json exists, it answers the
    // authenticated identity handshake, and it is the daemon it claims.
    let paths = descriptor_files(&dir);
    assert_eq!(paths.len(), 1, "expected exactly one descriptor: {paths:?}");
    let descriptor = read_descriptor(&paths[0]).expect("read the descriptor");
    let endpoint = descriptor["endpoint"]
        .as_str()
        .expect("endpoint")
        .to_string();
    let token = descriptor["token"].as_str().expect("token").to_string();
    let identity = probe_identity(&endpoint, &token).expect("probe the elected daemon");
    assert_eq!(identity["compat"], descriptor["compat"]);

    // The process table agrees: twenty adapters cold-started exactly one
    // daemon. Deliberately one-shot: a double election under load leaves the
    // loser serving its sessions until its idle grace, so waiting for the
    // count to converge would only mask the defect this row exists to catch.
    // The panic carries this case's daemon processes so a failure is evidence.
    let elected_pid = &descriptor["pid"];
    let after = daemon_process_count(&dir);
    assert_eq!(
        after.saturating_sub(before),
        1,
        "twenty simultaneous adapters must elect exactly one daemon \
         (elected pid {elected_pid}, {before} before, {after} after, \
         data dir {}); matching processes:\n{}",
        dir.display(),
        daemon_process_report(&dir).join("\n")
    );

    // Scoped teardown: the clients drop first (their adapters die), then the
    // fixture kills the daemon they elected and removes the scratch directory.
    drop(clients);
}

// ---------------------------------------------------------------------------
// Family 2: version and data-dir partitioning
// ---------------------------------------------------------------------------

#[test]
fn matrix_partitioning_separate_data_dirs_run_separate_daemons_without_cross_talk() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir_a) = Fixture::new("partition-a");
    let dir_b = fixture.add("partition-b");

    let mut client_a = spawn_adapter(&dir_a, &AdapterOptions::default());
    let mut client_b = spawn_adapter(&dir_b, &AdapterOptions::default());
    client_a.initialize("matrix-partition-a");
    client_b.initialize("matrix-partition-b");
    for (label, client) in [("A", &mut client_a), ("B", &mut client_b)] {
        assert!(
            !client
                .tool_names()
                .iter()
                .any(|name| name.ends_with("__echo")),
            "session {label} with an empty registry must not expose downstream tools"
        );
    }

    let descriptor_a = first_descriptor(&dir_a).expect("descriptor in data dir A");
    let descriptor_b = first_descriptor(&dir_b).expect("descriptor in data dir B");
    assert_ne!(
        descriptor_a["compat"], descriptor_b["compat"],
        "different data directories must not share a compatibility domain"
    );
    assert_ne!(
        descriptor_a["endpoint"], descriptor_b["endpoint"],
        "each data directory gets its own daemon endpoint"
    );
    assert_ne!(descriptor_a["pid"], descriptor_b["pid"]);

    // Both daemons are alive and answer their own identity handshake.
    for descriptor in [&descriptor_a, &descriptor_b] {
        let endpoint = descriptor["endpoint"].as_str().expect("endpoint");
        let token = descriptor["token"].as_str().expect("token");
        let identity = probe_identity(endpoint, token).expect("probe own daemon");
        assert_eq!(identity["compat"], descriptor["compat"]);
    }

    // No cross-talk: A's bearer is worthless against B's daemon.
    let endpoint_b = descriptor_b["endpoint"].as_str().expect("endpoint B");
    let token_a = descriptor_a["token"].as_str().expect("token A");
    assert!(
        probe_identity(endpoint_b, token_a).is_err(),
        "a token from one data directory must not authorize against another"
    );
}

#[test]
fn matrix_partitioning_a_foreign_compat_descriptor_is_rejected_not_adopted() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir_a) = Fixture::new("foreign-a");
    let dir_b = fixture.add("foreign-b");

    // A real daemon from another compatibility domain (a different data dir
    // stands in for a different build, since the version is compile-time).
    let foreign = Command::new(env!("CARGO_BIN_EXE_toolport-gateway"))
        .arg("--daemon")
        .env("TOOLPORT_DATA_DIR", &dir_b)
        .env("TOOLPORT_REGISTRY", dir_b.join("registry.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the foreign daemon");
    let mut foreign = foreign;
    let descriptor_b = wait_for_descriptor(&dir_b, Duration::from_secs(60));
    let endpoint_b = descriptor_b["endpoint"]
        .as_str()
        .expect("endpoint B")
        .to_string();
    let token_b = descriptor_b["token"].as_str().expect("token B").to_string();

    let raw_b = std::fs::read_to_string(
        descriptor_files(&dir_b)
            .first()
            .expect("foreign descriptor path"),
    )
    .expect("read foreign descriptor");
    // Plant the foreign descriptor at A's own descriptor path: a live daemon,
    // a valid token, but the wrong compatibility domain.
    std::fs::write(descriptor_path(&dir_a, &compat_for(&dir_a)), &raw_b)
        .expect("plant the foreign descriptor");

    let mut client = spawn_adapter(&dir_a, &AdapterOptions::default());
    client.initialize("matrix-foreign-compat");
    let reply = client.request("tools/list", json!({}));
    assert!(
        reply["result"]["tools"].is_array(),
        "the adapter must elect its own daemon, not adopt the foreign one: {reply}"
    );

    // The adapter's live descriptor claims its own domain and a different
    // endpoint than the foreign daemon's.
    let live = descriptor_files(&dir_a)
        .iter()
        .filter_map(|p| read_descriptor(p))
        .find(|d| {
            d["compat"] != descriptor_b["compat"] && d["endpoint"] != descriptor_b["endpoint"]
        })
        .expect("a descriptor for this domain, distinct from the foreign one");
    let endpoint_a = live["endpoint"].as_str().expect("endpoint A").to_string();
    let token_a = live["token"].as_str().expect("token A").to_string();
    assert_ne!(live["pid"], descriptor_b["pid"]);
    probe_identity(&endpoint_a, &token_a).expect("probe the elected daemon");

    // Cross-talk is still refused in both directions.
    assert!(probe_identity(&endpoint_a, &token_b).is_err());
    assert!(probe_identity(&endpoint_b, token_a.as_str()).is_err());

    let _ = foreign.kill();
    let _ = foreign.wait();
}

// ---------------------------------------------------------------------------
// Family: landed lifecycle rows (P2.3)
// ---------------------------------------------------------------------------

#[test]
fn matrix_lifecycle_adapter_eof_releases_the_session_and_lets_the_daemon_exit() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("eof");

    // The grace the daemon inherits through the adapter's environment.
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            grace_ms: Some(800),
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-eof");
    assert!(
        !client
            .tool_names()
            .iter()
            .any(|name| name.ends_with("__echo")),
        "a session with an empty registry must not expose downstream tools"
    );
    let descriptor = first_descriptor(&dir).expect("descriptor before EOF");
    let daemon_pid = descriptor["pid"].as_u64().expect("daemon pid");

    // A client shutting down closes stdin; the adapter releases the session and
    // exits, and with nothing left in flight the daemon idles out and clears
    // its descriptor rather than waiting for its full default grace.
    client.close_stdin();
    client.wait_exit(Duration::from_secs(20));
    wait_until(
        || first_descriptor(&dir).is_none() && !pid_alive(daemon_pid),
        "the daemon to idle out after client EOF",
        Duration::from_secs(30),
    );
    assert!(
        first_descriptor(&dir).is_none(),
        "the descriptor outlived the daemon"
    );
}

#[test]
fn matrix_lifecycle_eof_drains_pipelined_requests() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("eof-pipeline");
    write_registry(&dir, vec![], vec![]);
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("eof-pipeline");
    for id in 100..116 {
        client.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"}));
    }
    client.close_stdin();
    let mut replies = std::collections::HashSet::new();
    while replies.len() < 16 {
        let response = client.next_message();
        let Some(id) = response["id"].as_i64() else {
            continue;
        };
        assert!((100..116).contains(&id));
        assert!(replies.insert(id), "duplicate reply: {response}");
        assert!(
            response.get("error").is_none(),
            "queued reply at EOF: {response}"
        );
        assert!(response["result"]["tools"].is_array());
    }
    client.wait_exit(Duration::from_secs(20));
}

#[test]
fn matrix_lifecycle_idle_recovery_delivers_fresh_catalog_notification() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("idle-recovery-notification");
    let transcript = dir.join("fresh.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("fresh", &transcript, None)],
        vec![],
    );
    let client_id = "matrix-idle-recovery";
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            client_id: Some(client_id),
            startup_catalog_servers: &["fresh"],
            ..AdapterOptions::default()
        },
    );
    client.initialize(client_id);
    client.wait_for_tool("__grow", Duration::from_secs(30));
    assert!(!client
        .tool_names()
        .iter()
        .any(|name| name == "fresh__greet"));

    let session_records = || -> Vec<Value> {
        std::fs::read_to_string(dir.join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| {
                row["kind"] == "session" && row["client"] == format!("adapter:{client_id}")
            })
            .collect()
    };
    wait_until(
        || {
            session_records()
                .iter()
                .any(|row| row["phase"] == "start" && row["reason"] == "initialize")
        },
        "the original adapter session audit record",
        Duration::from_secs(15),
    );
    let original_sessions: Vec<String> = session_records()
        .iter()
        .filter_map(|row| row["sessionId"].as_str().map(str::to_string))
        .collect();
    let original = wait_for_descriptor(&dir, Duration::from_secs(10));
    let old_pid = original["pid"].as_u64().expect("original daemon pid");
    assert_ne!(old_pid, u64::from(std::process::id()));
    assert_ne!(old_pid, u64::from(client.child.id()));
    let identity = probe_identity(
        original["endpoint"].as_str().expect("endpoint"),
        original["token"].as_str().expect("token"),
    )
    .expect("authenticate the fixture daemon before stopping it");
    assert_eq!(identity["pid"], old_pid);
    assert_eq!(identity["compat"], original["compat"]);

    // No client request is sent after this point until the fresh notification.
    kill_daemons(&dir);
    wait_until(
        || !pid_alive(old_pid),
        "the original fixture daemon to exit",
        Duration::from_secs(20),
    );
    let mut replacement_pid = None;
    wait_until(
        || {
            let Some(descriptor) = first_descriptor(&dir) else {
                return false;
            };
            let Some(pid) = descriptor["pid"].as_u64() else {
                return false;
            };
            let log = std::fs::read_to_string(dir.join("gateway.log")).unwrap_or_default();
            let announced = log.lines().any(|line| {
                line.contains(&format!("pid={pid} role=daemon"))
                    && line.contains(
                        "background build: initial catalog announced; servers=[\"fresh\"]",
                    )
            });
            let records = session_records();
            let new_records: Vec<&Value> = records
                .iter()
                .filter(|row| {
                    row["sessionId"]
                        .as_str()
                        .is_some_and(|id| !original_sessions.iter().any(|original| original == id))
                })
                .collect();
            // Without an adapter lifetime holder, the gateway records each
            // handshake POST as a sessionless request, including initialize.
            let reinitialized = new_records
                .iter()
                .any(|row| row["phase"] == "start" && row["reason"] == "initialize")
                || new_records
                    .iter()
                    .filter(|row| row["phase"] == "start" && row["reason"] == "sessionless_request")
                    .filter(|start| {
                        new_records.iter().any(|end| {
                            end["sessionId"] == start["sessionId"]
                                && end["phase"] == "close"
                                && end["reason"] == "request_complete"
                        })
                    })
                    .count()
                    >= 2;
            if pid != old_pid && announced && reinitialized {
                replacement_pid = Some(pid);
                true
            } else {
                false
            }
        },
        "an idle replacement daemon and reinitialized adapter session",
        Duration::from_secs(60),
    );
    assert_ne!(replacement_pid, Some(old_pid));

    // Both startup builds adopt the mock before announcing their initial
    // catalogs. They announce only tools/list_changed; the mock has not grown.
    // A separate client triggers a prompt change without writing to the idle
    // client, whose server scope remains unchanged across daemon replacement.
    let mut producer = spawn_adapter(&dir, &AdapterOptions::default());
    producer.initialize("matrix-idle-recovery-producer");
    let grow = producer.wait_for_tool("__grow", Duration::from_secs(30));
    producer.call_tool(&grow, json!({}));
    let deadline = Instant::now() + Duration::from_secs(30);
    let notification = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "no fresh prompt notification\n{}",
            client.diagnostics()
        );
        let message = client
            .observed_message(remaining)
            .unwrap_or_else(|| panic!("no fresh prompt notification\n{}", client.diagnostics()));
        assert!(
            message.get("id").is_none(),
            "unexpected response: {message}"
        );
        if message["method"] == "notifications/prompts/list_changed" {
            break message;
        }
    };
    assert_eq!(notification["jsonrpc"], "2.0");
    assert!(notification.get("id").is_none());
    client.wait_for_tool_where(
        "the newly grown tool after idle recovery",
        |name| name == "fresh__greet",
        Duration::from_secs(30),
    );
    let client_pid = client.child.id();
    client.close_stdin();
    client.wait_exit(Duration::from_secs(20));
    // Rediscovering the lost daemon is not a second startup.
    let discovery: Vec<_> = startup_lines(&dir, client_pid)
        .into_iter()
        .filter(|line| line.contains(" stage=discovery "))
        .collect();
    assert_eq!(discovery.len(), 2, "{discovery:?}");
}

#[test]
fn matrix_lifecycle_a_stale_descriptor_does_not_stall_startup() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("stale");

    // A descriptor that claims the right domain but points at a dead endpoint:
    // grab a port and release it, so the probe cannot connect.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a scratch port");
    let port = listener.local_addr().expect("scratch port").port();
    drop(listener);
    let stale = json!({
        "endpoint": format!("127.0.0.1:{port}"),
        "token": "stale-token",
        "pid": 4_000_000u64,
        "compat": compat_for(&dir).fingerprint(),
        "protocol": 1u32,
        "createdAtMs": 0u64
    });
    std::fs::write(descriptor_path(&dir, &compat_for(&dir)), stale.to_string())
        .expect("plant the stale descriptor");

    // Bounded by construction: initialize answers within RESPONSE_TIMEOUT or
    // the case fails, which is the row itself — startup never waits forever.
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-stale");
    assert!(
        !client
            .tool_names()
            .iter()
            .any(|name| name.ends_with("__echo")),
        "a session with an empty registry must not expose downstream tools"
    );

    // The stale pointer was replaced by a live daemon's descriptor.
    let live = first_descriptor(&dir).expect("a live descriptor after startup");
    assert_ne!(
        live["token"], "stale-token",
        "the stale descriptor survived"
    );
    let endpoint = live["endpoint"].as_str().expect("endpoint");
    let token = live["token"].as_str().expect("token");
    probe_identity(endpoint, token).expect("probe the replacement daemon");
}

// ---------------------------------------------------------------------------
// Family 3: downstream launch pooling (P3.2)
// ---------------------------------------------------------------------------

#[test]
fn matrix_pooling_sessions_share_one_downstream_child() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("pool-share");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let before = mock_child_process_count(&dir);

    // Complete fixture writes before the first adapter starts its daemon.
    // Rewriting discovery choices while it boots can hold the registry lock
    // across fsync and charge fixture setup against the daemon's load budget.
    let ids = ["pool-one", "pool-two", "pool-three"];
    for id in ids {
        discovery_support::select_full(&dir, id);
    }
    let mut clients: Vec<AdapterClient> = ids
        .iter()
        .map(|id| spawn_configured_adapter(&dir, &AdapterOptions::default(), id))
        .collect();
    let mut echo_tools = Vec::new();
    for client in clients.iter_mut() {
        client.initialize("matrix-pool-share");
        // Every session waits for the server's tool to be exposed: the wait
        // itself is the visibility assertion, and it is bounded so a catalog
        // that never lands fails the row instead of hanging it.
        echo_tools.push(client.wait_for_tool("__echo", Duration::from_secs(30)));
    }
    let echoes = ["from-session-one", "from-session-two", "from-session-three"];
    for ((client, tool), expected) in clients.iter_mut().zip(&echo_tools).zip(echoes) {
        let result = client.call_tool(tool, json!({ "text": expected }));
        assert_eq!(text_of(&result), expected);
    }

    // The row: three ordinary client sessions, one downstream child. Counted
    // both as live processes and as initialize lines in the child's transcript.
    assert_eq!(transcript_initialize_count(&transcript), 1);
    assert_eq!(
        mock_child_process_count(&dir).saturating_sub(before),
        1,
        "three sessions on one ordinary stdio server must share one child; \
         matching processes:\n{}",
        process_report("mock-mcp-server").join("\n")
    );
}

#[test]
fn matrix_rollout_default_selects_the_shared_daemon() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("rollout-default");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).expect("load registry");
    reg.http_clients.push(registry::HttpClient {
        id: "probe-client".into(),
        label: "Probe client".into(),
        token_sha256: registry::sha256_hex("registered-probe-token"),
        profile: String::new(),
        unknown_fields: Default::default(),
    });
    registry::save_to(&path, &reg).expect("register probe client");

    let options = AdapterOptions {
        default_role: true,
        ..AdapterOptions::default()
    };
    let mut a = spawn_adapter(&dir, &options);
    let mut b = spawn_adapter(&dir, &options);
    a.initialize("matrix-default-a");
    b.initialize("matrix-default-b");
    let tool_a = a.wait_for_tool("__echo", Duration::from_secs(30));
    let tool_b = b.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(text_of(&a.call_tool(&tool_a, json!({ "text": "a" }))), "a");
    assert_eq!(text_of(&b.call_tool(&tool_b, json!({ "text": "b" }))), "b");
    let descriptor = first_descriptor(&dir).expect("daemon descriptor");
    assert_eq!(transcript_initialize_count(&transcript), 1);
    let endpoint = descriptor["endpoint"].as_str().expect("daemon endpoint");
    let token = descriptor["token"].as_str().expect("daemon bearer");
    let url = format!("http://{endpoint}{}", conduit_lib::daemon::TOPOLOGY_PATH);
    assert!(
        matches!(
            conduit_lib::http_client::agent()
                .get(&url)
                .call()
                .retain_status_body(),
            Err(conduit_lib::http_client::Error::Status(401, _))
        ),
        "topology probe must require the private bearer"
    );
    let public_route = conduit_lib::http_client::agent()
        .get(&format!("http://{endpoint}/openapi.json"))
        .set_header("Authorization", "Bearer registered-probe-token")
        .call()
        .retain_status_body()
        .expect("registered client can reach an ordinary HTTP route");
    assert_eq!(public_route.status().as_u16(), 200);
    for path in [
        conduit_lib::daemon::IDENTITY_PATH,
        conduit_lib::daemon::TOPOLOGY_PATH,
    ] {
        let response = conduit_lib::http_client::agent()
            .get(&format!("http://{endpoint}{path}"))
            .set_header("Authorization", "Bearer registered-probe-token")
            .call()
            .retain_status_body();
        assert!(
            matches!(
                &response,
                Err(conduit_lib::http_client::Error::Status(401, _))
            ),
            "a registered HTTP client token reached private {path}: {response:?}"
        );
    }
    let topology = json_body(
        conduit_lib::http_client::agent()
            .get(&url)
            .set_header("Authorization", &format!("Bearer {token}"))
            .config()
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .call()
            .retain_status_body()
            .expect("authenticated topology probe"),
    );
    assert_eq!(topology["role"], "daemon");
    assert_eq!(topology["compat"], descriptor["compat"]);
    assert_eq!(topology["pid"], descriptor["pid"]);
    assert_eq!(topology["sessions"], 2);
    assert_eq!(topology["purgeIdle"], false);
    let registry_before = std::fs::read(dir.join("registry.json")).unwrap();
    let removal = Command::new(env!("CARGO_BIN_EXE_toolport-gateway"))
        .args(["--remove-data", "--confirm"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env(
            "SystemRoot",
            std::env::var_os("SystemRoot").unwrap_or_default(),
        )
        .env("WINDIR", std::env::var_os("WINDIR").unwrap_or_default())
        .env("TOOLPORT_TEST_ROOT", dir.join("purge-home"))
        .env("USERPROFILE", dir.join("purge-home"))
        .env("APPDATA", dir.join("purge-home/AppData/Roaming"))
        .env("LOCALAPPDATA", dir.join("purge-home/AppData/Local"))
        .env("XDG_CONFIG_HOME", dir.join("purge-home/.config"))
        .env("XDG_DATA_HOME", dir.join("purge-home/.local/share"))
        .env("XDG_CACHE_HOME", dir.join("purge-home/.cache"))
        .env("TOOLPORT_DATA_DIR", &dir)
        .env("HOME", dir.join("purge-home"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    assert!(!removal.status.success());
    let report: Value = serde_json::from_slice(&removal.stdout).unwrap();
    assert!(report["clients"].as_array().unwrap().is_empty());
    assert!(report["removed"].as_array().unwrap().is_empty());
    assert_eq!(
        std::fs::read(dir.join("registry.json")).unwrap(),
        registry_before
    );
    assert_eq!(
        text_of(&a.call_tool(&tool_a, json!({ "text": "still connected" }))),
        "still connected"
    );

    assert_eq!(topology["ordinaryLaunches"], 1);
    assert_eq!(topology["rootedLaunches"], 0);
    assert_eq!(topology["launches"], 1);

    let lease_url = format!(
        "http://{endpoint}{}",
        conduit_lib::daemon::HTTP_SERVICE_LEASE_PATH
    );
    let bridge_token = "leased-public-bridge-token";
    let lease_body = json!({
        "tokenSha256": registry::sha256_hex(bridge_token),
        "bindHost": "bridge.example"
    });
    assert!(matches!(
        conduit_lib::http_client::agent()
            .post(&lease_url)
            .set_header("Authorization", "Bearer registered-probe-token")
            .send_json(lease_body.clone())
            .retain_status_body(),
        Err(conduit_lib::http_client::Error::Status(401, _))
    ));
    conduit_lib::http_client::agent()
        .post(&lease_url)
        .set_header("Authorization", &format!("Bearer {token}"))
        .send_json(lease_body.clone())
        .retain_status_body()
        .expect("private bearer acquires public bridge lease");
    conduit_lib::http_client::agent()
        .get(&format!("http://{endpoint}/openapi.json"))
        .set_header("Authorization", "Bearer registered-probe-token")
        .set_header("Origin", "http://127.0.0.1")
        .call()
        .retain_status_body()
        .expect("service lease keeps registered clients' Origin policy");
    conduit_lib::http_client::agent()
        .get(&format!("http://{endpoint}/openapi.json"))
        .set_header("Authorization", &format!("Bearer {bridge_token}"))
        .set_header("Origin", "http://bridge.example")
        .call()
        .retain_status_body()
        .expect("leased bridge token reaches its public origin");
    assert!(matches!(
        conduit_lib::http_client::agent()
            .get(&format!("http://{endpoint}/openapi.json"))
            .set_header("Authorization", &format!("Bearer {bridge_token}"))
            .set_header("Origin", "http://attacker.example")
            .call()
            .retain_status_body(),
        Err(conduit_lib::http_client::Error::Status(403, _))
    ));
    for path in [
        conduit_lib::daemon::IDENTITY_PATH,
        conduit_lib::daemon::TOPOLOGY_PATH,
        conduit_lib::daemon::HTTP_SERVICE_LEASE_PATH,
        conduit_lib::daemon::SHUTDOWN_IF_IDLE_PATH,
    ] {
        let response = conduit_lib::http_client::agent()
            .get(&format!("http://{endpoint}{path}"))
            .set_header("Authorization", &format!("Bearer {bridge_token}"))
            .call()
            .retain_status_body();
        assert!(
            matches!(
                response,
                Err(conduit_lib::http_client::Error::Status(401, _))
            ),
            "leased public bearer reached private {path}"
        );
    }
    for bearer in [bridge_token, "registered-probe-token"] {
        let response = conduit_lib::http_client::agent()
            .post(&format!(
                "http://{endpoint}{}",
                conduit_lib::daemon::SHUTDOWN_IF_IDLE_PATH
            ))
            .set_header("Authorization", &format!("Bearer {bearer}"))
            .send_empty()
            .retain_status_body();
        assert!(
            matches!(
                response,
                Err(conduit_lib::http_client::Error::Status(401, _))
            ),
            "a non-private bearer reached the shutdown endpoint: {response:?}"
        );
    }
    conduit_lib::http_client::agent()
        .delete(&lease_url)
        .set_header("Authorization", &format!("Bearer {token}"))
        .force_send_body()
        .send_json(lease_body)
        .retain_status_body()
        .expect("private bearer releases public bridge lease");
    assert!(matches!(
        conduit_lib::http_client::agent()
            .get(&format!("http://{endpoint}/openapi.json"))
            .set_header("Authorization", &format!("Bearer {bridge_token}"))
            .call()
            .retain_status_body(),
        Err(conduit_lib::http_client::Error::Status(401, _))
    ));
}

#[test]
fn matrix_desktop_http_proxy_shares_daemon_and_releases_lease() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("desktop-http-proxy");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let registry_path = dir.join("registry.json");
    let mut reg = registry::load_from(&registry_path).expect("load bridge registry");
    reg.http_clients.push(registry::HttpClient {
        id: "proxy-client".into(),
        label: "Proxy client".into(),
        token_sha256: registry::sha256_hex("registered-proxy-token"),
        profile: String::new(),
        unknown_fields: Default::default(),
    });
    registry::save_to(&registry_path, &reg).expect("register HTTP proxy client");
    let mut adapter = spawn_adapter(&dir, &AdapterOptions::default());
    adapter.initialize("matrix-http-proxy-stdio");
    let tool = adapter.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(transcript_initialize_count(&transcript), 1);

    let port_listener = TcpListener::bind("127.0.0.1:0").expect("allocate HTTP proxy port");
    let port = port_listener.local_addr().unwrap().port();
    drop(port_listener);
    let public_token = "matrix-desktop-bridge-token";
    let child = Command::new(env!("CARGO_BIN_EXE_toolport-gateway"))
        .arg("--http-proxy")
        .arg(port.to_string())
        .env("TOOLPORT_DATA_DIR", &dir)
        .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
        .env("TOOLPORT_HTTP_TOKEN", public_token)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start lightweight desktop HTTP proxy");
    let proxy_pid = child.id();
    let mut proxy = HttpProxyChild(child);
    let public_url = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(
            proxy.0.try_wait().unwrap().is_none(),
            "HTTP proxy exited before readiness"
        );
        if let Ok(response) = conduit_lib::http_client::agent()
            .get(&format!("{public_url}/"))
            .config()
            .timeout_global(Some(Duration::from_millis(300)))
            .build()
            .set_header("Authorization", &format!("Bearer {public_token}"))
            .call()
            .retain_status_body()
        {
            let banner = response
                .into_body()
                .read_to_string()
                .expect("read proxy readiness banner");
            assert!(
                banner.starts_with("Toolport gateway (HTTP mode)."),
                "desktop readiness requires the HTTP-mode banner: {banner}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "HTTP proxy did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        conduit_lib::http_client::agent()
            .get(&format!("{public_url}/openapi.json"))
            .set_header("Authorization", "Bearer registered-proxy-token")
            .set_header("Origin", "http://127.0.0.1")
            .call()
            .retain_status_body()
            .expect("registered client reaches Shared HTTP through the proxy")
            .status()
            .as_u16(),
        200
    );

    let request = |id: u64, method: &str, mut params: Value| {
        params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28" });
        let mut request = conduit_lib::http_client::agent()
            .post(&format!("{public_url}/mcp"))
            .config()
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .set_header("Authorization", &format!("Bearer {public_token}"))
            .set_header("MCP-Protocol-Version", "2026-07-28")
            .set_header("Mcp-Method", method)
            .set_header("Accept", "application/json");
        if let Some(name) = params.get("name").and_then(Value::as_str) {
            request = request.set_header("Mcp-Name", name);
        }
        json_body(
            request
                .send_json(json!({
                    "jsonrpc": "2.0", "id": id, "method": method, "params": params
                }))
                .retain_status_body()
                .expect("public MCP request through proxy"),
        )
    };
    let listed = request(1, "tools/list", json!({}));
    assert!(
        listed["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|entry| entry["name"] == tool)),
        "public MCP catalog missing shared tool: {listed}"
    );
    let called = request(
        2,
        "tools/call",
        json!({ "name": tool, "arguments": { "text": "via-http" } }),
    );
    assert_eq!(text_of(&called["result"]), "via-http");
    assert_eq!(
        transcript_initialize_count(&transcript),
        1,
        "the public bridge started a second downstream copy"
    );

    let descriptor = first_descriptor(&dir).expect("shared daemon descriptor");
    let endpoint = descriptor["endpoint"].as_str().unwrap();
    let private_token = descriptor["token"].as_str().unwrap();
    let identity_url = format!("http://{endpoint}{}", conduit_lib::daemon::IDENTITY_PATH);
    drop(proxy.0.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(4);
    while proxy.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "HTTP proxy ignored parent EOF");
        std::thread::sleep(Duration::from_millis(25));
    }
    conduit_lib::http_client::agent()
        .get(&identity_url)
        .set_header("Authorization", &format!("Bearer {private_token}"))
        .call()
        .retain_status_body()
        .expect("shared daemon survives desktop bridge exit");
    assert!(matches!(
        conduit_lib::http_client::agent()
            .get(&format!("http://{endpoint}/openapi.json"))
            .set_header("Authorization", &format!("Bearer {public_token}"))
            .call()
            .retain_status_body(),
        Err(conduit_lib::http_client::Error::Status(401, _))
    ));
    // The proxy runs discovery for every request and renewal, so it stays out of
    // the startup trace the adapter writes to this same log.
    wait_until(
        || !startup_lines(&dir, adapter.child.id()).is_empty(),
        "the adapter's startup trace",
        RESPONSE_TIMEOUT,
    );
    assert_eq!(startup_lines(&dir, proxy_pid), Vec::<String>::new());
}

#[test]
fn matrix_retired_legacy_override_uses_shared_daemon() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("rollout-legacy");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );

    let options = AdapterOptions {
        default_role: true,
        topology_override: Some("legacy"),
        ..AdapterOptions::default()
    };
    let mut a = spawn_adapter(&dir, &options);
    let mut b = spawn_adapter(&dir, &options);
    a.initialize("matrix-legacy-a");
    b.initialize("matrix-legacy-b");
    let tool_a = a.wait_for_tool("__echo", Duration::from_secs(30));
    let tool_b = b.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(text_of(&a.call_tool(&tool_a, json!({ "text": "a" }))), "a");
    assert_eq!(text_of(&b.call_tool(&tool_b, json!({ "text": "b" }))), "b");
    assert_eq!(
        descriptor_files(&dir).len(),
        1,
        "retired legacy must use the daemon"
    );
    assert_eq!(transcript_initialize_count(&transcript), 1);
    // RPC completion does not flush the daemon's asynchronous telemetry writer.
    wait_until(
        || {
            std::fs::read_to_string(dir.join("gateway.log"))
                .unwrap_or_default()
                .contains("Legacy gateway topology was retired in 2.0")
        },
        "the legacy topology retirement notice",
        RESPONSE_TIMEOUT,
    );
}

#[test]
fn matrix_retired_legacy_registry_uses_shared_daemon() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("rollout-registry-legacy");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    // A 1.x registry that pinned the legacy topology. The v2 migration drops it.
    let path = dir.join("registry.json");
    let mut document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    document["version"] = json!(1);
    document["gatewayTopology"] = json!("legacy");
    std::fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            default_role: true,
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-registry-legacy");
    let tool = client.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        text_of(&client.call_tool(&tool, json!({ "text": "legacy" }))),
        "legacy"
    );
    assert_eq!(
        descriptor_files(&dir).len(),
        1,
        "retired legacy must use the daemon"
    );
    assert_eq!(transcript_initialize_count(&transcript), 1);
    let migrated: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(migrated["version"], Registry::default().version);
    assert_eq!(migrated["servers"][0]["enabled"], true);
    assert!(migrated.get("gatewayTopology").is_none());
}

#[test]
fn matrix_rollout_ambiguous_daemon_startup_refuses_standalone_fallback() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("rollout-startup-fallback");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let compat = CompatKey::new(env!("CARGO_PKG_VERSION"), dir.display().to_string());
    let blocked_lock = election_lock_base(&dir, &compat).with_extension("lock");
    std::fs::create_dir(&blocked_lock).expect("block daemon election lock");

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            default_role: true,
            topology_override: Some("daemon"),
            ..AdapterOptions::default()
        },
    );
    assert!(!client.wait_exit(Duration::from_secs(25)).success());
    assert!(
        descriptor_files(&dir).is_empty(),
        "blocked election started a daemon"
    );
    assert_eq!(transcript_initialize_count(&transcript), 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if client
            .stderr
            .lock()
            .unwrap()
            .contains("refusing an in-process fallback")
        {
            break;
        }
        assert!(Instant::now() < deadline, "refusal was not reported");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn matrix_adapter_root_is_queried_on_its_own_session() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("session-roots");
    let root = std::fs::canonicalize(fixture.add("project")).expect("project root");
    write_registry(&dir, vec![], vec![]);
    let mut with_roots = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root],
            ..AdapterOptions::default()
        },
    );
    let mut without_roots = spawn_adapter(&dir, &AdapterOptions::default());
    with_roots.initialize("matrix-with-roots");
    without_roots.initialize("matrix-without-roots");
    let deadline = Instant::now() + Duration::from_secs(10);
    while with_roots.roots_queries.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        with_roots.roots_queries.load(Ordering::Relaxed),
        1,
        "daemon did not ask the capable adapter for roots\n{}",
        with_roots.diagnostics()
    );
    assert_eq!(without_roots.roots_queries.load(Ordering::Relaxed), 0);
}

#[test]
fn matrix_pooling_root_sharding_two_roots_two_children() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("pool-roots");
    let root_a = std::fs::canonicalize(fixture.add("root-a")).expect("canonical root A");
    let root_b = std::fs::canonicalize(fixture.add("root-b")).expect("canonical root B");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let before = mock_child_process_count(&dir);

    let options = |root: PathBuf| AdapterOptions {
        roots: vec![root],
        ..AdapterOptions::default()
    };
    let mut client_a = spawn_adapter(&dir, &options(root_a.clone()));
    let mut client_b = spawn_adapter(&dir, &options(root_b.clone()));
    let mut client_a2 = spawn_adapter(&dir, &options(root_a.clone()));
    for client in [&mut client_a, &mut client_b, &mut client_a2] {
        client.initialize("matrix-root-shard");
    }

    let pwd_of = |client: &mut AdapterClient| {
        let tool = client.wait_for_tool("__pwd", Duration::from_secs(30));
        text_of(&client.call_tool(&tool, json!({})))
    };
    assert_eq!(
        std::fs::canonicalize(pwd_of(&mut client_a)).expect("canonical cwd"),
        root_a,
        "a session rooted at A must run ${{ROOT}} servers in A"
    );
    assert_eq!(
        std::fs::canonicalize(pwd_of(&mut client_a2)).expect("canonical cwd"),
        root_a,
        "an equal root shares A's placement"
    );
    assert_eq!(
        std::fs::canonicalize(pwd_of(&mut client_b)).expect("canonical cwd"),
        root_b,
        "a session rooted at B must run ${{ROOT}} servers in B"
    );

    // Two distinct roots, two children; the third session shares A's child.
    assert_eq!(transcript_initialize_count(&transcript), 2);
    assert_eq!(
        mock_child_process_count(&dir).saturating_sub(before),
        2,
        "two distinct roots must shard into two downstream children; \
         matching processes:\n{}",
        process_report("mock-mcp-server").join("\n")
    );
}

#[test]
fn matrix_pooling_sessionless_modern_requests_keep_a_warm_root_launch() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("sessionless-root-lease");
    let root = std::fs::canonicalize(fixture.add("project")).unwrap();
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("rooted", &transcript, Some("${ROOT}"))],
        vec![],
    );
    discovery_support::select_full(&dir, "sessionless-root");
    let mut bootstrap = spawn_adapter(&dir, &AdapterOptions::default());
    bootstrap.initialize("matrix-sessionless-bootstrap");
    let descriptor = wait_for_descriptor(&dir, Duration::from_secs(10));
    let endpoint = descriptor["endpoint"].as_str().unwrap();
    let token = descriptor["token"].as_str().unwrap();
    let encoded_root =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(root.to_str().unwrap().as_bytes());
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
    });
    let request = || {
        let response = conduit_lib::http_client::agent()
            .post(&format!("http://{endpoint}/mcp"))
            .set_header("Authorization", &format!("Bearer {token}"))
            .set_header(
                conduit_lib::stdio_adapter::ADAPTER_CLIENT_ID_HEADER,
                "sessionless-root",
            )
            .set_header(
                conduit_lib::stdio_adapter::ADAPTER_CWD_HEADER,
                &encoded_root,
            )
            .set_header("MCP-Protocol-Version", "2026-07-28")
            .set_header("Mcp-Method", "tools/list")
            .set_header("Accept", "application/json")
            .set_header("Content-Type", "application/json")
            .send(&body.to_string())
            .retain_status_body()
            .expect("modern rooted tools/list");
        let value: Value = serde_json::from_reader(response.into_body().into_reader()).unwrap();
        assert!(
            value["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "rooted__pwd")),
            "sessionless root must expose the rooted child: {value}"
        );
    };
    request();
    let launches = transcript_initialize_count(&transcript);
    std::thread::sleep(Duration::from_millis(2200));
    request();
    assert_eq!(transcript_initialize_count(&transcript), launches);
}

#[test]
fn matrix_pooling_integrity_pins_are_independent_per_root() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-integrity-scope");
    let root_a = std::fs::canonicalize(fixture.add("root-a")).unwrap();
    let root_b = std::fs::canonicalize(fixture.add("root-b")).unwrap();
    std::fs::write(root_a.join("toolport-mock-schema.txt"), "project-a").unwrap();
    std::fs::write(root_b.join("toolport-mock-schema.txt"), "project-b").unwrap();
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("rooted", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Strict);
    reg.quarantine_on_drift = true;
    registry::save_to(&path, &reg).unwrap();
    let mut a = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a.clone()],
            ..AdapterOptions::default()
        },
    );
    let mut b = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_b.clone()],
            ..AdapterOptions::default()
        },
    );
    a.initialize("matrix-root-integrity-a");
    b.initialize("matrix-root-integrity-b");
    let tool = a.wait_for_tool("__pwd", Duration::from_secs(30));
    assert_eq!(b.wait_for_tool("__pwd", Duration::from_secs(30)), tool);
    assert_eq!(transcript_initialize_count(&transcript), 2);

    let resolved_root = conduit_lib::downstream::file_uri_to_path(&file_uri(&root_a))
        .expect("declared root URI decodes on this host");
    let scope = format!("root:{}", registry::sha256_hex(&resolved_root));
    let quarantine = dir.join(format!(
        "quarantine-v2-{}.json",
        registry::profile_store_key(&scope)
    ));
    std::fs::write(
        quarantine,
        json!({(tool.clone()): {"change": "changed"}}).to_string(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.tool_names().contains(&tool) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !a.tool_names().contains(&tool),
        "root A quarantine was ignored"
    );
    assert!(
        b.tool_names().contains(&tool),
        "root A quarantine leaked to B"
    );
}

#[test]
fn matrix_pooling_quarantine_reaches_every_cached_root_view() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-quarantine");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let registry_path = dir.join("registry.json");
    let mut registry_value: Registry =
        serde_json::from_slice(&std::fs::read(&registry_path).unwrap()).unwrap();
    registry_value.set_safety_level(registry::SafetyLevel::Strict);
    registry_value.quarantine_on_drift = true;
    registry::save_to(&registry_path, &registry_value).unwrap();

    let mut a = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a],
            ..AdapterOptions::default()
        },
    );
    let mut b = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_b],
            ..AdapterOptions::default()
        },
    );
    a.initialize("matrix-root-quarantine-a");
    b.initialize("matrix-root-quarantine-b");
    let tool = a.wait_for_tool("__pwd", Duration::from_secs(30));
    assert_eq!(b.wait_for_tool("__pwd", Duration::from_secs(30)), tool);
    std::fs::write(
        dir.join("quarantine.json"),
        json!({(tool.clone()): {"change": "changed"}}).to_string(),
    )
    .unwrap();

    for client in [&mut a, &mut b] {
        let deadline = Instant::now() + Duration::from_secs(10);
        while client.tool_names().contains(&tool) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !client.tool_names().contains(&tool),
            "quarantined tool remained in a cached root view: {}",
            client.diagnostics()
        );
    }
}

fn approve_displayed_quarantine(record: &Value) -> Result<(), String> {
    let scope = record["profile"].as_str().unwrap();
    conduit_lib::integrity::release_record(
        (!scope.is_empty()).then_some(scope),
        record["tool"].as_str().unwrap(),
        record["record_id"].as_str().unwrap(),
    )
    .map(|_| ())
}

#[test]
fn matrix_first_quarantine_approval_rejects_a_replaced_record() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("first-approval-bound");
    let _data_dir = registry::DataDirOverride::set(&dir);
    write_registry(&dir, vec![], vec![]);
    let path = dir.join("quarantine.json");
    std::fs::write(
        &path,
        json!({"srv__wipe":{"tool":"srv__wipe", "change":"changed", "ts":1}}).to_string(),
    )
    .unwrap();
    let displayed = conduit_lib::integrity::all_quarantined().unwrap().remove(0);
    std::fs::write(
        &path,
        json!({"srv__wipe":{"tool":"srv__wipe", "change":"poison", "ts":2}}).to_string(),
    )
    .unwrap();
    assert!(
        approve_displayed_quarantine(&displayed).is_err(),
        "first UI approval must reject a replaced finding"
    );
    assert!(conduit_lib::integrity::quarantined(None)
        .unwrap()
        .contains("srv__wipe"));
}

fn preview_approval_requires_gateway_review(
    level: registry::SafetyLevel,
    bulk: bool,
    lost_store: Option<bool>,
) {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("preview-release-review");
    let _data_dir = registry::DataDirOverride::set(&dir);
    write_registry(
        &dir,
        vec![mock_server_entry(
            "files",
            &dir.join("downstream.jsonl"),
            None,
        )],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    if level == registry::SafetyLevel::Ask {
        assert_eq!(reg.safety_level_effective(), level);
        assert!(
            !reg.quarantine_on_drift_effective(),
            "Ask must use default drift settings"
        );
    } else {
        reg.set_safety_level(level);
        registry::save_to(&path, &reg).unwrap();
    }
    let name = "files__echo";
    let tools = vec![
        json!({"name":name, "description":"Preview-era echo", "inputSchema":{"type":"object"}}),
    ];
    for scope in [None, reg.active_profile_id.as_deref()] {
        conduit_lib::integrity::check(scope, &tools).unwrap();
        conduit_lib::integrity::apply_quarantine(
            scope,
            &tools,
            &[json!({"type":"pins_load_failed", "change":"tamper", "severity":"high"})],
        )
        .unwrap();
    }
    for store in [
        dir.join("quarantine.json"),
        dir.join(format!(
            "quarantine-v2-{}.json",
            registry::profile_store_key(reg.active_profile_id.as_deref().unwrap())
        )),
    ] {
        let mut records: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        assert!(records[name]["pending_pin"]["fp"]
            .as_str()
            .unwrap()
            .starts_with("v4:"));
        records[name].as_object_mut().unwrap().remove("definition");
        std::fs::write(store, records.to_string()).unwrap();
    }
    let mut running = if level == registry::SafetyLevel::Off || lost_store.is_some() {
        None
    } else {
        let mut client = spawn_adapter(&dir, &AdapterOptions::default());
        client.initialize("matrix-preview-release-review");
        client.wait_for_tool("__add", Duration::from_secs(30));
        assert!(!client.tool_names().contains(&name.to_string()));
        Some(client)
    };
    let displayed = conduit_lib::integrity::all_quarantined_summaries().unwrap();
    assert_eq!(displayed.len(), 2);
    for record in &displayed {
        assert_eq!(record["has_definition"], false);
        let scope = record["profile"].as_str().unwrap();
        let scope = (!scope.is_empty()).then_some(scope);
        if bulk {
            let expected = std::collections::BTreeMap::from([(
                name.into(),
                record["record_id"].as_str().unwrap().into(),
            )]);
            assert_eq!(
                conduit_lib::integrity::release_all_records(scope, &expected)
                    .unwrap()
                    .released,
                1
            );
        } else {
            approve_displayed_quarantine(record).unwrap();
        }
    }
    if let Some(deleted) = lost_store {
        for scope in [None, reg.active_profile_id.as_deref()] {
            let events = conduit_lib::integrity::check_staged(scope, &tools).unwrap();
            conduit_lib::integrity::apply_quarantine(scope, &tools, &events).unwrap();
            conduit_lib::integrity::accept_quarantined_pins(scope).unwrap();
            assert!(conduit_lib::integrity::pending_definition_review(scope));
        }
        for store in [
            dir.join("quarantine.json"),
            dir.join(format!(
                "quarantine-v2-{}.json",
                registry::profile_store_key(reg.active_profile_id.as_deref().unwrap())
            )),
        ] {
            if deleted {
                std::fs::remove_file(store).unwrap();
            } else {
                std::fs::write(store, "{}").unwrap();
            }
        }
    }
    let mut client = running.take().unwrap_or_else(|| {
        let mut client = spawn_adapter(&dir, &AdapterOptions::default());
        client.initialize("matrix-preview-release-review");
        client.wait_for_tool("__add", Duration::from_secs(30));
        client
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            !client.tool_names().contains(&name.to_string()),
            "unseen definition published at {level:?}, bulk={bulk}"
        );
        let records = conduit_lib::integrity::all_quarantined_summaries().unwrap();
        if !records.is_empty() && records.iter().all(|r| r["has_definition"] == true) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no captured review at {level:?}, bulk={bulk}\n{}",
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    for route in [name, "toolport_call_tool"] {
        let args = if route == name {
            json!({"text":"unreviewed"})
        } else {
            json!({"name":name, "arguments":{"text":"unreviewed"}})
        };
        assert_eq!(client.call_tool(route, args)["isError"], true);
    }
    // Another publication and watcher pass must retain the captured block.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!client.tool_names().contains(&name.to_string()));
    // Load the finding shown for the second review after publication settles.
    let captured = conduit_lib::integrity::all_quarantined_summaries().unwrap();
    assert!(!captured.is_empty());
    for record in captured {
        assert_eq!(record["has_definition"], true);
        let scope = record["profile"].as_str().unwrap();
        let definition = conduit_lib::integrity::quarantine_definition(
            (!scope.is_empty()).then_some(scope),
            name,
            record["record_id"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(definition["name"], name);
        approve_displayed_quarantine(&record).unwrap();
    }
    client.wait_for_tool(name, Duration::from_secs(10));
    assert_eq!(
        client.call_tool(name, json!({"text":"approved"}))["isError"],
        false
    );
    assert_eq!(
        client.call_tool(
            "toolport_call_tool",
            json!({"name":name, "arguments":{"text":"approved"}})
        )["isError"],
        false
    );
}

#[test]
fn matrix_preview_approval_ask_single() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Ask, false, None);
}
#[test]
fn matrix_preview_approval_ask_bulk() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Ask, true, None);
}
#[test]
fn matrix_preview_approval_strict_single() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Strict, false, None);
}
#[test]
fn matrix_preview_approval_strict_bulk() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Strict, true, None);
}
#[test]
fn matrix_preview_approval_off_single() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Off, false, None);
}
#[test]
fn matrix_preview_approval_off_bulk() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Off, true, None);
}

#[test]
fn matrix_pending_review_ask_empty_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Ask, false, Some(false));
}

#[test]
fn matrix_pending_review_ask_deleted_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Ask, true, Some(true));
}

#[test]
fn matrix_pending_review_strict_empty_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Strict, false, Some(false));
}

#[test]
fn matrix_pending_review_strict_deleted_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Strict, true, Some(true));
}

#[test]
fn matrix_pending_review_off_empty_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Off, false, Some(false));
}

#[test]
fn matrix_pending_review_off_deleted_store() {
    preview_approval_requires_gateway_review(registry::SafetyLevel::Off, true, Some(true));
}

#[test]
fn matrix_retired_review_off_pin_store_failure() {
    retired_review_off_store_failure("pins");
}

#[test]
fn matrix_retired_review_off_quarantine_store_failure() {
    retired_review_off_store_failure("quarantine");
}

fn retired_review_off_store_failure(failed_store: &str) {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("retired-review-store-failure");
    let _data_dir = registry::DataDirOverride::set(&dir);
    write_registry(
        &dir,
        vec![mock_server_entry(
            "files",
            &dir.join("downstream.jsonl"),
            None,
        )],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Off);
    registry::save_to(&path, &reg).unwrap();
    let name = "files__echo";
    let tools = vec![
        json!({"name":name, "description":"Unseen definition.", "inputSchema":{"type":"object"}}),
    ];
    let mut failed_locks = Vec::new();
    for scope in [None, reg.active_profile_id.as_deref()] {
        conduit_lib::integrity::check(scope, &tools).unwrap();
        let quarantine = scope
            .map(|p| format!("quarantine-v2-{}.json", registry::profile_store_key(p)))
            .unwrap_or_else(|| "quarantine.json".into());
        let pins = scope
            .map(|p| format!("tool-pins-v2-{}.json", registry::profile_store_key(p)))
            .unwrap_or_else(|| "tool-pins.json".into());
        std::fs::write(
            dir.join(&quarantine),
            json!({name:{"tool":name, "change":"changed"}}).to_string(),
        )
        .unwrap();
        let displayed = conduit_lib::integrity::quarantine_list(scope).remove(0);
        conduit_lib::integrity::release_record(
            scope,
            name,
            &conduit_lib::integrity::quarantine_record_id(&displayed),
        )
        .unwrap();
        let events = conduit_lib::integrity::check_staged(scope, &tools).unwrap();
        conduit_lib::integrity::apply_quarantine(scope, &tools, &events).unwrap();
        conduit_lib::integrity::accept_quarantined_pins(scope).unwrap();
        // The server was deleted, then re-added before this daemon starts.
        conduit_lib::integrity::reconcile_definition_reviews(
            scope,
            &Registry::default(),
            &Default::default(),
        )
        .unwrap();
        assert!(!conduit_lib::integrity::pending_definition_review(scope));
        std::fs::write(
            dir.join(&quarantine),
            json!({"files__add":{"tool":"files__add", "change":"changed"}}).to_string(),
        )
        .unwrap();
        let lock = dir
            .join(if failed_store == "pins" {
                pins
            } else {
                quarantine
            })
            .with_extension("json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        failed_locks.push(lock);
    }
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-retired-review-store-failure");
    client.wait_for_tool("files__add", Duration::from_secs(30));
    for _ in 0..2 {
        assert!(
            !client.tool_names().contains(&name.to_string()),
            "Off published an unseen return after {failed_store} failure"
        );
        assert_eq!(
            client.call_tool(name, json!({"text":"unreviewed"}))["isError"],
            true
        );
        assert_eq!(
            client.call_tool(
                "toolport_call_tool",
                json!({"name":name, "arguments":{"text":"unreviewed"}})
            )["isError"],
            true
        );
        assert_eq!(
            client.call_tool("files__add", json!({"a":1,"b":2}))["isError"],
            false
        );
        std::thread::sleep(Duration::from_millis(1200));
    }
    for lock in failed_locks {
        std::fs::remove_dir(lock).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let captured = loop {
        assert!(!client.tool_names().contains(&name.to_string()));
        let records: Vec<_> = conduit_lib::integrity::all_quarantined_summaries()
            .unwrap()
            .into_iter()
            .filter(|record| record["tool"] == name)
            .collect();
        if !records.is_empty()
            && records.iter().all(|record| {
                record["has_definition"] == true && record["definition_fp"].is_string()
            })
        {
            break records;
        }
        assert!(
            Instant::now() < deadline,
            "store recovery did not recapture the review\n{}",
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let full = conduit_lib::integrity::all_quarantined().unwrap();
    for record in captured {
        assert!(full
            .iter()
            .any(|finding| finding["record_id"] == record["record_id"]
                && finding["profile"] == record["profile"]
                && finding["review_required"] == true));
        let scope = record["profile"].as_str().unwrap();
        let definition = conduit_lib::integrity::quarantine_definition(
            (!scope.is_empty()).then_some(scope),
            name,
            record["record_id"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(definition["name"], name);
        approve_displayed_quarantine(&record).unwrap();
    }
    client.wait_for_tool(name, Duration::from_secs(10));
    assert_eq!(
        client.call_tool(name, json!({"text":"approved"}))["isError"],
        false
    );
}

#[test]
fn matrix_disabled_server_keeps_pending_review_identity() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("review-disabled-server");
    let _data_dir = registry::DataDirOverride::set(&dir);
    write_registry(
        &dir,
        vec![mock_server_entry(
            "files",
            &dir.join("downstream.jsonl"),
            None,
        )],
        vec![],
    );
    let path = dir.join("registry.json");
    let reg = registry::load_from(&path).unwrap();
    let name = "files__echo";
    let tools = vec![
        json!({"name":name, "description":"Preview-era echo", "inputSchema":{"type":"object"}}),
    ];
    for scope in [None, reg.active_profile_id.as_deref()] {
        conduit_lib::integrity::check(scope, &tools).unwrap();
        let quarantine = scope
            .map(|p| format!("quarantine-v2-{}.json", registry::profile_store_key(p)))
            .unwrap_or_else(|| "quarantine.json".into());
        std::fs::write(
            dir.join(quarantine),
            json!({name:{"tool":name, "change":"changed"}}).to_string(),
        )
        .unwrap();
        let displayed = conduit_lib::integrity::quarantine_list(scope).remove(0);
        conduit_lib::integrity::release_record(
            scope,
            name,
            &conduit_lib::integrity::quarantine_record_id(&displayed),
        )
        .unwrap();
    }
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-review-disabled-server");
    client.wait_for_tool("files__add", Duration::from_secs(30));
    assert!(!client.tool_names().contains(&name.to_string()));
    let displayed: Vec<_> = conduit_lib::integrity::all_quarantined_summaries()
        .unwrap()
        .into_iter()
        .filter(|record| record["tool"] == name)
        .collect();
    assert!(!displayed.is_empty());
    assert!(displayed
        .iter()
        .all(|record| record["has_definition"] == true));
    registry::update(|reg| {
        reg.servers
            .iter_mut()
            .find(|s| s.id == "files")
            .unwrap()
            .enabled = false;
        Ok(())
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while client
        .tool_names()
        .iter()
        .any(|name| name.starts_with("files__"))
    {
        assert!(
            Instant::now() < deadline,
            "disabled server remained exposed\n{}",
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let after = conduit_lib::integrity::all_quarantined_summaries().unwrap();
    for record in &displayed {
        assert!(
            after
                .iter()
                .any(|next| next["record_id"] == record["record_id"]
                    && next["profile"] == record["profile"]),
            "disabled server retired an open Settings review"
        );
    }
    registry::update(|reg| {
        reg.servers
            .iter_mut()
            .find(|s| s.id == "files")
            .unwrap()
            .enabled = true;
        Ok(())
    })
    .unwrap();
    client.wait_for_tool("files__add", Duration::from_secs(30));
    assert!(!client.tool_names().contains(&name.to_string()));
    for record in displayed {
        approve_displayed_quarantine(&record).unwrap();
    }
    client.wait_for_tool(name, Duration::from_secs(10));
    assert_eq!(
        client.call_tool(name, json!({"text":"approved"}))["isError"],
        false
    );
}

#[test]
fn matrix_legacy_summary_release_uses_store_key() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("legacy-summary-store-key");
    let _data_dir = registry::DataDirOverride::set(&dir);
    write_registry(&dir, vec![], vec![]);
    let reg = registry::load_from(&dir.join("registry.json")).unwrap();
    let scope = reg.active_profile_id.as_deref().unwrap();
    for (profile, path) in [
        ("", dir.join("quarantine.json")),
        (
            scope,
            dir.join(format!(
                "quarantine-v2-{}.json",
                registry::profile_store_key(scope)
            )),
        ),
    ] {
        let record = json!({"tool":"wipe", "change":"changed", "ts":1, "definition":{"name":"srv__wipe", "inputSchema":{"type":"object"}}});
        std::fs::write(&path, json!({"srv__wipe":record}).to_string()).unwrap();
        let displayed = conduit_lib::integrity::all_quarantined_summaries()
            .unwrap()
            .into_iter()
            .find(|row| row["profile"] == profile)
            .unwrap();
        assert_eq!(displayed["tool"], "srv__wipe");
        assert_eq!(
            displayed["record_id"],
            conduit_lib::integrity::quarantine_record_id(&record)
        );
        assert_eq!(
            conduit_lib::integrity::quarantine_definition(
                (!profile.is_empty()).then_some(profile),
                "srv__wipe",
                displayed["record_id"].as_str().unwrap(),
            )
            .unwrap(),
            record["definition"]
        );
        let newer =
            json!({"tool":"wipe", "change":"poison", "ts":2, "definition":record["definition"]});
        std::fs::write(&path, json!({"srv__wipe":newer}).to_string()).unwrap();
        assert!(approve_displayed_quarantine(&displayed).is_err());
        let current = conduit_lib::integrity::all_quarantined_summaries()
            .unwrap()
            .into_iter()
            .find(|row| row["profile"] == profile)
            .unwrap();
        assert!(conduit_lib::integrity::release_record(
            (!profile.is_empty()).then_some(profile),
            current["tool"].as_str().unwrap(),
            current["record_id"].as_str().unwrap(),
        )
        .unwrap());
    }
}

fn quarantine_release_restores_calls(reserved_alias: bool, product_release: bool) {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("quarantine-release");
    let _data_dir = registry::DataDirOverride::set(&dir);
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("files", &transcript, None)],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Strict);
    reg.quarantine_on_drift = true;
    let exposed = "files__echo";
    let policy_name = if reserved_alias {
        reg.tool_overrides.insert(
            "files".into(),
            std::collections::HashMap::from([(
                "echo".into(),
                registry::ToolOverride {
                    name: Some("toolport_custom_echo".into()),
                    description: None,
                    unknown_fields: Default::default(),
                },
            )]),
        );
        "toolport_custom_echo"
    } else {
        exposed
    };
    registry::save_to(&path, &reg).unwrap();
    let profile = reg.active_profile_id.as_deref().unwrap();
    let stores = [
        dir.join("quarantine.json"),
        dir.join(format!(
            "quarantine-v2-{}.json",
            registry::profile_store_key(profile)
        )),
    ];
    for store in &stores {
        std::fs::write(
            store,
            json!({(policy_name): {"server": "files", "tool": "echo", "change": "changed"}})
                .to_string(),
        )
        .unwrap();
    }
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-quarantine-release");
    client.wait_for_tool("__add", Duration::from_secs(30));
    assert!(!client.tool_names().contains(&exposed.to_string()));
    for name in [policy_name, exposed] {
        assert_eq!(
            client.call_tool(name, json!({"text": "held"}))["isError"],
            true
        );
        assert_eq!(
            client.call_tool(
                "toolport_call_tool",
                json!({"name": name, "arguments": {"text": "held"}}),
            )["isError"],
            true
        );
    }

    if product_release {
        // The first product approval has no saved definition or pin to trust.
        // It must capture the live definition for one additional bound review,
        // then publish on that approval without a registry edit or reconnect.
        let displayed = conduit_lib::integrity::all_quarantined_summaries().unwrap();
        assert_eq!(displayed.len(), 2);
        for record in displayed {
            assert_eq!(
                record["tool"], policy_name,
                "UI release must use the store key, not the older tool field"
            );
            approve_displayed_quarantine(&record).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let captured = loop {
            let records: Vec<_> = conduit_lib::integrity::all_quarantined_summaries()
                .unwrap()
                .into_iter()
                .filter(|record| record["tool"] == policy_name)
                .collect();
            if !records.is_empty()
                && records.iter().all(|record| {
                    record["has_definition"] == true && record["definition_fp"].is_string()
                })
            {
                break records;
            }
            assert!(
                Instant::now() < deadline,
                "legacy release never captured a reviewable definition\n{}",
                client.diagnostics()
            );
            assert!(!client.tool_names().contains(&exposed.to_string()));
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(!client.tool_names().contains(&exposed.to_string()));
        assert_eq!(
            client.call_tool(exposed, json!({"text": "unreviewed"}))["isError"],
            true
        );
        assert_eq!(
            client.call_tool(
                "toolport_call_tool",
                json!({"name": exposed, "arguments": {"text": "unreviewed"}}),
            )["isError"],
            true
        );
        for record in captured {
            let scope = record["profile"].as_str().unwrap();
            let definition = conduit_lib::integrity::quarantine_definition(
                (!scope.is_empty()).then_some(scope),
                policy_name,
                record["record_id"].as_str().unwrap(),
            )
            .unwrap();
            assert_eq!(definition["name"], policy_name);
            assert!(definition["inputSchema"].is_object());
            assert!(record["reason"]
                .as_str()
                .unwrap()
                .contains("no saved definition"));
            let scope = record["profile"].as_str().unwrap();
            conduit_lib::integrity::release_record(
                (!scope.is_empty()).then_some(scope),
                policy_name,
                record["record_id"].as_str().unwrap(),
            )
            .unwrap();
        }
    } else {
        // The watcher explicitly supports hand edits as well as product release.
        for store in &stores {
            std::fs::write(store, "{}").unwrap();
        }
    }
    client.wait_for_tool_where(exposed, |name| name == exposed, Duration::from_secs(10));
    for (name, arguments) in [
        (exposed, json!({"text": "released"})),
        (
            "toolport_call_tool",
            json!({"name": exposed, "arguments": {"text": "released"}}),
        ),
    ] {
        let result = client.call_tool(name, arguments);
        assert_ne!(result["isError"], true, "released call failed: {result}");
        assert!(result.to_string().contains("released"), "{result}");
    }
    if reserved_alias {
        assert!(!client.tool_names().contains(&policy_name.to_string()));
        assert_eq!(client.call_tool(policy_name, json!({}))["isError"], true);
        assert_eq!(
            client.call_tool(
                "toolport_call_tool",
                json!({"name": policy_name, "arguments": {}}),
            )["isError"],
            true
        );
    }
}

#[test]
fn matrix_quarantine_release_reserved_alias_product() {
    quarantine_release_restores_calls(true, true);
}

#[test]
fn matrix_quarantine_release_reserved_alias_disk() {
    quarantine_release_restores_calls(true, false);
}

#[test]
fn matrix_quarantine_release_normal_product() {
    quarantine_release_restores_calls(false, true);
}

#[test]
fn matrix_quarantine_release_normal_disk() {
    quarantine_release_restores_calls(false, false);
}

#[test]
fn matrix_pooling_rooted_servers_launch_only_for_authorized_profiles() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-profile-launches");
    let root = fixture.add("root");
    let first_transcript = dir.join("first.jsonl");
    let second_transcript = dir.join("second.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("first", &first_transcript, Some("${ROOT}")),
            mock_server_entry("second", &second_transcript, Some("${ROOT}")),
        ],
        vec![
            profile("first-profile", &["first"]),
            profile("second-profile", &["second"]),
        ],
    );
    let options = |profile: &'static str| AdapterOptions {
        profile: Some(profile),
        roots: vec![root.clone()],
        ..AdapterOptions::default()
    };
    let mut first = spawn_adapter(&dir, &options("first-profile"));
    first.initialize("matrix-root-first-profile");
    first.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(transcript_initialize_count(&first_transcript), 1);
    assert_eq!(
        transcript_initialize_count(&second_transcript),
        0,
        "the first profile must not launch the other profile's rooted server"
    );

    let mut second = spawn_adapter(&dir, &options("second-profile"));
    second.initialize("matrix-root-second-profile");
    second.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(transcript_initialize_count(&first_transcript), 1);
    assert_eq!(transcript_initialize_count(&second_transcript), 1);
}

#[test]
fn matrix_pooling_rooted_catalog_change_reaches_only_its_root() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-catalog-change");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let mut a = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a],
            ..AdapterOptions::default()
        },
    );
    let mut b = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_b],
            ..AdapterOptions::default()
        },
    );
    a.initialize("matrix-root-catalog-a");
    b.initialize("matrix-root-catalog-b");
    let grow = a.wait_for_tool("__grow", Duration::from_secs(30));
    b.wait_for_tool("__grow", Duration::from_secs(30));
    for client in [&a, &b] {
        while client.lines.try_recv().is_ok() {}
        client.pending_notifications.lock().unwrap().clear();
    }

    a.call_tool(&grow, json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = a
            .observed_message(remaining.max(Duration::from_millis(1)))
            .expect("root A did not receive tools/list_changed");
        if message["method"] == "notifications/tools/list_changed" {
            break;
        }
    }
    a.wait_for_tool("__greet", Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(message) = b.observed_message(remaining) else {
            break;
        };
        assert_ne!(
            message["method"], "notifications/tools/list_changed",
            "root B received root A's tool catalog change"
        );
    }
    assert!(!b.tool_names().iter().any(|name| name.ends_with("__greet")));
    assert_eq!(transcript_initialize_count(&transcript), 2);
}

#[test]
fn matrix_pooling_equal_resource_uris_keep_rooted_subscriptions_separate() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-resource-subscriptions");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let transcript = dir.join("downstream.jsonl");
    let trace = dir.join("downstream.wire.jsonl");
    write_registry(
        &dir,
        vec![traced_mock_server_entry(
            "mock",
            &transcript,
            &trace,
            Some("${ROOT}"),
        )],
        vec![],
    );
    let options = |root| AdapterOptions {
        roots: vec![root],
        ..AdapterOptions::default()
    };
    let mut a = spawn_adapter(&dir, &options(root_a));
    let mut b = spawn_adapter(&dir, &options(root_b));
    a.initialize("matrix-root-sub-a");
    b.initialize("matrix-root-sub-b");
    let grow = a.wait_for_tool("__grow", Duration::from_secs(30));
    b.wait_for_tool("__grow", Duration::from_secs(30));
    for client in [&mut a, &mut b] {
        let reply = client.request("resources/subscribe", json!({ "uri": "mock://base" }));
        assert_eq!(reply["result"], json!({}), "subscribe failed: {reply}");
        while client.lines.try_recv().is_ok() {}
    }

    a.next_id += 1;
    let grow_id = a.next_id;
    a.send(json!({
        "jsonrpc": "2.0",
        "id": grow_id,
        "method": "tools/call",
        "params": { "name": grow, "arguments": {} }
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_reply = false;
    let mut got_update = false;
    loop {
        if got_reply && got_update {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = a
            .lines
            .recv_timeout(remaining.max(Duration::from_millis(1)))
            .unwrap_or_else(|error| {
                panic!(
                    "root A did not receive its resource update ({error})\ntranscript:\n{}\n{}",
                    std::fs::read_to_string(&transcript).unwrap_or_default(),
                    a.diagnostics()
                )
            });
        let message: Value = serde_json::from_str(&line).expect("valid notification");
        if message["id"] == grow_id {
            assert!(message.get("result").is_some(), "grow failed: {message}");
            got_reply = true;
        }
        if message["method"] == "notifications/resources/updated" {
            assert_eq!(message["params"]["uri"], "mock://base");
            got_update = true;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = b.lines.recv_timeout(remaining) else {
            break;
        };
        let message: Value = serde_json::from_str(&line).expect("valid notification");
        assert_ne!(
            message["method"], "notifications/resources/updated",
            "root B received root A's resource update"
        );
    }
    assert_eq!(
        transcript_initialize_count(&transcript),
        2,
        "unexpected rooted downstream initialization\n{}\nroot A:\n{}\nroot B:\n{}",
        launch_evidence(&transcript, &trace),
        a.diagnostics(),
        b.diagnostics()
    );
}

#[test]
fn matrix_pooling_rooted_server_request_returns_to_the_originating_adapter() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("rooted-server-request");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let options = |root| AdapterOptions {
        roots: vec![root],
        elicitation: true,
        ..AdapterOptions::default()
    };
    let mut origin = spawn_adapter(&dir, &options(root_a));
    let mut other = spawn_adapter(&dir, &options(root_b));
    origin.initialize("matrix-rooted-origin");
    other.initialize("matrix-rooted-other");
    let tool = origin.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    other.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    let result = origin.call_tool(&tool, json!({}));
    assert!(
        text_of(&result).contains("legacy confirmed"),
        "the rooted server request did not reach its caller: {result}"
    );
    assert_eq!(origin.elicitation_queries.load(Ordering::Relaxed), 1);
    assert_eq!(other.elicitation_queries.load(Ordering::Relaxed), 0);
    assert_eq!(transcript_initialize_count(&transcript), 2);
}

#[test]
fn matrix_pooling_unused_root_launch_exits_while_another_root_stays_live() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-launch-retirement");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let before = mock_child_process_count(&dir);
    let mut a = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a],
            ..AdapterOptions::default()
        },
    );
    let mut b = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_b],
            ..AdapterOptions::default()
        },
    );
    a.initialize("matrix-retire-a");
    b.initialize("matrix-retire-b");
    let a_pwd = a.wait_for_tool("__pwd", Duration::from_secs(30));
    let b_pwd = b.wait_for_tool("__pwd", Duration::from_secs(30));
    a.call_tool(&a_pwd, json!({}));
    b.call_tool(&b_pwd, json!({}));
    assert_eq!(mock_child_process_count(&dir).saturating_sub(before), 2);

    a.close_stdin();
    assert!(a.wait_exit(Duration::from_secs(10)).success());
    let deadline = Instant::now() + Duration::from_secs(10);
    while mock_child_process_count(&dir).saturating_sub(before) > 1 {
        assert!(
            Instant::now() < deadline,
            "unused root child stayed live:\n{}",
            process_report("mock-mcp-server").join("\n")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!b.call_tool(&b_pwd, json!({}))["isError"]
        .as_bool()
        .unwrap_or(false));
    assert_eq!(transcript_initialize_count(&transcript), 2);
}

#[test]
fn matrix_pooling_root_views_keep_one_ordinary_child() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("mixed-root-pool");
    let root_a = fixture.add("root-a");
    let root_b = fixture.add("root-b");
    let ordinary_log = dir.join("ordinary.jsonl");
    let rooted_log = dir.join("rooted.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("ordinary", &ordinary_log, None),
            mock_server_entry("rooted", &rooted_log, Some("${ROOT}")),
        ],
        vec![],
    );
    let before = mock_child_process_count(&dir);
    let mut a = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a],
            ..AdapterOptions::default()
        },
    );
    let mut b = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_b],
            ..AdapterOptions::default()
        },
    );
    a.initialize("matrix-mixed-a");
    b.initialize("matrix-mixed-b");
    for client in [&mut a, &mut b] {
        let ordinary = client.wait_for_tool("ordinary__echo", Duration::from_secs(30));
        let rooted = client.wait_for_tool("rooted__pwd", Duration::from_secs(30));
        assert_eq!(
            text_of(&client.call_tool(&ordinary, json!({ "text": "shared" }))),
            "shared"
        );
        client.call_tool(&rooted, json!({}));
    }
    assert_eq!(transcript_initialize_count(&ordinary_log), 1);
    assert_eq!(transcript_initialize_count(&rooted_log), 2);
    assert_eq!(mock_child_process_count(&dir).saturating_sub(before), 3);
}

#[test]
fn matrix_pooling_root_restarts_only_when_its_effective_spec_changes() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-secret-generation");
    let root = fixture.add("project");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let before = mock_child_process_count(&dir);
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root],
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-root-secret-generation");
    let pwd = client.wait_for_tool("__pwd", Duration::from_secs(30));
    client.call_tool(&pwd, json!({}));
    assert_eq!(transcript_initialize_count(&transcript), 1);

    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).expect("load fixture registry");
    reg.secrets_generation += 1;
    registry::save_to(&path, &reg).expect("rotate secret generation");
    // An unrelated vault revision must leave this plain server warm.
    std::thread::sleep(Duration::from_millis(2200));
    assert!(client.call_tool(&pwd, json!({}))["isError"] != true);
    assert_eq!(transcript_initialize_count(&transcript), 1);
    // Changing a connection input retires only that effective launch.
    reg.servers[0].env.push(registry::EnvVar {
        key: "ROOT_LAUNCH_REVISION".into(),
        value: Some("2".into()),
        secret: false,
        unknown_fields: Default::default(),
    });
    registry::save_to(&path, &reg).expect("change root launch spec");
    demand_root_replacement(
        &mut client,
        &transcript,
        &pwd,
        "initialize",
        "the old rooted launch survived an effective spec change",
    );
    assert!(
        client.call_tool(&pwd, json!({}))["isError"] != true,
        "replacement child must remain callable"
    );
    let settled = Instant::now() + Duration::from_secs(10);
    while mock_child_process_count(&dir).saturating_sub(before) != 1 {
        assert!(
            Instant::now() < settled,
            "root launch did not settle to one live child: {}\n{}",
            process_report("mock-mcp-server").join("\n"),
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        client.call_tool(&pwd, json!({}))["isError"] != true,
        "replacement child must remain callable"
    );
}

#[test]
fn matrix_pooling_rooted_subscription_survives_an_effective_spec_change() {
    rooted_subscription_rollover(false);
}

#[test]
fn matrix_pooling_rooted_subscription_survives_a_slow_replacement_call() {
    rooted_subscription_rollover(true);
}

fn rooted_subscription_rollover(slow_call: bool) {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-subscription-rollover");
    let root = fixture.add("project");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, Some("${ROOT}"))],
        vec![],
    );
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root],
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-root-subscription-rollover");
    let pwd = client.wait_for_tool("__pwd", Duration::from_secs(30));
    let grow = client.wait_for_tool("__grow", Duration::from_secs(30));
    let subscribe = client.request("resources/subscribe", json!({ "uri": "mock://base" }));
    assert_eq!(
        subscribe["result"],
        json!({}),
        "subscribe failed: {subscribe}"
    );
    assert_eq!(
        transcript_method_count(&transcript, "resources/subscribe"),
        1
    );

    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).expect("load fixture registry");
    reg.secrets_generation += 1;
    reg.servers[0].env.push(registry::EnvVar {
        key: "ROOT_LAUNCH_REVISION".into(),
        value: Some("2".into()),
        secret: false,
        unknown_fields: Default::default(),
    });
    if slow_call {
        // Delay only the replacement. Its first demand completes after the
        // rollover deadline, but inside the existing RPC budget.
        reg.servers[0].env.push(EnvVar {
            key: "MOCK_MCP_CALL_DELAY_MS".into(),
            value: Some("11000".into()),
            secret: false,
            unknown_fields: Default::default(),
        });
    }
    registry::save_to(&path, &reg).expect("rotate secret generation");
    demand_root_replacement(
        &mut client,
        &transcript,
        &pwd,
        "resources/subscribe",
        "replacement rooted child did not resume the subscription",
    );
    assert_eq!(
        transcript_method_count(&transcript, "resources/subscribe"),
        2,
        "the replacement child did not resume the subscription"
    );
    if slow_call {
        return;
    }
    while client.lines.try_recv().is_ok() {}

    client.next_id += 1;
    let grow_id = client.next_id;
    client.send(json!({
        "jsonrpc": "2.0",
        "id": grow_id,
        "method": "tools/call",
        "params": { "name": grow, "arguments": {} }
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_reply = false;
    let mut got_update = false;
    while !got_reply || !got_update {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = client
            .lines
            .recv_timeout(remaining.max(Duration::from_millis(1)))
            .expect("replacement child did not deliver its resource update");
        let message: Value = serde_json::from_str(&line).expect("valid gateway frame");
        if message["id"] == grow_id {
            assert!(message.get("result").is_some(), "grow failed: {message}");
            got_reply = true;
        }
        if message["method"] == "notifications/resources/updated" {
            assert_eq!(message["params"]["uri"], "mock://base");
            got_update = true;
        }
    }
}

#[test]
fn matrix_pooling_live_root_change_drops_the_old_resource_subscription() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-subscription-change");
    let root_a = std::fs::canonicalize(fixture.add("root-a")).expect("root A");
    let root_b = std::fs::canonicalize(fixture.add("root-b")).expect("root B");
    let transcript = dir.join("downstream.jsonl");
    let trace = dir.join("downstream.wire.jsonl");
    write_registry(
        &dir,
        vec![traced_mock_server_entry(
            "mock",
            &transcript,
            &trace,
            Some("${ROOT}"),
        )],
        vec![],
    );
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            roots: vec![root_a.clone()],
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-live-root-subscription");
    let pwd = client.wait_for_tool("__pwd", Duration::from_secs(30));
    let grow = client.wait_for_tool("__grow", Duration::from_secs(30));
    let subscribe = client.request("resources/subscribe", json!({ "uri": "mock://base" }));
    assert_eq!(
        subscribe["result"],
        json!({}),
        "subscribe failed: {subscribe}"
    );
    let queries_before = client.roots_queries.load(Ordering::Relaxed);

    client.set_roots(vec![root_b.clone()]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = client.call_tool(&pwd, json!({}));
        let current = text_of(&reply);
        if std::fs::canonicalize(&current).ok().as_ref() == Some(&root_b) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "root change never selected B: {reply}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(client.roots_queries.load(Ordering::Relaxed) > queries_before);
    assert_eq!(
        transcript_initialize_count(&transcript),
        2,
        "unexpected rooted downstream initialization\n{}\n{}",
        launch_evidence(&transcript, &trace),
        client.diagnostics()
    );
    assert_eq!(
        transcript_method_count(&transcript, "resources/subscribe"),
        1,
        "a subscription for root A must not silently move to root B"
    );

    let subscribe = client.request("resources/subscribe", json!({ "uri": "mock://base" }));
    assert_eq!(
        subscribe["result"],
        json!({}),
        "B subscribe failed: {subscribe}"
    );
    assert_eq!(
        transcript_method_count(&transcript, "resources/subscribe"),
        2
    );
    while client.lines.try_recv().is_ok() {}
    client.next_id += 1;
    let grow_id = client.next_id;
    client.send(json!({
        "jsonrpc": "2.0",
        "id": grow_id,
        "method": "tools/call",
        "params": { "name": grow, "arguments": {} }
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got_reply = false;
    let mut got_update = false;
    while !got_reply || !got_update {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = client
            .lines
            .recv_timeout(remaining.max(Duration::from_millis(1)))
            .expect("new root did not deliver its resource update");
        let message: Value = serde_json::from_str(&line).expect("valid gateway frame");
        if message["id"] == grow_id {
            assert!(message.get("result").is_some(), "grow failed: {message}");
            got_reply = true;
        }
        if message["method"] == "notifications/resources/updated" {
            assert_eq!(message["params"]["uri"], "mock://base");
            got_update = true;
        }
    }
}

// ---------------------------------------------------------------------------
// Family 4: per-principal routing (P3.1 / P3.3)
// ---------------------------------------------------------------------------

#[test]
fn matrix_routing_identical_request_ids_stay_per_session() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("id-collision");
    let transcript = dir.join("downstream.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );

    let mut client_a = spawn_adapter(&dir, &AdapterOptions::default());
    let mut client_b = spawn_adapter(&dir, &AdapterOptions::default());
    client_a.initialize("matrix-ids-a");
    client_b.initialize("matrix-ids-b");
    let tool_a = client_a.wait_for_tool("__echo", Duration::from_secs(30));
    let tool_b = client_b.wait_for_tool("__echo", Duration::from_secs(30));

    // Both clients choose the same id for in-flight calls with different
    // payloads; each answer must come back on the session that asked.
    client_a.send(json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": tool_a, "arguments": { "text": "from-a" } }
    }));
    client_b.send(json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": tool_b, "arguments": { "text": "from-b" } }
    }));
    assert_eq!(text_of(&client_a.response_to(7)["result"]), "from-a");
    assert_eq!(text_of(&client_b.response_to(7)["result"]), "from-b");
}

#[test]
fn matrix_routing_profiles_cannot_reach_servers_outside_their_scope() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("profile-scope");
    let transcript_one = dir.join("one.jsonl");
    let transcript_two = dir.join("two.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &transcript_one, None),
            mock_server_entry("two", &transcript_two, None),
        ],
        vec![
            profile("scope-one", &["one"]),
            profile("scope-two", &["two"]),
        ],
    );

    let mut scoped_one = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("scope-one"),
            ..AdapterOptions::default()
        },
    );
    let mut scoped_two = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("scope-two"),
            ..AdapterOptions::default()
        },
    );
    scoped_one.initialize("matrix-scope-one");
    scoped_two.initialize("matrix-scope-two");

    // A partial adapter claim must not fall back to the daemon bearer's
    // unscoped administrative identity.
    let descriptor = wait_for_descriptor(&dir, Duration::from_secs(10));
    let endpoint = descriptor["endpoint"].as_str().expect("endpoint");
    let token = descriptor["token"].as_str().expect("token");
    let rejected = conduit_lib::http_client::agent()
        .post(&format!("http://{endpoint}/mcp"))
        .set_header("Authorization", &format!("Bearer {token}"))
        .set_header(
            conduit_lib::stdio_adapter::ADAPTER_PROFILE_HEADER,
            "scope-two",
        )
        .set_header("Content-Type", "application/json")
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .retain_status_body();
    assert!(
        matches!(
            rejected,
            Err(conduit_lib::http_client::Error::Status(401, _))
        ),
        "a profile claim without a client id must be refused"
    );
    let rejected_root = conduit_lib::http_client::agent()
        .post(&format!("http://{endpoint}/mcp"))
        .set_header("Authorization", &format!("Bearer {token}"))
        .set_header(conduit_lib::stdio_adapter::ADAPTER_CWD_HEADER, "!!!")
        .set_header("Content-Type", "application/json")
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .retain_status_body();
    assert!(
        matches!(
            rejected_root,
            Err(conduit_lib::http_client::Error::Status(401, _))
        ),
        "a root claim without a client id must be refused"
    );
    let malformed_root = conduit_lib::http_client::agent()
        .post(&format!("http://{endpoint}/mcp"))
        .set_header("Authorization", &format!("Bearer {token}"))
        .set_header(
            conduit_lib::stdio_adapter::ADAPTER_CLIENT_ID_HEADER,
            "matrix-root",
        )
        .set_header(conduit_lib::stdio_adapter::ADAPTER_CWD_HEADER, "!!!")
        .set_header("Content-Type", "application/json")
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .retain_status_body();
    assert!(
        matches!(
            malformed_root,
            Err(conduit_lib::http_client::Error::Status(401, _))
        ),
        "a malformed root claim must be refused"
    );

    scoped_one.wait_for_tool_where(
        "the one__ prefix",
        |name| name.starts_with("one__"),
        Duration::from_secs(30),
    );
    scoped_two.wait_for_tool_where(
        "the two__ prefix",
        |name| name.starts_with("two__"),
        Duration::from_secs(30),
    );
    let names_one = scoped_one.tool_names();
    let names_two = scoped_two.tool_names();
    assert!(
        names_one.iter().any(|n| n.starts_with("one__"))
            && !names_one.iter().any(|n| n.starts_with("two__")),
        "scope-one must see only its own server: {names_one:?}"
    );
    assert!(
        names_two.iter().any(|n| n.starts_with("two__"))
            && !names_two.iter().any(|n| n.starts_with("one__")),
        "scope-two must see only its own server: {names_two:?}"
    );

    // And not just hidden: a direct call to an out-of-scope tool is refused.
    let out_of_scope = names_two
        .iter()
        .find(|name| name.starts_with("two__"))
        .expect("scope-two exposes its downstream tool")
        .clone();
    let before = transcript_method_count(&transcript_two, "tools/call");
    let reply = scoped_one.request(
        "tools/call",
        json!({ "name": out_of_scope, "arguments": {} }),
    );
    assert!(
        reply["result"]["isError"] == true || reply.get("error").is_some(),
        "an out-of-scope call must be refused: {reply}"
    );
    assert_eq!(
        transcript_method_count(&transcript_two, "tools/call"),
        before,
        "the out-of-scope call reached the downstream server"
    );
}

#[test]
fn matrix_routing_live_profile_change_reopens_the_adapter_session() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("live-rescope");
    let path = dir.join("registry.json");
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &dir.join("one.jsonl"), None),
            mock_server_entry("two", &dir.join("two.jsonl"), None),
        ],
        vec![
            profile("scope-one", &["one"]),
            profile("scope-two", &["two"]),
        ],
    );
    discovery_support::select_full(&dir, "matrix-rescope");
    let mut reg = registry::load_from(&path).expect("load fixture registry");
    reg.client_scopes
        .insert("matrix-rescope".to_string(), "scope-one".to_string());
    registry::save_to(&path, &reg).expect("set initial client scope");

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            client_id: Some("matrix-rescope"),
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-rescope");
    client.wait_for_tool_where(
        "the one__ prefix",
        |name| name.starts_with("one__"),
        Duration::from_secs(30),
    );

    reg.client_scopes
        .insert("matrix-rescope".to_string(), "scope-two".to_string());
    registry::save_to(&path, &reg).expect("change client scope");
    // The daemon refuses the old session before dispatch. The adapter reopens it
    // and sends the refused request again, so the client never sees the rescope
    // as an error.
    let names = list_until_no_error(
        &mut client,
        |names| names.iter().any(|name| name.starts_with("two__")),
        "the two__ prefix after the rescope",
    );
    assert!(
        !names.iter().any(|name| name.starts_with("one__")),
        "the reopened session still exposes the old profile: {names:?}"
    );
}

/// Poll tools/list until `done` holds, failing on any error reply. A scope change
/// must reach the client as the new catalog, never as a failed request.
fn list_until_no_error(
    client: &mut AdapterClient,
    done: impl Fn(&[String]) -> bool,
    label: &str,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let reply = client.request("tools/list", json!({}));
        assert!(
            reply.get("error").is_none(),
            "a scope change surfaced as an error: {reply}\n{}",
            client.diagnostics()
        );
        let names: Vec<String> = reply["result"]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str().map(str::to_string))
            .collect();
        if done(&names) {
            return names;
        }
        assert!(
            Instant::now() < deadline,
            "no catalog matching {label} before the deadline: {names:?}\n{}",
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Turn one server off in the active profile, the way a Team handoff swaps a
/// personal server for its Team copy, then wait until `observer` sees the change.
/// The observer is a separate session, so the session under test sends nothing
/// until the daemon has loaded the new enabled set.
fn disable_and_observe(dir: &Path, server: &str, observer: &mut AdapterClient) {
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).expect("load fixture registry");
    let active = reg.active_profile_id();
    reg.set_server_enabled(&active, server, false)
        .expect("disable the server");
    registry::save_to(&path, &reg).expect("save the enabled-set change");
    let prefix = format!("{server}__");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let reply = observer.request("tools/list", json!({}));
        let visible = reply["result"]["tools"].as_array().is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with(&prefix))
            })
        });
        if reply.get("result").is_some() && !visible {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon never loaded the enabled-set change\n{}",
            observer.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn enabled_set_fixture(tag: &str) -> (Fixture, PathBuf, AdapterClient, AdapterClient) {
    let (fixture, dir) = Fixture::new(tag);
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &dir.join("one.jsonl"), None),
            mock_server_entry("two", &dir.join("two.jsonl"), None),
        ],
        vec![],
    );
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    let mut observer = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize(tag);
    observer.initialize(&format!("{tag}-observer"));
    for session in [&mut client, &mut observer] {
        session.wait_for_tool_where(
            "both servers",
            |name| name.starts_with("two__"),
            Duration::from_secs(30),
        );
        session.wait_for_tool_where(
            "both servers",
            |name| name.starts_with("one__"),
            Duration::from_secs(30),
        );
    }
    (fixture, dir, client, observer)
}

/// Wait for a downstream transcript to settle at exactly `expected` calls.
fn assert_call_count(path: &Path, expected: usize, label: &str) {
    wait_until(
        || transcript_method_count(path, "tools/call") >= expected,
        label,
        Duration::from_secs(10),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        transcript_method_count(path, "tools/call"),
        expected,
        "{label}"
    );
}

#[test]
fn matrix_routing_enabled_set_change_resends_a_refused_call_once() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir, mut client, mut observer) = enabled_set_fixture("enabled-set");
    let transcript = dir.join("one.jsonl");
    let echo = client.wait_for_tool_where(
        "one__echo",
        |name| name.starts_with("one__") && name.ends_with("__echo"),
        Duration::from_secs(30),
    );
    assert_eq!(
        text_of(&client.call_tool(&echo, json!({ "text": "before" }))),
        "before"
    );
    let calls = transcript_method_count(&transcript, "tools/call");

    disable_and_observe(&dir, "two", &mut observer);

    // The client's session belongs to the old enabled set. Its next request is
    // refused before dispatch, then sent once more on a fresh session.
    let reply = client.request(
        "tools/call",
        json!({ "name": echo, "arguments": { "text": "after" } }),
    );
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"] != true,
        "the refused call was not recovered: {reply}\n{}",
        client.diagnostics()
    );
    assert_eq!(text_of(&reply["result"]), "after");
    assert_call_count(&transcript, calls + 1, "the resent call ran exactly once");
}

#[test]
fn matrix_routing_resent_call_uses_the_narrowed_enabled_set() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir, mut client, mut observer) = enabled_set_fixture("narrowed-set");
    let transcript = dir.join("two.jsonl");
    let removed = client.wait_for_tool_where(
        "two__echo",
        |name| name.starts_with("two__") && name.ends_with("__echo"),
        Duration::from_secs(30),
    );
    let calls = transcript_method_count(&transcript, "tools/call");

    disable_and_observe(&dir, "two", &mut observer);

    // The fresh session no longer includes the disabled server, so the gateway
    // itself refuses the call. It must not reach the downstream, and it must not
    // look like a transport failure.
    let reply = client.request(
        "tools/call",
        json!({ "name": removed, "arguments": { "text": "blocked" } }),
    );
    assert!(
        !reply.to_string().contains("host daemon request failed"),
        "the refused session reached the client: {reply}\n{}",
        client.diagnostics()
    );
    assert!(
        reply["result"]["isError"] == true || reply.get("error").is_some(),
        "a call to a disabled server must be refused: {reply}"
    );
    assert_call_count(&transcript, calls, "the disabled server never ran the call");
}

#[test]
fn matrix_routing_profile_tool_scopes_are_independent_on_one_shared_server() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("tool-scope");
    let transcript = dir.join("shared.jsonl");
    let mut echo_only = profile("echo-only", &["shared"]);
    echo_only
        .tool_scope
        .insert("shared".to_string(), vec!["echo".to_string()]);
    let mut add_only = profile("add-only", &["shared"]);
    add_only
        .tool_scope
        .insert("shared".to_string(), vec!["add".to_string()]);
    write_registry(
        &dir,
        vec![mock_server_entry("shared", &transcript, None)],
        vec![echo_only, add_only],
    );

    let mut echo = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("echo-only"),
            ..AdapterOptions::default()
        },
    );
    let mut add = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("add-only"),
            ..AdapterOptions::default()
        },
    );
    echo.initialize("matrix-tool-scope-echo");
    add.initialize("matrix-tool-scope-add");
    let echo_tool = echo.wait_for_tool("__echo", Duration::from_secs(30));
    let add_tool = add.wait_for_tool("__add", Duration::from_secs(30));
    assert!(!echo.tool_names().contains(&add_tool));
    assert!(!add.tool_names().contains(&echo_tool));
    assert_eq!(
        text_of(&echo.call_tool(&echo_tool, json!({ "text": "yes" }))),
        "yes"
    );
    assert!(add.call_tool(&add_tool, json!({ "a": 2, "b": 3 }))["isError"] != true);
    assert_eq!(
        echo.call_tool(&add_tool, json!({ "a": 2, "b": 3 }))["isError"],
        true,
        "a direct call must not bypass the profile's tool allowlist"
    );
    assert_eq!(transcript_initialize_count(&transcript), 1);
}

#[test]
fn matrix_routing_approved_call_rebinds_to_its_profile_view() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("profile-hitl");
    let transcript = dir.join("shared.jsonl");
    let mut echo_only = profile("echo-only", &["shared"]);
    echo_only
        .tool_scope
        .insert("shared".to_string(), vec!["echo".to_string()]);
    let mut add_only = profile("add-only", &["shared"]);
    add_only
        .tool_scope
        .insert("shared".to_string(), vec!["add".to_string()]);
    let mut server = mock_server_entry("shared", &transcript, None);
    // Strict asks before non-destructive calls to untrusted servers.
    server.source = Some("shared".to_string());
    write_registry(&dir, vec![server], vec![echo_only, add_only]);
    let registry_path = dir.join("registry.json");
    let mut reg = registry::load_from(&registry_path).expect("load registry");
    reg.set_safety_level(registry::SafetyLevel::Strict);
    registry::save_to(&registry_path, &reg).expect("enable approval");

    let listener = TcpListener::bind("127.0.0.1:0").expect("approval listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let token = "matrix-approval-token".to_string();
    let descriptor = EndpointDescriptor {
        endpoint: listener.local_addr().unwrap().to_string(),
        unix_endpoint: None,
        token: token.clone(),
    };
    std::fs::write(
        dir.join(approval::ENDPOINT_FILE),
        serde_json::to_vec(&descriptor).unwrap(),
    )
    .expect("approval descriptor");
    let broker_stop = Arc::new(AtomicBool::new(false));
    let broker_requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::clone(&broker_stop);
    let requests = Arc::clone(&broker_requests);
    let broker = std::thread::spawn(move || {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // BSD may inherit nonblocking mode from the listener. The
                    // broker waits for the request after answering the challenge.
                    stream
                        .set_nonblocking(false)
                        .expect("blocking approval socket");
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("approval challenge");
                    let challenge: BrokerChallenge =
                        serde_json::from_str(&line).expect("valid challenge");
                    let proof = BrokerProof {
                        toolport_approval_proof: approval::challenge_proof(
                            &token,
                            &challenge.toolport_approval_challenge,
                        ),
                    };
                    writeln!(stream, "{}", serde_json::to_string(&proof).unwrap())
                        .expect("approval proof");
                    line.clear();
                    reader.read_line(&mut line).expect("approval request");
                    let request: approval::ApprovalRequest =
                        serde_json::from_str(&line).expect("valid approval request");
                    assert_eq!(request.server, "shared");
                    requests.lock().unwrap().push(request.tool);
                    writeln!(stream, "\"approved\"").expect("approval decision");
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline || !requests.lock().unwrap().is_empty(),
                        "no approval request"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("approval accept failed: {error}"),
            }
        }
    });
    let mut echo = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("echo-only"),
            ..AdapterOptions::default()
        },
    );
    let mut add = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("add-only"),
            ..AdapterOptions::default()
        },
    );
    echo.initialize("matrix-hitl-echo");
    add.initialize("matrix-hitl-add");
    let echo_tool = echo.wait_for_tool("__echo", Duration::from_secs(30));
    let add_tool = add.wait_for_tool("__add", Duration::from_secs(30));
    assert!(!add.tool_names().contains(&echo_tool));
    assert_eq!(
        text_of(&echo.call_tool(&echo_tool, json!({ "text": "approved" }))),
        "approved"
    );
    let before = transcript_method_count(&transcript, "tools/call");
    let rejected = echo.call_tool(&add_tool, json!({ "a": 2, "b": 3 }));
    broker_stop.store(true, Ordering::Release);
    broker.join().expect("approval broker");
    assert_eq!(*broker_requests.lock().unwrap(), ["echo"]);
    assert_eq!(transcript_method_count(&transcript, "tools/call"), before);
    assert!(
        rejected["isError"] == true,
        "approval did not preserve the caller's tool scope"
    );
}

/// Toolport's Codex entry sets `supports_parallel_tool_calls`, so Codex may send
/// overlapping calls down one stdio adapter. Every call here waits on a human
/// approval, one makes a server-to-client elicitation round trip while another is
/// parked at the server, and the two sleeps only answer once both reached the
/// server at the same time.
#[test]
fn matrix_overlapping_calls_through_one_adapter_keep_their_answers() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("adapter-overlap");
    let transcript = dir.join("parallel.jsonl");
    let mut server = mock_server_entry("par", &transcript, None);
    server.source = Some("shared".to_string());
    for (key, value) in [
        ("MOCK_MCP_CONCURRENT", "1"),
        ("MOCK_MCP_SLEEP_BARRIER", "2"),
    ] {
        server.env.push(EnvVar {
            key: key.to_string(),
            value: Some(value.to_string()),
            secret: false,
            unknown_fields: Default::default(),
        });
    }
    write_registry(&dir, vec![server], vec![]);
    let registry_path = dir.join("registry.json");
    let mut reg = registry::load_from(&registry_path).expect("load registry");
    reg.set_safety_level(registry::SafetyLevel::Strict);
    registry::save_to(&registry_path, &reg).expect("enable approval");
    let broker = approval_broker_serving(&dir, "par", 3);

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            elicitation: true,
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-adapter-overlap");
    let sleep = client.wait_for_tool("__sleep", Duration::from_secs(30));
    let elicit = client.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    let call = |id: i64, name: &str, arguments: Value| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
    };

    // The first sleep is approved, then parks at the server until a second arrives.
    client.send(call(100, &sleep, json!({ "ms": 50 })));
    // Meanwhile a call that needs the client to answer an elicitation completes.
    client.send(call(101, &elicit, json!({})));
    let confirmed = client.response_to(101);
    assert_eq!(
        text_of(&confirmed["result"]),
        "legacy confirmed",
        "{confirmed}\n{}",
        client.diagnostics()
    );
    // The second sleep releases both. Each answer carries its own id.
    client.send(call(102, &sleep, json!({ "ms": 60 })));
    let mut answers = std::collections::BTreeMap::new();
    while answers.len() < 2 {
        let message = client.next_message();
        match message["id"].as_i64() {
            Some(id @ (100 | 102)) => {
                answers.insert(id, text_of(&message["result"]));
            }
            Some(other) => panic!("unexpected answer {other}: {message}"),
            None => assert!(message.get("method").is_some(), "{message}"),
        }
    }
    assert_eq!(answers[&100], "slept 50 ms after 2 arrivals", "{answers:?}");
    assert_eq!(answers[&102], "slept 60 ms after 2 arrivals", "{answers:?}");
    assert_eq!(client.elicitation_queries.load(Ordering::Relaxed), 1);
    let mut approved = broker.join().expect("approval broker");
    approved.sort();
    assert_eq!(approved, vec!["legacy_elicitation", "sleep", "sleep"]);
}

/// Two overlapping calls down one stdio adapter, one cancelled while both are parked
/// at the server. The other answers under its own id. The cancelled one gets no
/// message at all afterwards (MCP: receivers do not answer a cancelled request), even
/// though the gateway and the server both finish it. A cancellation that arrives after
/// its answer is harmless, and the session keeps serving.
#[test]
fn matrix_cancelling_one_of_two_overlapping_calls_leaks_no_late_answer() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("adapter-overlap-cancel");
    let transcript = dir.join("cancel.jsonl");
    let mut server = mock_server_entry("par", &transcript, None);
    server.source = Some("shared".to_string());
    server.env.push(EnvVar {
        key: "MOCK_MCP_CONCURRENT".to_string(),
        value: Some("1".to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    write_registry(&dir, vec![server], vec![]);

    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-adapter-overlap-cancel");
    let sleep = client.wait_for_tool("__sleep", Duration::from_secs(30));
    let call = |id: i64, ms: u64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": sleep, "arguments": { "ms": ms } }
        })
    };
    let cancel = |id: i64| {
        json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "user cancelled" }
        })
    };
    let before = transcript_method_count(&transcript, "tools/call");
    client.send(call(200, 3_000));
    client.send(call(201, 1_500));
    wait_until(
        || transcript_method_count(&transcript, "tools/call") >= before + 2,
        "both calls reached the server",
        Duration::from_secs(20),
    );
    client.send(cancel(200));

    // Only 201 answers; nothing ever arrives for 200.
    loop {
        let message = client.next_message();
        assert_ne!(message["id"], 200, "answer after cancellation: {message}");
        if message["id"] == 201 {
            assert_eq!(text_of(&message["result"]), "slept 1500 ms", "{message}");
            break;
        }
        assert!(message.get("method").is_some(), "{message}");
    }
    wait_until(
        || transcript_method_count(&transcript, "notifications/cancelled") >= 1,
        "the cancellation reached the server",
        Duration::from_secs(10),
    );
    // A cancellation for a call that already answered changes nothing.
    client.send(call(202, 10));
    let done = client.response_to(202);
    assert_eq!(text_of(&done["result"]), "slept 10 ms", "{done}");
    client.send(cancel(202));
    client.send(call(203, 10));
    let next = client.response_to(203);
    assert_eq!(text_of(&next["result"]), "slept 10 ms", "{next}");
    // Past the point where the server answered the cancelled call, nothing more.
    let quiet_until = Instant::now() + Duration::from_secs(4);
    while let Some(message) =
        client.observed_message(quiet_until.saturating_duration_since(Instant::now()))
    {
        assert!(
            message.get("id").is_none() || message.get("method").is_some(),
            "late answer after cancellation: {message}\n{}",
            client.diagnostics()
        );
    }
}

/// The two ways a client speaks to the adapter: a handshake-era session opened by
/// `initialize`, or modern `2026-07-28` requests that each carry their version.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Era {
    Handshake,
    Modern,
}

impl Era {
    fn request(self, id: Value, method: &str, mut params: Value) -> Value {
        if self == Era::Modern {
            params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28" });
        }
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn cancel(self, id: Value) -> Value {
        let mut params = json!({ "requestId": id, "reason": "user cancelled" });
        if self == Era::Modern {
            params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28" });
        }
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": params })
    }
}

/// The answer to `id` (any JSON-RPC id), skipping notifications.
fn answer_to(client: &AdapterClient, id: &Value) -> Value {
    loop {
        let message = client.next_message();
        if message.get("method").is_some() {
            continue;
        }
        assert_eq!(
            &message["id"],
            id,
            "unexpected answer: {message}\n{}",
            client.diagnostics()
        );
        return message;
    }
}

/// An id is reused after its request was cancelled, before the cancelled exchange
/// has finished. Cancellation belongs to the request, not the id: the replacement
/// gets its own answer and never the cancelled one's, the cancelled request is
/// cancelled at the server exactly once, and the cancelled exchange finishing does
/// not stop the replacement from being cancelled in turn.
///
/// Ordered by gates, not timing: each call holds at the server until the test opens
/// its gate, and the test moves on only after the event it waits for happened.
fn cancelled_id_reused_before_its_exchange_finishes(era: Era, id: Value, label: &str) {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new(&format!("adapter-reuse-{label}"));
    let transcript = dir.join("reuse.jsonl");
    let wire = dir.join("wire.jsonl");
    let mut server = mock_server_entry("par", &transcript, None);
    server.source = Some("shared".to_string());
    for (key, value) in [
        ("MOCK_MCP_CONCURRENT", "1".to_string()),
        ("MOCK_MCP_WIRE_TRACE", wire.display().to_string()),
    ] {
        server.env.push(EnvVar {
            key: key.to_string(),
            value: Some(value),
            secret: false,
            unknown_fields: Default::default(),
        });
    }
    write_registry(&dir, vec![server], vec![]);

    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    let hold = match era {
        Era::Handshake => {
            client.initialize(&format!("matrix-adapter-reuse-{label}"));
            client.wait_for_tool("__hold", Duration::from_secs(30))
        }
        Era::Modern => {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut next = 9_000;
            loop {
                next += 1;
                let list = json!(next);
                client.send(era.request(list.clone(), "tools/list", json!({})));
                let reply = answer_to(&client, &list);
                let found = reply["result"]["tools"].as_array().and_then(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str())
                        .find(|name| name.ends_with("__hold"))
                        .map(str::to_string)
                });
                if let Some(found) = found {
                    break found;
                }
                assert!(Instant::now() < deadline, "no hold tool: {reply}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    let call = |gate: &str| {
        era.request(
            id.clone(),
            "tools/call",
            json!({ "name": hold, "arguments": { "gate": gate } }),
        )
    };
    let calls_reached = |count: usize| {
        wait_until(
            || transcript_method_count(&transcript, "tools/call") >= count,
            "the call reached the server",
            Duration::from_secs(20),
        )
    };
    let cancels_reached = |count: usize| {
        wait_until(
            || transcript_method_count(&transcript, "notifications/cancelled") >= count,
            "the cancellation reached the server",
            Duration::from_secs(20),
        )
    };
    let open = |gate: &str| {
        std::fs::write(dir.join(format!("gate-{gate}")), b"").unwrap();
        let released = format!("released {gate}");
        wait_until(
            || {
                std::fs::read_to_string(&wire).is_ok_and(|trace| {
                    trace
                        .lines()
                        .any(|line| line.contains("response-flush") && line.contains(&released))
                })
            },
            "the held call answered at the server",
            Duration::from_secs(20),
        );
    };
    // The next answer the client reads is for `ping`: nothing for the reused id
    // came before it.
    let mut pings = 8_000;
    let mut answered_next = |client: &mut AdapterClient| {
        pings += 1;
        let ping = json!(pings);
        client.send(era.request(ping.clone(), "tools/list", json!({})));
        let listed = answer_to(client, &ping);
        assert!(listed["result"]["tools"].is_array(), "{listed}");
    };
    let calls = transcript_method_count(&transcript, "tools/call");
    let cancels = transcript_method_count(&transcript, "notifications/cancelled");

    // Open the id, cancel it, and open it again while the first is still held.
    client.send(call("a"));
    calls_reached(calls + 1);
    client.send(era.cancel(id.clone()));
    cancels_reached(cancels + 1);
    client.send(call("b"));
    calls_reached(calls + 2);
    // `7` and `"7"` are different ids: cancelling the other spelling is a no-op.
    let other = if id.is_string() {
        json!(id.as_str().unwrap().parse::<i64>().unwrap())
    } else {
        json!(id.to_string())
    };
    client.send(era.cancel(other));
    // The cancelled call answers at the server first; the client must not get it.
    open("a");
    open("b");
    let answer = answer_to(&client, &id);
    assert_eq!(
        text_of(&answer["result"]),
        "released b",
        "the replacement got another request's answer: {answer}\n{}",
        client.diagnostics()
    );
    answered_next(&mut client);
    assert_eq!(
        transcript_method_count(&transcript, "notifications/cancelled"),
        cancels + 1,
        "only the cancelled call is cancelled at the server, once"
    );

    // Again, and this time cancel the replacement after the first exchange ended.
    client.send(call("c"));
    calls_reached(calls + 3);
    client.send(era.cancel(id.clone()));
    cancels_reached(cancels + 2);
    client.send(call("d"));
    calls_reached(calls + 4);
    open("c");
    answered_next(&mut client);
    client.send(era.cancel(id.clone()));
    cancels_reached(cancels + 3);
    open("d");
    answered_next(&mut client);
    assert_eq!(
        transcript_method_count(&transcript, "notifications/cancelled"),
        cancels + 3,
        "each cancelled call is cancelled at the server once"
    );
}

#[test]
fn matrix_cancelling_then_reusing_a_numeric_id_handshake() {
    cancelled_id_reused_before_its_exchange_finishes(Era::Handshake, json!(7), "hs-num");
}

#[test]
fn matrix_cancelling_then_reusing_a_string_id_handshake() {
    cancelled_id_reused_before_its_exchange_finishes(Era::Handshake, json!("7"), "hs-str");
}

#[test]
fn matrix_cancelling_then_reusing_a_numeric_id_modern() {
    cancelled_id_reused_before_its_exchange_finishes(Era::Modern, json!(7), "modern-num");
}

#[test]
fn matrix_cancelling_then_reusing_a_string_id_modern() {
    cancelled_id_reused_before_its_exchange_finishes(Era::Modern, json!("7"), "modern-str");
}

/// MCP: `initialize` must not be cancelled. A cancellation for it, sent right
/// behind it, is ignored: the reply still arrives and the session works. The same
/// holds for an `initialize` sent again on an open session, which runs on a worker
/// and so is still open when its cancellation is read.
#[test]
fn matrix_cancelling_initialize_is_ignored() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("adapter-cancel-initialize");
    let transcript = dir.join("init.jsonl");
    let mut server = mock_server_entry("init", &transcript, None);
    server.source = Some("shared".to_string());
    write_registry(&dir, vec![server], vec![]);

    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    let initialize = |id: i64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "matrix-cancel-initialize", "version": "1" }
            }
        })
    };
    let cancel = Era::Handshake.cancel(json!(1));
    // One write, so the cancellation is read while initialize is in flight.
    {
        let mut guard = client.stdin.lock().unwrap();
        let stdin = guard.as_mut().unwrap();
        writeln!(stdin, "{}\n{cancel}", initialize(1)).unwrap();
        stdin.flush().unwrap();
    }
    let reply = answer_to(&client, &json!(1));
    assert!(reply.get("result").is_some(), "initialize failed: {reply}");
    client.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    client.next_id = 100;
    client.wait_for_tool("__echo", Duration::from_secs(30));

    let cancel = Era::Handshake.cancel(json!(2));
    {
        let mut guard = client.stdin.lock().unwrap();
        let stdin = guard.as_mut().unwrap();
        writeln!(stdin, "{}\n{cancel}", initialize(2)).unwrap();
        stdin.flush().unwrap();
    }
    let reply = answer_to(&client, &json!(2));
    assert!(
        reply.get("result").is_some(),
        "the second initialize failed: {reply}\n{}",
        client.diagnostics()
    );
    client.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));
    let result = client.call_tool(&echo, json!({ "text": "still here" }));
    assert_eq!(text_of(&result), "still here", "{result}");
}

/// Hold one approval request open like the app's prompt does, and report how long
/// after the request the gateway withdrew it by closing the connection.
fn approval_broker_holding(
    dir: &Path,
) -> (
    mpsc::Receiver<approval::ApprovalRequest>,
    std::thread::JoinHandle<Option<Instant>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("approval listener");
    let token = "matrix-approval-token".to_string();
    let descriptor = EndpointDescriptor {
        endpoint: listener.local_addr().unwrap().to_string(),
        unix_endpoint: None,
        token: token.clone(),
    };
    std::fs::write(
        dir.join(approval::ENDPOINT_FILE),
        serde_json::to_vec(&descriptor).unwrap(),
    )
    .expect("approval descriptor");
    let (pending, requests) = mpsc::channel();
    let held = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("approval connection");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).expect("approval challenge");
        let challenge: BrokerChallenge = serde_json::from_str(&line).expect("valid challenge");
        let proof = BrokerProof {
            toolport_approval_proof: approval::challenge_proof(
                &token,
                &challenge.toolport_approval_challenge,
            ),
        };
        writeln!(stream, "{}", serde_json::to_string(&proof).unwrap()).expect("approval proof");
        line.clear();
        reader.read_line(&mut line).expect("approval request");
        pending
            .send(serde_json::from_str(&line).expect("valid approval request"))
            .unwrap();
        // The app withdraws its prompt when the caller disconnects; so do we.
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => Some(Instant::now()),
            Ok(_) => None,
        }
    });
    (requests, held)
}

/// A call waiting on a human approval is cancelled: the prompt is withdrawn (the
/// gateway hangs up on the broker, which is what dismisses it in the app), the call
/// never answers, and the next call is served.
#[test]
fn matrix_cancelling_a_call_waiting_on_approval_withdraws_the_prompt() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("adapter-cancel-approval");
    let transcript = dir.join("approval.jsonl");
    let mut server = mock_server_entry("gate", &transcript, None);
    server.source = Some("shared".to_string());
    write_registry(&dir, vec![server], vec![]);
    let registry_path = dir.join("registry.json");
    let mut reg = registry::load_from(&registry_path).expect("load registry");
    reg.set_safety_level(registry::SafetyLevel::Strict);
    registry::save_to(&registry_path, &reg).expect("enable approval");
    let (requests, held) = approval_broker_holding(&dir);

    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("matrix-adapter-cancel-approval");
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));
    client.send(json!({
        "jsonrpc": "2.0", "id": 300, "method": "tools/call",
        "params": { "name": echo, "arguments": { "text": "held" } }
    }));
    let request = requests
        .recv_timeout(RESPONSE_TIMEOUT)
        .expect("the approval prompt opened");
    assert_eq!(request.server, "gate");
    let cancelled_at = Instant::now();
    client.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 300, "reason": "user cancelled" }
    }));
    let withdrawn = held
        .join()
        .expect("approval broker")
        .expect("the gateway withdrew the prompt");
    assert!(
        withdrawn.duration_since(cancelled_at) < Duration::from_secs(10),
        "the prompt stayed open"
    );
    assert_eq!(
        transcript_method_count(&transcript, "tools/call"),
        0,
        "a withdrawn approval must not run the call"
    );
    // Nothing for the cancelled id, and the session still answers.
    let ping = client.request("ping", json!({}));
    assert!(ping.get("result").is_some(), "{ping}");
    let quiet_until = Instant::now() + Duration::from_secs(2);
    while let Some(message) =
        client.observed_message(quiet_until.saturating_duration_since(Instant::now()))
    {
        assert_ne!(message["id"], 300, "answer after cancellation: {message}");
    }
}

#[test]
fn matrix_pooling_approved_rooted_call_rebinds_to_its_root_view() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-hitl");
    let root = std::fs::canonicalize(fixture.add("project")).expect("project root");
    let transcript = dir.join("rooted.jsonl");
    let mut server = mock_server_entry("rooted", &transcript, Some("${ROOT}"));
    server.source = Some("shared".to_string());
    write_registry(
        &dir,
        vec![server],
        vec![profile("rooted-only", &["rooted"])],
    );
    let registry_path = dir.join("registry.json");
    let mut reg = registry::load_from(&registry_path).expect("load registry");
    reg.set_safety_level(registry::SafetyLevel::Strict);
    registry::save_to(&registry_path, &reg).expect("enable approval");
    let broker = approval_broker(&dir, "rooted", "pwd");

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("rooted-only"),
            roots: vec![root.clone()],
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-root-hitl");
    let tool = client.wait_for_tool("__pwd", Duration::from_secs(30));
    let result = client.call_tool(&tool, json!({}));
    broker.join().expect("approval broker");
    assert_eq!(
        std::fs::canonicalize(text_of(&result)).ok().as_ref(),
        Some(&root),
        "approved rooted call lost its route: {result}"
    );
}

#[test]
fn matrix_routing_live_tool_scope_change_reopens_the_adapter_session() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("live-tool-scope");
    let path = dir.join("registry.json");
    let transcript = dir.join("shared.jsonl");
    let mut scoped = profile("scoped", &["shared"]);
    scoped
        .tool_scope
        .insert("shared".to_string(), vec!["echo".to_string()]);
    write_registry(
        &dir,
        vec![mock_server_entry("shared", &transcript, None)],
        vec![scoped],
    );
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("scoped"),
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-live-tool-scope");
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));

    let mut reg = registry::load_from(&path).expect("load fixture registry");
    reg.profiles[0]
        .tool_scope
        .insert("shared".to_string(), vec!["add".to_string()]);
    registry::save_to(&path, &reg).expect("change tool scope");
    let names = list_until_no_error(
        &mut client,
        |names| names.iter().any(|name| name.ends_with("__add")),
        "the new tool scope",
    );
    assert!(!names.contains(&echo));
    let add = client.wait_for_tool("__add", Duration::from_secs(30));
    assert_eq!(
        client.call_tool(&echo, json!({ "text": "blocked" }))["isError"],
        true
    );
    assert!(client.call_tool(&add, json!({ "a": 2, "b": 3 }))["isError"] != true);
}

#[test]
fn matrix_routing_tool_change_notifies_only_profiles_that_can_see_it() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("tool-scope-notifications");
    let transcript = dir.join("shared.jsonl");
    let mut grow_profile = profile("grow-profile", &["shared"]);
    grow_profile.tool_scope.insert(
        "shared".to_string(),
        vec!["grow".to_string(), "greet".to_string()],
    );
    let mut echo_profile = profile("echo-profile", &["shared"]);
    echo_profile
        .tool_scope
        .insert("shared".to_string(), vec!["echo".to_string()]);
    write_registry(
        &dir,
        vec![mock_server_entry("shared", &transcript, None)],
        vec![grow_profile, echo_profile],
    );
    let _warmup = warm_initial_catalog(&dir, &["shared"]);
    let mut grow = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("grow-profile"),
            ..AdapterOptions::default()
        },
    );
    let mut echo = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("echo-profile"),
            ..AdapterOptions::default()
        },
    );
    grow.initialize("matrix-grow-profile");
    echo.initialize("matrix-echo-profile");
    let grow_tool = grow.wait_for_tool("__grow", Duration::from_secs(30));
    echo.wait_for_tool("__echo", Duration::from_secs(30));

    let publications = tool_publication_count(&dir);
    grow.call_tool(&grow_tool, json!({}));
    wait_for_tool_publication(&dir, publications);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = grow
            .observed_message(remaining.max(Duration::from_millis(1)))
            .expect("grow profile did not receive tools/list_changed");
        if message["method"] == "notifications/tools/list_changed" {
            break;
        }
    }
    grow.wait_for_tool("__greet", Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(message) = echo.observed_message(remaining) else {
            break;
        };
        assert_ne!(
            message["method"], "notifications/tools/list_changed",
            "the other tool profile received a tool catalog notification"
        );
    }
    assert!(!echo
        .tool_names()
        .iter()
        .any(|name| name.ends_with("__greet")));
    assert_eq!(transcript_initialize_count(&transcript), 1);
}

#[test]
fn matrix_routing_declared_root_selects_folder_profile() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("folder-scope");
    let cwd = fixture.add("launch-cwd");
    let root = fixture.add("mapped-project");
    let transcript_one = dir.join("one.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &transcript_one, None),
            mock_server_entry("two", &dir.join("two.jsonl"), None),
        ],
        vec![
            profile("scope-one", &["one"]),
            profile("scope-two", &["two"]),
        ],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).expect("load fixture registry");
    reg.client_scopes
        .insert("matrix-folder".to_string(), "scope-one".to_string());
    reg.folder_profiles.push(FolderProfile {
        path: root.display().to_string(),
        profile: "scope-two".to_string(),
        unknown_fields: Default::default(),
    });
    let reported_root = conduit_lib::downstream::file_uri_to_path(&file_uri(&root))
        .expect("declared root URI must decode on this platform");
    assert_eq!(
        reg.profile_for_root(&reported_root),
        Some("scope-two".to_string())
    );
    registry::save_to(&path, &reg).expect("set folder profile");

    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            client_id: Some("matrix-folder"),
            cwd: Some(&cwd),
            roots: vec![root],
            ..AdapterOptions::default()
        },
    );
    client.initialize("matrix-folder");
    let deadline = Instant::now() + Duration::from_secs(30);
    let names = loop {
        let reply = client.request("tools/list", json!({}));
        if let Some(tools) = reply["result"]["tools"].as_array() {
            let names: Vec<String> = tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect();
            if names.iter().any(|name| name.starts_with("two__")) {
                break names;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the declared root never selected its folder profile: {reply}\n{}",
            client.diagnostics()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        !names.iter().any(|name| name.starts_with("one__")),
        "the configured profile leaked into the folder scope: {names:?}"
    );
    let before = transcript_method_count(&transcript_one, "tools/call");
    let refused = client.request(
        "tools/call",
        json!({"name": "one__echo", "arguments": {"text": "blocked"}}),
    );
    assert!(
        refused["result"]["isError"] == true || refused.get("error").is_some(),
        "a call outside the folder profile was accepted: {refused}"
    );
    assert_eq!(
        transcript_method_count(&transcript_one, "tools/call"),
        before
    );
}

#[test]
fn matrix_routing_server_change_notifies_only_authorized_sessions() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("route-notifications");
    let transcript_one = dir.join("one.jsonl");
    let transcript_two = dir.join("two.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &transcript_one, None),
            mock_server_entry("two", &transcript_two, None),
        ],
        vec![
            profile("scope-one", &["one"]),
            profile("scope-two", &["two"]),
        ],
    );
    let _warmup = warm_initial_catalog(&dir, &["one", "two"]);
    let options = |profile| AdapterOptions {
        profile: Some(profile),
        ..AdapterOptions::default()
    };
    let mut session_a = spawn_adapter(&dir, &options("scope-one"));
    let mut session_b = spawn_adapter(&dir, &options("scope-one"));
    let mut session_c = spawn_adapter(&dir, &options("scope-two"));
    session_a.initialize("matrix-route-a");
    session_b.initialize("matrix-route-b");
    session_c.initialize("matrix-route-c");
    let grow = session_a.wait_for_tool("__grow", Duration::from_secs(30));
    session_b.wait_for_tool_where(
        "the one__ prefix",
        |name| name.starts_with("one__"),
        Duration::from_secs(30),
    );
    session_c.wait_for_tool_where(
        "the two__ prefix",
        |name| name.starts_with("two__"),
        Duration::from_secs(30),
    );

    // A and B share the same downstream server. Its catalog change belongs to
    // both of them; C is scoped to another server and must not learn about it.
    let publications = tool_publication_count(&dir);
    session_a.call_tool(&grow, json!({}));
    wait_for_tool_publication(&dir, publications);
    session_a.next_notification("notifications/tools/list_changed", Duration::from_secs(10));
    session_b.next_notification("notifications/tools/list_changed", Duration::from_secs(10));
    session_b.wait_for_tool("__greet", Duration::from_secs(30));
    session_c.assert_no_notification(
        Duration::from_secs(3),
        "out-of-scope session received a notification",
    );
    assert!(
        !session_c
            .tool_names()
            .iter()
            .any(|n| n.ends_with("__greet")),
        "an out-of-scope tool leaked into C's catalog"
    );
}

#[test]
fn matrix_routing_root_change_notifies_only_authorized_downstreams() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut fixture, dir) = Fixture::new("root-change-scope");
    let root = fixture.add("project");
    let transcript_one = dir.join("one.jsonl");
    let transcript_two = dir.join("two.jsonl");
    write_registry(
        &dir,
        vec![
            mock_server_entry("one", &transcript_one, None),
            mock_server_entry("two", &transcript_two, None),
        ],
        vec![
            profile("scope-one", &["one"]),
            profile("scope-two", &["two"]),
        ],
    );
    let mut one = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("scope-one"),
            roots: vec![root],
            ..AdapterOptions::default()
        },
    );
    let mut two = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("scope-two"),
            ..AdapterOptions::default()
        },
    );
    one.initialize("matrix-root-one");
    two.initialize("matrix-root-two");
    one.wait_for_tool_where(
        "one's catalog",
        |name| name.starts_with("one__"),
        Duration::from_secs(30),
    );
    let two_echo = two.wait_for_tool("__echo", Duration::from_secs(30));
    one.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/roots/list_changed"
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    while transcript_method_count(&transcript_one, "notifications/roots/list_changed") == 0 {
        assert!(
            Instant::now() < deadline,
            "the authorized server saw no root change"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // The next request on adapter one acknowledges that its preceding
    // notification has finished traversing the daemon. A call on adapter two
    // then places an acknowledgement after any wrongly forwarded notification
    // on server two's single stdio stream.
    let acknowledged = one.request("tools/list", json!({}));
    assert!(acknowledged.get("result").is_some());
    assert_eq!(
        text_of(&two.call_tool(&two_echo, json!({ "text": "barrier" }))),
        "barrier"
    );
    assert_eq!(
        transcript_method_count(&transcript_two, "notifications/roots/list_changed"),
        0,
        "an out-of-scope server received the other client's root change"
    );
}

#[test]
fn matrix_routing_server_request_reaches_only_the_originating_adapter() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("originating-server-request");
    let transcript = dir.join("shared.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("shared", &transcript, None)],
        vec![],
    );
    let options = AdapterOptions {
        elicitation: true,
        ..AdapterOptions::default()
    };
    let mut origin = spawn_adapter(&dir, &options);
    let mut other = spawn_adapter(&dir, &options);
    origin.initialize("matrix-origin");
    other.initialize("matrix-other");
    let tool = origin.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    other.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    let result = origin.call_tool(&tool, json!({}));
    assert!(
        text_of(&result).contains("legacy confirmed"),
        "the originating client did not complete elicitation: {result}"
    );
    assert_eq!(origin.elicitation_queries.load(Ordering::Relaxed), 1);
    assert_eq!(other.elicitation_queries.load(Ordering::Relaxed), 0);
    assert_eq!(transcript_initialize_count(&transcript), 1);
}

#[test]
fn matrix_routing_server_request_is_refused_while_another_client_has_a_call_in_flight() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("concurrent-server-request");
    let transcript = dir.join("shared.jsonl");
    // Concurrent mode keeps both calls in flight on the one child at once.
    let mut server = mock_server_entry("shared", &transcript, None);
    server.env.push(EnvVar {
        key: "MOCK_MCP_CONCURRENT".to_string(),
        value: Some("1".to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    write_registry(&dir, vec![server], vec![]);
    let options = AdapterOptions {
        elicitation: true,
        ..AdapterOptions::default()
    };
    let mut origin = spawn_adapter(&dir, &options);
    let mut other = spawn_adapter(&dir, &options);
    origin.initialize("matrix-concurrent-origin");
    other.initialize("matrix-concurrent-other");
    let tool = origin.wait_for_tool("__legacy_elicitation", Duration::from_secs(30));
    let sleep = other.wait_for_tool("__sleep", Duration::from_secs(30));
    let other = std::thread::spawn(move || {
        let result = other.call_tool(&sleep, json!({ "ms": 3000 }));
        (other, result)
    });
    wait_until(
        || transcript_method_count(&transcript, "tools/call") == 1,
        "the other client's call to reach the server",
        Duration::from_secs(10),
    );

    // JSON-RPC does not say which call the elicitation belongs to, and two
    // clients have calls in flight: neither may be asked, so it is refused.
    let started = Instant::now();
    let result = origin.call_tool(&tool, json!({}));
    assert!(
        text_of(&result).contains("legacy refused"),
        "the server request was not refused: {result}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let (other, slept) = other.join().unwrap();
    assert_eq!(text_of(&slept), "slept 3000 ms");
    assert_eq!(origin.elicitation_queries.load(Ordering::Relaxed), 0);
    assert_eq!(other.elicitation_queries.load(Ordering::Relaxed), 0);
}

// Protocol lane: every call below crosses the real adapter and daemon boundary.
fn protocol_lane_tool(name: &str, destructive: bool) -> Value {
    json!({"name":name, "description":"Protocol fixture tool.",
        "annotations":{"destructiveHint":destructive},
        "inputSchema":{"type":"object","properties":{}}})
}

fn protocol_lane_server(dir: &Path, id: &str, tools: &[Value]) -> ServerEntry {
    let catalog = dir.join(format!("catalog-{}.json", registry::sha256_hex(id)));
    std::fs::write(&catalog, serde_json::to_vec(tools).unwrap()).unwrap();
    let mut server = mock_server_entry(id, &dir.join(format!("transcript-{id}.jsonl")), None);
    server.env.push(EnvVar {
        key: "MOCK_MCP_TOOLS_FILE".into(),
        value: Some(catalog.display().to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    server
}

fn protocol_lane_error(result: &Value, expected: &str) -> String {
    assert_eq!(result["isError"], true, "{result}");
    let text = text_of(result);
    assert!(text.contains(expected), "expected {expected:?}, got {text}");
    let tokens = conduit_lib::savings::count_tokens(&text);
    assert!(tokens <= 140, "error grew to {tokens} tokens: {text}");
    println!("PROTOCOL_ERROR tokens={tokens} text={text:?}");
    text
}

#[test]
fn protocol_lane_unknown_names_never_request_approval_or_leak_hidden_matches() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (_fixture, dir) = Fixture::new("protocol-unknown");
    let tools = [
        protocol_lane_tool("read_item", false),
        protocol_lane_tool("read_items", false),
        protocol_lane_tool("read_itam", false),
        protocol_lane_tool("read_itum", false),
        {
            let mut app = protocol_lane_tool("read_itma", false);
            app["_meta"] = json!({"ui":{"visibility":["app"]}});
            app
        },
        protocol_lane_tool("delete_item", true),
    ];
    let mut scoped = profile("visible", &["files"]);
    scoped.tool_scope.insert(
        "files".into(),
        vec!["read_item".into(), "delete_item".into()],
    );
    write_registry(
        &dir,
        vec![protocol_lane_server(&dir, "files", &tools)],
        vec![scoped, profile("full", &["files"]), profile("none", &[])],
    );
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("visible"),
            ..Default::default()
        },
    );
    client.initialize("protocol-unknown");
    client.wait_for_tool("__read_item", Duration::from_secs(30));
    protocol_lane_error(
        &client.call_tool(
            "toolport_call_tool",
            json!({"name":"invented","arguments":{}}),
        ),
        "Unknown tool: invented",
    );
    let message = protocol_lane_error(
        &client.call_tool("files__read_itm", json!({})),
        "Unknown tool: files__read_itm",
    );
    assert!(
        message.contains("Close matches: files__read_item"),
        "{message}"
    );
    assert!(
        !message.contains("read_items") && !message.contains("read_itam"),
        "{message}"
    );
    assert!(message.contains("toolport_search_tools"));
    let mut none = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("none"),
            ..Default::default()
        },
    );
    none.initialize("protocol-no-access");
    for name in ["files__read_item", "files__private_guessed"] {
        let text = protocol_lane_error(&none.call_tool(name, json!({})), "Unknown tool:");
        assert!(
            text.contains("toolport_search_tools") && !text.contains("Mock files"),
            "{text}"
        );
    }
    let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap_or_default();
    assert!(
        !audit.contains("\"kind\":\"approval\""),
        "unknown call raised approval: {audit}"
    );
    let mut full = spawn_adapter(
        &dir,
        &AdapterOptions {
            profile: Some("full"),
            ..Default::default()
        },
    );
    full.initialize("protocol-unknown-full");
    full.wait_for_tool("__read_item", Duration::from_secs(30));
    let text = protocol_lane_error(
        &full.call_tool("files__read_itm", json!({})),
        "Unknown tool:",
    );
    let matches = text
        .lines()
        .find(|line| line.starts_with("Close matches:"))
        .unwrap();
    assert_eq!(matches.split(',').count(), 3, "{text}");
    assert!(
        !text.contains("read_itma"),
        "app-only suggestion leaked: {text}"
    );
    // A known destructive tool still fails closed without a broker.
    protocol_lane_error(
        &client.call_tool("files__delete_item", json!({})),
        "approval",
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rows = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap_or_default();
        if let Some(row) = rows
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["decision"] == "requested")
        {
            assert_eq!(row["safetyLevel"], "ask");
            assert_eq!(row["safetySource"], "personal");
            assert_eq!(row["gatewayVersion"], env!("CARGO_PKG_VERSION"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no approval safety snapshot: {rows}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn protocol_lane_cursor_name_budget_routes_the_same_tools_as_claude() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (_fixture, dir) = Fixture::new("protocol-client-name-budget");
    let medium = format!("read_{}", "x".repeat(49));
    let long = format!("read_{}", "item_".repeat(20));
    let tools = [
        protocol_lane_tool(&medium, false),
        protocol_lane_tool(&long, false),
    ];
    write_registry(
        &dir,
        vec![protocol_lane_server(&dir, "files", &tools)],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    for client in ["cursor", "claude-code"] {
        reg.set_client_discovery(client, Some("full"));
    }
    registry::save_to(&path, &reg).unwrap();
    let default_aliases =
        conduit_lib::router::Router::server_tool_aliases("files", &tools, Default::default());
    for (client_id, budget) in [("cursor", 52), ("claude-code", 64)] {
        let mut client = spawn_adapter(
            &dir,
            &AdapterOptions {
                client_id: Some(client_id),
                ..Default::default()
            },
        );
        client.initialize(client_id);
        client.wait_for_tool_where(
            "client budget catalog",
            |name| name.starts_with("files__"),
            Duration::from_secs(30),
        );
        let listed = client.request("tools/list", json!({}));
        let aliases: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .filter(|name| name.starts_with("files__"))
            .map(str::to_string)
            .collect();
        assert_eq!(aliases.len(), 2, "{listed}");
        assert!(
            aliases.iter().all(|name| name.len() <= budget),
            "{aliases:?}"
        );
        let mut originals = Vec::new();
        for alias in aliases {
            let response = client.call_tool(&alias, json!({}));
            originals.push(text_of(&response));
            if client_id == "claude-code" {
                assert!(default_aliases.values().any(|name| name == &alias));
            }
        }
        originals.sort();
        let mut expected = vec![medium.clone(), long.clone()];
        expected.sort();
        assert_eq!(originals, expected);
    }
}

#[test]
fn protocol_lane_policy_refusals_explain_the_reason_and_fix() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    for case in [
        "strict",
        "client",
        "disabled",
        "quarantine",
        "reserved",
        "team",
    ] {
        let (_fixture, dir) = Fixture::new(&format!("protocol-{case}"));
        let tools = [
            protocol_lane_tool("read_item", false),
            protocol_lane_tool("delete_item", true),
        ];
        write_registry(
            &dir,
            vec![protocol_lane_server(&dir, "files", &tools)],
            vec![],
        );
        let path = dir.join("registry.json");
        let mut reg = registry::load_from(&path).unwrap();
        let profile_id = reg.active_profile_id.clone().unwrap();
        let (name, reason, fix) = match case {
            "strict" => {
                reg.set_safety_level(registry::SafetyLevel::Strict);
                ("files__delete_item", "Strict safety", "Toolport > Settings")
            }
            "team" => {
                reg.set_safety_level(registry::SafetyLevel::Off);
                reg.team_min_safety_level = registry::SafetyLevel::Strict;
                ("files__delete_item", "team's Strict safety", "team admin")
            }
            "client" => {
                reg.profiles
                    .iter_mut()
                    .find(|p| p.id == profile_id)
                    .unwrap()
                    .tool_scope
                    .insert("files".into(), vec!["read_item".into()]);
                (
                    "files__delete_item",
                    "Unknown tool:",
                    "toolport_search_tools",
                )
            }
            "disabled" => {
                reg.servers[0].disabled_tools.push("delete_item".into());
                ("files__delete_item", "turned off", "Toolport > Servers")
            }
            _ => {
                let legacy = if case == "reserved" {
                    reg.tool_overrides.insert(
                        "files".into(),
                        std::collections::HashMap::from([(
                            "delete_item".into(),
                            registry::ToolOverride {
                                name: Some("toolport_old_delete".into()),
                                description: None,
                                unknown_fields: Default::default(),
                            },
                        )]),
                    );
                    "toolport_old_delete"
                } else {
                    "files__delete_item"
                };
                reg.team_forced_quarantine_on_drift = true;
                for store in [
                    dir.join("quarantine.json"),
                    dir.join(format!(
                        "quarantine-v2-{}.json",
                        registry::profile_store_key(&profile_id)
                    )),
                ] {
                    std::fs::write(store, json!({(legacy):{"server":"files","tool":"delete_item","change":"changed"}}).to_string()).unwrap();
                }
                (
                    "files__delete_item",
                    "quarantined after a tool change",
                    "Toolport > Settings > Quarantined tools",
                )
            }
        };
        registry::save_to(&path, &reg).unwrap();
        let mut client = spawn_adapter(
            &dir,
            &AdapterOptions {
                profile: Some(&profile_id),
                ..AdapterOptions::default()
            },
        );
        client.initialize(&format!("protocol-{case}"));
        client.wait_for_tool("__read_item", Duration::from_secs(30));
        for result in [
            client.call_tool(name, json!({})),
            client.call_tool("toolport_call_tool", json!({"name":name,"arguments":{}})),
        ] {
            let text = protocol_lane_error(
                &result,
                if case == "client" {
                    "Unknown tool:"
                } else {
                    "Blocked by Toolport:"
                },
            );
            assert!(
                text.contains(reason) && text.contains(fix),
                "{case}: {text}"
            );
        }
        assert_eq!(
            transcript_method_count(&dir.join("transcript-files.jsonl"), "tools/call"),
            0
        );
    }
}

#[test]
fn protocol_lane_cold_calls_wait_for_catalog_or_report_starting() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    for delay in [400, 4000] {
        let (_fixture, dir) = Fixture::new("protocol-cold");
        let mut server =
            protocol_lane_server(&dir, "files", &[protocol_lane_tool("read_item", false)]);
        server.args.push(format!("--start-delay-ms={delay}"));
        let release = dir.join("start-release");
        server.env.push(EnvVar {
            key: "MOCK_MCP_START_RELEASE_FILE".into(),
            value: Some(release.display().to_string()),
            secret: false,
            unknown_fields: Default::default(),
        });
        write_registry(&dir, vec![server], vec![]);
        let mut client = spawn_adapter(&dir, &AdapterOptions::default());
        client.initialize("protocol-cold");
        // Load the mock process while keeping its catalog unavailable. Windows
        // process loading must not consume the unchanged 400/4000 ms fixture delay.
        assert!(!client
            .tool_names()
            .iter()
            .any(|name| name == "files__read_item"));
        wait_until(
            || release.with_extension("ready").exists(),
            "cold mock process startup",
            Duration::from_secs(30),
        );
        let started = Instant::now();
        std::fs::write(&release, "go").unwrap();
        let result = client.call_tool("files__read_item", json!({}));
        if delay == 400 {
            // The elapsed time tells a spent catalog budget from a wait that ended early.
            assert_eq!(
                text_of(&result),
                "read_item",
                "{result} after {:?}",
                started.elapsed()
            );
            assert_ne!(result["isError"], true);
        } else {
            let text = protocol_lane_error(&result, "has not connected yet");
            assert!(
                text.contains("connecting") && !text.contains("approval"),
                "{text}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "first catalog budget was exceeded"
            );
            client.wait_for_tool("__read_item", Duration::from_secs(30));
            assert_eq!(
                text_of(&client.call_tool("files__read_item", json!({}))),
                "read_item"
            );
        }
        let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap_or_default();
        assert!(
            !audit.contains("\"kind\":\"approval\""),
            "cold read raised approval: {audit}"
        );
    }
}

#[test]
fn protocol_lane_unknown_on_loaded_owner_does_not_wait_for_other_catalogs() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (_fixture, dir) = Fixture::new("protocol-loaded-owner");
    let mut slow = protocol_lane_server(&dir, "slow", &[protocol_lane_tool("read_item", false)]);
    slow.args.push("--start-delay-ms=20000".into());
    write_registry(
        &dir,
        vec![
            protocol_lane_server(&dir, "files", &[protocol_lane_tool("read_item", false)]),
            slow,
        ],
        vec![],
    );
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("protocol-loaded-owner");
    client.wait_for_tool("files__read_item", Duration::from_secs(30));
    assert_eq!(
        transcript_method_count(&dir.join("transcript-slow.jsonl"), "tools/list"),
        0
    );
    let started = Instant::now();
    protocol_lane_error(
        &client.call_tool(
            "toolport_call_tool",
            json!({"name":"files__read_itm","arguments":{}}),
        ),
        "Unknown tool: files__read_itm",
    );
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "loaded owner waited for another server"
    );
}

#[test]
fn protocol_lane_cached_routes_refresh_safety_before_approval() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (_fixture, dir) = Fixture::new("protocol-cached-safety");
    write_registry(
        &dir,
        vec![protocol_lane_server(
            &dir,
            "files",
            &[protocol_lane_tool("read_item", false)],
        )],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Ask);
    registry::save_to(&path, &reg).unwrap();
    let mut first = spawn_adapter(&dir, &AdapterOptions::default());
    first.initialize("protocol-cached-safety");
    first.wait_for_tool("files__read_item", Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cached = std::fs::read(dir.join("tool-cache.servers.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if cached.is_some_and(|cache| {
            cache["servers"]["files"]["tools"]
                .as_array()
                .is_some_and(|tools| {
                    tools.iter().any(|tool| {
                        tool["name"] == "read_item"
                            && tool["annotations"]["destructiveHint"] == false
                    })
                })
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "read-only catalog was not persisted"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(first);
    kill_daemons(&dir);
    // The launch identity stays unchanged, so restart restores the old read-only
    // catalog. Current metadata must be loaded before deciding whether to approve.
    protocol_lane_server(&dir, "files", &[protocol_lane_tool("read_item", true)]);
    let mut second = spawn_adapter(&dir, &AdapterOptions::default());
    second.initialize("protocol-cached-safety-restart");
    protocol_lane_error(
        &second.call_tool("files__read_item", json!({})),
        "approval service was unreachable",
    );
    assert_eq!(
        transcript_method_count(&dir.join("transcript-files.jsonl"), "tools/call"),
        0
    );
}

#[test]
fn protocol_lane_long_aliases_route_and_survive_reorder_restart_and_old_policy() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _data_lock = registry::data_dir_test_lock();
    let (_fixture, dir) = Fixture::new("protocol-long");
    let _data_dir = registry::DataDirOverride::set(&dir);
    let long = format!("read_{}", "customer_account_details_".repeat(4));
    let twin = long.replace('_', "-");
    let unicode = format!("read_{}", "用戶".repeat(40));
    let override_name = format!("custom_{}", "account_".repeat(12));
    let tools = [
        protocol_lane_tool(&long, false),
        protocol_lane_tool(&twin, false),
        protocol_lane_tool(&unicode, false),
        protocol_lane_tool("short", false),
        protocol_lane_tool("renamed", false),
    ];
    write_registry(
        &dir,
        vec![protocol_lane_server(&dir, "files", &tools)],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Strict);
    reg.tool_overrides.insert(
        "files".into(),
        std::collections::HashMap::from([(
            "renamed".into(),
            registry::ToolOverride {
                name: Some(override_name.clone()),
                description: None,
                unknown_fields: Default::default(),
            },
        )]),
    );
    registry::save_to(&path, &reg).unwrap();
    let profile = reg.active_profile_id.as_deref();
    // Seed pins using the exact old client-facing definitions. Bounding the name
    // must keep these records and fingerprints rather than silently re-pin them.
    let mut old_tools = tools.to_vec();
    for tool in &mut old_tools {
        let original = tool["name"].as_str().unwrap();
        let old_name = if original == "renamed" {
            override_name.clone()
        } else {
            let suffix = if original == long { "_2" } else { "" };
            format!(
                "files__{}{suffix}",
                conduit_lib::router::sanitize_segment(original)
            )
        };
        tool["name"] = json!(old_name);
        conduit_lib::router::normalize_tool_schema(&mut tool["inputSchema"]);
    }
    conduit_lib::integrity::check(profile, &old_tools).unwrap();
    let old_pins = serde_json::to_value(conduit_lib::integrity::baselines(profile)).unwrap();
    let aliases = conduit_lib::router::Router::server_tool_aliases(
        "files",
        &tools,
        reg.tool_overrides.clone(),
    );
    assert_eq!(aliases["short"], "files__short");
    assert_eq!(aliases.len(), tools.len());
    assert_ne!(aliases[&long], aliases[&twin]);
    assert!(aliases.values().all(
        |name| name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    ));
    for restart in 0..2 {
        let mut client = spawn_adapter(&dir, &AdapterOptions::default());
        client.initialize("protocol-long");
        client.wait_for_tool("__short", Duration::from_secs(30));
        let names = client.tool_names();
        for (original, alias) in &aliases {
            assert!(names.contains(alias), "alias missing: {alias}: {names:?}");
            assert_eq!(text_of(&client.call_tool(alias, json!({}))), *original);
        }
        assert_eq!(
            serde_json::to_value(conduit_lib::integrity::baselines(profile)).unwrap(),
            old_pins,
            "alias change rewrote old pins"
        );
        drop(client);
        kill_daemons(&dir);
        if restart == 0 {
            let mut reversed = tools.to_vec();
            reversed.reverse();
            protocol_lane_server(&dir, "files", &reversed);
        }
    }
    // Existing quarantine names still block their bounded aliases after restart.
    let legacy = format!("files__{}_2", conduit_lib::router::sanitize_segment(&long));
    for store in [
        dir.join("quarantine.json"),
        dir.join(format!(
            "quarantine-v2-{}.json",
            registry::profile_store_key(profile.unwrap())
        )),
    ] {
        std::fs::write(store, json!({(legacy.clone()):{"server":"files","tool":long,"change":"changed"}, (override_name.clone()):{"server":"files","tool":"renamed","change":"changed"}}).to_string()).unwrap();
    }
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("protocol-long-quarantine");
    client.wait_for_tool("__short", Duration::from_secs(30));
    for original in [&long, &"renamed".to_string()] {
        protocol_lane_error(
            &client.call_tool(&aliases[original], json!({})),
            "quarantined after a tool change",
        );
    }
    assert_eq!(text_of(&client.call_tool(&aliases[&twin], json!({}))), twin);
}

#[test]
fn protocol_lane_long_destructive_names_keep_approval_and_team_source() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (_fixture, dir) = Fixture::new("protocol-long-approval");
    let original = format!("{}_delete", "account_".repeat(12));
    let mut tool = protocol_lane_tool(&original, true);
    tool.as_object_mut().unwrap().remove("annotations");
    let aliases = conduit_lib::router::Router::server_tool_aliases(
        "files",
        &[tool.clone()],
        Default::default(),
    );
    write_registry(
        &dir,
        vec![protocol_lane_server(&dir, "files", &[tool])],
        vec![],
    );
    let path = dir.join("registry.json");
    let mut reg = registry::load_from(&path).unwrap();
    reg.set_safety_level(registry::SafetyLevel::Off);
    reg.team_min_safety_level = registry::SafetyLevel::Ask;
    registry::save_to(&path, &reg).unwrap();
    let mut client = spawn_adapter(&dir, &AdapterOptions::default());
    client.initialize("protocol-long-approval");
    let alias = &aliases[&original];
    client.wait_for_tool_where("long alias", |name| name == alias, Duration::from_secs(30));
    protocol_lane_error(
        &client.call_tool(alias, json!({})),
        "approval service was unreachable",
    );
    assert_eq!(
        transcript_method_count(&dir.join("transcript-files.jsonl"), "tools/call"),
        0
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rows = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap_or_default();
        if let Some(row) = rows
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|row| row["decision"] == "requested")
        {
            assert_eq!(row["safetyLevel"], "ask");
            assert_eq!(row["safetySource"], "team_floor");
            assert_eq!(row["gatewayVersion"], env!("CARGO_PKG_VERSION"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no team approval snapshot: {rows}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn protocol_lane_long_server_aliases_keep_both_identity_parts_and_cached_routes() {
    let _guard = CASE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    for prefix in ["service_", "service__"] {
        let (_fixture, dir) = Fixture::new("protocol-long-server");
        let server = format!("{prefix}{}", "account_".repeat(12));
        let tools = [
            protocol_lane_tool("read_item", false),
            protocol_lane_tool("read__item", false),
        ];
        let aliases =
            conduit_lib::router::Router::server_tool_aliases(&server, &tools, Default::default());
        let alias = &aliases["read_item"];
        assert!(
            alias.len() <= 64 && alias.contains("__read_item_"),
            "{alias}"
        );
        write_registry(
            &dir,
            vec![protocol_lane_server(&dir, &server, &tools)],
            vec![],
        );
        let registry_path = dir.join("registry.json");
        let mut reg = registry::load_from(&registry_path).unwrap();
        reg.profiles.push(profile("none", &[]));
        registry::save_to(&registry_path, &reg).unwrap();
        let mut first = spawn_adapter(&dir, &AdapterOptions::default());
        first.initialize("protocol-long-server");
        first.wait_for_tool_where(
            "long server alias",
            |name| name == alias,
            Duration::from_secs(30),
        );
        let found = first.call_tool("toolport_search_tools", json!({"query":"","server":server}));
        assert!(
            text_of(&found).contains(alias),
            "raw server selector lost its bounded alias: {found}"
        );
        for (original, alias) in &aliases {
            assert_eq!(text_of(&first.call_tool(alias, json!({}))), *original);
        }
        let calls_before = transcript_method_count(
            &dir.join(format!("transcript-{server}.jsonl")),
            "tools/call",
        );
        let mut none = spawn_adapter(
            &dir,
            &AdapterOptions {
                profile: Some("none"),
                ..Default::default()
            },
        );
        none.initialize("protocol-long-server-no-access");
        let refused = protocol_lane_error(&none.call_tool(alias, json!({})), "Unknown tool:");
        assert!(refused.contains("toolport_search_tools"), "{refused}");
        assert_eq!(
            transcript_method_count(
                &dir.join(format!("transcript-{server}.jsonl")),
                "tools/call"
            ),
            calls_before
        );
        drop(none);
        drop(first);
        kill_daemons(&dir);
        let mut second = spawn_adapter(&dir, &AdapterOptions::default());
        second.initialize("protocol-long-server-restart");
        for (original, alias) in &aliases {
            assert_eq!(text_of(&second.call_tool(alias, json!({}))), *original);
        }
    }
}

// ---------------------------------------------------------------------------
// Lifecycle when Toolport itself goes away or is replaced
// ---------------------------------------------------------------------------

/// An installed copy of the gateway in `dir/app`, standing in for the binary
/// inside Toolport.app, a package, or the published copy clients launch.
fn installed_gateway(dir: &Path) -> PathBuf {
    let app = dir.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let path = app.join(
        Path::new(env!("CARGO_BIN_EXE_toolport-gateway"))
            .file_name()
            .unwrap(),
    );
    std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &path).unwrap();
    path
}

fn daemon_pid(dir: &Path) -> Option<u32> {
    first_descriptor(dir).and_then(|descriptor| descriptor["pid"].as_u64().map(|pid| pid as u32))
}

fn wait_for_pid_exit(pid: u32, within: Duration, dir: &Path) {
    let deadline = Instant::now() + within;
    while pid_alive(u64::from(pid)) {
        assert!(
            Instant::now() < deadline,
            "daemon pid {pid} is still running\n{}",
            gateway_log_tail(dir)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The lead's lifecycle question 2. Quitting the app asks the daemon to stop.
/// A terminal client that connects later must still get a working gateway,
/// started on demand from the same installed binary, with nothing else to do.
#[test]
fn after_the_app_quits_a_later_client_starts_a_gateway_on_demand() {
    let (_fixture, dir) = Fixture::new("quit-later-client");
    let transcript = dir.join("mock.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let exe = installed_gateway(&dir);
    let options = AdapterOptions {
        exe: Some(&exe),
        grace_ms: Some(600_000),
        ..AdapterOptions::default()
    };

    let mut first = spawn_adapter(&dir, &options);
    first.initialize("quit-first");
    let echo = first.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        text_of(&first.call_tool(&echo, json!({ "text": "before" }))),
        "before"
    );
    let first_daemon = daemon_pid(&dir).expect("a daemon descriptor");
    first.close_stdin();
    first.wait_exit(Duration::from_secs(20));

    // The app quits with no client connected: the daemon stops at once instead
    // of idling for its grace.
    let outcomes = conduit_lib::daemon::stop_when_idle(&dir, Duration::from_secs(10));
    assert!(
        matches!(
            outcomes.as_slice(),
            [conduit_lib::daemon::IdleStop::Stopped(pid)] if *pid == first_daemon
        ),
        "{outcomes:?}\n{}",
        gateway_log_tail(&dir)
    );
    wait_for_pid_exit(first_daemon, Duration::from_secs(20), &dir);

    // Later, a terminal client with no app running.
    let mut later = spawn_adapter(&dir, &options);
    later.initialize("quit-later");
    let echo = later.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        text_of(&later.call_tool(&echo, json!({ "text": "later" }))),
        "later"
    );
    let second_daemon = daemon_pid(&dir).expect("a new daemon descriptor");
    assert_ne!(second_daemon, first_daemon, "the old daemon was reused");
}

/// The lead's lifecycle question 1. An in-app update, dmg drag or package
/// upgrade replaces the gateway file while a client is in the middle of a call.
/// The call finishes, the connected client keeps its daemon, and once it
/// disconnects the old daemon exits and the next client runs the new binary.
/// Unix only: Windows cannot replace a running image, so its installer stops
/// gateways first (installer_preflight) and clients reconnect to the new one.
#[cfg(unix)]
#[test]
fn an_upgrade_mid_call_finishes_the_call_and_the_next_client_runs_the_new_binary() {
    let (_fixture, dir) = Fixture::new("upgrade-mid-call");
    let transcript = dir.join("mock.jsonl");
    let mut server = mock_server_entry("mock", &transcript, None);
    server.env.push(EnvVar {
        key: "MOCK_MCP_CONCURRENT".to_string(),
        value: Some("1".to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    write_registry(&dir, vec![server], vec![]);
    let exe = installed_gateway(&dir);
    let options = AdapterOptions {
        exe: Some(&exe),
        grace_ms: Some(600_000),
        ..AdapterOptions::default()
    };

    let mut client = spawn_adapter(&dir, &options);
    client.initialize("upgrade-client");
    let sleep = client.wait_for_tool("__sleep", Duration::from_secs(30));
    let old_daemon = daemon_pid(&dir).expect("a daemon descriptor");

    // Start a four-second call, then replace the binary under it the way an
    // updater does: write the new file beside it and rename it over the old.
    client.send(json!({
        "jsonrpc": "2.0", "id": 9001, "method": "tools/call",
        "params": { "name": sleep, "arguments": { "ms": 4000 } }
    }));
    std::thread::sleep(Duration::from_millis(500));
    let staged = exe.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &staged).unwrap();
    std::fs::rename(&staged, &exe).unwrap();

    let reply = client.response_to(9001);
    assert!(
        reply.get("result").is_some() && reply["result"]["isError"] != true,
        "the call in flight during the upgrade failed: {reply}\n{}",
        gateway_log_tail(&dir)
    );
    // Well past the daemon's binary checks: the connected client is still
    // served by the same daemon.
    std::thread::sleep(Duration::from_secs(3));
    let echo = client.wait_for_tool("__echo", Duration::from_secs(10));
    assert_eq!(
        text_of(&client.call_tool(&echo, json!({ "text": "after" }))),
        "after"
    );
    assert_eq!(
        daemon_pid(&dir),
        Some(old_daemon),
        "the daemon changed under a client"
    );

    // The client disconnects: the old daemon leaves without the idle grace.
    client.close_stdin();
    client.wait_exit(Duration::from_secs(20));
    wait_for_pid_exit(old_daemon, Duration::from_secs(60), &dir);
    assert!(
        gateway_log_tail(&dir).contains("reason=binary_removed")
            || std::fs::read_to_string(dir.join("gateway.log"))
                .unwrap_or_default()
                .contains("reason=binary_removed"),
        "the old daemon did not exit for the replaced binary\n{}",
        gateway_log_tail(&dir)
    );

    // The next client starts a daemon from the new file.
    let mut next = spawn_adapter(&dir, &options);
    next.initialize("upgrade-next");
    let echo = next.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        text_of(&next.call_tool(&echo, json!({ "text": "new" }))),
        "new"
    );
    let new_daemon = daemon_pid(&dir).expect("a new daemon descriptor");
    assert_ne!(new_daemon, old_daemon);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let running = std::fs::metadata(format!("/proc/{new_daemon}/exe")).unwrap();
        let installed = std::fs::metadata(&exe).unwrap();
        assert_eq!(
            (running.dev(), running.ino()),
            (installed.dev(), installed.ino()),
            "the new daemon is not running the upgraded file"
        );
    }
}

/// Where an updatable install keeps the app and the gateway its clients launch:
/// inside the bundle on macOS, a copy in the data directory for an AppImage.
#[cfg(unix)]
struct UpdatableInstall {
    app: PathBuf,
    gateway: PathBuf,
}

#[cfg(unix)]
impl UpdatableInstall {
    fn new(dir: &Path) -> Self {
        let (app, gateway) = if cfg!(target_os = "macos") {
            let contents = dir.join("Toolport.app/Contents");
            (
                contents.join("MacOS/conduit"),
                contents.join("Helpers/ToolportGateway.app/Contents/MacOS/toolport-gateway"),
            )
        } else {
            (
                dir.join("mount/usr/bin/conduit"),
                dir.join("bin/toolport-gateway"),
            )
        };
        for path in [&app, &gateway] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::copy(std::env::current_exe().unwrap(), &app).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &gateway).unwrap();
        #[cfg(target_os = "macos")]
        std::os::unix::fs::symlink(
            "../Helpers/ToolportGateway.app/Contents/MacOS/toolport-gateway",
            app.with_file_name("toolport-gateway"),
        )
        .unwrap();
        Self { app, gateway }
    }

    /// Put the new version in place the way the platform's updater does: macOS
    /// swaps the whole bundle and deletes the old one, an AppImage's first launch
    /// renames a new gateway over the published copy.
    fn replace(&self, dir: &Path) {
        if cfg!(target_os = "macos") {
            let staged = dir.join("staged");
            Self::new(&staged);
            let retired = dir.join("retired.app");
            std::fs::rename(dir.join("Toolport.app"), &retired).unwrap();
            std::fs::rename(staged.join("Toolport.app"), dir.join("Toolport.app")).unwrap();
            std::fs::remove_dir_all(&retired).unwrap();
        } else {
            let staged = self.gateway.with_extension("new");
            std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &staged).unwrap();
            std::fs::rename(&staged, &self.gateway).unwrap();
        }
    }

    /// Run one step of Toolport itself from the installed app, as `version`.
    fn run_app(&self, dir: &Path, step: &str, version: &str) -> Value {
        let report = dir.join(format!("{step}.json"));
        let output = Command::new(&self.app)
            .args(["--exact", "toolport_app_fixture", "--nocapture"])
            .env("TOOLPORT_APP_FIXTURE_STEP", step)
            .env("TOOLPORT_APP_FIXTURE_REPORT", &report)
            .env("TOOLPORT_APP_FIXTURE_GATEWAY", &self.gateway)
            .env("TOOLPORT_TEST_BUILD_VERSION", version)
            .env("TOOLPORT_DATA_DIR", dir)
            .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
            .output()
            .expect("run the app fixture");
        assert!(
            output.status.success(),
            "{step} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap()
    }
}

/// This test executable doubles as the Toolport app: what it does right before an
/// in-app update installs, and its gateway cleanup on the launch after it.
#[cfg(unix)]
#[test]
fn toolport_app_fixture() {
    use conduit_lib::gateway_publish;
    let Ok(step) = std::env::var("TOOLPORT_APP_FIXTURE_STEP") else {
        return;
    };
    let gateway = PathBuf::from(std::env::var_os("TOOLPORT_APP_FIXTURE_GATEWAY").unwrap());
    let report = match step.as_str() {
        "prepare-update" => gateway_publish::stop_spawned_gateways(),
        "startup-cleanup" => gateway_publish::reap_stale(&[gateway]),
        other => panic!("unknown step {other}"),
    };
    std::fs::write(
        std::env::var_os("TOOLPORT_APP_FIXTURE_REPORT").unwrap(),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
}

#[cfg(unix)]
fn assert_nothing_blocks_the_update(report: &Value) {
    for field in ["failed", "remaining", "killed"] {
        assert_eq!(report[field], json!([]), "{field}: {report}");
    }
}

#[cfg(unix)]
fn concurrent_mock_registry(dir: &Path) {
    let mut server = mock_server_entry("mock", &dir.join("mock.jsonl"), None);
    server.env.push(EnvVar {
        key: "MOCK_MCP_CONCURRENT".to_string(),
        value: Some("1".to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    write_registry(dir, vec![server], vec![]);
}

/// Start a call that stays open at the server until [`finish_held_call`], and wait
/// for it to get there, so what runs in between is certain to overlap it.
#[cfg(unix)]
fn hold_call(client: &mut AdapterClient, dir: &Path, tool: &str, id: i64) {
    client.send(json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": tool, "arguments": { "gate": "update" } }
    }));
    wait_until(
        || transcript_method_count(&dir.join("mock.jsonl"), "tools/call") == 1,
        "the call reached the server",
        Duration::from_secs(20),
    );
}

#[cfg(unix)]
fn finish_held_call(client: &AdapterClient, dir: &Path, id: i64) {
    std::fs::write(dir.join("gate-update"), b"").unwrap();
    let reply = client.response_to(id);
    assert!(
        reply.get("result").is_some() && reply["result"]["isError"] != true,
        "the call in flight across the update failed: {reply}\n{}",
        client.diagnostics()
    );
}

/// Issue #1580: an AI client keeps its gateway open for its whole session, so an
/// update that waits for every gateway to close never installs. Neither an idle
/// client nor one in the middle of a call holds it back or loses its session, and
/// the daemon leaves as soon as nobody needs it.
#[cfg(unix)]
#[test]
fn an_in_app_update_goes_ahead_while_a_client_is_idle_or_mid_call() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("update-open-client");
    concurrent_mock_registry(&dir);
    let install = UpdatableInstall::new(&dir);
    let mut client = spawn_adapter(
        &dir,
        &AdapterOptions {
            exe: Some(&install.gateway),
            grace_ms: Some(600_000),
            ..AdapterOptions::default()
        },
    );
    client.initialize("update-open-client");
    let hold = client.wait_for_tool("__hold", Duration::from_secs(30));
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));
    let daemon = daemon_pid(&dir).expect("a daemon descriptor");

    let idle = install.run_app(&dir, "prepare-update", env!("CARGO_PKG_VERSION"));
    assert_nothing_blocks_the_update(&idle);

    hold_call(&mut client, &dir, &hold, 9201);
    let busy = install.run_app(&dir, "prepare-update", env!("CARGO_PKG_VERSION"));
    assert_nothing_blocks_the_update(&busy);

    finish_held_call(&client, &dir, 9201);
    assert_eq!(
        text_of(&client.call_tool(&echo, json!({ "text": "still here" }))),
        "still here"
    );
    assert_eq!(daemon_pid(&dir), Some(daemon));

    // Ten minutes of idle grace left, so only the update's request ends it.
    client.close_stdin();
    client.wait_exit(Duration::from_secs(20));
    wait_for_pid_exit(daemon, Duration::from_secs(20), &dir);
}

/// The launch after an update finds the old version's daemon with a client on it.
/// That client finishes its call and keeps working, a new client gets the new
/// version beside it, and the old daemon exits with its last client.
#[cfg(unix)]
#[test]
fn after_an_update_open_sessions_finish_on_the_old_version_beside_the_new_one() {
    update_with_an_open_session("update-side-by-side", false);
}

/// The daemon belongs to whichever installed copy of a version started it. An
/// AppImage client keeps its session when that was another copy than its own.
#[cfg(target_os = "linux")]
#[test]
fn after_an_update_a_client_keeps_a_daemon_another_copy_started() {
    update_with_an_open_session("update-other-copy", true);
}

#[cfg(unix)]
fn update_with_an_open_session(label: &str, another_copy_starts_the_daemon: bool) {
    const NEW_VERSION: &str = "99.0.0";
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new(label);
    concurrent_mock_registry(&dir);
    let install = UpdatableInstall::new(&dir);
    let options = AdapterOptions {
        exe: Some(&install.gateway),
        grace_ms: Some(600_000),
        ..AdapterOptions::default()
    };
    let starter = another_copy_starts_the_daemon.then(|| {
        let copy = dir.join("other-install/toolport-gateway");
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::copy(&install.gateway, &copy).unwrap();
        let mut client = spawn_adapter(
            &dir,
            &AdapterOptions {
                exe: Some(&copy),
                grace_ms: options.grace_ms,
                ..AdapterOptions::default()
            },
        );
        client.initialize("update-other-copy");
        client.wait_for_tool("__echo", Duration::from_secs(30));
        (client, daemon_pid(&dir).expect("a daemon descriptor"))
    });
    let mut old = spawn_adapter(&dir, &options);
    old.initialize("update-old");
    let hold = old.wait_for_tool("__hold", Duration::from_secs(30));
    let echo = old.wait_for_tool("__echo", Duration::from_secs(30));
    let old_daemon = daemon_pid(&dir).expect("a daemon descriptor");
    if let Some((mut client, started)) = starter {
        assert_eq!(
            old_daemon, started,
            "both copies share the first one's daemon"
        );
        client.close_stdin();
        client.wait_exit(Duration::from_secs(20));
    }

    hold_call(&mut old, &dir, &hold, 9301);
    let prepared = install.run_app(&dir, "prepare-update", env!("CARGO_PKG_VERSION"));
    assert_nothing_blocks_the_update(&prepared);
    install.replace(&dir);

    let cleanup = install.run_app(&dir, "startup-cleanup", NEW_VERSION);
    assert_nothing_blocks_the_update(&cleanup);
    assert!(
        cleanup["serving"][0]
            .as_str()
            .is_some_and(|label| label.contains(&format!("pid {old_daemon}"))),
        "the old daemon is not reported as serving: {cleanup}"
    );

    finish_held_call(&old, &dir, 9301);

    let mut new = spawn_adapter(
        &dir,
        &AdapterOptions {
            build_version: Some(NEW_VERSION),
            ..options
        },
    );
    new.initialize("update-new");
    let new_echo = new.wait_for_tool("__echo", Duration::from_secs(30));
    let new_compat = CompatKey::new(NEW_VERSION, dir.display().to_string());
    let new_daemon = conduit_lib::daemon::read_descriptor(&descriptor_path(&dir, &new_compat))
        .expect("the new version's daemon descriptor")
        .pid;
    assert_ne!(new_daemon, old_daemon);
    for (client, echo, text) in [(&mut old, &echo, "old"), (&mut new, &new_echo, "new")] {
        assert_eq!(
            text_of(&client.call_tool(echo, json!({ "text": text }))),
            text,
            "{}",
            client.diagnostics()
        );
    }
    assert!(pid_alive(u64::from(old_daemon)) && pid_alive(u64::from(new_daemon)));

    old.close_stdin();
    old.wait_exit(Duration::from_secs(20));
    wait_for_pid_exit(old_daemon, Duration::from_secs(20), &dir);
    assert_eq!(
        text_of(&new.call_tool(&new_echo, json!({ "text": "after" }))),
        "after"
    );
    assert!(pid_alive(u64::from(new_daemon)));
}

/// Start the shared daemon from `exe` the way the desktop HTTP service or an
/// older client config does: a `--daemon` process running from the install
/// directory. Returns its pid once it advertises itself.
fn start_daemon_from(dir: &Path, exe: &Path) -> u32 {
    let mut child = Command::new(exe)
        .arg("--daemon")
        .env("TOOLPORT_DATA_DIR", dir)
        .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
        .env("TOOLPORT_DAEMON_IDLE_GRACE_MS", "600000")
        .env_remove("TOOLPORT_GATEWAY_TOPOLOGY")
        .env_remove("CONDUIT_GATEWAY_TOPOLOGY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the daemon");
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    wait_until(
        || daemon_pid(dir) == Some(pid),
        "the daemon to advertise itself",
        Duration::from_secs(30),
    );
    pid
}

/// Stop a process the way the Windows installer's preflight does
/// (TerminateProcess), with no chance to clean up.
fn terminate(pid: u32) {
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status();
}

/// A client whose daemon a Windows installer stops in the middle of a call.
/// Clients launch the published copy of the gateway in the data directory, so
/// the installer leaves their adapters alone; a daemon running from the install
/// directory (started by the desktop HTTP service or an older client config) is
/// stopped by `--installer-preflight` once it does not leave by itself. The call
/// in flight fails with a clear error, and the next call from the same adapter
/// process works on a daemon it starts again, without the client restarting.
/// Other platforms defer a busy daemon instead of stopping it, so there the
/// test checks the deferral and then stops the daemon the way Windows does.
#[test]
fn an_installer_stopping_the_daemon_mid_call_fails_that_call_and_the_client_recovers() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("installer-mid-call");
    let transcript = dir.join("mock.jsonl");
    let mut server = mock_server_entry("mock", &transcript, None);
    server.env.push(EnvVar {
        key: "MOCK_MCP_CONCURRENT".to_string(),
        value: Some("1".to_string()),
        secret: false,
        unknown_fields: Default::default(),
    });
    write_registry(&dir, vec![server], vec![]);
    let installed = installed_gateway(&dir);
    let install_dir = installed.parent().unwrap().to_path_buf();
    let published_dir = dir.join("bin");
    std::fs::create_dir_all(&published_dir).unwrap();
    let published = published_dir.join(installed.file_name().unwrap());
    std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &published).unwrap();

    let old_daemon = start_daemon_from(&dir, &installed);
    let options = AdapterOptions {
        exe: Some(&published),
        grace_ms: Some(600_000),
        ..AdapterOptions::default()
    };
    let mut client = spawn_adapter(&dir, &options);
    client.initialize("installer-client");
    let sleep = client.wait_for_tool("__sleep", Duration::from_secs(30));
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        daemon_pid(&dir),
        Some(old_daemon),
        "the adapter did not join the running daemon"
    );

    client.send(json!({
        "jsonrpc": "2.0", "id": 9101, "method": "tools/call",
        "params": { "name": sleep, "arguments": { "ms": 30000 } }
    }));
    std::thread::sleep(Duration::from_millis(1000));

    // NSIS order: the incoming gateway's preflight runs from the plugins
    // directory first, then setup replaces the installed files.
    let plugins = dir.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let preflight = plugins.join(installed.file_name().unwrap());
    std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &preflight).unwrap();
    let outcome = Command::new(&preflight)
        .arg("--installer-preflight")
        .arg(&install_dir)
        .env("TOOLPORT_DATA_DIR", &dir)
        .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
        .output()
        .expect("run the installer preflight");
    let preflight_report = format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        outcome.status.code(),
        String::from_utf8_lossy(&outcome.stdout),
        String::from_utf8_lossy(&outcome.stderr)
    );
    #[cfg(windows)]
    {
        assert!(outcome.status.success(), "preflight: {preflight_report}");
        wait_for_pid_exit(old_daemon, Duration::from_secs(20), &dir);
    }
    #[cfg(not(windows))]
    {
        assert!(
            !outcome.status.success(),
            "a busy daemon must defer the install here: {preflight_report}"
        );
        assert!(
            pid_alive(u64::from(old_daemon)),
            "the deferral stopped the daemon"
        );
        terminate(old_daemon);
        wait_for_pid_exit(old_daemon, Duration::from_secs(20), &dir);
    }
    let retired = install_dir.join("toolport-gateway.old");
    std::fs::rename(&installed, &retired).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_toolport-gateway"), &installed).unwrap();

    let reply = client.response_to(9101);
    eprintln!("client saw for the interrupted call: {reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert_eq!(reply["error"]["code"], -32603, "{reply}");
    // The transport detail in the parentheses is the platform's own wording
    // (Linux: "io: Peer disconnected").
    assert!(
        message.starts_with(
            "host daemon request failed: the Toolport gateway stopped while handling this request ("
        ) && message.ends_with(
            "). It may have run, so it was not retried; the next request reconnects"
        ),
        "unexpected error for the interrupted call: {reply}\n{}",
        client.diagnostics()
    );

    // The same adapter process: the next call starts a daemon again and works.
    assert_eq!(
        text_of(&client.call_tool(&echo, json!({ "text": "after the installer" }))),
        "after the installer",
        "{}",
        client.diagnostics()
    );
    let new_daemon = daemon_pid(&dir).expect("a new daemon descriptor");
    assert_ne!(new_daemon, old_daemon);
}

/// The daemon stops between two calls (an installer, a crash, Task Manager) and
/// the client calls before the adapter's liveness check has noticed. Nothing
/// reached the daemon, so the adapter starts it again and sends the call there
/// instead of failing it.
#[test]
fn a_call_after_the_daemon_stopped_reconnects_instead_of_failing() {
    let _guard = CASE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_fixture, dir) = Fixture::new("call-after-stop");
    let transcript = dir.join("mock.jsonl");
    write_registry(
        &dir,
        vec![mock_server_entry("mock", &transcript, None)],
        vec![],
    );
    let options = AdapterOptions {
        grace_ms: Some(600_000),
        ..AdapterOptions::default()
    };
    let mut client = spawn_adapter(&dir, &options);
    client.initialize("call-after-stop");
    let echo = client.wait_for_tool("__echo", Duration::from_secs(30));
    assert_eq!(
        text_of(&client.call_tool(&echo, json!({ "text": "before" }))),
        "before"
    );
    let old_daemon = daemon_pid(&dir).expect("a daemon descriptor");
    terminate(old_daemon);
    wait_for_pid_exit(old_daemon, Duration::from_secs(20), &dir);

    let reply = client.request(
        "tools/call",
        json!({ "name": echo, "arguments": { "text": "after" } }),
    );
    assert!(
        reply.get("result").is_some(),
        "the call after the daemon stopped failed: {reply}\n{}",
        client.diagnostics()
    );
    assert_eq!(text_of(&reply["result"]), "after");
    assert_ne!(daemon_pid(&dir), Some(old_daemon));
}
