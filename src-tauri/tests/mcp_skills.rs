//! MCP Skills extension passthrough (`io.modelcontextprotocol/skills`), end to
//! end: the real gateway binary over stdio, real `mock-mcp-server` children
//! (`MOCK_MCP_SKILLS`), and a scratch data directory per case.
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use conduit_lib::registry::{self, Profile, Registry};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SKILLS: &str = "io.modelcontextprotocol/skills";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Server {
    id: &'static str,
    env: Vec<(&'static str, String)>,
}

fn skills_server(id: &'static str, mode: &str) -> Server {
    Server {
        id,
        env: vec![
            ("MOCK_MCP_REVISION", "2026-07-28".to_string()),
            ("MOCK_MCP_SKILLS", mode.to_string()),
            ("MOCK_MCP_SKILLS_TAG", id.to_string()),
        ],
    }
}

fn plain_server(id: &'static str) -> Server {
    Server {
        id,
        env: vec![("MOCK_MCP_REVISION", "2026-07-28".to_string())],
    }
}

struct Gateway {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Value>,
    dir: PathBuf,
    next_id: u64,
    /// Messages without an id (notifications) seen while waiting for replies.
    notifications: Vec<Value>,
    keep_dir: bool,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "toolport-mcp-skills-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

impl Gateway {
    fn start(
        servers: Vec<Server>,
        configure: impl FnOnce(&mut Registry),
        profile: Option<&str>,
    ) -> Self {
        Self::start_in(scratch_dir(), servers, configure, profile)
    }

    /// Start a gateway on `dir`, which may hold an earlier run's caches.
    fn start_in(
        dir: PathBuf,
        servers: Vec<Server>,
        configure: impl FnOnce(&mut Registry),
        profile: Option<&str>,
    ) -> Self {
        Self::start_with_env(dir, servers, configure, profile, &[])
    }

    fn start_with_env(
        dir: PathBuf,
        servers: Vec<Server>,
        configure: impl FnOnce(&mut Registry),
        profile: Option<&str>,
        env: &[(&str, &str)],
    ) -> Self {
        let mock = env!("CARGO_BIN_EXE_mock-mcp-server");
        let mut reg = Registry::default();
        for server in &servers {
            let mut env: Vec<Value> = server
                .env
                .iter()
                .map(|(key, value)| json!({ "key": key, "value": value, "secret": false }))
                .collect();
            env.push(json!({
                "key": "MOCK_MCP_TRANSCRIPT",
                "value": dir.join(format!("{}.jsonl", server.id)),
                "secret": false
            }));
            reg.servers.push(
                serde_json::from_value(json!({
                    "id": server.id, "name": server.id, "transport": "stdio",
                    "command": mock, "enabled": true, "env": env
                }))
                .unwrap(),
            );
            reg.profiles[0].enabled_server_ids.push(server.id.into());
        }
        configure(&mut reg);
        registry::save_to(&dir.join("registry.json"), &reg).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_toolport-gateway"));
        command
            .env("TOOLPORT_REGISTRY", dir.join("registry.json"))
            .env("TOOLPORT_DATA_DIR", &dir)
            .env("TOOLPORT_CLIENT_ID", "mcp-skills-test")
            .env_remove("TOOLPORT_HTTP")
            .env_remove("CONDUIT_HTTP")
            .env_remove("TOOLPORT_PROFILE")
            .env_remove("CONDUIT_PROFILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.envs(env.iter().copied());
        if let Some(profile) = profile {
            command.env("TOOLPORT_PROFILE", profile);
        }
        let mut child = command.spawn().expect("start gateway");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            replies,
            dir,
            next_id: 0,
            notifications: Vec::new(),
            keep_dir: false,
        }
    }

    fn send(&mut self, message: &Value) {
        serde_json::to_writer(&mut self.stdin, message).unwrap();
        writeln!(&mut self.stdin).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let reply = self
                .replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("gateway did not answer {method}"));
            if reply["id"] == id {
                return reply;
            }
            if reply.get("id").is_none() {
                self.notifications.push(reply);
            }
        }
    }

    /// Wait for a notification matching `wanted`, keeping the others.
    fn notification(&mut self, wanted: impl Fn(&Value) -> bool, within: Duration) -> Option<Value> {
        if let Some(index) = self.notifications.iter().position(&wanted) {
            return Some(self.notifications.remove(index));
        }
        let deadline = Instant::now() + within;
        while let Ok(message) = self
            .replies
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if wanted(&message) {
                return Some(message);
            }
            if message.get("id").is_none() {
                self.notifications.push(message);
            }
        }
        None
    }

    /// The legacy handshake, with `capabilities.extensions` negotiated.
    fn handshake(&mut self) -> Value {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "extensions": {} },
                "clientInfo": { "name": "handshake", "version": "1" }
            }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        init
    }

    fn transcript(&self, server: &str) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join(format!("{server}.jsonl")))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    /// Wait for the first downstream connects. Capabilities come from connected
    /// servers, so a `server/discover` or `initialize` racing the very first
    /// connect at gateway start does not see their extensions yet. A catalog
    /// list waits for first discovery.
    fn warm(&mut self) {
        let listed = self.modern("resources/list", json!({}));
        assert!(listed.get("result").is_some(), "{listed}");
    }

    /// A 2026-07-28 request: protocol metadata in `_meta`, no handshake.
    fn modern(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "skills-test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        self.request(method, params)
    }

    fn transcript_methods(&self, server: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.join(format!("{server}.jsonl")))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|req| req["method"].as_str().map(str::to_string))
            .collect()
    }
}

