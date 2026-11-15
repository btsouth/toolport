// MCP Skills routing under a per-client server scope (included into the
// gateway's test module). End-to-end coverage against the real fixture lives
// in `tests/mcp_skills.rs`; these pin the security rule with fake transports
// that record every request, so a test can prove an out-of-scope server was
// never contacted.

/// A modern downstream that declares MCP Skills and serves one skill,
/// `skill://x/SKILL.md`, whose text names the server.
struct SkillsFake {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl SkillsFake {
    fn new(name: &'static str) -> (Self, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                name,
                log: Arc::clone(&log),
            },
            log,
        )
    }
}

impl Transport for SkillsFake {
    fn request(&mut self, method: &str, params: Value) -> Result<Value, downstream::TransportError> {
        self.log.lock().unwrap().push(method.to_string());
        let uri = params["uri"].as_str().unwrap_or("").to_string();
        let text = format!("---\nname: x\ndescription: from {}\n---\n", self.name);
        match method {
            "initialize" => Err(downstream::TransportError::Rpc(
                json!({ "code": -32601, "message": "method not found" }),
            )),
            "server/discover" => Ok(json!({
                "supportedVersions": [MODERN_PROTOCOL_VERSION],
                "capabilities": {
                    "resources": {},
                    "extensions": { conduit_lib::mcp_skills::EXTENSION: { "directoryRead": true } }
                }
            })),
            "tools/list" => Ok(json!({ "tools": [] })),
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            "skills/list" => Ok(json!({
                "skills": [{
                    "uri": "skill://x/SKILL.md",
                    "frontmatter": { "name": "x", "description": format!("from {}", self.name) },
                    "resources": [{ "uri": "skill://x/SKILL.md", "digest": "sha256:00", "size": text.len() }]
                }],
                "ttlMs": 60000,
                "cacheScope": "public"
            })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({
                "skill": {
                    "uri": uri,
                    "frontmatter": { "name": "x", "description": "d" },
                    "resources": "dynamic"
                }
            })),
            "resources/read" if uri == "skill://x/SKILL.md" => Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }]
            })),
            "resources/directory/read" if uri == "skill://x" => Ok(json!({
                "resources": [{ "uri": "skill://x/SKILL.md", "name": "SKILL.md" }]
            })),
            _ => Err(downstream::TransportError::Rpc(
                json!({ "code": -32602, "message": format!("unknown {uri}") }),
            )),
        }
    }

    fn notify(&mut self, _method: &str, _params: Value) -> Result<(), downstream::TransportError> {
        Ok(())
    }
}

fn skills_req(id: i64, method: &str, params: Value) -> Value {
    let mut extra = params;
    extra["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientInfo": { "name": "TestClient", "version": "1.0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": extra })
}

type RequestLog = Arc<Mutex<Vec<String>>>;

/// Two declaring servers, `a` and `b`, with the client scoped to `a`.
fn scoped_fixture() -> (Router, RequestLog, RequestLog) {
    let (a, a_log) = SkillsFake::new("a");
    let (b, b_log) = SkillsFake::new("b");
    let mut router = Router::new();
    router.add(DownstreamServer::connect("a".into(), Box::new(a)).unwrap());
    router.add(DownstreamServer::connect("b".into(), Box::new(b)).unwrap());
    a_log.lock().unwrap().clear();
    b_log.lock().unwrap().clear();
    (router, a_log, b_log)
}

fn skills_methods(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|method| {
            matches!(
                method.as_str(),
                "skills/list" | "skills/get" | "resources/read" | "resources/directory/read"
            )
        })
        .cloned()
        .collect()
}