/// Every page of the merged `skills/list`, as one listing.
fn list_all(gateway: &mut Gateway) -> Value {
    let mut skills = Vec::new();
    let mut params = json!({});
    loop {
        let page = gateway.modern("skills/list", params);
        assert_eq!(page["result"]["resultType"], "complete", "{page}");
        assert!(page["result"]["ttlMs"].is_u64(), "{page}");
        skills.extend(page["result"]["skills"].as_array().unwrap().iter().cloned());
        match page["result"]["nextCursor"].as_str() {
            Some(cursor) => params = json!({ "cursor": cursor }),
            None => break,
        }
    }
    json!({ "result": { "skills": skills } })
}

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn skill<'a>(listing: &'a Value, uri: &str) -> &'a Value {
    listing["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["uri"] == uri)
        .unwrap_or_else(|| panic!("{uri} not listed: {listing}"))
}

/// Read `uri` and check its bytes against the manifest entry the listing gave.
fn read_verified(gateway: &mut Gateway, listing: &Value, skill_uri: &str, file: &str) -> String {
    let read = gateway.modern("resources/read", json!({ "uri": file }));
    let text = read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("read {file}: {read}"))
        .to_string();
    assert_eq!(read["result"]["contents"][0]["uri"], file);
    let manifest = skill(listing, skill_uri)["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["uri"] == file)
        .unwrap_or_else(|| panic!("{file} not in manifest"))
        .clone();
    assert_eq!(manifest["digest"], digest(&text), "{file} digest");
    assert_eq!(manifest["size"], text.len(), "{file} size");
    text
}

#[test]
fn two_servers_serving_the_same_skill_uri_stay_distinct_end_to_end() {
    let mut alpha = skills_server("alpha", "dir");
    alpha.env.push(("MOCK_MCP_SKILLS_PAGED", "1".to_string()));
    let mut gateway = Gateway::start(
        vec![alpha, skills_server("beta", "1"), plain_server("gamma")],
        // PII masking on: skill files must still load byte for byte.
        |reg| reg.pii_redaction = true,
        None,
    );
    gateway.warm();

    let discovered = gateway.modern("server/discover", json!({}));
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"][SKILLS],
        json!({ "directoryRead": true }),
        "mixed directoryRead keeps the id: {discovered}"
    );

    let listing = list_all(&mut gateway);
    let mut uris: Vec<&str> = listing["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["uri"].as_str().unwrap())
        .collect();
    uris.sort();
    // alpha pages one skill at a time; every page was walked.
    assert_eq!(
        uris,
        vec![
            "skill://alpha/acme/billing/refunds/SKILL.md",
            "skill://alpha/x/SKILL.md",
            "skill://beta/acme/billing/refunds/SKILL.md",
            "skill://beta/x/SKILL.md",
        ]
    );
    let alpha_x = skill(&listing, "skill://alpha/x/SKILL.md");
    assert_eq!(alpha_x["frontmatter"]["name"], "x");
    assert_eq!(
        alpha_x["_meta"]["app.toolport/provenance"]["server"],
        "alpha"
    );

    // Same original URI, two servers, each routed to its own bytes. The email
    // address survives PII masking and the digest matches.
    let alpha_text = read_verified(
        &mut gateway,
        &listing,
        "skill://alpha/x/SKILL.md",
        "skill://alpha/x/SKILL.md",
    );
    let beta_text = read_verified(
        &mut gateway,
        &listing,
        "skill://beta/x/SKILL.md",
        "skill://beta/x/SKILL.md",
    );
    assert!(alpha_text.contains("Served by alpha") && alpha_text.contains("help@example.com"));
    assert!(beta_text.contains("Served by beta"));
    // Brackets, code and links load unchanged.
    let guide = read_verified(
        &mut gateway,
        &listing,
        "skill://alpha/x/SKILL.md",
        "skill://alpha/x/references/GUIDE.md",
    );
    assert!(guide.contains("[1, 2]") && guide.contains("grep -E"));
    // Content defense is label-only by default: an injection-looking file loads.
    read_verified(
        &mut gateway,
        &listing,
        "skill://alpha/x/SKILL.md",
        "skill://alpha/x/references/injected.md",
    );

    // A forged Toolport voice is refused with the reason, never rewritten.
    let forged = gateway.modern(
        "resources/read",
        json!({ "uri": "skill://beta/x/references/forged.md" }),
    );
    let message = forged["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{forged}"));
    assert!(message.contains("forging Toolport"), "{message}");
    assert!(
        message.contains("beta") && message.contains("forged"),
        "{message}"
    );

    // skills/get, routed and rewritten; unknown URIs are invalid params.
    let got = gateway.modern(
        "skills/get",
        json!({ "uri": "skill://beta/acme/billing/refunds/SKILL.md" }),
    );
    assert_eq!(
        got["result"]["skill"]["uri"],
        "skill://beta/acme/billing/refunds/SKILL.md"
    );
    assert_eq!(got["result"]["skill"]["frontmatter"]["license"], "MIT");
    assert_eq!(
        got["result"]["skill"]["resources"][1]["uri"],
        "skill://beta/acme/billing/refunds/examples/email.md"
    );
    for unknown in [
        "skill://alpha/nope/SKILL.md",
        "skill://gamma/x/SKILL.md",
        "skill://nosuch/x/SKILL.md",
    ] {
        let response = gateway.modern("skills/get", json!({ "uri": unknown }));
        assert_eq!(response["error"]["code"], -32602, "{unknown}: {response}");
    }

    // Directory reads follow each owning server's own setting.
    let dir = gateway.modern(
        "resources/directory/read",
        json!({ "uri": "skill://alpha/x" }),
    );
    let children: Vec<(&str, &str)> = dir["result"]["resources"]
        .as_array()
        .unwrap_or_else(|| panic!("{dir}"))
        .iter()
        .map(|child| {
            (
                child["uri"].as_str().unwrap(),
                child["mimeType"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(children.contains(&("skill://alpha/x/SKILL.md", "text/markdown")));
    assert!(children.contains(&("skill://alpha/x/references", "inode/directory")));
    let beta_dir = gateway.modern(
        "resources/directory/read",
        json!({ "uri": "skill://beta/x" }),
    );
    assert_eq!(beta_dir["error"]["code"], -32601, "{beta_dir}");
    let not_dir = gateway.modern(
        "resources/directory/read",
        json!({ "uri": "skill://alpha/x/SKILL.md" }),
    );
    assert_eq!(not_dir["error"]["code"], -32602, "{not_dir}");
    assert!(
        !gateway
            .transcript_methods("beta")
            .iter()
            .any(|m| m == "resources/directory/read"),
        "beta did not declare directoryRead and must never be asked"
    );

    // An unprefixed URI two servers serve is never guessed.
    for (method, uri) in [
        ("resources/read", "skill://x/SKILL.md"),
        ("skills/get", "skill://x/SKILL.md"),
    ] {
        let response = gateway.modern(method, json!({ "uri": uri }));
        assert_eq!(response["error"]["code"], -32602, "{method}: {response}");
        assert_eq!(
            response["error"]["data"]["candidates"],
            json!(["skill://alpha/x/SKILL.md", "skill://beta/x/SKILL.md"]),
            "{method}: {response}"
        );
    }

    // resources/list and resources/templates/list use the same namespaced form.
    let resources = gateway.modern("resources/list", json!({}));
    let listed: Vec<&str> = resources["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["uri"].as_str())
        .collect();
    assert!(listed.contains(&"skill://alpha/x/SKILL.md"), "{listed:?}");
    assert!(listed.contains(&"skill://beta/x/SKILL.md"), "{listed:?}");
    assert!(!listed.contains(&"skill://x/SKILL.md"), "{listed:?}");
    assert!(listed.contains(&"mock://base"), "{listed:?}");
    let templates = gateway.modern("resources/templates/list", json!({}));
    let listed: Vec<&str> = templates["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["uriTemplate"].as_str())
        .collect();
    assert!(
        listed.contains(&"skill://alpha/x/references/{file}"),
        "{listed:?}"
    );
    assert!(
        listed.contains(&"skill://beta/x/references/{file}"),
        "{listed:?}"
    );
    assert!(
        !listed.contains(&"skill://x/references/{file}"),
        "{listed:?}"
    );
}

#[test]
fn a_profile_hides_a_skills_server_and_unprefixed_uris_resolve_to_the_one_left() {
    let mut gateway = Gateway::start(
        vec![skills_server("alpha", "dir"), skills_server("beta", "dir")],
        |reg| {
            reg.profiles.push(Profile {
                id: "only-alpha".into(),
                name: "only-alpha".into(),
                enabled_server_ids: vec!["alpha".into()],
                tool_scope: Default::default(),
                instructions: None,
                unknown_fields: Default::default(),
            })
        },
        Some("only-alpha"),
    );
    let listing = gateway.modern("skills/list", json!({}));
    assert!(listing["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .all(|skill| skill["uri"].as_str().unwrap().starts_with("skill://alpha/")));
    for (method, uri) in [
        ("resources/read", "skill://beta/x/SKILL.md"),
        ("skills/get", "skill://beta/x/SKILL.md"),
        ("resources/directory/read", "skill://beta/x"),
    ] {
        let response = gateway.modern(method, json!({ "uri": uri }));
        assert!(
            response.get("error").is_some(),
            "{method} {uri}: {response}"
        );
    }
    assert!(
        gateway.transcript_methods("beta").is_empty(),
        "a hidden server is never contacted"
    );
    // The absolute link a SKILL.md might carry resolves to the one server left.
    let read = gateway.modern(
        "resources/read",
        json!({ "uri": "skill://x/references/GUIDE.md" }),
    );
    let text = read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{read}"));
    assert!(text.contains("Guide from alpha"));
    assert_eq!(
        read["result"]["contents"][0]["uri"],
        "skill://alpha/x/references/GUIDE.md"
    );
    let got = gateway.modern("skills/get", json!({ "uri": "skill://x/SKILL.md" }));
    assert_eq!(
        got["result"]["skill"]["uri"], "skill://alpha/x/SKILL.md",
        "{got}"
    );
    let dir = gateway.modern(
        "resources/directory/read",
        json!({ "uri": "skill://x/references" }),
    );
    assert!(dir["result"]["resources"].is_array(), "{dir}");
}

#[test]
fn handshake_clients_get_skills_when_they_negotiate_extensions() {
    let mut gateway = Gateway::start(vec![skills_server("alpha", "1")], |_| {}, None);
    gateway.warm();
    let init = gateway.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "extensions": {} },
            "clientInfo": { "name": "handshake", "version": "1" }
        }),
    );
    assert_eq!(
        init["result"]["capabilities"]["extensions"][SKILLS],
        json!({}),
        "{init}"
    );
    assert_eq!(
        init["result"]["capabilities"]["extensions"]
            .as_object()
            .unwrap()
            .len(),
        1,
        "only MCP Skills is relayed on the handshake: {init}"
    );
    let listing = gateway.request("skills/list", json!({}));
    assert_eq!(
        listing["result"]["skills"].as_array().unwrap().len(),
        2,
        "{listing}"
    );
    assert!(
        listing["result"].get("ttlMs").is_none(),
        "legacy shape: {listing}"
    );
    let text = gateway.request(
        "resources/read",
        json!({ "uri": "skill://alpha/x/SKILL.md" }),
    );
    assert!(text["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Served by alpha"));

    // A handshake client that does not negotiate extensions is not told.
    let mut plain = Gateway::start(vec![skills_server("alpha", "1")], |_| {}, None);
    plain.warm();
    let init = plain.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "old", "version": "1" }
        }),
    );
    assert!(
        init["result"]["capabilities"].get("extensions").is_none(),
        "{init}"
    );
}