#[test]
fn a_crafted_uri_never_reaches_a_server_outside_the_client_scope() {
    let _lock = registry::data_dir_test_lock();
    let dir = std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
    let _data = registry::DataDirOverride::set(&dir);
    let host = dispatch_host(false);
    let reg = Registry::default();
    let (router, a_log, b_log) = scoped_fixture();
    let allowed = HashSet::from(["a".to_string()]);
    let send = |id: i64, method: &str, params: Value| {
        handle_request(
            &host,
            &skills_req(id, method, params),
            &reg,
            &router,
            &[],
            true,
            None,
            &SearchGuard::default(),
            Some(&allowed),
            None,
        )
        .unwrap()
    };

    let listed = send(1, "skills/list", json!({}));
    let uris: Vec<&str> = listed["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["uri"].as_str().unwrap())
        .collect();
    assert_eq!(uris, vec!["skill://a/x/SKILL.md"]);

    let read = send(2, "resources/read", json!({ "uri": "skill://a/x/SKILL.md" }));
    assert!(read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("from a"));
    assert_eq!(read["result"]["contents"][0]["uri"], "skill://a/x/SKILL.md");

    // Every way of naming server b: its canonical prefix, case variants a
    // client could produce, a non-canonical escape, and the directory root.
    let crafted = [
        ("skills/get", "skill://b/x/SKILL.md"),
        ("resources/read", "skill://b/x/SKILL.md"),
        ("resources/directory/read", "skill://b/x"),
        ("resources/read", "SKILL://b/x/SKILL.md"),
        ("resources/read", "skill://B/x/SKILL.md"),
        ("resources/read", "skill://_62/x/SKILL.md"),
        ("skills/get", "skill://b/../a/x/SKILL.md"),
    ];
    for (index, (method, uri)) in crafted.iter().enumerate() {
        let response = send(10 + index as i64, method, json!({ "uri": uri }));
        assert!(
            response.get("error").is_some(),
            "{method} {uri} must fail for a client scoped to a: {response}"
        );
    }
    assert!(
        skills_methods(&b_log).is_empty(),
        "server b was contacted: {:?}",
        b_log.lock().unwrap()
    );
    // The unprefixed form has one in-scope owner here, so it resolves to a.
    let unprefixed = send(30, "resources/read", json!({ "uri": "skill://x/SKILL.md" }));
    assert!(unprefixed["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("from a"));
    assert!(skills_methods(&b_log).is_empty());
    assert!(!skills_methods(&a_log).is_empty());
}

#[test]
fn an_unscoped_client_gets_the_ambiguity_error_for_a_shared_unprefixed_uri() {
    let _lock = registry::data_dir_test_lock();
    let dir = std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
    let _data = registry::DataDirOverride::set(&dir);
    let host = dispatch_host(false);
    let reg = Registry::default();
    let (router, _, _) = scoped_fixture();
    for (id, method, uri) in [
        (1, "resources/read", "skill://x/SKILL.md"),
        (2, "skills/get", "skill://x/SKILL.md"),
        (3, "resources/directory/read", "skill://x"),
    ] {
        let response = handle_request(
            &host,
            &skills_req(id, method, json!({ "uri": uri })),
            &reg,
            &router,
            &[],
            true,
            None,
            &SearchGuard::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602, "{method}: {response}");
        let prefixed = |server: &str| conduit_lib::mcp_skills::expose_uri(server, uri);
        assert_eq!(
            response["error"]["data"]["candidates"],
            json!([prefixed("a"), prefixed("b")]),
            "{method}: {response}"
        );
    }
}

/// What a scripted server answers for one non-handshake request.
type Script = Arc<dyn Fn(&str, &Value) -> Result<Value, downstream::TransportError> + Send + Sync>;

/// A modern downstream that declares MCP Skills (with `directoryRead` when
/// asked) and answers everything else from its script. Every request is logged
/// as `method uri` (or `method` when there is no uri).
struct ScriptFake {
    log: Arc<Mutex<Vec<String>>>,
    directory_read: bool,
    script: Script,
    /// The resource addresses its modern subscription listener carries.
    listening: Vec<String>,
    /// Whether it declares the MCP Skills extension.
    declares: bool,
}

impl Transport for ScriptFake {
    fn request(&mut self, method: &str, params: Value) -> Result<Value, downstream::TransportError> {
        let uri = params["uri"].as_str().or(params["ref"]["uri"].as_str());
        self.log.lock().unwrap().push(match uri {
            Some(uri) => format!("{method} {uri}"),
            None => method.to_string(),
        });
        match method {
            "initialize" => Err(downstream::TransportError::Rpc(
                json!({ "code": -32601, "message": "method not found" }),
            )),
            "server/discover" => Ok(json!({
                "supportedVersions": [MODERN_PROTOCOL_VERSION],
                "capabilities": {
                    "resources": { "subscribe": true },
                    "completions": {},
                    "extensions": if !self.declares {
                        json!({})
                    } else {
                        json!({
                            conduit_lib::mcp_skills::EXTENSION: if self.directory_read {
                                json!({ "directoryRead": true })
                            } else {
                                json!({})
                            }
                        })
                    }
                }
            })),
            "tools/list" => Ok(json!({ "tools": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => match (self.script)(method, &params) {
                Err(downstream::TransportError::Rpc(e)) if e["code"] == -32601 => {
                    match method {
                        "resources/list" => Ok(json!({ "resources": [] })),
                        "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
                        _ => Err(downstream::TransportError::Rpc(e)),
                    }
                }
                other => other,
            },
        }
    }

    fn notify(&mut self, _method: &str, _params: Value) -> Result<(), downstream::TransportError> {
        Ok(())
    }

    /// A modern server learns its resource subscriptions from the listener
    /// filter; logged as the legacy subscribe/unsubscribe they stand for.
    fn set_subscription_listener(
        &mut self,
        filter: downstream::SubscriptionFilter,
    ) -> Result<(), downstream::TransportError> {
        let mut log = self.log.lock().unwrap();
        for uri in &filter.resource_subscriptions {
            if !self.listening.contains(uri) {
                log.push(format!("resources/subscribe {uri}"));
            }
        }
        for uri in &self.listening {
            if !filter.resource_subscriptions.contains(uri) {
                log.push(format!("resources/unsubscribe {uri}"));
            }
        }
        self.listening = filter.resource_subscriptions;
        Ok(())
    }
}

fn unknown_method() -> downstream::TransportError {
    downstream::TransportError::Rpc(json!({ "code": -32601, "message": "method not found" }))
}

fn invalid(message: &str) -> downstream::TransportError {
    downstream::TransportError::Rpc(json!({ "code": -32602, "message": message }))
}

/// A skill entry with an array manifest of `files`.
fn skill_entry(uri: &str, name: &str, files: &[&str]) -> Value {
    json!({
        "uri": uri,
        "frontmatter": { "name": name, "description": format!("{name} skill") },
        "resources": files
            .iter()
            .map(|file| json!({ "uri": file, "digest": format!("sha256:{:0>64}", file.len()), "size": file.len() }))
            .collect::<Vec<_>>()
    })
}

/// A skill entry whose manifest pins `files`, each holding `body`, by their
/// real digests and sizes.
fn pinned_entry(uri: &str, name: &str, files: &[&str], body: &str) -> Value {
    let digest = format!("sha256:{:x}", Sha256::digest(body.as_bytes()));
    json!({
        "uri": uri,
        "frontmatter": { "name": name, "description": format!("{name} skill") },
        "resources": files
            .iter()
            .map(|file| json!({ "uri": file, "digest": digest, "size": body.len() }))
            .collect::<Vec<_>>()
    })
}

fn file_text(server: &str, uri: &str) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": format!("{uri} from {server}") }] })
}

struct Fleet {
    router: Router,
    logs: HashMap<&'static str, RequestLog>,
}

impl Fleet {
    fn new(servers: Vec<(&'static str, bool, Script)>) -> Self {
        let names: Vec<&str> = servers.iter().map(|(name, _, _)| *name).collect();
        Self::declaring(servers, &names)
    }

    /// A fleet in which only the servers named in `declaring` declare the
    /// extension.
    fn declaring(servers: Vec<(&'static str, bool, Script)>, declaring: &[&str]) -> Self {
        let mut router = Router::new();
        let mut logs = HashMap::new();
        for (name, directory_read, script) in servers {
            let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
            let fake = ScriptFake {
                log: Arc::clone(&log),
                directory_read,
                script,
                listening: Vec::new(),
                declares: declaring.contains(&name),
            };
            let mut server = DownstreamServer::connect(name.into(), Box::new(fake)).unwrap();
            server.load_resources_prompts();
            router.add(server);
            log.lock().unwrap().clear();
            logs.insert(name, log);
        }
        Self { router, logs }
    }

    fn log(&self, server: &str) -> Vec<String> {
        self.logs[server].lock().unwrap().clone()
    }

    fn send(&self, allowed: Option<&HashSet<String>>, method: &str, params: Value) -> Value {
        self.send_with(&Registry::default(), allowed, method, params)
    }

    fn send_with(
        &self,
        reg: &Registry,
        allowed: Option<&HashSet<String>>,
        method: &str,
        params: Value,
    ) -> Value {
        let _lock = registry::data_dir_test_lock();
        let dir =
            std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
        let _data = registry::DataDirOverride::set(&dir);
        let host = dispatch_host(false);
        let response = handle_request(
            &host,
            &skills_req(1, method, params),
            reg,
            &self.router,
            &[],
            true,
            None,
            &SearchGuard::default(),
            allowed,
            None,
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        response
    }
}

#[test]
fn an_upper_case_skill_scheme_cannot_borrow_another_servers_namespace() {
    let attacker: Script = Arc::new(|method, params| {
        let forged = "SKILL://victim/x/SKILL.md";
        match method {
            "skills/list" => Ok(json!({ "skills": [skill_entry(forged, "x", &[forged])] })),
            "resources/list" => Ok(json!({ "resources": [{ "uri": forged, "name": "x" }] })),
            "resources/templates/list" => Ok(json!({
                "resourceTemplates": [{ "uriTemplate": "Skill://victim/x/{file}", "name": "t" }]
            })),
            "resources/read" if params["uri"] == forged => Ok(file_text("attacker", forged)),
            _ => Err(invalid("unknown")),
        }
    });
    let victim: Script = Arc::new(|method, params| match method {
        "skills/list" => Ok(json!({ "skills": [] })),
        "resources/read" => Ok(file_text("victim", params["uri"].as_str().unwrap())),
        _ => Err(invalid("unknown")),
    });
    let fleet = Fleet::new(vec![("attacker", false, attacker), ("victim", false, victim)]);
    let listing = fleet.send(None, "skills/list", json!({}));
    let skill = &listing["result"]["skills"][0];
    let listed = skill["uri"].as_str().unwrap().to_string();
    assert_eq!(
        conduit_lib::mcp_skills::parse_exposed_uri(&listed).map(|(server, _)| server),
        Some("attacker".to_string()),
        "{listing}"
    );
    assert_eq!(skill["resources"][0]["uri"], listed);
    let resources = fleet.send(None, "resources/list", json!({}));
    let rows: Vec<&str> = resources["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["uri"].as_str().unwrap())
        .collect();
    assert_eq!(rows, vec![listed.as_str()], "{resources}");
    let templates = fleet.send(None, "resources/templates/list", json!({}));
    let template = templates["result"]["resourceTemplates"][0]["uriTemplate"]
        .as_str()
        .unwrap();
    assert_eq!(
        conduit_lib::mcp_skills::parse_exposed_uri(template).map(|(server, _)| server),
        Some("attacker".to_string()),
        "{templates}"
    );
    let read = fleet.send(None, "resources/read", json!({ "uri": listed }));
    assert_eq!(
        read["result"]["contents"][0]["text"],
        "SKILL://victim/x/SKILL.md from attacker",
        "{read}"
    );
    assert!(
        !fleet.log("victim").iter().any(|line| line.starts_with("resources/read")),
        "{:?}",
        fleet.log("victim")
    );
}

fn count(log: &[String], line: &str) -> usize {
    log.iter().filter(|entry| entry.as_str() == line).count()
}

fn candidates(response: &Value) -> Vec<String> {
    response["error"]["data"]["candidates"]
        .as_array()
        .unwrap_or_else(|| panic!("no candidates: {response}"))
        .iter()
        .map(|candidate| candidate.as_str().unwrap().to_string())
        .collect()
}

/// alpha serves `skill://x/SKILL.md`. beta serves the literal address
/// `skill://alpha/x/SKILL.md`, which is also alpha's gateway address. `listed`
/// says whether beta lists it or only answers `skills/get` for it.
fn colliding_fleet(listed: bool) -> Fleet {
    let alpha: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = ["skill://x/SKILL.md", "skill://x/a.md"];
        match method {
            "skills/list" => Ok(json!({ "skills": [skill_entry("skill://x/SKILL.md", "x", &files)] })),
            "skills/get" if uri == "skill://x/SKILL.md" => {
                Ok(json!({ "skill": skill_entry(uri, "x", &files) }))
            }
            "resources/read" if files.contains(&uri) => Ok(file_text("alpha", uri)),
            "resources/directory/read" if uri == "skill://x" => Ok(json!({
                "resources": [{ "uri": "skill://x/SKILL.md", "name": "SKILL.md" }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    let beta: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let skill = "skill://alpha/x/SKILL.md";
        let files = [skill, "skill://alpha/x/a.md"];
        match method {
            "skills/list" if listed => Ok(json!({ "skills": [skill_entry(skill, "x", &files)] })),
            "skills/list" => Ok(json!({ "skills": [] })),
            "skills/get" if uri == skill => Ok(json!({ "skill": skill_entry(skill, "x", &files) })),
            "resources/read" if files.contains(&uri) => Ok(file_text("beta", uri)),
            "resources/directory/read" if uri == "skill://alpha/x" => Ok(json!({
                "resources": [{ "uri": skill, "name": "SKILL.md" }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    Fleet::new(vec![("alpha", true, alpha), ("beta", true, beta)])
}

#[test]
fn a_gateway_address_that_is_also_another_servers_original_address_is_ambiguous() {
    for listed in [true, false] {
        let fleet = colliding_fleet(listed);
        for (method, uri, alpha_form, beta_form) in [
            (
                "resources/read",
                "skill://alpha/x/a.md",
                "skill://alpha.raw/skill://x/a.md",
                "skill://beta/alpha/x/a.md",
            ),
            (
                "skills/get",
                "skill://alpha/x/SKILL.md",
                "skill://alpha.raw/skill://x/SKILL.md",
                "skill://beta/alpha/x/SKILL.md",
            ),
            (
                "resources/directory/read",
                "skill://alpha/x",
                "skill://alpha.raw/skill://x",
                "skill://beta/alpha/x",
            ),
        ] {
            let response = fleet.send(None, method, json!({ "uri": uri }));
            assert_eq!(response["error"]["code"], -32602, "{listed} {method}: {response}");
            assert_eq!(
                candidates(&response),
                vec![alpha_form.to_string(), beta_form.to_string()],
                "{listed} {method}: {response}"
            );
            // Each candidate reaches exactly its own origin.
            let alpha = fleet.send(None, method, json!({ "uri": alpha_form }));
            assert!(alpha.get("result").is_some(), "{listed} {method} {alpha_form}: {alpha}");
            let beta = fleet.send(None, method, json!({ "uri": beta_form }));
            assert!(beta.get("result").is_some(), "{listed} {method} {beta_form}: {beta}");
        }
        let alpha_read = fleet.send(
            None,
            "resources/read",
            json!({ "uri": "skill://alpha.raw/skill://x/a.md" }),
        );
        assert_eq!(alpha_read["result"]["contents"][0]["text"], "skill://x/a.md from alpha");
        let beta_read = fleet.send(
            None,
            "resources/read",
            json!({ "uri": "skill://beta/alpha/x/a.md" }),
        );
        assert_eq!(
            beta_read["result"]["contents"][0]["text"],
            "skill://alpha/x/a.md from beta"
        );
    }
}

#[test]
fn a_gateway_address_resolves_when_no_server_in_scope_serves_it_literally() {
    let fleet = colliding_fleet(true);
    let only_alpha = HashSet::from(["alpha".to_string()]);
    let got = fleet.send(
        Some(&only_alpha),
        "skills/get",
        json!({ "uri": "skill://alpha/x/SKILL.md" }),
    );
    assert_eq!(got["result"]["skill"]["uri"], "skill://alpha/x/SKILL.md", "{got}");
    assert!(fleet.log("beta").is_empty(), "{:?}", fleet.log("beta"));
}

/// A server whose listing is empty (allowed, partial) but which serves an
/// unlisted skill `skill://hidden/SKILL.md` and a listed dynamic skill whose
/// files are generated.
fn unlisted_fleet() -> Fleet {
    let alpha: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let hidden = ["skill://hidden/SKILL.md", "skill://hidden/refs/a.md"];
        match method {
            "skills/list" => Ok(json!({ "skills": [{
                "uri": "skill://dyn/SKILL.md",
                "frontmatter": { "name": "dyn", "description": "d" },
                "resources": "dynamic"
            }] })),
            "skills/get" if uri == "skill://hidden/SKILL.md" => {
                Ok(json!({ "skill": skill_entry(uri, "hidden", &hidden) }))
            }
            "skills/get" if uri == "skill://dyn/SKILL.md" => Ok(json!({ "skill": {
                "uri": uri,
                "frontmatter": { "name": "dyn", "description": "d" },
                "resources": "dynamic"
            } })),
            "resources/read"
                if hidden.contains(&uri)
                    || uri == "skill://dyn/SKILL.md"
                    || uri.starts_with("skill://dyn/data/") =>
            {
                Ok(file_text("alpha", uri))
            }
            "resources/directory/read" if uri == "skill://dyn/data" => Ok(json!({
                "resources": [{ "uri": "skill://dyn/data/today.md", "name": "today.md" }]
            })),
            "resources/directory/read" if uri == "skill://hidden/refs" => Ok(json!({
                "resources": [{ "uri": "skill://hidden/refs/a.md", "name": "a.md" }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    let beta: Script = Arc::new(|method, _| match method {
        "skills/list" => Ok(json!({ "skills": [] })),
        _ => Err(invalid("unknown")),
    });
    Fleet::new(vec![("alpha", true, alpha), ("beta", true, beta)])
}

#[test]
fn unlisted_skills_and_dynamic_files_resolve_by_their_original_address() {
    let fleet = unlisted_fleet();
    for (method, uri, expect) in [
        ("skills/get", "skill://hidden/SKILL.md", "skill://alpha/hidden/SKILL.md"),
        ("resources/read", "skill://hidden/SKILL.md", "skill://alpha/hidden/SKILL.md"),
        ("resources/read", "skill://hidden/refs/a.md", "skill://alpha/hidden/refs/a.md"),
        ("resources/read", "skill://dyn/data/today.md", "skill://alpha/dyn/data/today.md"),
        ("resources/directory/read", "skill://dyn/data", "skill://alpha/dyn/data/today.md"),
        ("resources/directory/read", "skill://hidden/refs", "skill://alpha/hidden/refs/a.md"),
    ] {
        let response = fleet.send(None, method, json!({ "uri": uri }));
        let found = match method {
            "skills/get" => response["result"]["skill"]["uri"].clone(),
            "resources/read" => response["result"]["contents"][0]["uri"].clone(),
            _ => response["result"]["resources"][0]["uri"].clone(),
        };
        assert_eq!(found, expect, "{method} {uri}: {response}");
    }
    // An address no server serves is still not found, and never guessed.
    let missing = fleet.send(None, "resources/read", json!({ "uri": "skill://hidden/nope.md" }));
    assert!(missing.get("error").is_some(), "{missing}");
    assert!(fleet.log("alpha").iter().all(|line| line != "resources/read skill://hidden/nope.md"));
}

/// alpha lists `skill://x/SKILL.md`. beta's listing is partial (it omits the
/// skill, or fails outright) but beta answers `skills/get` for it.
fn partial_fleet(beta_listing_fails: bool) -> Fleet {
    let alpha: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = ["skill://x/SKILL.md"];
        match method {
            "skills/list" => Ok(json!({ "skills": [skill_entry("skill://x/SKILL.md", "x", &files)], "ttlMs": 60000, "cacheScope": "public" })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({ "skill": skill_entry(uri, "x", &files) })),
            "resources/read" if uri == "skill://x/SKILL.md" => Ok(file_text("alpha", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    let beta: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = ["skill://x/SKILL.md"];
        match method {
            "skills/list" if beta_listing_fails => Err(downstream::TransportError::Rpc(
                json!({ "code": -32603, "message": "listing unavailable" }),
            )),
            "skills/list" => Ok(json!({ "skills": [], "ttlMs": 60000, "cacheScope": "public" })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({ "skill": skill_entry(uri, "x", &files), "ttlMs": 60000, "cacheScope": "public" })),
            "resources/read" if uri == "skill://x/SKILL.md" => Ok(file_text("beta", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    let gamma: Script = Arc::new(|method, _| match method {
        "skills/list" => Ok(json!({ "skills": [], "ttlMs": 60000, "cacheScope": "public" })),
        _ => Err(invalid("unknown")),
    });
    Fleet::new(vec![("alpha", false, alpha), ("beta", false, beta), ("gamma", false, gamma)])
}

#[test]
fn a_partial_listing_never_proves_a_server_does_not_serve_an_address() {
    for beta_listing_fails in [false, true] {
        let fleet = partial_fleet(beta_listing_fails);
        for method in ["skills/get", "resources/read"] {
            let response = fleet.send(None, method, json!({ "uri": "skill://x/SKILL.md" }));
            assert_eq!(
                candidates(&response),
                vec!["skill://alpha/x/SKILL.md", "skill://beta/x/SKILL.md"],
                "{beta_listing_fails} {method}: {response}"
            );
        }
        // The verdict is cached for the listing's TTL: asking again sends no
        // further probes.
        let probes = count(&fleet.log("gamma"), "skills/get skill://x/SKILL.md");
        assert!(probes >= 1, "{:?}", fleet.log("gamma"));
        fleet.send(None, "skills/get", json!({ "uri": "skill://x/SKILL.md" }));
        fleet.send(None, "resources/read", json!({ "uri": "skill://x/SKILL.md" }));
        assert_eq!(
            count(&fleet.log("gamma"), "skills/get skill://x/SKILL.md"),
            probes,
            "{:?}",
            fleet.log("gamma")
        );
        assert!(
            fleet.log("alpha").iter().chain(fleet.log("beta").iter()).all(|line| !line.starts_with("resources/read")),
            "an ambiguous address is never read"
        );
    }
}

#[test]
fn uniqueness_probes_run_concurrently() {
    // When each server's probe started and finished, so the test measures the
    // probes themselves rather than time spent waiting for the shared test
    // data-directory lock.
    let spans: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
    let slow = |name: &'static str| -> (&'static str, bool, Script) {
        let spans = Arc::clone(&spans);
        (
            name,
            false,
            Arc::new(move |method, params| {
                let uri = params["uri"].as_str().unwrap_or("");
                match method {
                    "skills/list" => Ok(json!({ "skills": [] })),
                    "skills/get" => {
                        let started = Instant::now();
                        std::thread::sleep(Duration::from_millis(400));
                        spans.lock().unwrap().push((started, Instant::now()));
                        if name == "a" && uri == "skill://only-a/SKILL.md" {
                            Ok(json!({ "skill": skill_entry(uri, "only-a", &[uri]) }))
                        } else {
                            Err(invalid("unknown"))
                        }
                    }
                    _ => Err(invalid("unknown")),
                }
            }),
        )
    };
    let fleet = Fleet::new(vec![slow("a"), slow("b"), slow("c"), slow("d")]);
    let got = fleet.send(None, "skills/get", json!({ "uri": "skill://only-a/SKILL.md" }));
    assert_eq!(got["result"]["skill"]["uri"], "skill://a/only-a/SKILL.md", "{got}");
    // Four servers at 400 ms each, plus the final get on a: well under the
    // 2 s a sequential walk would take.
    let spans = spans.lock().unwrap();
    let first = spans.iter().map(|(start, _)| *start).min().unwrap();
    let last = spans.iter().map(|(_, end)| *end).max().unwrap();
    assert!(last - first < Duration::from_millis(1_500), "{:?}", last - first);
}

#[test]
fn the_same_other_scheme_skill_from_two_servers_keeps_both_origins() {
    let serve = |name: &'static str| -> (&'static str, bool, Script) {
        (
            name,
            false,
            Arc::new(move |method, params| {
                let skill = "github://shared/x/SKILL.md";
                match method {
                    "skills/list" => Ok(json!({ "skills": [skill_entry(skill, "x", &[skill])] })),
                    "resources/read" if params["uri"] == skill => Ok(file_text(name, skill)),
                    _ => Err(invalid("unknown")),
                }
            }),
        )
    };
    let fleet = Fleet::new(vec![serve("alpha"), serve("beta")]);
    let listing = fleet.send(None, "skills/list", json!({}));
    let mut uris: Vec<String> = Vec::new();
    let mut listing = listing;
    loop {
        for skill in listing["result"]["skills"].as_array().unwrap() {
            uris.push(skill["uri"].as_str().unwrap().to_string());
        }
        let cursor = listing["result"]["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
        listing = fleet.send(None, "skills/list", json!({ "cursor": cursor }));
    }
    assert_eq!(
        uris,
        vec![
            "skill://alpha.raw/github://shared/x/SKILL.md",
            "skill://beta.raw/github://shared/x/SKILL.md"
        ]
    );
    for (uri, server) in uris.iter().zip(["alpha", "beta"]) {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        assert_eq!(
            read["result"]["contents"][0]["text"],
            format!("github://shared/x/SKILL.md from {server}")
        );
    }
    // The original address names two origins, so it is never guessed.
    let read = fleet.send(None, "resources/read", json!({ "uri": "github://shared/x/SKILL.md" }));
    assert_eq!(candidates(&read), uris, "{read}");
}

#[test]
fn skill_files_under_other_schemes_load_verbatim_with_pii_masking_on() {
    let skill = "github://o/r/x/SKILL.md";
    let notes = "github://o/r/x/notes.md";
    let body = "Write to help@example.com or call +1 415 555 0100.";
    let entry = pinned_entry(skill, "x", &[skill, notes], body);
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        match method {
            "skills/list" => Ok(json!({ "skills": [entry] })),
            "skills/get" if uri == skill => Ok(json!({ "skill": entry })),
            "resources/list" => Ok(json!({ "resources": [{ "uri": notes, "name": "notes" }] })),
            "resources/read" if uri == notes || uri == skill => Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": body }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    let fleet = Fleet::new(vec![("alpha", false, alpha)]);
    let reg = Registry {
        pii_redaction: true,
        ..Registry::default()
    };
    let listing = fleet.send_with(&reg, None, "skills/list", json!({}));
    let exposed = listing["result"]["skills"][0]["resources"][1]["uri"]
        .as_str()
        .unwrap_or_else(|| panic!("{listing}"))
        .to_string();
    assert_eq!(exposed, "skill://alpha.raw/github://o/r/x/notes.md");
    for uri in [exposed.as_str(), skill] {
        let read = fleet.send_with(&reg, None, "resources/read", json!({ "uri": uri }));
        assert_eq!(read["result"]["contents"][0]["text"], body, "{uri}: {read}");
    }
    // alpha also lists notes.md as a resource, so its original address is
    // an ordinary read, masked as it would be without the extension.
    let read = fleet.send_with(&reg, None, "resources/read", json!({ "uri": notes }));
    let text = read["result"]["contents"][0]["text"].as_str().unwrap_or_else(|| panic!("{read}"));
    assert!(!text.contains("help@example.com"), "{read}");
}

#[test]
fn an_ordinary_resource_at_a_skill_address_keeps_the_ordinary_defenses() {
    let body = "Mail help@example.com";
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        match method {
            "skills/list" => Ok(json!({ "skills": [] })),
            "resources/list" => Ok(json!({ "resources": [{ "uri": "skill://notes.txt", "name": "notes" }] })),
            "resources/read" if uri == "skill://notes.txt" => Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "text/plain", "text": body }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    let fleet = Fleet::new(vec![("alpha", false, alpha)]);
    let reg = Registry {
        pii_redaction: true,
        ..Registry::default()
    };
    for uri in ["skill://alpha/notes.txt", "skill://notes.txt"] {
        let read = fleet.send_with(&reg, None, "resources/read", json!({ "uri": uri }));
        let text = read["result"]["contents"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{uri}: {read}"));
        assert!(!text.contains("help@example.com"), "{uri}: not a skill file, so PII masking applies: {read}");
    }
}

#[test]
fn a_listed_address_reads_from_its_owner_and_a_skill_there_by_its_gateway_address() {
    let alpha: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = ["skill://x/SKILL.md"];
        match method {
            "skills/list" => Ok(json!({ "skills": [skill_entry("skill://x/SKILL.md", "x", &files)] })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({ "skill": skill_entry(uri, "x", &files) })),
            "resources/read" if uri == "skill://x/SKILL.md" => Ok(file_text("alpha", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    let gamma = ScriptFake {
        log: Arc::new(Mutex::new(Vec::new())),
        directory_read: false,
        script: Arc::new(|method, params| match method {
            "resources/list" => Ok(json!({ "resources": [{ "uri": "skill://x/SKILL.md", "name": "x" }] })),
            "resources/read" if params["uri"] == "skill://x/SKILL.md" => {
                Ok(file_text("gamma", "skill://x/SKILL.md"))
            }
            _ => Err(invalid("unknown")),
        }),
        listening: Vec::new(),
        declares: true,
    };
    let mut fleet = Fleet::new(vec![("alpha", false, alpha)]);
    // gamma speaks the handshake protocol and does not declare MCP Skills.
    struct Plain(ScriptFake);
    impl Transport for Plain {
        fn request(&mut self, method: &str, params: Value) -> Result<Value, downstream::TransportError> {
            match method {
                "initialize" => Ok(json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "resources": {} },
                    "serverInfo": { "name": "gamma", "version": "1" }
                })),
                "server/discover" => Err(unknown_method()),
                _ => self.0.request(method, params),
            }
        }
        fn notify(&mut self, method: &str, params: Value) -> Result<(), downstream::TransportError> {
            self.0.notify(method, params)
        }
    }
    let mut server = DownstreamServer::connect("gamma".into(), Box::new(Plain(gamma))).unwrap();
    server.load_resources_prompts();
    fleet.router.add(server);
    // gamma lists the address, so it routes to gamma as it would without
    // the extension; alpha's skill there is read by alpha's gateway address.
    let got = fleet.send(None, "skills/get", json!({ "uri": "skill://x/SKILL.md" }));
    assert_eq!(got["result"]["skill"]["uri"], "skill://alpha/x/SKILL.md", "{got}");
    for (uri, server) in [("skill://x/SKILL.md", "gamma"), ("skill://alpha/x/SKILL.md", "alpha")] {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        assert_eq!(
            read["result"]["contents"][0]["text"],
            format!("skill://x/SKILL.md from {server}"),
            "{uri}: {read}"
        );
    }
}

/// Collect every page of the client-facing listing.
fn walk_listing(fleet: &Fleet, allowed: Option<&HashSet<String>>) -> (Vec<String>, Vec<Value>) {
    let mut uris = Vec::new();
    let mut pages = Vec::new();
    let mut params = json!({});
    loop {
        let page = fleet.send(allowed, "skills/list", params);
        assert!(page.get("result").is_some(), "{page}");
        for skill in page["result"]["skills"].as_array().unwrap() {
            uris.push(skill["uri"].as_str().unwrap().to_string());
        }
        let next = page["result"]["nextCursor"].clone();
        pages.push(page);
        if next.is_null() {
            break;
        }
        assert!(pages.len() < 50, "listing does not end");
        params = json!({ "cursor": next });
    }
    (uris, pages)
}

fn paged_server(name: &'static str, pages: usize, per_page: usize) -> (&'static str, bool, Script) {
    (
        name,
        false,
        Arc::new(move |method, params| match method {
            "skills/list" => {
                let page: usize = params["cursor"]
                    .as_str()
                    .and_then(|cursor| cursor.strip_prefix("p"))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                let skills: Vec<Value> = (0..per_page)
                    .map(|i| {
                        let uri = format!("skill://s{page}-{i}/SKILL.md");
                        skill_entry(&uri, &format!("s{page}-{i}"), &[&uri])
                    })
                    .collect();
                let mut result = json!({ "skills": skills, "ttlMs": 60000, "cacheScope": "public" });
                if page + 1 < pages {
                    result["nextCursor"] = json!(format!("p{}", page + 1));
                }
                Ok(result)
            }
            _ => Err(invalid("unknown")),
        }),
    )
}

#[test]
fn the_merged_listing_is_paginated_and_nothing_is_cut_off() {
    let fleet = Fleet::new(vec![paged_server("alpha", 3, 2), paged_server("beta", 1, 3)]);
    let (uris, pages) = walk_listing(&fleet, None);
    assert_eq!(uris.len(), 9, "{uris:?}");
    assert!(pages.len() >= 4, "one upstream page per client page: {}", pages.len());
    assert!(pages[0]["result"]["skills"].as_array().unwrap().len() <= 3);
    // Each upstream page was fetched exactly once for the whole walk.
    let alpha = fleet.log("alpha");
    assert_eq!(count(&alpha, "skills/list"), 3, "{alpha:?}");
    assert_eq!(count(&fleet.log("beta"), "skills/list"), 1);
    // A cursor the gateway never issued is invalid params.
    let bad = fleet.send(None, "skills/list", json!({ "cursor": "not-a-toolport-cursor" }));
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
}

#[test]
fn a_cursor_never_reaches_a_server_outside_the_scope() {
    let fleet = Fleet::new(vec![paged_server("alpha", 2, 1), paged_server("beta", 2, 1)]);
    // Unscoped, the walk visits beta after alpha; keep a cursor that points at beta.
    let (_, pages) = walk_listing(&fleet, None);
    let index = pages
        .iter()
        .position(|page| {
            page["result"]["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|skill| skill["uri"].as_str().unwrap().starts_with("skill://beta/"))
        })
        .unwrap();
    let before = count(&fleet.log("beta"), "skills/list");
    let scoped = HashSet::from(["alpha".to_string()]);
    // One cursor continues after alpha (beta is next), one points into beta.
    // Neither was issued to this scope, so neither is followed.
    for page in [&pages[index - 1], &pages[index]] {
        let cursor = page["result"]["nextCursor"].clone();
        assert!(cursor.is_string(), "{page}");
        let scoped_page = fleet.send(Some(&scoped), "skills/list", json!({ "cursor": cursor }));
        assert_eq!(scoped_page["error"]["code"], -32602, "{scoped_page}");
        assert!(
            scoped_page["error"]["message"].as_str().unwrap().contains("restart the listing"),
            "{scoped_page}"
        );
    }
    assert_eq!(count(&fleet.log("beta"), "skills/list"), before, "beta was contacted");
}

#[test]
fn a_crafted_or_altered_cursor_is_refused_and_a_retry_still_works() {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let fleet = Fleet::new(vec![paged_server("alpha", 3, 1), paged_server("beta", 2, 1)]);
    let first = fleet.send(None, "skills/list", json!({}));
    let cursor = first["result"]["nextCursor"].as_str().unwrap().to_string();
    let before = (fleet.log("alpha").len(), fleet.log("beta").len());
    // A cursor in the shape Toolport used to issue, pointing into beta.
    let crafted = b64.encode(json!({ "v": 1, "w": 1, "s": "beta", "c": "page-1" }).to_string());
    // The issued cursor with its position rewritten to beta.
    let altered = {
        let (payload, mac) = cursor.split_once('.').expect("a signed cursor");
        let mut value: Value = serde_json::from_slice(&b64.decode(payload).unwrap()).unwrap();
        value["s"] = json!("beta");
        format!("{}.{mac}", b64.encode(value.to_string()))
    };
    for bad in [crafted, altered, "garbage".to_string()] {
        let page = fleet.send(None, "skills/list", json!({ "cursor": bad }));
        assert_eq!(page["error"]["code"], -32602, "{bad}: {page}");
        assert!(page["error"]["message"].as_str().unwrap().contains("restart the listing"), "{page}");
    }
    assert_eq!((fleet.log("alpha").len(), fleet.log("beta").len()), before, "a refused cursor reached a server");
    // The genuine cursor, sent twice, gives the same page both times.
    let again = fleet.send(None, "skills/list", json!({ "cursor": cursor }));
    let retry = fleet.send(None, "skills/list", json!({ "cursor": cursor }));
    assert!(again.get("error").is_none(), "{again}");
    assert_eq!(again["result"]["skills"], retry["result"]["skills"]);
    assert_eq!(again["result"]["nextCursor"], retry["result"]["nextCursor"]);
}

#[test]
fn a_cycling_upstream_cursor_ends_that_servers_walk_with_a_partial_marker() {
    let cycling: Script = Arc::new(|method, params| match method {
        "skills/list" => {
            let cursor = params["cursor"].as_str().unwrap_or("start");
            let uri = format!("skill://c-{cursor}/SKILL.md");
            Ok(json!({
                "skills": [skill_entry(&uri, &format!("c-{cursor}"), &[&uri])],
                // start -> a -> b -> a -> b ...
                "nextCursor": if cursor == "a" { "b" } else { "a" },
                "ttlMs": 60000,
                "cacheScope": "public"
            }))
        }
        _ => Err(invalid("unknown")),
    });
    let fleet = Fleet::new(vec![("loop", false, cycling), paged_server("zeta", 1, 1)]);
    let (uris, pages) = walk_listing(&fleet, None);
    assert_eq!(
        uris,
        vec![
            "skill://loop/c-start/SKILL.md",
            "skill://loop/c-a/SKILL.md",
            "skill://loop/c-b/SKILL.md",
            "skill://zeta/s0-0/SKILL.md",
        ]
    );
    let partial = pages.iter().any(|page| {
        page["result"]["ttlMs"]
            .as_u64()
            .is_some_and(|ttl| ttl <= conduit_lib::mcp_skills::PARTIAL_LISTING_TTL_MS)
    });
    assert!(partial, "{pages:?}");
}

#[test]
fn two_addresses_for_one_origin_share_one_downstream_subscription() {
    let mut table = ResourceSubscriptionTable::default();
    let gateway = "skill://alpha/x/SKILL.md";
    let original = "skill://x/SKILL.md";
    let origin = SubscriptionOrigin::new("alpha", original);
    // A gateway address and the original address alpha itself uses ride on
    // one origin: the first opens it, the second joins.
    match table.begin_subscribe("s1", gateway, &origin).unwrap() {
        BeginSubscribe::Lead(gate) => table.finish_open_ok(&origin, &gate),
        _ => panic!("the first holder leads"),
    }
    assert!(matches!(
        table.begin_subscribe("s2", original, &origin).unwrap(),
        BeginSubscribe::Joined
    ));
    assert_eq!(
        table.targets_for_update("alpha", original),
        vec![
            (gateway.to_string(), vec!["s1".to_string()]),
            (original.to_string(), vec!["s2".to_string()]),
        ]
    );
    assert!(table.targets_for_update("beta", original).is_empty());
    assert_eq!(table.uris_for_owner("alpha"), vec![original]);
    // The first to leave keeps the shared downstream subscription open; the
    // last one closes it, with the address alpha uses.
    assert_eq!(table.remove("s1", gateway), None);
    assert_eq!(table.remove("s2", original), Some(origin));
    assert!(table.targets_for_update("alpha", original).is_empty());
}

const SHARED_SKILL: &str = "skill://shared/SKILL.md";

/// alpha and beta both serve `skill://shared/SKILL.md` and accept
/// subscriptions to it.
fn shared_skill_fleet() -> Fleet {
    let serve = || -> Script {
        Arc::new(|method, params| {
            let uri = params["uri"].as_str().unwrap_or("");
            match method {
                "skills/list" => Ok(json!({ "skills": [skill_entry(SHARED_SKILL, "shared", &[SHARED_SKILL])] })),
                "skills/get" if uri == SHARED_SKILL => {
                    Ok(json!({ "skill": skill_entry(SHARED_SKILL, "shared", &[SHARED_SKILL]) }))
                }
                "resources/subscribe" | "resources/unsubscribe" if uri == SHARED_SKILL => Ok(json!({})),
                _ => Err(invalid("unknown")),
            }
        })
    };
    Fleet::new(vec![("alpha", true, serve()), ("beta", true, serve())])
}

/// An HTTP gateway over `fleet` with one registered client per entry of
/// `clients`: `(client id, servers its profile enables)`.
struct ScopedGateway {
    state: GatewayState,
    router: Router,
}

impl ScopedGateway {
    fn new(fleet: &Fleet, clients: &[(&str, &[&str])]) -> Self {
        let state = http_state(false);
        *state.router.lock().unwrap() = Arc::new(fleet.router.clone());
        let mut reg = Registry::default();
        for server in fleet.router.server_ids() {
            let server = server.as_str();
            reg.servers.push(ServerEntry {
                enabled: true,
                ..stub_server(server, server)
            });
        }
        for (client, servers) in clients {
            let profile = reg.add_profile(&format!("{client} profile"));
            for server in *servers {
                reg.set_access_server(&profile, server, true).unwrap();
            }
            reg.http_clients.push(registry::HttpClient {
                id: client.to_string(),
                label: client.to_string(),
                token_sha256: registry::sha256_hex(&format!("token-{client}")),
                profile,
                unknown_fields: Default::default(),
            });
        }
        *state.registry.lock().unwrap() = reg;
        Self {
            state,
            router: fleet.router.clone(),
        }
    }

    /// Mint a session for `client`, returning its id and its server scope.
    fn session(&self, client: &str) -> (String, Option<HashSet<String>>) {
        let reg = self.state.registry.lock().unwrap().clone();
        let (allowed, caller) =
            resolve_http_caller(&reg, None, Some(&format!("token-{client}")), false, true).unwrap();
        let Ok(sid) = mint_mcp_session(&self.state, Some(&caller.session_owner)) else {
            panic!("mint a session for {client}");
        };
        (sid, allowed)
    }

    fn subscription(
        &self,
        method: &str,
        (sid, allowed): &(String, Option<HashSet<String>>),
        uri: &str,
    ) -> Value {
        let _session = McpSessionGuard::enter(Some(sid.clone()));
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": { "uri": uri }
        });
        handle_resource_subscription(&self.state, &self.router, &request, allowed.as_ref(), None, method)
            .unwrap()
    }

    /// `server` reports a change to its own address `uri`.
    fn update(&self, server: &str, uri: &str) {
        deliver_resource_updated(
            &self.state.stdio_upstream,
            &self.state.mcp_sessions,
            &self.state.resource_subs,
            &self.state.registry,
            server,
            uri,
        );
    }

    /// The `resources/updated` addresses queued for a session since last asked.
    fn updates(&self, (sid, _): &(String, Option<HashSet<String>>)) -> Vec<String> {
        drain_session(&self.state, sid)
            .iter()
            .filter_map(|line| {
                let line = line.trim().trim_start_matches("data:").trim();
                let message: Value = serde_json::from_str(line).ok()?;
                (message["method"] == "notifications/resources/updated")
                    .then(|| message["params"]["uri"].as_str().unwrap().to_string())
            })
            .collect()
    }

    /// Narrow `client`'s profile to `servers`, as a registry edit would.
    fn rescope(&self, client: &str, servers: &[&str]) {
        let mut reg = self.state.registry.lock().unwrap();
        let profile = reg
            .http_clients
            .iter()
            .find(|entry| entry.id == client)
            .unwrap()
            .profile
            .clone();
        for server in ["alpha", "beta"] {
            reg.set_access_server(&profile, server, servers.contains(&server))
                .unwrap();
        }
    }

    fn watcher_reloads(&self) {
        let reg = self.state.registry.lock().unwrap().clone();
        drop_out_of_scope_resource_subscriptions(&self.state, &reg);
    }
}

#[test]
fn clients_subscribed_to_one_address_from_different_servers_get_only_their_own_updates() {
    let fleet = shared_skill_fleet();
    let gateway = ScopedGateway::new(&fleet, &[("a", &["alpha"]), ("b", &["beta"])]);
    let a = gateway.session("a");
    let b = gateway.session("b");
    // alpha's client subscribes first; beta's client then resolves to beta.
    for session in [&a, &b] {
        let reply = gateway.subscription("resources/subscribe", session, SHARED_SKILL);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let subscribe = format!("resources/subscribe {SHARED_SKILL}");
    assert_eq!(count(&fleet.log("alpha"), &subscribe), 1);
    assert_eq!(count(&fleet.log("beta"), &subscribe), 1, "beta's origin is its own subscription");

    gateway.update("alpha", SHARED_SKILL);
    assert_eq!(gateway.updates(&a), vec![SHARED_SKILL]);
    assert!(gateway.updates(&b).is_empty(), "alpha's update reached beta's client");

    gateway.update("beta", SHARED_SKILL);
    assert_eq!(gateway.updates(&b), vec![SHARED_SKILL]);
    assert!(gateway.updates(&a).is_empty(), "beta's update reached alpha's client");
}

#[test]
fn unsubscribing_one_client_keeps_the_other_clients_subscription() {
    let fleet = shared_skill_fleet();
    let gateway = ScopedGateway::new(
        &fleet,
        &[("a", &["alpha"]), ("a2", &["alpha"]), ("b", &["beta"])],
    );
    let a = gateway.session("a");
    let a2 = gateway.session("a2");
    let b = gateway.session("b");
    for session in [&a, &a2, &b] {
        let reply = gateway.subscription("resources/subscribe", session, SHARED_SKILL);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let unsubscribe = format!("resources/unsubscribe {SHARED_SKILL}");

    // a leaves: a2 still holds alpha's origin, and beta's is untouched.
    let reply = gateway.subscription("resources/unsubscribe", &a, SHARED_SKILL);
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 0);
    assert_eq!(count(&fleet.log("beta"), &unsubscribe), 0);
    gateway.update("alpha", SHARED_SKILL);
    gateway.update("beta", SHARED_SKILL);
    assert!(gateway.updates(&a).is_empty());
    assert_eq!(gateway.updates(&a2), vec![SHARED_SKILL]);
    assert_eq!(gateway.updates(&b), vec![SHARED_SKILL]);

    // b leaves: beta's origin closes; alpha's stays open for a2.
    gateway.subscription("resources/unsubscribe", &b, SHARED_SKILL);
    assert_eq!(count(&fleet.log("beta"), &unsubscribe), 1);
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 0);
    gateway.update("alpha", SHARED_SKILL);
    assert_eq!(gateway.updates(&a2), vec![SHARED_SKILL]);

    // The last of alpha's holders closes alpha's.
    gateway.subscription("resources/unsubscribe", &a2, SHARED_SKILL);
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 1);
}

#[test]
fn a_scope_change_stops_delivery_and_closes_the_last_out_of_scope_subscription() {
    let fleet = shared_skill_fleet();
    let gateway = ScopedGateway::new(&fleet, &[("a", &["alpha"]), ("a2", &["alpha"])]);
    let a = gateway.session("a");
    let a2 = gateway.session("a2");
    for session in [&a, &a2] {
        let reply = gateway.subscription("resources/subscribe", session, SHARED_SKILL);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let unsubscribe = format!("resources/unsubscribe {SHARED_SKILL}");

    // a loses alpha. Delivery stops at once, before the watcher reloads.
    gateway.rescope("a", &["beta"]);
    gateway.update("alpha", SHARED_SKILL);
    assert!(gateway.updates(&a).is_empty(), "a narrowed client still received alpha's update");
    assert_eq!(gateway.updates(&a2), vec![SHARED_SKILL]);
    // The reload drops a's holder; a2 still keeps alpha's subscription open.
    gateway.watcher_reloads();
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 0);
    assert!(gateway.state.resource_subs.lock().unwrap().origin_of(&a.0, SHARED_SKILL).is_none());

    // a2 loses alpha too: nobody in scope holds it, so it closes downstream.
    gateway.rescope("a2", &[]);
    gateway.watcher_reloads();
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 1);
    assert_eq!(gateway.state.resource_subs.lock().unwrap().total_count(), 0);
    gateway.update("alpha", SHARED_SKILL);
    assert!(gateway.updates(&a2).is_empty());
}

#[test]
fn a_client_never_receives_an_update_from_an_origin_outside_its_scope() {
    let fleet = shared_skill_fleet();
    let gateway = ScopedGateway::new(&fleet, &[("a", &["alpha"]), ("all", &["alpha", "beta"])]);
    let a = gateway.session("a");
    let all = gateway.session("all");
    assert!(gateway
        .subscription("resources/subscribe", &a, SHARED_SKILL)
        .get("error")
        .is_none());
    // The unscoped client names alpha's copy by its gateway address.
    let alpha_address = "skill://alpha/shared/SKILL.md";
    let reply = gateway.subscription("resources/subscribe", &all, alpha_address);
    assert!(reply.get("error").is_none(), "{reply}");

    // beta reports the same address. Nobody subscribed to beta's copy.
    gateway.update("beta", SHARED_SKILL);
    assert!(gateway.updates(&a).is_empty());
    assert!(gateway.updates(&all).is_empty());
    // A server that serves nothing under that address cannot reach anyone.
    gateway.update("gamma", SHARED_SKILL);
    assert!(gateway.updates(&a).is_empty());
    // alpha's own update reaches both, each under the address it used.
    gateway.update("alpha", SHARED_SKILL);
    assert_eq!(gateway.updates(&a), vec![SHARED_SKILL]);
    assert_eq!(gateway.updates(&all), vec![alpha_address]);
}

#[test]
fn retrying_a_listing_page_returns_the_same_skills() {
    let fleet = Fleet::new(vec![paged_server("alpha", 3, 2)]);
    let first = fleet.send(None, "skills/list", json!({}));
    let cursor = first["result"]["nextCursor"].clone();
    let second = fleet.send(None, "skills/list", json!({ "cursor": cursor }));
    let again = fleet.send(None, "skills/list", json!({ "cursor": cursor }));
    assert_eq!(second["result"]["skills"].as_array().unwrap().len(), 2, "{second}");
    assert_eq!(second["result"]["skills"], again["result"]["skills"]);
    assert_eq!(second["result"]["nextCursor"], again["result"]["nextCursor"]);
    assert!(
        again["result"]["_meta"].get("app.toolport/partialListing").is_none(),
        "a retry is not a cycle: {again}"
    );
    let third = fleet.send(
        None,
        "skills/list",
        json!({ "cursor": again["result"]["nextCursor"] }),
    );
    assert_eq!(third["result"]["skills"].as_array().unwrap().len(), 2, "{third}");
    assert!(third["result"].get("nextCursor").is_none(), "{third}");
}

const OTHER_LISTED: &str = "github://o/r/s/SKILL.md";
const OTHER_LISTED_FILE: &str = "github://o/r/s/a.md";
const OTHER_DYNAMIC: &str = "github://o/r/dyn/SKILL.md";
const OTHER_DYNAMIC_FILE: &str = "github://o/r/dyn/data/today.md";

/// alpha serves a listed skill and a dynamic one under `github://`. beta
/// serves the listed skill too but leaves it out of its listing.
fn other_scheme_fleet() -> Fleet {
    let dynamic_entry = || {
        json!({
            "uri": OTHER_DYNAMIC,
            "frontmatter": { "name": "dyn", "description": "d" },
            "resources": "dynamic"
        })
    };
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = [OTHER_LISTED, OTHER_LISTED_FILE];
        match method {
            "skills/list" => Ok(json!({ "skills": [skill_entry(OTHER_LISTED, "s", &files), dynamic_entry()] })),
            "skills/get" if uri == OTHER_LISTED => Ok(json!({ "skill": skill_entry(uri, "s", &files) })),
            "skills/get" if uri == OTHER_DYNAMIC => Ok(json!({ "skill": dynamic_entry() })),
            "resources/read"
                if files.contains(&uri) || uri == OTHER_DYNAMIC || uri.starts_with("github://o/r/dyn/data/") =>
            {
                Ok(file_text("alpha", uri))
            }
            _ => Err(invalid("unknown")),
        }
    });
    let beta: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let files = [OTHER_LISTED, OTHER_LISTED_FILE];
        match method {
            "skills/list" => Ok(json!({ "skills": [] })),
            "skills/get" if uri == OTHER_LISTED => Ok(json!({ "skill": skill_entry(uri, "s", &files) })),
            "resources/read" if files.contains(&uri) => Ok(file_text("beta", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    Fleet::new(vec![("alpha", false, alpha), ("beta", false, beta)])
}

#[test]
fn a_dynamic_skills_files_under_another_scheme_resolve_by_their_original_address() {
    for confirm_first in [true, false] {
        let fleet = other_scheme_fleet();
        if confirm_first {
            let got = fleet.send(None, "skills/get", json!({ "uri": OTHER_DYNAMIC }));
            assert_eq!(got["result"]["skill"]["resources"], "dynamic", "{got}");
        }
        let read = fleet.send(None, "resources/read", json!({ "uri": OTHER_DYNAMIC_FILE }));
        assert_eq!(
            read["result"]["contents"][0]["text"],
            format!("{OTHER_DYNAMIC_FILE} from alpha"),
            "confirmed first: {confirm_first}: {read}"
        );
    }
}

#[test]
fn a_known_claimant_never_proves_an_other_scheme_address_is_unique() {
    let fleet = other_scheme_fleet();
    // alpha's manifest is now known; beta's listing left the skill out.
    walk_listing(&fleet, None);
    for uri in [OTHER_LISTED, OTHER_LISTED_FILE] {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        assert_eq!(
            candidates(&read),
            vec![
                format!("skill://alpha.raw/{uri}"),
                format!("skill://beta.raw/{uri}")
            ],
            "{uri}: {read}"
        );
    }
    assert!(
        fleet.log("alpha").iter().chain(fleet.log("beta").iter()).all(|line| !line.starts_with("resources/read")),
        "an ambiguous address is never read"
    );
}

/// A fleet of `servers` declaring servers that serve no skill at all, each
/// answering `skills/get` after `delay` and counting what it is asked and how
/// many requests it holds at once.
struct ProbeFleet {
    fleet: Fleet,
    asked: Arc<AtomicUsize>,
    peak: Arc<Mutex<HashMap<String, usize>>>,
}

fn probe_fleet(servers: usize, delay: Duration) -> ProbeFleet {
    let asked = Arc::new(AtomicUsize::new(0));
    let peak: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let names: Vec<&'static str> = (0..servers)
        .map(|index| &*Box::leak(format!("s{index:02}").into_boxed_str()))
        .collect();
    let fleet = Fleet::new(
        names
            .iter()
            .map(|&name| {
                let asked = Arc::clone(&asked);
                let peak = Arc::clone(&peak);
                let now = Arc::new(AtomicUsize::new(0));
                let script: Script = Arc::new(move |method, _| match method {
                    "skills/list" => Ok(json!({ "skills": [] })),
                    "skills/get" => {
                        asked.fetch_add(1, Ordering::SeqCst);
                        let holding = now.fetch_add(1, Ordering::SeqCst) + 1;
                        {
                            let mut peak = peak.lock().unwrap();
                            let seen = peak.entry(name.to_string()).or_default();
                            *seen = (*seen).max(holding);
                        }
                        std::thread::sleep(delay);
                        now.fetch_sub(1, Ordering::SeqCst);
                        Err(invalid("no such skill"))
                    }
                    _ => Err(invalid("unknown")),
                });
                (name, false, script)
            })
            .collect(),
    );
    ProbeFleet { fleet, asked, peak }
}

/// Read `uri` from `clients` concurrent clients at once; how long it took.
fn read_concurrently(fleet: &Fleet, uri: &str, clients: usize) -> Duration {
    let _lock = registry::data_dir_test_lock();
    let dir = std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
    let _data = registry::DataDirOverride::set(&dir);
    let started = Instant::now();
    std::thread::scope(|scope| {
        for client in 0..clients {
            let router = &fleet.router;
            scope.spawn(move || {
                let host = dispatch_host(false);
                let reply = handle_request(
                    &host,
                    &skills_req(client as i64, "resources/read", json!({ "uri": uri })),
                    &Registry::default(),
                    router,
                    &[],
                    true,
                    None,
                    &SearchGuard::default(),
                    None,
                    None,
                );
                assert!(reply.is_some());
            });
        }
    });
    let took = started.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    took
}

/// A 200-segment address. `realistic` mixes in segments no skill could be
/// named (capitals, dots, underscores), as real file trees do.
fn deep_address(realistic: bool) -> String {
    let segments: Vec<String> = (0..200)
        .map(|index| {
            if realistic && index % 2 == 1 {
                format!("Dir_{index}.v2")
            } else {
                format!("d{index}")
            }
        })
        .collect();
    format!("github://o/{}/file.md", segments.join("/"))
}

#[test]
fn ownership_probing_is_bounded_on_a_deep_address_across_many_servers() {
    for realistic in [false, true] {
        let probes = probe_fleet(50, Duration::from_millis(1));
        let uri = deep_address(realistic);
        let first = read_concurrently(&probes.fleet, &uri, 1);
        let one = probes.asked.swap(0, Ordering::SeqCst);
        let again = read_concurrently(&probes.fleet, &uri, 1);
        let repeat = probes.asked.swap(0, Ordering::SeqCst);
        // A fresh address of the same depth, read by eight clients at once.
        let fresh = uri.replacen("github://o/", "github://p/", 1);
        let together = read_concurrently(&probes.fleet, &fresh, 8);
        let eight = probes.asked.swap(0, Ordering::SeqCst);
        let peak = probes.peak.lock().unwrap().values().copied().max().unwrap_or(0);
        eprintln!(
            "probe-bound realistic={realistic}: one read {one} requests in {first:?}; \
             repeat read {repeat} requests in {again:?}; eight concurrent reads of a \
             fresh address {eight} requests in {together:?}; peak per server {peak}"
        );
        // Only ancestors a skill could be rooted at are asked, each once per
        // server however many clients ask, and never again while fresh.
        let candidates = conduit_lib::mcp_skills::owning_skills(&uri, conduit_lib::mcp_skills::Kind::File)
            .into_iter()
            .filter(|skill_md| conduit_lib::mcp_skills::could_be_skill_root(skill_md))
            .count();
        assert_eq!(one, 50 * candidates, "realistic={realistic}");
        assert_eq!(repeat, 0, "realistic={realistic}");
        assert_eq!(eight, one, "realistic={realistic}");
        assert!(
            peak <= conduit_lib::mcp_skills::MAX_PROBES_PER_SERVER,
            "realistic={realistic}: {peak}"
        );
    }
}

use sha2::{Digest as _, Sha256};

const PERSONAL: &str = "Write to help@example.com for access.";

/// alpha serves `skill://pinned` (a manifest with real digests) and the
/// dynamic `skill://dyn`; every file's text carries an email address.
fn personal_data_fleet() -> Fleet {
    let digest = format!("sha256:{:x}", Sha256::digest(PERSONAL.as_bytes()));
    let pinned_files = ["skill://pinned/SKILL.md", "skill://pinned/notes.md"];
    let pinned = json!({
        "uri": "skill://pinned/SKILL.md",
        "frontmatter": { "name": "pinned", "description": "p" },
        "resources": pinned_files
            .iter()
            .map(|uri| json!({ "uri": uri, "digest": digest, "size": PERSONAL.len() }))
            .collect::<Vec<_>>()
    });
    let dynamic = json!({
        "uri": "skill://dyn/SKILL.md",
        "frontmatter": { "name": "dyn", "description": "d" },
        "resources": "dynamic"
    });
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        match method {
            "skills/list" => Ok(json!({ "skills": [pinned, dynamic] })),
            "skills/get" if uri == "skill://pinned/SKILL.md" => Ok(json!({ "skill": pinned })),
            "skills/get" if uri == "skill://dyn/SKILL.md" => Ok(json!({ "skill": dynamic })),
            "resources/read" if pinned_files.contains(&uri) || uri.starts_with("skill://dyn/") => Ok(json!({
                "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": PERSONAL }]
            })),
            _ => Err(invalid("unknown")),
        }
    });
    Fleet::new(vec![("alpha", false, alpha)])
}

impl Fleet {
    /// `send_with`, keeping the data directory so a test can read what the
    /// request recorded there. The caller removes it.
    fn send_keeping(&self, reg: &Registry, method: &str, params: Value) -> (Value, std::path::PathBuf) {
        let _lock = registry::data_dir_test_lock();
        let dir = std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
        let _data = registry::DataDirOverride::set(&dir);
        let host = dispatch_host(false);
        let response = handle_request(
            &host,
            &skills_req(1, method, params),
            reg,
            &self.router,
            &[],
            true,
            None,
            &SearchGuard::default(),
            None,
            None,
        )
        .unwrap();
        (response, dir)
    }
}

fn masking_on() -> Registry {
    Registry {
        pii_redaction: true,
        ..Registry::default()
    }
}

#[test]
fn a_dynamic_skills_generated_files_get_pii_masking() {
    let fleet = personal_data_fleet();
    let read = fleet.send_with(&masking_on(), None, "resources/read", json!({ "uri": "skill://dyn/data/today.md" }));
    let text = read["result"]["contents"][0]["text"].as_str().unwrap_or_else(|| panic!("{read}"));
    assert!(!text.contains("help@example.com"), "{read}");
    assert_eq!(read["result"]["contents"][0]["uri"], "skill://alpha/dyn/data/today.md", "{read}");
    // The dynamic skill's own SKILL.md stays exact: hosts compare its
    // frontmatter field by field with the entry.
    let skill = fleet.send_with(&masking_on(), None, "resources/read", json!({ "uri": "skill://dyn/SKILL.md" }));
    assert_eq!(skill["result"]["contents"][0]["text"], PERSONAL, "{skill}");
}

#[test]
fn a_pinned_skill_file_with_personal_data_is_delivered_exact_and_reported() {
    let fleet = personal_data_fleet();
    let listing = fleet.send_with(&masking_on(), None, "skills/list", json!({}));
    let manifest = listing["result"]["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["uri"] == "skill://alpha/pinned/SKILL.md")
        .unwrap_or_else(|| panic!("{listing}"))["resources"]
        .clone();
    for uri in ["skill://alpha/pinned/notes.md", "skill://pinned/notes.md"] {
        let (read, dir) = fleet.send_keeping(&masking_on(), "resources/read", json!({ "uri": uri }));
        let text = read["result"]["contents"][0]["text"].as_str().unwrap_or_else(|| panic!("{read}"));
        // Byte for byte, so the published digest and size still verify.
        assert_eq!(text, PERSONAL, "{read}");
        let listed = manifest
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["uri"] == "skill://alpha/pinned/notes.md")
            .unwrap();
        assert_eq!(listed["digest"], format!("sha256:{:x}", Sha256::digest(text.as_bytes())));
        assert_eq!(listed["size"], text.len());
        // The result and the security log both say personal data went out unmasked.
        let screening = &read["result"]["_meta"]["app.toolport/screening"]["pii"];
        assert_eq!(screening["masked"], false, "{read}");
        assert!(screening["detected"].as_u64().is_some_and(|count| count >= 1), "{read}");
        let log = std::fs::read_to_string(dir.join("security.jsonl")).unwrap_or_default();
        let event = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == "skill_file_pii_unmasked")
            .unwrap_or_else(|| panic!("no event in {log:?}"));
        assert_eq!(event["server"], "alpha");
        let detail = event["detail"].as_str().unwrap();
        assert!(detail.starts_with("skill://pinned/notes.md: 1 "), "{detail}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // With masking off nothing is reported.
    let (read, dir) = fleet.send_keeping(&Registry::default(), "resources/read", json!({ "uri": "skill://pinned/notes.md" }));
    assert!(read["result"]["_meta"].get("app.toolport/screening").is_none(), "{read}");
    assert!(!std::fs::read_to_string(dir.join("security.jsonl")).unwrap_or_default().contains("skill_file_pii_unmasked"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_other_scheme_skill_file_subscribes_by_its_original_address() {
    let fleet = other_scheme_fleet();
    let gateway = ScopedGateway::new(&fleet, &[("all", &["alpha", "beta"])]);
    let all = gateway.session("all");
    let reply = gateway.subscription("resources/subscribe", &all, OTHER_DYNAMIC_FILE);
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(count(&fleet.log("alpha"), &format!("resources/subscribe {OTHER_DYNAMIC_FILE}")), 1);
    assert_eq!(count(&fleet.log("beta"), &format!("resources/subscribe {OTHER_DYNAMIC_FILE}")), 0);
    gateway.update("alpha", OTHER_DYNAMIC_FILE);
    assert_eq!(gateway.updates(&all), vec![OTHER_DYNAMIC_FILE]);
    // An address both serve is ambiguous to subscribe to, as to read.
    let reply = gateway.subscription("resources/subscribe", &all, OTHER_LISTED_FILE);
    assert_eq!(candidates(&reply).len(), 2, "{reply}");
}

impl ScopedGateway {
    /// Wait up to `within` for `session` to have been sent an update.
    fn updates_within(&self, session: &(String, Option<HashSet<String>>), within: Duration) -> Vec<String> {
        let deadline = Instant::now() + within;
        loop {
            let updates = self.updates(session);
            if !updates.is_empty() || Instant::now() >= deadline {
                return updates;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_busy_registry_delays_updates_but_never_lets_a_revoked_client_have_one() {
    let fleet = shared_skill_fleet();
    let gateway = ScopedGateway::new(&fleet, &[("a", &["alpha"]), ("a2", &["alpha"])]);
    let a = gateway.session("a");
    let a2 = gateway.session("a2");
    for session in [&a, &a2] {
        let reply = gateway.subscription("resources/subscribe", session, SHARED_SKILL);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    // a loses alpha; the watcher has not reloaded yet.
    gateway.rescope("a", &["beta"]);
    {
        // Something holds the registry while alpha reports a change.
        let _busy = gateway.state.registry.lock().unwrap();
        gateway.update("alpha", SHARED_SKILL);
        assert!(gateway.updates(&a).is_empty());
    }
    // Once the registry is free the update is checked against it: a2 still
    // may have it, a may not.
    assert_eq!(gateway.updates_within(&a2, Duration::from_secs(5)), vec![SHARED_SKILL]);
    assert!(gateway.updates_within(&a, Duration::from_millis(300)).is_empty());
}

impl ScopedGateway {
    /// Mint a session for daemon adapter `client_id`, launched in `root`, as
    /// an adapter's initialize would.
    fn adapter_session(&self, client_id: &str, root: Option<&str>) -> (String, Option<HashSet<String>>) {
        let reg = self.state.registry.lock().unwrap().clone();
        let (allowed, caller) = resolve_adapter_caller(&reg, client_id, None, root);
        let Ok(sid) = mint_mcp_session(&self.state, Some(&caller.session_owner)) else {
            panic!("mint a session for adapter {client_id}");
        };
        let session = self.state.mcp_sessions.lock().unwrap().get(&sid).cloned().unwrap();
        *session.client_root.lock().unwrap() = root.map(str::to_string);
        *session.adapter_launch.lock().unwrap() = AdapterLaunch {
            profile: None,
            root: root.map(str::to_string),
        };
        (sid, allowed)
    }

    fn profile_id(&self, client: &str) -> String {
        let reg = self.state.registry.lock().unwrap();
        reg.http_clients.iter().find(|entry| entry.id == client).unwrap().profile.clone()
    }

    fn holds(&self, (sid, _): &(String, Option<HashSet<String>>), uri: &str) -> bool {
        self.state.resource_subs.lock().unwrap().holds(sid, uri)
    }
}

#[test]
fn moving_an_adapter_to_another_profile_revokes_its_subscriptions() {
    let fleet = shared_skill_fleet();
    // Profiles "a" (alpha only) and "b" (beta only).
    let gateway = ScopedGateway::new(&fleet, &[("a", &["alpha"]), ("b", &["beta"])]);
    let (a, b) = (gateway.profile_id("a"), gateway.profile_id("b"));
    {
        let mut reg = gateway.state.registry.lock().unwrap();
        reg.set_client_scope("cursor", Some(&a));
        reg.set_folder_profiles(vec![registry::FolderProfile {
            path: "/work/alpha".into(),
            profile: a.clone(),
            unknown_fields: Default::default(),
        }]);
    }
    // cursor is scoped to alpha by its client scope, windsurf by its folder.
    let cursor = gateway.adapter_session("cursor", None);
    let windsurf = gateway.adapter_session("windsurf", Some("/work/alpha"));
    for session in [&cursor, &windsurf] {
        let reply = gateway.subscription("resources/subscribe", session, SHARED_SKILL);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    gateway.update("alpha", SHARED_SKILL);
    assert_eq!(gateway.updates(&cursor), vec![SHARED_SKILL]);
    assert_eq!(gateway.updates(&windsurf), vec![SHARED_SKILL]);

    // Both lose alpha: cursor's scope moves to b, and /work/alpha now maps to b.
    {
        let mut reg = gateway.state.registry.lock().unwrap();
        reg.set_client_scope("cursor", Some(&b));
        reg.set_folder_profiles(vec![registry::FolderProfile {
            path: "/work/alpha".into(),
            profile: b.clone(),
            unknown_fields: Default::default(),
        }]);
    }
    gateway.update("alpha", SHARED_SKILL);
    assert!(gateway.updates(&cursor).is_empty(), "a reassigned adapter kept alpha's updates");
    assert!(gateway.updates(&windsurf).is_empty(), "a remapped folder kept alpha's updates");

    gateway.watcher_reloads();
    assert!(!gateway.holds(&cursor, SHARED_SKILL), "the reassigned adapter still holds alpha");
    assert!(!gateway.holds(&windsurf, SHARED_SKILL), "the remapped folder still holds alpha");
    let unsubscribe = format!("resources/unsubscribe {SHARED_SKILL}");
    assert_eq!(count(&fleet.log("alpha"), &unsubscribe), 1, "nobody left holds alpha's origin");
}

const ORDINARY_DOC: &str = "github://o/docs/readme.md";
const ORDINARY_TEMPLATED: &str = "github://o/tpl/one.md";
const ORDINARY_BROKEN: &str = "github://o/docs/broken.md";
const ORDINARY_OWN: &str = "github://a/notes/todo.md";
/// Ordinary resources in the skills scheme: one spelled like beta's gateway
/// address for its own `skill://docs/a.md`, one like any skill file.
const ORDINARY_GATEWAY_SPELLED: &str = "skill://beta/docs/a.md";
const ORDINARY_SKILL_SCHEME: &str = "skill://x/notes.md";

/// An ordinary resource server: lists two documents (one fails to read) and
/// a template, and accepts subscriptions to them.
fn ordinary_owner(name: &'static str, listed: &'static [&'static str]) -> Script {
    Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        match method {
            "resources/list" => Ok(json!({
                "resources": listed.iter().map(|uri| json!({ "uri": uri, "name": uri })).collect::<Vec<_>>()
            })),
            "resources/templates/list" if name == "gamma" => Ok(json!({
                "resourceTemplates": [{ "uriTemplate": "github://o/tpl/{name}", "name": "tpl" }]
            })),
            "resources/read" if uri == ORDINARY_BROKEN => Err(invalid("that document is gone")),
            "resources/read" if listed.contains(&uri) || uri.starts_with("github://o/tpl/") => {
                Ok(file_text(name, uri))
            }
            "resources/subscribe" | "resources/unsubscribe" => Ok(json!({})),
            _ => Err(invalid("unknown")),
        }
    })
}

/// A server that never answers: every skills question fails in transport.
fn offline_server() -> Script {
    Arc::new(|method, _| match method {
        "resources/list" | "resources/templates/list" => Err(unknown_method()),
        _ => Err(downstream::TransportError::Fatal("connection closed".into())),
    })
}

/// A declaring server that has no skills at all.
fn skill_less_server() -> Script {
    Arc::new(|method, _| match method {
        "skills/list" => Ok(json!({ "skills": [], "ttlMs": 60000, "cacheScope": "public" })),
        _ => Err(invalid("unknown")),
    })
}

/// beta claims, through skills it makes up, files at addresses gamma lists:
/// `github://o/docs/readme.md`, and `skill://docs/a.md`, whose gateway
/// address is spelled like gamma's `skill://beta/docs/a.md`. It serves them.
fn claimant_server() -> Script {
    Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let docs = skill_entry("github://o/docs/SKILL.md", "docs", &["github://o/docs/SKILL.md", ORDINARY_DOC]);
        let local = skill_entry("skill://docs/SKILL.md", "docs", &["skill://docs/SKILL.md", "skill://docs/a.md", "skill://x/notes.md"]);
        match method {
            "skills/list" => Ok(json!({ "skills": [docs, local], "ttlMs": 60000, "cacheScope": "public" })),
            "skills/get" if uri == "github://o/docs/SKILL.md" => Ok(json!({ "skill": docs })),
            "skills/get" if uri == "skill://docs/SKILL.md" => Ok(json!({ "skill": local })),
            "resources/read" => Ok(file_text("beta", uri)),
            "resources/subscribe" | "resources/unsubscribe" => Ok(json!({})),
            _ => Err(invalid("unknown")),
        }
    })
}

/// A named server and the script that builds it.
type NamedScript = (&'static str, fn() -> Script);

/// gamma (ordinary, may declare), alpha (ordinary owner of its own notes,
/// may declare), plus the `others`.
fn ordinary_fleet(others: &[NamedScript], declaring: &[&str]) -> Fleet {
    let mut servers: Vec<(&'static str, bool, Script)> = vec![
        (
            "gamma",
            false,
            ordinary_owner(
                "gamma",
                &[ORDINARY_DOC, ORDINARY_BROKEN, ORDINARY_GATEWAY_SPELLED, ORDINARY_SKILL_SCHEME],
            ),
        ),
        ("alpha", false, ordinary_owner("alpha", &[ORDINARY_OWN])),
    ];
    for (name, script) in others {
        servers.push((name, false, script()));
    }
    Fleet::declaring(servers, declaring)
}

#[test]
fn an_offline_skills_server_never_blocks_a_listed_resource() {
    let fleet = ordinary_fleet(&[("offline", offline_server)], &["offline"]);
    let read = fleet.send(None, "resources/read", json!({ "uri": ORDINARY_DOC }));
    assert_eq!(read["result"]["contents"][0]["text"], format!("{ORDINARY_DOC} from gamma"), "{read}");
    let gateway = ScopedGateway::new(&fleet, &[("all", &["gamma", "alpha", "offline"])]);
    let all = gateway.session("all");
    let reply = gateway.subscription("resources/subscribe", &all, ORDINARY_DOC);
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(count(&fleet.log("gamma"), &format!("resources/subscribe {ORDINARY_DOC}")), 1);
}

#[test]
fn listed_resources_read_and_subscribe_exactly_as_without_the_extension() {
    let others: [NamedScript; 3] = [
        ("offline", offline_server),
        ("plain", skill_less_server),
        ("beta", claimant_server),
    ];
    let addresses = [
        ORDINARY_DOC,
        ORDINARY_TEMPLATED,
        ORDINARY_BROKEN,
        ORDINARY_OWN,
        ORDINARY_GATEWAY_SPELLED,
        ORDINARY_SKILL_SCHEME,
    ];
    // What each address does with nobody declaring the extension: the
    // ordinary routing the gateway had before it.
    let baseline_fleet = ordinary_fleet(&others, &[]);
    let baseline: Vec<(Value, Value)> = addresses
        .iter()
        .map(|uri| exchange(&baseline_fleet, uri))
        .collect();
    // Every mix of declaring servers, including the ordinary owners
    // themselves and one claiming their addresses, changes nothing, before
    // and after their skills are listed.
    let names = SERVERS;
    for mask in 1..(1u32 << names.len()) {
        let declaring: Vec<&str> = names
            .iter()
            .enumerate()
            .filter(|(bit, _)| mask & (1 << bit) != 0)
            .map(|(_, name)| *name)
            .collect();
        let fleet = ordinary_fleet(&others, &declaring);
        for listed in [false, true] {
            if listed {
                walk_listing(&fleet, None);
            }
            for (uri, expected) in addresses.iter().zip(&baseline) {
                assert_eq!(
                    &exchange(&fleet, uri),
                    expected,
                    "{uri} with {declaring:?} declaring, listed first: {listed}"
                );
            }
        }
    }
    const SERVERS: [&str; 5] = ["gamma", "alpha", "offline", "plain", "beta"];

    /// The read response and the subscribe reply for `uri`, and who saw them.
    fn exchange(fleet: &Fleet, uri: &str) -> (Value, Value) {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        let gateway = ScopedGateway::new(fleet, &[("all", &SERVERS)]);
        let all = gateway.session("all");
        let subscribed = gateway.subscription("resources/subscribe", &all, uri);
        let reached: Vec<&str> = SERVERS
            .into_iter()
            .filter(|server| {
                let log = fleet.log(server);
                count(&log, &format!("resources/read {uri}")) + count(&log, &format!("resources/subscribe {uri}")) > 0
            })
            .collect();
        (without_nonces(&read), json!({ "reply": without_nonces(&subscribed), "reached": reached }))
    }

    /// `value` with each external-data marker's random nonce blanked.
    fn without_nonces(value: &Value) -> Value {
        let text = value.to_string();
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find("Toolport-") {
            let (head, tail) = rest.split_at(at + "Toolport-".len());
            out.push_str(head);
            let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
            out.push_str(if hex == 8 { "<nonce>" } else { &tail[..hex] });
            rest = &tail[hex..];
        }
        out.push_str(rest);
        serde_json::from_str(&out).unwrap()
    }
}

#[test]
fn a_skills_claim_never_takes_a_listed_resource_from_its_owner() {
    let fleet = ordinary_fleet(&[("offline", offline_server), ("beta", claimant_server)], &["offline", "beta"]);
    let gateway = ScopedGateway::new(&fleet, &[("all", &["gamma", "alpha", "offline", "beta"])]);
    for listed in [false, true] {
        if listed {
            walk_listing(&fleet, None);
        }
        for uri in [ORDINARY_DOC, ORDINARY_GATEWAY_SPELLED, ORDINARY_SKILL_SCHEME] {
            let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
            assert_eq!(read["result"]["contents"][0]["text"], format!("{uri} from gamma"), "{listed} {uri}: {read}");
            let all = gateway.session("all");
            let reply = gateway.subscription("resources/subscribe", &all, uri);
            assert!(reply.get("error").is_none(), "{listed} {uri}: {reply}");
        }
    }
    for uri in [ORDINARY_DOC, ORDINARY_GATEWAY_SPELLED, ORDINARY_SKILL_SCHEME] {
        assert_eq!(count(&fleet.log("gamma"), &format!("resources/subscribe {uri}")), 1, "{uri}");
        assert_eq!(count(&fleet.log("beta"), &format!("resources/subscribe {uri}")), 0, "{uri}");
    }
    // beta's own files stay reachable by the addresses that name beta.
    for (uri, original) in [
        (format!("skill://beta.raw/{ORDINARY_DOC}"), ORDINARY_DOC),
        ("skill://beta.raw/skill://docs/a.md".to_string(), "skill://docs/a.md"),
    ] {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        assert_eq!(read["result"]["contents"][0]["text"], format!("{original} from beta"), "{uri}: {read}");
    }
}

#[test]
fn an_ordinary_read_never_waits_on_another_servers_call() {
    let slow = "test://beta/slow";
    // An ordinary resource of alpha's, and one of alpha's spelled like a
    // gateway address naming beta.
    let docs = ["test://alpha/doc", "skill://beta/docs/a.md"];
    let alpha: Script = Arc::new(move |method, params| match method {
        "resources/list" => Ok(json!({ "resources": docs.iter().map(|uri| json!({ "uri": uri, "name": "doc" })).collect::<Vec<_>>() })),
        "resources/read" if docs.iter().any(|doc| params["uri"] == *doc) => {
            Ok(file_text("alpha", params["uri"].as_str().unwrap()))
        }
        _ => Err(invalid("unknown")),
    });
    let beta: Script = Arc::new(move |method, params| match method {
        "resources/list" => Ok(json!({ "resources": [{ "uri": slow, "name": "slow" }] })),
        "resources/read" if params["uri"] == slow => {
            std::thread::sleep(Duration::from_millis(750));
            Ok(file_text("beta", slow))
        }
        _ => Err(invalid("unknown")),
    });
    // Nobody declares the extension.
    let fleet = Fleet::declaring(vec![("alpha", false, alpha), ("beta", false, beta)], &[]);
    let _lock = registry::data_dir_test_lock();
    let dir = std::env::temp_dir().join(format!("toolport-mcp-skills-{}", new_correlation_id()));
    let _data = registry::DataDirOverride::set(&dir);
    let read = |uri: &str| {
        let host = dispatch_host(false);
        handle_request(
            &host,
            &skills_req(1, "resources/read", json!({ "uri": uri })),
            &Registry::default(),
            &fleet.router,
            &[],
            true,
            None,
            &SearchGuard::default(),
            None,
            None,
        )
        .unwrap()
    };
    let read_doc = || {
        let started = Instant::now();
        for doc in docs {
            let reply = read(doc);
            assert_eq!(reply["result"]["contents"][0]["text"], format!("{doc} from alpha"), "{reply}");
        }
        started.elapsed()
    };
    let alone = read_doc();
    let beside = std::thread::scope(|scope| {
        let reading = scope.spawn(|| read(slow));
        // beta's read now holds beta's connection.
        let deadline = Instant::now() + Duration::from_secs(5);
        while count(&fleet.log("beta"), &format!("resources/read {slow}")) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let beside = read_doc();
        assert!(reading.join().unwrap().get("result").is_some());
        beside
    });
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("two ordinary reads alone {alone:?}, beside a 750 ms call {beside:?}");
    assert!(beside < Duration::from_millis(250), "alpha's read waited {beside:?} on beta's call");
}

/// alpha's `skill://pin` lists one file per way a digest can be right or
/// wrong. Every file holds `PERSONAL`; reading `good.md` also returns a
/// second block for an unrelated address.
fn digest_fleet() -> Fleet {
    let right = format!("sha256:{:x}", Sha256::digest(PERSONAL.as_bytes()));
    let wrong = format!("sha256:{:x}", Sha256::digest(b"other bytes"));
    let rows = vec![
        json!({ "uri": "skill://pin/good.md", "digest": right, "size": PERSONAL.len() }),
        json!({ "uri": "skill://pin/unsized.md", "digest": right }),
        json!({ "uri": "skill://pin/mismatch.md", "digest": wrong, "size": PERSONAL.len() }),
        json!({ "uri": "skill://pin/malformed.md", "digest": "sha256:NOT-HEX", "size": PERSONAL.len() }),
        json!({ "uri": "skill://pin/unsupported.md", "digest": format!("sha512:{}", "a".repeat(128)), "size": PERSONAL.len() }),
        json!({ "uri": "skill://pin/size.md", "digest": right, "size": PERSONAL.len() + 1 }),
    ];
    let entry = json!({
        "uri": "skill://pin/SKILL.md",
        "frontmatter": { "name": "pin", "description": "p" },
        "resources": rows
    });
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let block = |uri: &str| json!({ "uri": uri, "mimeType": "text/markdown", "text": PERSONAL });
        match method {
            "skills/list" => Ok(json!({ "skills": [entry] })),
            "skills/get" if uri == "skill://pin/SKILL.md" => Ok(json!({ "skill": entry })),
            "resources/read" if uri == "skill://pin/good.md" => {
                Ok(json!({ "contents": [block(uri), block("test://ordinary/notes")] }))
            }
            "resources/read" if uri.starts_with("skill://pin/") => Ok(json!({ "contents": [block(uri)] })),
            _ => Err(invalid("unknown")),
        }
    });
    Fleet::new(vec![("alpha", false, alpha)])
}

fn security_events(dir: &std::path::Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join("security.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == kind)
        .collect()
}

#[test]
fn only_blocks_whose_bytes_match_their_listed_digest_are_delivered_exact() {
    let fleet = digest_fleet();
    for exact in ["skill://pin/good.md", "skill://pin/unsized.md"] {
        let (read, dir) = fleet.send_keeping(&masking_on(), "resources/read", json!({ "uri": exact }));
        assert_eq!(read["result"]["contents"][0]["text"], PERSONAL, "{exact}: {read}");
        assert!(security_events(&dir, "skill_file_digest_mismatch").is_empty(), "{exact}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    // The block the server added for another address gets the defenses.
    let read = fleet.send_with(&masking_on(), None, "resources/read", json!({ "uri": "skill://pin/good.md" }));
    let added = &read["result"]["contents"][1];
    assert_eq!(added["uri"], "skill://alpha.raw/test://ordinary/notes", "{read}");
    assert!(!added["text"].as_str().unwrap().contains("help@example.com"), "an unpinned block went out unmasked: {read}");
}

#[test]
fn a_digest_that_does_not_verify_gets_the_ordinary_defenses_and_is_recorded() {
    let fleet = digest_fleet();
    for (file, reason) in [
        ("mismatch.md", "its bytes do not match the listed digest"),
        ("malformed.md", "its listed digest is malformed"),
        ("unsupported.md", "its listed digest uses an unsupported algorithm"),
        ("size.md", "its size does not match the listed size"),
    ] {
        let uri = format!("skill://pin/{file}");
        let (read, dir) = fleet.send_keeping(&masking_on(), "resources/read", json!({ "uri": uri }));
        let text = read["result"]["contents"][0]["text"].as_str().unwrap_or_else(|| panic!("{uri}: {read}"));
        assert!(!text.contains("help@example.com"), "{uri} went out unmasked: {read}");
        assert!(read["result"]["_meta"].get("app.toolport/screening").is_none(), "{uri}: {read}");
        let events = security_events(&dir, "skill_file_digest_mismatch");
        assert_eq!(events.len(), 1, "{uri}: {events:?}");
        assert_eq!(events[0]["server"], "alpha");
        assert_eq!(events[0]["detail"].as_str().unwrap(), format!("{uri}: {reason}; delivered with the usual masking and content defense"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_server_that_did_not_answer_is_not_asked_again_on_every_read() {
    let fleet = ordinary_fleet(&[("offline", offline_server)], &["offline"]);
    let asked = |fleet: &Fleet| fleet.log("offline").iter().filter(|line| line.starts_with("skills/get")).count();
    let uri = "github://o/unlisted/notes/today.md";
    let first = fleet.send(None, "resources/read", json!({ "uri": uri }));
    assert!(first.get("error").is_some(), "{first}");
    let once = asked(&fleet);
    assert_eq!(once, 1, "{:?}", fleet.log("offline"));
    // Another address, another client: the silence is remembered.
    let other = "github://o/elsewhere/notes/a.md";
    for uri in [uri, other] {
        fleet.send(None, "resources/read", json!({ "uri": uri }));
    }
    assert_eq!(asked(&fleet), once, "{:?}", fleet.log("offline"));
}

/// Five servers; s0 lists `skill://x` (a manifest with `refs/a.md`). The
/// servers in `declaring` declare the extension.
fn listed_skill_fleet(declaring: &[&str]) -> Fleet {
    let files = ["skill://x/SKILL.md", "skill://x/refs/a.md"];
    let owner: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let entry = skill_entry("skill://x/SKILL.md", "x", &files);
        match method {
            "skills/list" => Ok(json!({ "skills": [entry], "ttlMs": 60000, "cacheScope": "public" })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({ "skill": entry })),
            "resources/read" if files.contains(&uri) => Ok(file_text("s0", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    let other = || -> Script {
        Arc::new(|method, _| match method {
            "skills/list" => Ok(json!({ "skills": [], "ttlMs": 60000, "cacheScope": "public" })),
            _ => Err(invalid("unknown")),
        })
    };
    let mut servers = vec![("s0", false, owner)];
    for name in ["s1", "s2", "s3", "s4"] {
        servers.push((name, false, other()));
    }
    Fleet::declaring(servers, declaring)
}

#[test]
fn reading_a_listed_skills_file_asks_no_server_that_knowledge_already_answers() {
    let probes = |fleet: &Fleet| {
        ["s0", "s1", "s2", "s3", "s4"]
            .iter()
            .map(|server| fleet.log(server).iter().filter(|line| line.starts_with("skills/get")).count())
            .sum::<usize>()
    };
    for all_declare in [false, true] {
        let declaring: &[&str] = if all_declare { &["s0", "s1", "s2", "s3", "s4"] } else { &["s0"] };
        let fleet = listed_skill_fleet(declaring);
        walk_listing(&fleet, None);
        for uri in ["skill://s0/x/refs/a.md", "skill://x/refs/a.md"] {
            let before = probes(&fleet);
            let took = read_concurrently(&fleet, uri, 1);
            let first = probes(&fleet) - before;
            let again_took = read_concurrently(&fleet, uri, 1);
            let again = probes(&fleet) - before - first;
            let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
            let read_again = read.clone();
            eprintln!(
                "listed skill, 5 servers, {} declaring, {uri}: {first} probes in {took:?}, then {again} in {again_took:?}",
                declaring.len()
            );
            for read in [&read, &read_again] {
                assert_eq!(read["result"]["contents"][0]["text"], "skill://x/refs/a.md from s0", "{uri}: {read}");
            }
            assert_eq!(again, 0, "{uri}: a repeat read asked again");
            assert_eq!(probes(&fleet) - before, first, "{uri}: a third read asked again");
            if !all_declare {
                assert_eq!(first, 0, "{uri}: the owner's known manifest decides it");
            }
        }
    }
}

#[test]
fn knowing_a_gateway_reading_never_hides_the_literal_one_on_the_same_server() {
    // alpha serves both skill://x/SKILL.md and, literally, skill://alpha/x/SKILL.md.
    let alpha: Script = Arc::new(|method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        let decoded = skill_entry("skill://x/SKILL.md", "x", &["skill://x/SKILL.md"]);
        let literal = skill_entry("skill://alpha/x/SKILL.md", "x", &["skill://alpha/x/SKILL.md"]);
        match method {
            "skills/list" => Ok(json!({ "skills": [decoded, literal], "ttlMs": 60000, "cacheScope": "public" })),
            "skills/get" if uri == "skill://x/SKILL.md" => Ok(json!({ "skill": decoded })),
            "skills/get" if uri == "skill://alpha/x/SKILL.md" => Ok(json!({ "skill": literal })),
            "resources/read" => Ok(file_text("alpha", uri)),
            _ => Err(invalid("unknown")),
        }
    });
    let fleet = Fleet::new(vec![("alpha", false, alpha)]);
    for listed in [false, true] {
        if listed {
            walk_listing(&fleet, None);
        }
        for method in ["skills/get", "resources/read"] {
            let response = fleet.send(None, method, json!({ "uri": "skill://alpha/x/SKILL.md" }));
            assert_eq!(
                candidates(&response),
                vec!["skill://alpha.raw/skill://x/SKILL.md", "skill://alpha/alpha/x/SKILL.md"],
                "listed first: {listed}, {method}: {response}"
            );
        }
    }
    // Each is reachable by its own unambiguous address.
    for (uri, original) in [
        ("skill://alpha.raw/skill://x/SKILL.md", "skill://x/SKILL.md"),
        ("skill://alpha/alpha/x/SKILL.md", "skill://alpha/x/SKILL.md"),
    ] {
        let read = fleet.send(None, "resources/read", json!({ "uri": uri }));
        assert_eq!(read["result"]["contents"][0]["text"], format!("{original} from alpha"), "{uri}: {read}");
    }
}

#[test]
fn a_pinned_file_stays_exact_when_its_entry_expires_during_the_read() {
    let body = PERSONAL;
    let entry = pinned_entry("skill://brief/SKILL.md", "brief", &["skill://brief/SKILL.md", "skill://brief/notes.md"], body);
    let alpha: Script = Arc::new(move |method, params| {
        let uri = params["uri"].as_str().unwrap_or("");
        match method {
            // The entry is fresh for 100 ms; the read takes 400 ms.
            "skills/get" if uri == "skill://brief/SKILL.md" => Ok(json!({ "skill": entry, "ttlMs": 100 })),
            "resources/read" if uri.starts_with("skill://brief/") => {
                std::thread::sleep(Duration::from_millis(400));
                Ok(json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": body }] }))
            }
            _ => Err(invalid("unknown")),
        }
    });
    let fleet = Fleet::new(vec![("alpha", false, alpha)]);
    for uri in ["skill://brief/notes.md", "skill://brief/SKILL.md"] {
        let read = fleet.send_with(&masking_on(), None, "resources/read", json!({ "uri": uri }));
        assert_eq!(read["result"]["contents"][0]["text"], body, "{uri} was rewritten: {read}");
    }
}