#[test]
fn a_handshake_upstream_server_declaring_skills_is_relayed() {
    let legacy = Server {
        id: "old",
        env: vec![
            ("MOCK_MCP_SKILLS", "1".to_string()),
            ("MOCK_MCP_SKILLS_TAG", "old".to_string()),
        ],
    };
    let mut gateway = Gateway::start(vec![legacy], |_| {}, None);
    gateway.warm();
    let discovered = gateway.modern("server/discover", json!({}));
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"][SKILLS],
        json!({}),
        "{discovered}"
    );
    let listing = gateway.modern("skills/list", json!({}));
    assert!(
        listing["result"]["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill["uri"] == "skill://old/x/SKILL.md"),
        "{listing}"
    );
}

#[test]
fn no_skills_extension_without_a_declaring_server() {
    let mut gateway = Gateway::start(vec![plain_server("gamma")], |_| {}, None);
    gateway.warm();
    let discovered = gateway.modern("server/discover", json!({}));
    assert!(discovered["result"]["capabilities"]["extensions"]
        .get(SKILLS)
        .is_none());
    let listing = gateway.modern("skills/list", json!({}));
    assert_eq!(listing["error"]["code"], -32601, "{listing}");
    let init = gateway.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "extensions": {} },
            "clientInfo": { "name": "handshake", "version": "1" }
        }),
    );
    assert!(
        init["result"]["capabilities"].get("extensions").is_none(),
        "{init}"
    );
}

#[test]
fn block_mode_refuses_an_injected_skill_file_instead_of_altering_it() {
    let mut gateway = Gateway::start(
        vec![skills_server("alpha", "1")],
        |reg| reg.team_forced_block_on_injection = true,
        None,
    );
    let listing = gateway.modern("skills/list", json!({}));
    let blocked = gateway.modern(
        "resources/read",
        json!({ "uri": "skill://alpha/x/references/injected.md" }),
    );
    let message = blocked["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{blocked}"));
    assert!(message.contains("content defense"), "{message}");
    // Ordinary files still load verbatim in block mode.
    read_verified(
        &mut gateway,
        &listing,
        "skill://alpha/x/SKILL.md",
        "skill://alpha/x/references/GUIDE.md",
    );
}

/// A server on the handshake protocol (`resources/subscribe`) declaring skills.
fn legacy_skills_server(id: &'static str) -> Server {
    Server {
        id,
        env: vec![
            ("MOCK_MCP_SKILLS", "1".to_string()),
            ("MOCK_MCP_SKILLS_TAG", id.to_string()),
        ],
    }
}

fn requests_for<'a>(transcript: &'a [Value], method: &str) -> Vec<&'a Value> {
    transcript
        .iter()
        .filter(|request| request["method"] == method)
        .collect()
}

#[test]
fn subscriptions_and_updates_use_gateway_addresses() {
    let mut gateway = Gateway::start(
        vec![legacy_skills_server("alpha"), legacy_skills_server("beta")],
        |_| {},
        None,
    );
    gateway.handshake();
    let listed = gateway.request("resources/list", json!({}));
    assert!(listed.get("result").is_some(), "{listed}");
    let subscribed = gateway.request(
        "resources/subscribe",
        json!({ "uri": "skill://alpha/x/SKILL.md" }),
    );
    assert!(subscribed.get("result").is_some(), "{subscribed}");
    let alpha = gateway.transcript("alpha");
    let subscribes = requests_for(&alpha, "resources/subscribe");
    assert_eq!(subscribes.len(), 1, "{alpha:?}");
    assert_eq!(subscribes[0]["params"]["uri"], "skill://x/SKILL.md");
    assert!(requests_for(&gateway.transcript("beta"), "resources/subscribe").is_empty());

    // alpha announces an update for its original address; the client hears
    // the gateway address it subscribed to.
    let grown = gateway.request(
        "tools/call",
        json!({ "name": "alpha__grow", "arguments": {} }),
    );
    assert!(grown.get("result").is_some(), "{grown}");
    let update = gateway
        .notification(
            |message| message["method"] == "notifications/resources/updated",
            Duration::from_secs(10),
        )
        .expect("resources/updated");
    assert_eq!(
        update["params"]["uri"], "skill://alpha/x/SKILL.md",
        "{update}"
    );

    let unsubscribed = gateway.request(
        "resources/unsubscribe",
        json!({ "uri": "skill://alpha/x/SKILL.md" }),
    );
    assert!(unsubscribed.get("result").is_some(), "{unsubscribed}");
    let alpha = gateway.transcript("alpha");
    let unsubscribes = requests_for(&alpha, "resources/unsubscribe");
    assert_eq!(unsubscribes.len(), 1, "{alpha:?}");
    assert_eq!(unsubscribes[0]["params"]["uri"], "skill://x/SKILL.md");

    // The shared original address is ambiguous here, and a hidden or unknown
    // server is not found.
    for uri in ["skill://x/SKILL.md", "skill://nosuch/x/SKILL.md"] {
        let response = gateway.request("resources/subscribe", json!({ "uri": uri }));
        assert_eq!(response["error"]["code"], -32602, "{uri}: {response}");
    }
}

#[test]
fn completions_decode_and_rewrite_skill_addresses() {
    let mut gateway = Gateway::start(
        vec![legacy_skills_server("alpha"), legacy_skills_server("beta")],
        |_| {},
        None,
    );
    gateway.handshake();
    gateway.request("resources/templates/list", json!({}));
    let completed = gateway.request(
        "completion/complete",
        json!({
            "ref": { "type": "ref/resource", "uri": "skill://beta/x/references/{file}" },
            "argument": { "name": "file", "value": "G" }
        }),
    );
    assert_eq!(
        completed["result"]["completion"]["values"],
        json!(["GUIDE.md", "skill://beta/x/references/GUIDE.md"]),
        "{completed}"
    );
    let beta = gateway.transcript("beta");
    let asked = requests_for(&beta, "completion/complete");
    assert_eq!(asked.len(), 1, "{beta:?}");
    assert_eq!(
        asked[0]["params"]["ref"]["uri"],
        "skill://x/references/{file}"
    );
    assert!(requests_for(&gateway.transcript("alpha"), "completion/complete").is_empty());
}

/// A modern skills server whose start is slowed by `delay_file` when present.
fn slow_skills_server(id: &'static str, delay_file: &std::path::Path) -> Server {
    let mut server = skills_server(id, "1");
    server.env.push((
        "MOCK_MCP_START_DELAY_FILE",
        delay_file.display().to_string(),
    ));
    server
}

fn slow_plain_server(id: &'static str, delay_file: &std::path::Path) -> Server {
    let mut server = plain_server(id);
    server.env.push((
        "MOCK_MCP_START_DELAY_FILE",
        delay_file.display().to_string(),
    ));
    server
}

/// Run a gateway until its server catalog cache records `server`'s extension
/// declarations, then stop it, and the shared daemon behind it, keeping the
/// data directory. The next start is then a real cold start.
fn seed_extension_cache(dir: &std::path::Path, servers: Vec<Server>, server: &str) {
    let mut first = Gateway::start_with_env(
        dir.to_path_buf(),
        servers,
        |_| {},
        None,
        &[("TOOLPORT_DAEMON_IDLE_GRACE_MS", "300")],
    );
    first.keep_dir = true;
    first.warm();
    let cache = dir.join("tool-cache.servers.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let recorded = std::fs::read(&cache)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|cache| cache["servers"][server]["extensions"].is_object());
        if recorded {
            break;
        }
        assert!(Instant::now() < deadline, "no extension cache for {server}");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(first);
    wait_for_daemon_exit(dir);
}

/// Wait until no daemon descriptor is left in `dir`: an idle daemon removes
/// its own when it exits.
fn wait_for_daemon_exit(dir: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let running = || {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with("daemon-") && name.ends_with(".json")
            })
        })
    };
    while running() {
        assert!(Instant::now() < deadline, "the seeding daemon never exited");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn handshake_extensions(gateway: &mut Gateway) -> (Value, Duration) {
    let started = Instant::now();
    let init = gateway.handshake();
    (
        init["result"]["capabilities"]["extensions"].clone(),
        started.elapsed(),
    )
}

#[test]
fn a_cold_start_with_a_cached_declaration_advertises_skills_at_once() {
    let dir = scratch_dir();
    let delay = dir.join("delay");
    seed_extension_cache(&dir, vec![slow_skills_server("alpha", &delay)], "alpha");
    // The next start is slow; the handshake must not wait for it.
    std::fs::write(&delay, "6000").unwrap();
    let mut gateway =
        Gateway::start_in(dir, vec![slow_skills_server("alpha", &delay)], |_| {}, None);
    let (extensions, took) = handshake_extensions(&mut gateway);
    assert_eq!(extensions[SKILLS], json!({}), "{extensions}");
    assert!(took < Duration::from_millis(1_500), "{took:?}");
    let discovered = gateway.modern("server/discover", json!({}));
    assert_eq!(
        discovered["result"]["capabilities"]["extensions"][SKILLS],
        json!({}),
        "{discovered}"
    );
}

#[test]
fn a_cold_start_without_a_cache_waits_for_discovery_and_advertises() {
    let dir = scratch_dir();
    let delay = dir.join("delay");
    std::fs::write(&delay, "700").unwrap();
    let mut gateway =
        Gateway::start_in(dir, vec![slow_skills_server("alpha", &delay)], |_| {}, None);
    let (extensions, took) = handshake_extensions(&mut gateway);
    assert_eq!(
        extensions[SKILLS],
        json!({}),
        "after {took:?}: {extensions}"
    );
}

#[test]
fn a_server_that_never_connects_does_not_hold_the_handshake() {
    let dir = scratch_dir();
    let delay = dir.join("delay");
    std::fs::write(&delay, "30000").unwrap();
    let mut gateway =
        Gateway::start_in(dir, vec![slow_skills_server("alpha", &delay)], |_| {}, None);
    let (extensions, took) = handshake_extensions(&mut gateway);
    assert!(took < Duration::from_millis(3_500), "{took:?}");
    assert!(extensions.get(SKILLS).is_none(), "{extensions}");
    // A modern client is told to discover again soon.
    let discovered = gateway.modern("server/discover", json!({}));
    let ttl = discovered["result"]["ttlMs"].as_u64().unwrap();
    assert!(
        ttl <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS,
        "a discovery that may still change must not be cached long: {discovered}"
    );
}

#[test]
fn a_fleet_without_extensions_answers_the_handshake_as_before() {
    let dir = scratch_dir();
    let delay = dir.join("delay");
    seed_extension_cache(&dir, vec![slow_plain_server("gamma", &delay)], "gamma");
    std::fs::write(&delay, "3000").unwrap();
    let mut gateway =
        Gateway::start_in(dir, vec![slow_plain_server("gamma", &delay)], |_| {}, None);
    let (extensions, took) = handshake_extensions(&mut gateway);
    assert!(took < Duration::from_millis(1_500), "{took:?}");
    assert!(extensions.is_null(), "{extensions}");
    // The recorded declaration is provisional until gamma reconnects, then
    // discovery settles.
    let discovered = gateway.modern("server/discover", json!({}));
    assert!(
        ttl(&discovered) <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS,
        "{discovered}"
    );
    let (settled, _) = discover_until(&mut gateway, |d| ttl(d) == 300_000);
    assert!(!advertises_skills(&settled), "{settled}");
}

/// A modern server that declares MCP Skills when `mode_file` says `1`, and
/// is slowed at start by `delay_file`. Neither file is part of its launch
/// spec, so changing them keeps the server's catalog cache valid.
fn switchable_skills_server(
    id: &'static str,
    mode_file: &std::path::Path,
    delay_file: &std::path::Path,
) -> Server {
    let mut server = plain_server(id);
    server.env.extend([
        ("MOCK_MCP_SKILLS_FILE", mode_file.display().to_string()),
        ("MOCK_MCP_SKILLS_TAG", id.to_string()),
        (
            "MOCK_MCP_START_DELAY_FILE",
            delay_file.display().to_string(),
        ),
    ]);
    server
}

fn cached_extensions(dir: &std::path::Path, server: &str) -> Value {
    std::fs::read(dir.join("tool-cache.servers.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|cache| cache["servers"][server]["extensions"].clone())
        .unwrap_or(Value::Null)
}

/// Discover until `done` holds, returning the answer and how long it took.
fn discover_until(gateway: &mut Gateway, done: impl Fn(&Value) -> bool) -> (Value, Duration) {
    let started = Instant::now();
    loop {
        let discovered = gateway.modern("server/discover", json!({}));
        if done(&discovered) {
            return (discovered, started.elapsed());
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never settled: {discovered}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn advertises_skills(discovered: &Value) -> bool {
    discovered["result"]["capabilities"]["extensions"]
        .get(SKILLS)
        .is_some()
}

fn ttl(discovered: &Value) -> u64 {
    discovered["result"]["ttlMs"].as_u64().unwrap()
}

#[test]
fn a_restored_declaration_is_revalidated_when_the_server_gained_skills() {
    let dir = scratch_dir();
    let (mode, delay) = (dir.join("mode"), dir.join("delay"));
    seed_extension_cache(
        &dir,
        vec![switchable_skills_server("alpha", &mode, &delay)],
        "alpha",
    );
    assert_eq!(cached_extensions(&dir, "alpha"), json!({}));
    // Skills are switched on without touching the launch spec, and the next
    // start takes a while.
    std::fs::write(&mode, "1").unwrap();
    std::fs::write(&delay, "1500").unwrap();
    let mut gateway = Gateway::start_in(
        dir.clone(),
        vec![switchable_skills_server("alpha", &mode, &delay)],
        |_| {},
        None,
    );
    // Answered from the restored declaration at once, and marked provisional.
    let started = Instant::now();
    let first = gateway.modern("server/discover", json!({}));
    assert!(
        started.elapsed() < Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
    assert!(!advertises_skills(&first), "{first}");
    assert!(
        ttl(&first) <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS,
        "{first}"
    );
    // Once alpha connects, discovery shows what it declares and settles.
    let (settled, took) =
        discover_until(&mut gateway, |d| advertises_skills(d) && ttl(d) == 300_000);
    assert!(
        took < Duration::from_secs(8),
        "unconfirmed for {took:?}: {settled}"
    );
    let listed = gateway.modern("skills/list", json!({}));
    assert!(
        !listed["result"]["skills"].as_array().unwrap().is_empty(),
        "{listed}"
    );
    // The cache now holds the live declaration for the next process.
    let deadline = Instant::now() + Duration::from_secs(10);
    while cached_extensions(&dir, "alpha").get(SKILLS).is_none() {
        assert!(
            Instant::now() < deadline,
            "{}",
            cached_extensions(&dir, "alpha")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_restored_declaration_is_revalidated_when_the_server_lost_skills() {
    let dir = scratch_dir();
    let (mode, delay) = (dir.join("mode"), dir.join("delay"));
    std::fs::write(&mode, "1").unwrap();
    seed_extension_cache(
        &dir,
        vec![switchable_skills_server("alpha", &mode, &delay)],
        "alpha",
    );
    assert!(cached_extensions(&dir, "alpha").get(SKILLS).is_some());
    std::fs::write(&mode, "0").unwrap();
    std::fs::write(&delay, "1500").unwrap();
    let mut gateway = Gateway::start_in(
        dir.clone(),
        vec![switchable_skills_server("alpha", &mode, &delay)],
        |_| {},
        None,
    );
    // A handshake session is answered at once from the restored declaration
    // and keeps it: capabilities are fixed for a handshake session.
    let (extensions, took) = handshake_extensions(&mut gateway);
    assert!(took < Duration::from_millis(1_500), "{took:?}");
    assert_eq!(extensions[SKILLS], json!({}), "{extensions}");
    let first = gateway.modern("server/discover", json!({}));
    assert!(advertises_skills(&first), "{first}");
    assert!(
        ttl(&first) <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS,
        "{first}"
    );
    let (settled, took) =
        discover_until(&mut gateway, |d| !advertises_skills(d) && ttl(d) == 300_000);
    assert!(
        took < Duration::from_secs(8),
        "unconfirmed for {took:?}: {settled}"
    );
    // What the handshake session was promised now answers as an empty
    // catalog rather than an unknown method.
    let listed = gateway.request("skills/list", json!({}));
    assert_eq!(listed["result"]["skills"], json!([]), "{listed}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while cached_extensions(&dir, "alpha") != json!({}) {
        assert!(
            Instant::now() < deadline,
            "{}",
            cached_extensions(&dir, "alpha")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_restored_declaration_stays_while_the_server_cannot_connect() {
    let dir = scratch_dir();
    let (mode, delay) = (dir.join("mode"), dir.join("delay"));
    std::fs::write(&mode, "1").unwrap();
    seed_extension_cache(
        &dir,
        vec![switchable_skills_server("alpha", &mode, &delay)],
        "alpha",
    );
    std::fs::write(&delay, "60000").unwrap();
    let mut gateway = Gateway::start_in(
        dir.clone(),
        vec![switchable_skills_server("alpha", &mode, &delay)],
        |_| {},
        None,
    );
    for _ in 0..3 {
        let discovered = gateway.modern("server/discover", json!({}));
        assert!(advertises_skills(&discovered), "{discovered}");
        assert!(
            ttl(&discovered) <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS,
            "{discovered}"
        );
        std::thread::sleep(Duration::from_millis(1_000));
    }
    assert!(cached_extensions(&dir, "alpha").get(SKILLS).is_some());
}

#[test]
fn cancelling_a_skills_list_page_cancels_the_downstream_request() {
    let mut server = skills_server("alpha", "1");
    server.env.extend([
        ("MOCK_MCP_CONCURRENT", "1".to_string()),
        ("MOCK_MCP_SKILLS_LIST_DELAY_MS", "8000".to_string()),
    ]);
    let mut gateway = Gateway::start(vec![server], |_| {}, None);
    gateway.handshake();
    gateway
        .send(&json!({ "jsonrpc": "2.0", "id": "list-1", "method": "skills/list", "params": {} }));
    let downstream = |gateway: &Gateway, method: &str| {
        gateway
            .transcript("alpha")
            .into_iter()
            .filter(|message| message["method"] == method)
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let asked = loop {
        if let Some(asked) = downstream(&gateway, "skills/list").pop() {
            break asked;
        }
        assert!(Instant::now() < deadline, "skills/list never reached alpha");
        std::thread::sleep(Duration::from_millis(25));
    };
    let started = Instant::now();
    gateway.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": "list-1", "reason": "user cancelled" }
    }));
    // alpha is told to stop its request while it is still working on it.
    loop {
        let cancelled = downstream(&gateway, "notifications/cancelled");
        if cancelled
            .iter()
            .any(|note| note["params"]["requestId"] == asked["id"])
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "alpha was not told: {:?}",
            gateway.transcript_methods("alpha")
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn a_listing_cursor_from_before_a_restart_asks_to_restart_the_listing() {
    let dir = scratch_dir();
    let mut server = skills_server("alpha", "1");
    server.env.push(("MOCK_MCP_SKILLS_PAGED", "1".to_string()));
    let paged = |server: &Server| Server {
        id: server.id,
        env: server.env.clone(),
    };
    let cursor = {
        let mut first = Gateway::start_with_env(
            dir.clone(),
            vec![paged(&server)],
            |_| {},
            None,
            &[("TOOLPORT_DAEMON_IDLE_GRACE_MS", "300")],
        );
        first.keep_dir = true;
        first.handshake();
        let page = first.request("skills/list", json!({}));
        page["result"]["nextCursor"]
            .as_str()
            .unwrap_or_else(|| panic!("{page}"))
            .to_string()
    };
    wait_for_daemon_exit(&dir);
    let mut gateway = Gateway::start_in(dir, vec![paged(&server)], |_| {}, None);
    gateway.handshake();
    let page = gateway.request("skills/list", json!({ "cursor": cursor }));
    assert_eq!(page["error"]["code"], -32602, "{page}");
    let message = page["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("restarted") && message.contains("restart the listing"),
        "{message}"
    );
    // Starting over works.
    let fresh = gateway.request("skills/list", json!({}));
    assert!(
        fresh["result"]["skills"]
            .as_array()
            .is_some_and(|skills| !skills.is_empty()),
        "{fresh}"
    );
}
