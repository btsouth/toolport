//! Gateway side of the MCP Skills passthrough (`io.modelcontextprotocol/skills`).
//!
//! The URI codec and entry rewriting live in `conduit_lib::mcp_skills`. This
//! module applies the request's scope, routes to the owning server and builds
//! the client-facing results. A namespaced URI is decoded and its server is
//! checked against the scoped server set before any upstream request.
//!
//! An address resolves only when exactly one origin (server, original
//! address) in scope serves it. A gateway address such as
//! `skill://alpha/x/SKILL.md` is also a plausible original address (server
//! beta may serve exactly that and link to it from its verbatim file
//! content), so it is checked against every in-scope declaring server too.
//! Whether a server serves an address comes from the server itself: its
//! listing entries (which show presence, and absence inside a complete
//! manifest, but never absence of a whole skill, since listings may be
//! partial) and its answer to `skills/get` for each `SKILL.md` that could own
//! the address. Servers are asked concurrently, under the usual per-server
//! timeouts, and each answer is remembered for the server's TTL.
//!
//! Served on every client protocol version. Modern clients learn of it from
//! `server/discover`; a handshake client from `initialize`, when it declared
//! `capabilities.extensions` itself (the pre-2026-07-28 negotiation form).

use super::*;
use conduit_lib::mcp_skills::{self, Kind, Known, Probed};

/// Bound on waiting for a lazily started server to finish its first connect,
/// so a skill URI from before a restart can still reach its server.
const START_WAIT: Duration = Duration::from_secs(30);

fn in_scope(server: &str, allowed: Option<&HashSet<String>>) -> bool {
    allowed.is_none_or(|scope| server_in_allowed_scope(server, scope))
}

use mcp_skills::is_skill_scheme;

fn declaration(router: &Router, allowed: Option<&HashSet<String>>) -> Option<Value> {
    let declarations = router.mcp_skills_servers(|server| in_scope(server, allowed));
    mcp_skills::aggregate_declaration(declarations.iter().map(|(_, settings)| settings))
}

/// Advertise the extension when at least one in-scope server declares it,
/// with `directoryRead: true` when any of them does. A per-setting mismatch
/// must not drop the id, so this replaces the generic aggregate's value.
pub(super) fn advertise(
    router: &Router,
    allowed: Option<&HashSet<String>>,
    extensions: &mut serde_json::Map<String, Value>,
) {
    match declaration(router, allowed) {
        Some(settings) => {
            extensions.insert(mcp_skills::EXTENSION.to_string(), settings);
        }
        None => {
            extensions.remove(mcp_skills::EXTENSION);
        }
    }
}

/// `initialize` (2025-11-25 and earlier): advertise MCP Skills under
/// `capabilities.extensions` when the client declared that field itself, the
/// handshake-era negotiation form. Other extensions stay modern-only: their
/// client settings are per-request on 2026-07-28 and cannot be relayed from a
/// one-time handshake over shared downstream connections. MCP Skills has no
/// client settings, so nothing needs relaying.
pub(super) fn advertise_on_initialize(
    req: &Value,
    router: &Router,
    allowed: Option<&HashSet<String>>,
    capabilities: &mut Value,
) {
    let client_negotiates = req
        .pointer("/params/capabilities/extensions")
        .is_some_and(Value::is_object);
    if !client_negotiates {
        return;
    }
    if let Some(settings) = declaration(router, allowed) {
        capabilities["extensions"] = json!({ mcp_skills::EXTENSION: settings });
    }
}

/// Whether the `initialize` answer for `req` advertises MCP Skills.
pub(super) fn advertised_on_initialize(
    req: &Value,
    router: &Router,
    allowed: Option<&HashSet<String>>,
) -> bool {
    req.pointer("/params/capabilities/extensions")
        .is_some_and(Value::is_object)
        && declaration(router, allowed).is_some()
}

thread_local! {
    static PROMISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks a request from a handshake session that was told MCP Skills is
/// available. Handshake capabilities cannot change mid-session, so if every
/// declaring server later goes away the methods still answer (an empty,
/// short-lived listing; unknown addresses) instead of method-not-found.
pub(super) struct PromiseGuard(bool);

impl PromiseGuard {
    pub(super) fn enter(promised: bool) -> Self {
        Self(PROMISED.with(|cell| cell.replace(promised)))
    }
}

impl Drop for PromiseGuard {
    fn drop(&mut self) {
        PROMISED.with(|cell| cell.set(self.0));
    }
}

/// The server's MCP Skills settings, starting it first if it is a lazy server
/// that has not connected yet.
fn skills_settings(router: &Router, server: &str) -> Option<Value> {
    if let Some(settings) = router.server_extension_settings(server, mcp_skills::EXTENSION) {
        return Some(settings);
    }
    router.demand_servers(|id| id == server);
    let deadline = Instant::now() + START_WAIT;
    while router.any_discovering(|id| id == server) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    router.server_extension_settings(server, mcp_skills::EXTENSION)
}

fn not_served(id: Value, uri: &str) -> Value {
    error(
        id,
        -32602,
        &format!(
            "Toolport: no skill is served at '{}'",
            integrity::sanitize_wrapper_label(uri)
        ),
    )
}

fn downstream_error(id: Value, server: &str, message: &str) -> Value {
    error(
        id,
        -32602,
        &format!(
            "Toolport: {}",
            integrity::defend_error_text(&integrity::sanitize_wrapper_label(server), message)
        ),
    )
}

/// The address names more than one origin, or one origin that could not be
/// checked against a server that did not answer. Toolport never guesses, so
/// the client is told an unambiguous address for each origin.
fn ambiguous(id: Value, candidates: &[String], unverified: &[String]) -> Value {
    let all: Vec<&String> = candidates.iter().chain(unverified).collect();
    let printable = all.iter().all(|candidate| {
        !candidate
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    });
    let listed = if printable {
        all.iter()
            .map(|candidate| candidate.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "(see error data)".to_string()
    };
    let message = if unverified.is_empty() {
        format!("Toolport: several servers serve this address; use one of: {listed}")
    } else {
        format!(
            "Toolport: a server that may serve this address did not answer, so Toolport cannot tell which server it names; use one of: {listed}"
        )
    };
    let mut data = json!({ "candidates": candidates });
    if !unverified.is_empty() {
        data["unverified"] = json!(unverified);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32602, "message": message, "data": data }
    })
}

/// One place an address can come from: a server and the address it uses.
#[derive(Clone, Debug)]
pub(super) struct Origin {
    pub server: String,
    pub original: String,
    /// The server's MCP Skills settings.
    pub settings: Value,
    /// The client named it with the raw spelling, so results keep it.
    pub raw: bool,
    /// The client named it with its gateway address, not the original.
    pub prefixed: bool,
}

/// How an address resolved.
pub(super) enum Resolution {
    /// Exactly one origin.
    One(Origin),
    /// No in-scope origin is known for it.
    Nothing,
    /// The error response listing each origin's unambiguous address.
    Ambiguous(Value),
}

/// One server's answer on whether it serves an address.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Serves,
    Absent,
    /// The server could not be asked (transport failure, timeout, cancel).
    Silent,
}

/// Whether `rows` (one server's `resources/list`) show it serves `uri`.
fn rows_serve(rows: &[Value], uri: &str, kind: Kind) -> bool {
    let prefix = format!("{uri}/");
    rows.iter().any(|row| {
        row.get("uri")
            .and_then(Value::as_str)
            .is_some_and(|listed| match kind {
                Kind::File => listed == uri,
                Kind::Directory => listed.starts_with(&prefix),
                Kind::Skill => false,
            })
    })
}

/// Rows of `key` (`uri` or `uriTemplate`) a declaring server publishes under
/// `skill://` are replaced by their namespaced form, taken from that server's
/// own list so a first-writer collision cannot hide one. Another server's raw
/// row that decodes to a declaring server's namespace is dropped: requests for
/// that address route to the declaring server, so the row could not be used.
fn namespace_rows(
    router: &Router,
    allowed: Option<&HashSet<String>>,
    mut rows: Vec<Value>,
    key: &str,
    owner_of: impl Fn(&str) -> Option<String>,
    rows_of: impl Fn(&str) -> Vec<Value>,
) -> Vec<Value> {
    let servers: Vec<String> = router
        .mcp_skills_servers(|server| in_scope(server, allowed))
        .into_iter()
        .map(|(server, _)| server)
        .collect();
    if servers.is_empty() {
        return rows;
    }
    let declaring: HashSet<&str> = servers.iter().map(String::as_str).collect();
    rows.retain(|row| {
        let Some(uri) = row.get(key).and_then(Value::as_str) else {
            return true;
        };
        if !is_skill_scheme(uri) {
            return true;
        }
        let owned_by_declaring =
            owner_of(uri).is_some_and(|owner| declaring.contains(owner.as_str()));
        let shadows = mcp_skills::parse_exposed_uri(uri)
            .is_some_and(|(server, _)| declaring.contains(server.as_str()));
        !owned_by_declaring && !shadows
    });
    for server in &servers {
        for mut row in rows_of(server) {
            let Some(uri) = row.get(key).and_then(Value::as_str) else {
                continue;
            };
            if !is_skill_scheme(uri) {
                continue;
            }
            row[key] = json!(mcp_skills::expose_uri(server, uri));
            rows.push(row);
        }
    }
    rows
}

/// `resources/list` rows with declaring servers' `skill://` URIs namespaced.
pub(super) fn list_resources(
    router: &Router,
    allowed: Option<&HashSet<String>>,
    resources: Vec<Value>,
) -> Vec<Value> {
    namespace_rows(
        router,
        allowed,
        resources,
        "uri",
        |uri| router.resource_server(uri).map(str::to_string),
        |server| router.server_resources(server),
    )
}

/// `resources/templates/list` rows with declaring servers' `skill://`
/// templates namespaced, so an expanded URI has the same form as a listed one.
pub(super) fn list_resource_templates(
    router: &Router,
    allowed: Option<&HashSet<String>>,
    templates: Vec<Value>,
) -> Vec<Value> {
    namespace_rows(
        router,
        allowed,
        templates,
        "uriTemplate",
        |template| {
            router
                .resource_template_server(template)
                .map(str::to_string)
        },
        |server| router.server_resource_templates(server),
    )
}

/// Everything a skills handler needs from the dispatch.
pub(super) struct SkillsRequest<'a> {
    pub id: Value,
    pub req: &'a Value,
    pub reg: &'a Registry,
    pub router: &'a Router,
    pub allowed: Option<&'a HashSet<String>>,
    pub cancel: Option<downstream::CancelContext>,
    pub live_router: Option<&'a Arc<Mutex<Arc<Router>>>>,
    pub cache_scoped: bool,
    /// The client the request is attributed to (its PII session).
    pub client: Option<&'a str>,
}

impl SkillsRequest<'_> {
    fn params(&self) -> Option<&Value> {
        self.req.get("params")
    }

    fn uri(&self) -> Option<&str> {
        self.params()
            .and_then(|params| params.get("uri"))
            .and_then(Value::as_str)
    }

    fn client_meta(&self) -> Option<Value> {
        self.params()
            .and_then(|params| params.get("_meta"))
            .cloned()
    }

    /// Forward the client's request to `server`, with live-policy checks and
    /// progress relaying as `resources/read` has.
    fn forward(&self, server: &str, method: &str, params: Value) -> Result<Value, String> {
        let mrtr = MrtrRequest::from_params(self.params());
        let client_meta = self.client_meta();
        let (_progress_route, relay_owned) = prepare_progress(client_meta.as_ref(), server);
        let client_meta = relay_owned.or(client_meta);
        prepare_dispatch(
            self.router,
            self.live_router,
            DispatchTarget::Server(server),
            self.cancel.as_ref(),
            !mrtr.is_empty(),
        )?;
        match self.router.mcp_skills_request(
            server,
            method,
            params,
            self.cancel.clone(),
            client_meta.as_ref(),
            (!mrtr.is_empty()).then_some(&mrtr),
        )? {
            Ok(result) => Ok(result),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Ask `server` something on Toolport's own behalf, to learn which server
    /// serves an address. No client metadata, progress or input requests ride
    /// along. `Ok(Err(_))` is the server's own error answer.
    fn probe(
        &self,
        server: &str,
        method: &str,
        params: Value,
    ) -> Result<Result<Value, Value>, String> {
        prepare_dispatch(
            self.router,
            self.live_router,
            DispatchTarget::Server(server),
            self.cancel.as_ref(),
            false,
        )?;
        self.router
            .mcp_skills_request(server, method, params, self.cancel.clone(), None, None)
    }

    /// Whether the declaring `server` serves `uri` for a request of `kind`,
    /// from what is known and, where that is not enough, the server's own
    /// answers to `skills/get` for each `SKILL.md` that could own `uri`,
    /// nearest first, stopping at the first skill it has. Only ancestors a
    /// skill could be rooted at are asked about (a skill's directory carries
    /// its name), and each question is asked once across every request at
    /// the same moment, under the server's probe limit, then remembered for
    /// the answer's TTL. A directory a server with `directoryRead` answers a
    /// directory read for is served too, skill or not.
    fn answer(&self, server: &str, settings: &Value, uri: &str, kind: Kind) -> Answer {
        let knowledge = self.router.mcp_skills_knowledge();
        let cancelled = || {
            self.cancel
                .as_ref()
                .is_some_and(downstream::CancelContext::is_cancelled)
        };
        let owning = mcp_skills::owning_skills(uri, kind);
        // A fresh entry already known for a skill that owns the address
        // decides it with no questions: a complete manifest lists every file
        // under its root, nested skills' included, and a dynamic skill may
        // generate any of them. Only an address no known skill encloses is
        // asked about.
        let enclosed = owning
            .iter()
            .any(|skill_md| matches!(knowledge.lookup(server, skill_md), Known::Skill(_)));
        if self.known_to_serve(server, uri, kind) {
            return Answer::Serves;
        }
        let unknown = if enclosed { Vec::new() } else { owning };
        // A server that just failed to answer on this connection is not
        // asked again until it reconnects or the short silence expires.
        let connection = self.router.connection_generation(server);
        let silent = || knowledge.is_silent(server, connection);
        let fell_silent = || {
            if !cancelled() {
                knowledge.record_silence(server, connection);
            }
            Probed::Silent
        };
        for skill_md in unknown {
            let known = || match knowledge.lookup(server, &skill_md) {
                Known::Skill(entry) => Some(Probed::Skill(entry)),
                Known::NoSkill => Some(Probed::NoSkill),
                // An address the client named as a skill is always asked
                // about; an ancestor no skill could be rooted at never is.
                Known::Unknown
                    if kind != Kind::Skill && !mcp_skills::could_be_skill_root(&skill_md) =>
                {
                    Some(Probed::NoSkill)
                }
                Known::Unknown if silent() => Some(Probed::Silent),
                Known::Unknown => None,
            };
            let probed = knowledge.probe_once(server, &skill_md, &cancelled, &known, || {
                match self.probe(server, "skills/get", json!({ "uri": skill_md })) {
                    Ok(Ok(result)) => {
                        // Only an entry for exactly this address counts, so a
                        // server that answers every request does not claim it.
                        let entry = result
                            .get("skill")
                            .filter(|skill| skill.get("uri") == Some(&json!(skill_md)))
                            .cloned();
                        knowledge.record_get(
                            server,
                            &skill_md,
                            entry.as_ref(),
                            &CacheHint::from_result(&result),
                        );
                        entry.map_or(Probed::NoSkill, Probed::Skill)
                    }
                    Ok(Err(_)) => {
                        knowledge.record_get(server, &skill_md, None, &CacheHint::default());
                        Probed::NoSkill
                    }
                    Err(_) => fell_silent(),
                }
            });
            match probed {
                Probed::Skill(entry) => {
                    return if mcp_skills::skill_serves(&entry, &skill_md, uri, kind) {
                        Answer::Serves
                    } else {
                        Answer::Absent
                    };
                }
                Probed::NoSkill | Probed::Directory(_) => {}
                Probed::Silent | Probed::Cancelled => return Answer::Silent,
            }
        }
        if kind == Kind::Directory && mcp_skills::declares_directory_read(settings) {
            let known = || {
                knowledge
                    .directory(server, uri)
                    .map(Probed::Directory)
                    .or_else(|| silent().then_some(Probed::Silent))
            };
            let key = format!("directory {uri}");
            let probed = knowledge.probe_once(server, &key, &cancelled, &known, || {
                match self.probe(server, "resources/directory/read", json!({ "uri": uri })) {
                    Ok(Ok(result)) => {
                        knowledge.record_directory(
                            server,
                            uri,
                            true,
                            &CacheHint::from_result(&result),
                        );
                        Probed::Directory(true)
                    }
                    Ok(Err(_)) => {
                        knowledge.record_directory(server, uri, false, &CacheHint::default());
                        Probed::Directory(false)
                    }
                    Err(_) => fell_silent(),
                }
            });
            match probed {
                Probed::Directory(true) => return Answer::Serves,
                Probed::Silent | Probed::Cancelled => return Answer::Silent,
                _ => {}
            }
        }
        Answer::Absent
    }

    /// Whether what is known already shows `server` serves `uri` for
    /// `kind`, without asking it anything.
    fn known_to_serve(&self, server: &str, uri: &str, kind: Kind) -> bool {
        let knowledge = self.router.mcp_skills_knowledge();
        mcp_skills::owning_skills(uri, kind)
            .iter()
            .find_map(|skill_md| match knowledge.lookup(server, skill_md) {
                Known::Skill(entry) => Some(mcp_skills::skill_serves(&entry, skill_md, uri, kind)),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Ask every server in `servers` at once.
    fn answers(&self, servers: &[(String, Value)], uri: &str, kind: Kind) -> Vec<Answer> {
        match servers {
            [] => Vec::new(),
            [(server, settings)] => vec![self.answer(server, settings, uri, kind)],
            _ => std::thread::scope(|scope| {
                let asking: Vec<_> = servers
                    .iter()
                    .map(|(server, settings)| {
                        scope.spawn(move || self.answer(server, settings, uri, kind))
                    })
                    .collect();
                asking
                    .into_iter()
                    .map(|asked| asked.join().unwrap_or(Answer::Silent))
                    .collect()
            }),
        }
    }

    /// Resolve `uri` to the one origin that serves it for `kind`.
    ///
    /// Two readings exist. As a gateway address it names (server, original)
    /// when its authority decodes to an in-scope server that declares the
    /// extension. As an original address it names every in-scope server that
    /// serves it literally. Exactly one origin across both readings resolves;
    /// several are ambiguous. A server that does not answer cannot be shown
    /// not to serve the address: it makes an original-address reading
    /// ambiguous, but not a gateway address, which Toolport itself issued.
    fn resolve_address(&self, uri: &str, kind: Kind) -> Resolution {
        let router = self.router;
        // A gateway address names a declaring server, or, for a file, any
        // server that lists the original as a resource. The latter is how an
        // ambiguity error can name a server without the extension.
        let prefixed = mcp_skills::parse_exposed_uri(uri)
            .filter(|(server, _)| router.has_server(server) && in_scope(server, self.allowed))
            .and_then(|(server, original)| {
                let settings = match skills_settings(router, &server) {
                    Some(settings) => settings,
                    None if kind == Kind::File
                        && (router.resource_server(&original) == Some(server.as_str())
                            || rows_serve(&router.server_resources(&server), &original, kind)) =>
                    {
                        Value::Null
                    }
                    None => return None,
                };
                Some(Origin {
                    server,
                    original,
                    settings,
                    raw: mcp_skills::uses_raw_form(uri),
                    prefixed: true,
                })
            });
        // Every scheme resolves the same way: each in-scope server that
        // declares the extension is asked, from what is known where that is
        // enough and its own answers where it is not. Knowing one server
        // serves an address is evidence it is there, never that it is alone.
        // The server a gateway address names is not asked about the same
        // address read literally once a fresh entry of its own shows it
        // serves the address it names: Toolport issued that address for that
        // file, and would have issued another for a literal one.
        let decided = prefixed
            .as_ref()
            .filter(|origin| self.known_to_serve(&origin.server, &origin.original, kind))
            .map(|origin| origin.server.clone());
        let ask = router.mcp_skills_servers(|server| {
            in_scope(server, self.allowed) && decided.as_deref() != Some(server)
        });
        if prefixed.is_none() && ask.is_empty() {
            return Resolution::Nothing;
        }
        let answers = self.answers(&ask, uri, kind);
        let mut owners: Vec<Origin> = Vec::new();
        let mut silent: Vec<String> = Vec::new();
        for ((server, settings), answer) in ask.iter().zip(&answers) {
            match answer {
                Answer::Serves => owners.push(Origin {
                    server: server.clone(),
                    original: uri.to_string(),
                    settings: settings.clone(),
                    raw: false,
                    prefixed: false,
                }),
                Answer::Silent => silent.push(server.clone()),
                Answer::Absent => {}
            }
        }
        // An address ordinary routing owns stays with its ordinary owner,
        // chosen exactly as without the extension. Only a server that answers
        // it serves the address as a skill file can contest it; a server that
        // does not answer never takes an address another server lists.
        if prefixed.is_none() && kind != Kind::Skill {
            if let Some(ordinary) = router
                .resource_server(uri)
                .filter(|server| in_scope(server, self.allowed))
            {
                return self.contest_ordinary(uri, ordinary, owners);
            }
        }
        // No skills origin serves or might serve the original address: it is
        // an ordinary resource, and the ordinary rules decide who owns it.
        if prefixed.is_none() && owners.is_empty() && silent.is_empty() {
            return Resolution::Nothing;
        }
        // A listed resource row shows a server serves the address too.
        if kind != Kind::Skill {
            for server in router.server_ids() {
                if in_scope(&server, self.allowed)
                    && !owners.iter().any(|owner| owner.server == server)
                    && rows_serve(&router.server_resources(&server), uri, kind)
                {
                    owners.push(Origin {
                        settings: skills_settings(router, &server).unwrap_or(Value::Null),
                        server,
                        original: uri.to_string(),
                        raw: false,
                        prefixed: false,
                    });
                }
            }
        }
        let address = |origin: &Origin| mcp_skills::expose_uri(&origin.server, &origin.original);
        match (prefixed, owners.len()) {
            (Some(origin), 0) => Resolution::One(origin),
            (Some(origin), _) => {
                let mut candidates = vec![mcp_skills::raw_uri(&origin.server, &origin.original)];
                candidates.extend(owners.iter().map(address));
                Resolution::Ambiguous(ambiguous(self.id.clone(), &candidates, &[]))
            }
            (None, 0) => Resolution::Nothing,
            (None, 1) if silent.is_empty() => Resolution::One(owners.remove(0)),
            (None, _) => {
                let candidates: Vec<String> = owners.iter().map(address).collect();
                let unverified: Vec<String> = silent
                    .iter()
                    .map(|server| mcp_skills::expose_uri(server, uri))
                    .collect();
                Resolution::Ambiguous(ambiguous(self.id.clone(), &candidates, &unverified))
            }
        }
    }

    /// Resolve an address ordinary routing gives to `ordinary`. It stays an
    /// ordinary read unless a declaring server answered that it serves it as
    /// a skill file: the ordinary owner itself makes it that skill file, and
    /// any other server makes it ambiguous, naming both.
    fn contest_ordinary(
        &self,
        uri: &str,
        ordinary: &str,
        mut claimants: Vec<Origin>,
    ) -> Resolution {
        let address = |origin: &Origin| mcp_skills::expose_uri(&origin.server, &origin.original);
        if claimants.iter().all(|claimant| claimant.server == ordinary) {
            return match claimants.pop() {
                Some(own) => Resolution::One(own),
                None => Resolution::Nothing,
            };
        }
        let mut candidates: Vec<String> = claimants.iter().map(address).collect();
        if !claimants.iter().any(|claimant| claimant.server == ordinary) {
            candidates.push(mcp_skills::expose_uri(ordinary, uri));
        }
        Resolution::Ambiguous(ambiguous(self.id.clone(), &candidates, &[]))
    }

    /// Resolve the request's `uri` for a skills method, or the error to send.
    fn resolve(&self, kind: Kind) -> Result<Origin, Value> {
        let Some(uri) = self.uri() else {
            return Err(error(
                self.id.clone(),
                -32602,
                "Toolport: params.uri is required",
            ));
        };
        match self.resolve_address(uri, kind) {
            Resolution::One(origin) if !origin.settings.is_null() => Ok(origin),
            Resolution::One(_) | Resolution::Nothing => Err(not_served(self.id.clone(), uri)),
            Resolution::Ambiguous(response) => Err(response),
        }
    }
}

/// `skills/list`, `skills/get` and `resources/directory/read`.
pub(super) fn handle(method: &str, request: SkillsRequest<'_>) -> Value {
    if declaration(request.router, request.allowed).is_none() {
        if PROMISED.with(std::cell::Cell::get) {
            return match method {
                "skills/list" => success(
                    request.id,
                    cacheable_for_upstream(
                        json!({ "skills": [] }),
                        mcp_skills::merged_listing_hint(None, true),
                        request.cache_scoped,
                    ),
                ),
                _ => not_served(request.id.clone(), request.uri().unwrap_or("")),
            };
        }
        return error(request.id, -32601, &format!("Method not found: {method}"));
    }
    match method {
        "skills/list" => list_skills(request),
        "skills/get" => get_skill(request),
        _ => read_directory(request),
    }
}

/// `_meta` key naming the servers a partial page is missing skills from.
const PARTIAL_KEY: &str = "app.toolport/partialListing";

/// `skills/list`, paginated across servers. Each client page is at most one
/// upstream page, so a large fleet is never fetched (or cut off) in one go:
/// the cursor Toolport issues carries the server and that server's own
/// cursor. Servers are visited in id order. A server that fails is skipped
/// and the page is marked partial; a server whose cursors repeat or cycle ends
/// its walk with a warning and a partial marker. There is no page, count or
/// time ceiling: each upstream page is one request under the server's own
/// timeout and the client's cancellation, and the client decides how far to
/// page.
/// What a `skills/list` cursor is bound to: the session it was issued in
/// (none for a stdio client or a sessionless modern request) and the
/// client's server scope.
fn cursor_binding(allowed: Option<&HashSet<String>>) -> String {
    let scope = allowed.map_or_else(
        || "*".to_string(),
        |allowed| {
            let mut ids: Vec<&str> = allowed.iter().map(String::as_str).collect();
            ids.sort_unstable();
            serde_json::to_string(&ids).unwrap_or_default()
        },
    );
    format!(
        "session={}\nscope={scope}",
        active_mcp_session().unwrap_or_default()
    )
}

fn list_skills(request: SkillsRequest<'_>) -> Value {
    let id = request.id.clone();
    let binding = cursor_binding(request.allowed);
    let refused = |reason: &str| {
        error(
            id.clone(),
            -32602,
            &format!("Toolport: {reason}; restart the listing without a cursor"),
        )
    };
    let cursor = match request.params().and_then(|params| params.get("cursor")) {
        None | Some(Value::Null) => mcp_skills::ListCursor {
            walk: mcp_skills::new_walk(),
            position: mcp_skills::ListPosition::Start,
        },
        Some(Value::String(cursor)) => match mcp_skills::ListCursor::decode(cursor, &binding) {
            Ok(cursor) => cursor,
            Err(mcp_skills::CursorError::Malformed) => {
                return refused("this is not a skills/list cursor Toolport issued")
            }
            Err(mcp_skills::CursorError::EarlierProcess) => {
                return refused("Toolport restarted since this skills/list cursor was issued")
            }
            Err(mcp_skills::CursorError::NotIssuedHere) => return refused(
                "this skills/list cursor was not issued to this client and scope, or was altered",
            ),
        },
        Some(_) => return refused("this is not a skills/list cursor Toolport issued"),
    };
    let walk = cursor.walk;
    let mut servers = request
        .router
        .mcp_skills_servers(|server| in_scope(server, request.allowed));
    servers.sort_by(|left, right| left.0.cmp(&right.0));
    let knowledge = request.router.mcp_skills_knowledge();
    let mut position = cursor.position;
    let mut skills = Vec::new();
    let mut hint: Option<CacheHint> = None;
    let mut missing: Vec<String> = Vec::new();
    loop {
        // The server to ask and its own cursor. A cursor naming a server that
        // is out of scope or gone continues after it, never at it.
        let (server, upstream_cursor) = match &position {
            mcp_skills::ListPosition::At { server, cursor }
                if servers.iter().any(|(candidate, _)| candidate == server) =>
            {
                (server.clone(), Some(cursor.clone()))
            }
            mcp_skills::ListPosition::Start => match servers.first() {
                Some((server, _)) => (server.clone(), None),
                None => break,
            },
            mcp_skills::ListPosition::At { server: after, .. }
            | mcp_skills::ListPosition::After(after) => {
                match servers.iter().find(|(candidate, _)| candidate > after) {
                    Some((server, _)) => (server.clone(), None),
                    None => {
                        position = mcp_skills::ListPosition::After(after.clone());
                        break;
                    }
                }
            }
        };
        let params = upstream_cursor
            .as_ref()
            .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
        let page = match request.forward(&server, "skills/list", params) {
            Ok(page) => page,
            Err(e) => {
                gtrace(&format!("skills/list: skipping '{server}': {e}"));
                missing.push(server.clone());
                position = mcp_skills::ListPosition::After(server);
                continue;
            }
        };
        let page_hint = CacheHint::from_result(&page);
        hint = Some(hint.map_or(page_hint, |current| current.merge(page_hint)));
        let entries = page
            .get("skills")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if page.get("skills").and_then(Value::as_array).is_none() {
            gtrace(&format!("skills/list: '{server}' returned no skills array"));
            missing.push(server.clone());
        }
        knowledge.record_listing(&server, &entries, &page_hint);
        for mut entry in entries {
            let Some(uri) = entry.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if !mcp_skills::first_listing(walk, &server, upstream_cursor.as_deref(), uri) {
                continue;
            }
            mcp_skills::expose_skill_entry(&server, &mut entry);
            skills.push(entry);
        }
        position = match page.get("nextCursor").and_then(Value::as_str) {
            Some(next)
                if mcp_skills::follow_cursor(walk, &server, upstream_cursor.as_deref(), next) =>
            {
                mcp_skills::ListPosition::At {
                    server: server.clone(),
                    cursor: next.to_string(),
                }
            }
            Some(_) => {
                eprintln!(
                    "toolport: MCP Skills server '{}' repeated a skills/list cursor; ending its listing here",
                    integrity::sanitize_wrapper_label(&server)
                );
                missing.push(server.clone());
                mcp_skills::ListPosition::After(server.clone())
            }
            None => mcp_skills::ListPosition::After(server.clone()),
        };
        // An empty final page moves straight on to the next server, so a
        // client page is empty only when a server itself paged emptily.
        let moved_on = matches!(position, mcp_skills::ListPosition::After(_));
        if !(skills.is_empty() && moved_on) {
            break;
        }
    }
    let more = match &position {
        mcp_skills::ListPosition::At { .. } => true,
        mcp_skills::ListPosition::After(after) => {
            servers.iter().any(|(candidate, _)| candidate > after)
        }
        mcp_skills::ListPosition::Start => false,
    };
    gtrace(&format!(
        "skills/list page -> {} skills{}{}",
        skills.len(),
        if more { ", more" } else { "" },
        if missing.is_empty() { "" } else { " (partial)" }
    ));
    let hint = mcp_skills::merged_listing_hint(hint, !missing.is_empty());
    let mut result = json!({ "skills": skills });
    if more {
        result["nextCursor"] = json!(mcp_skills::ListCursor { walk, position }.encode(&binding));
    }
    if !missing.is_empty() {
        result["_meta"] = json!({
            PARTIAL_KEY: {
                "servers": missing
                    .iter()
                    .map(|server| integrity::sanitize_wrapper_label(server))
                    .collect::<Vec<_>>()
            }
        });
    }
    success(
        id,
        cacheable_for_upstream(result, hint, request.cache_scoped),
    )
}

fn get_skill(request: SkillsRequest<'_>) -> Value {
    let id = request.id.clone();
    let origin = match request.resolve(Kind::Skill) {
        Ok(origin) => origin,
        Err(response) => return response,
    };
    let Origin {
        server,
        original,
        raw,
        ..
    } = origin;
    match request.forward(&server, "skills/get", json!({ "uri": original })) {
        Ok(result) => {
            let Some(mut skill) = result.get("skill").cloned().filter(Value::is_object) else {
                return downstream_error(id, &server, "skills/get result has no skill object");
            };
            let hint = CacheHint::from_result(&result);
            if skill.get("uri") == Some(&json!(original)) {
                request.router.mcp_skills_knowledge().record_get(
                    &server,
                    &original,
                    Some(&skill),
                    &hint,
                );
            }
            mcp_skills::expose_skill_entry_in(&server, &mut skill, raw);
            success(
                id,
                cacheable_for_upstream(json!({ "skill": skill }), hint, request.cache_scoped),
            )
        }
        Err(e) => downstream_error(id, &server, &e),
    }
}

fn read_directory(request: SkillsRequest<'_>) -> Value {
    let id = request.id.clone();
    let Origin {
        server,
        original,
        settings,
        raw,
        ..
    } = match request.resolve(Kind::Directory) {
        Ok(origin) => origin,
        Err(response) => return response,
    };
    if !mcp_skills::declares_directory_read(&settings) {
        // The owning server did not declare directoryRead, so for it this is
        // an unknown method, and it must not be called (extension rule).
        return error(id, -32601, "Method not found: resources/directory/read");
    }
    let mut params = json!({ "uri": original });
    if let Some(cursor) = request
        .params()
        .and_then(|params| params.get("cursor"))
        .filter(|cursor| !cursor.is_null())
    {
        // A directory cursor is the owning server's own token; the URI already
        // names the server, so it passes through unchanged.
        params["cursor"] = cursor.clone();
    }
    match request.forward(&server, "resources/directory/read", params) {
        Ok(mut result) => {
            let hint = CacheHint::from_result(&result);
            mcp_skills::expose_directory_result(&server, &mut result, raw);
            let mut out = json!({
                "resources": result.get("resources").cloned().unwrap_or_else(|| json!([]))
            });
            if let Some(cursor) = result.get("nextCursor").filter(|cursor| cursor.is_string()) {
                out["nextCursor"] = cursor.clone();
            }
            out["_meta"] = json!({
                mcp_skills::PROVENANCE_KEY: result["_meta"][mcp_skills::PROVENANCE_KEY].clone()
            });
            success(id, cacheable_for_upstream(out, hint, request.cache_scoped))
        }
        Err(e) => downstream_error(id, &server, &e),
    }
}

/// `resources/read` of an address in the skills namespace: one exactly one
/// in-scope origin serves. `None` when no such origin is known, so the
/// ordinary resource path (with its own scope guard) handles it.
///
/// A skill file whose bytes the skill's entry pins (its `SKILL.md`, or a
/// manifest file listed with a `digest`) is delivered verbatim, byte for
/// byte, so the digest and size its listing published stay true and the
/// skill loads. PII masking cannot rewrite those bytes, so it runs as a
/// detector: when masking is on and the file carries personal data, the
/// read records a security event naming the server, the file and the count,
/// and the result says so under `_meta["app.toolport/screening"]`.
/// Toolport-voice neutralization and content defense also run as detectors
/// on a copy: the read is refused (with an audit entry) when the file forges
/// Toolport's own voice or content defense would block it. Altered bytes are
/// never returned.
///
/// A dynamic skill's supporting files have no digest to keep true, so they
/// get the same PII masking and content defense as any resource from that
/// server, as does anything else at such an address.
pub(super) fn read_skill_file(request: SkillsRequest<'_>) -> Option<Value> {
    let uri = request.uri()?.to_string();
    let origin = match request.resolve_address(&uri, Kind::File) {
        Resolution::One(origin) => origin,
        Resolution::Nothing => return None,
        Resolution::Ambiguous(response) => return Some(response),
    };
    let file = if origin.settings.is_null() {
        None
    } else {
        request.skill_file(&origin)
    };
    Some(match file {
        Some(SkillFile::Pinned) => read_verbatim(&request, &uri, origin),
        Some(SkillFile::Generated) => read_ordinary(&request, origin, true),
        None => {
            let expose = origin.prefixed;
            read_ordinary(&request, origin, expose)
        }
    })
}

/// What kind of skill file an origin's address is.
enum SkillFile {
    /// The skill's `SKILL.md`, or a manifest file with a `digest`: the entry
    /// pins these exact bytes.
    Pinned,
    /// A file a dynamic skill generates, or a manifest file without a digest.
    Generated,
}

impl SkillsRequest<'_> {
    /// Whether `origin` is a skill file, and which kind, from the entry of
    /// the nearest skill that owns it.
    fn skill_file(&self, origin: &Origin) -> Option<SkillFile> {
        if self.answer(
            &origin.server,
            &origin.settings,
            &origin.original,
            Kind::File,
        ) != Answer::Serves
        {
            return None;
        }
        let knowledge = self.router.mcp_skills_knowledge();
        let pinned = mcp_skills::owning_skills(&origin.original, Kind::File)
            .into_iter()
            .find_map(
                |skill_md| match knowledge.lookup(&origin.server, &skill_md) {
                    Known::Skill(entry) => Some(
                        skill_md == origin.original
                            || mcp_skills::lists_with_digest(&entry, &origin.original),
                    ),
                    _ => None,
                },
            );
        // An entry that expired since the answer gets the defenses: nothing
        // pins the bytes any more.
        Some(if pinned == Some(true) {
            SkillFile::Pinned
        } else {
            SkillFile::Generated
        })
    }
}

fn read_verbatim(request: &SkillsRequest<'_>, uri: &str, origin: Origin) -> Value {
    let Origin {
        server,
        original,
        raw,
        ..
    } = origin;
    let id = request.id.clone();
    let mut result = match request.forward(&server, "resources/read", json!({ "uri": original })) {
        Ok(result) => result,
        Err(e) => return downstream_error(id, &server, &e),
    };
    // Each block is judged by its own address: only a block whose bytes
    // match the digest its skill's manifest lists for that address is
    // delivered byte for byte. Every other block, including one the server
    // added for some other address, gets the ordinary defenses.
    let blocks: Vec<Value> = result
        .get_mut("contents")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let pinned: Vec<bool> = blocks
        .iter()
        .map(|block| request.block_is_pinned(&server, block))
        .collect();
    let (verbatim, others): (Vec<_>, Vec<_>) = blocks
        .into_iter()
        .zip(pinned.iter().copied())
        .partition(|(_, pinned)| *pinned);
    let verbatim =
        json!({ "contents": verbatim.into_iter().map(|(block, _)| block).collect::<Vec<_>>() });
    let others: Vec<Value> = others.into_iter().map(|(block, _)| block).collect();
    if let Some(reason) = skill_file_refusal(request.reg, &server, &verbatim) {
        integrity::record_skill_file_refusal(&server, &original, reason);
        return error(
            id,
            -32603,
            &format!(
                "Toolport: refused skill file '{}' from server '{}': {reason}. Skill files are delivered unchanged or not at all.",
                integrity::sanitize_wrapper_label(uri),
                integrity::sanitize_wrapper_label(&server)
            ),
        );
    }
    let personal = personal_data_in(request.reg, &server, &verbatim);
    if !others.is_empty() || pinned.is_empty() {
        result["contents"] = Value::Array(others);
        if let Err(message) = defend_resource_result(
            request.router,
            request.reg,
            request.client,
            request.allowed,
            Some(&server),
            &original,
            &mut result,
        ) {
            return error(id, -32602, &message);
        }
    }
    // Put the blocks back in the order the server sent them.
    let mut defended = result
        .get_mut("contents")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default()
        .into_iter();
    let mut exact = match verbatim {
        Value::Object(mut object) => match object.remove("contents") {
            Some(Value::Array(blocks)) => blocks.into_iter(),
            _ => Vec::new().into_iter(),
        },
        _ => Vec::new().into_iter(),
    };
    let merged: Vec<Value> = pinned
        .iter()
        .filter_map(|pinned| {
            if *pinned {
                exact.next()
            } else {
                defended.next()
            }
        })
        .collect();
    if let Some(object) = result.as_object_mut() {
        object.insert("contents".to_string(), Value::Array(merged));
    }
    integrity::label_untrusted_result(&server, &mut result);
    mcp_skills::expose_read_result(&server, &mut result, raw);
    if personal > 0 {
        integrity::record_skill_file_pii(&server, &original, personal);
        if let Some(object) = result.as_object_mut() {
            let meta = object.entry("_meta").or_insert_with(|| json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(
                    "app.toolport/screening".to_string(),
                    json!({
                        "pii": {
                            "detected": personal,
                            "masked": false,
                            "reason": "skill file pinned by its digest, delivered byte for byte"
                        }
                    }),
                );
            }
        }
    }
    let hint = CacheHint::from_result(&result);
    success(
        id,
        cacheable_for_upstream(result, hint, request.cache_scoped),
    )
}

impl SkillsRequest<'_> {
    /// Whether the skill that owns `block`'s own address, as `server` last
    /// described it, pins exactly the bytes the block delivers. A manifest
    /// that lists a digest the bytes do not match (or one Toolport cannot
    /// check) is recorded as a finding.
    fn block_is_pinned(&self, server: &str, block: &Value) -> bool {
        let Some(address) = block.get("uri").and_then(Value::as_str) else {
            return false;
        };
        let knowledge = self.router.mcp_skills_knowledge();
        let entry = mcp_skills::owning_skills(address, Kind::File)
            .into_iter()
            .find_map(|skill_md| match knowledge.lookup(server, &skill_md) {
                Known::Skill(entry) => Some(entry),
                _ => None,
            });
        let Some(entry) = entry else {
            return false;
        };
        match mcp_skills::verify_pinned_block(&entry, block) {
            Ok(()) => true,
            Err(failure) => {
                if failure.is_finding() {
                    integrity::record_skill_file_digest_mismatch(server, address, failure.reason());
                }
                false
            }
        }
    }
}

/// How many personal data values PII masking would have replaced in a
/// pinned skill file, when masking is on. Counted on a copy with a throwaway
/// map, so the session's pseudonyms are untouched.
fn personal_data_in(reg: &Registry, server: &str, result: &Value) -> usize {
    if !reg.pii_redaction_effective() {
        return 0;
    }
    let mut probe = result.clone();
    let mut map = pii::SessionMap::new();
    pii::pseudonymize_result(&mut map, &pii_origin_id(server), &mut probe).replaced
}

/// A resource at a skills-namespace address read from its origin with the
/// ordinary defenses: an ordinary resource, or a generated skill file. Its
/// block addresses take the gateway form when `expose` is set (a gateway
/// address, or a skill file, whose listing used that form) and stay the
/// original otherwise.
fn read_ordinary(request: &SkillsRequest<'_>, origin: Origin, expose: bool) -> Value {
    let Origin {
        server,
        original,
        raw,
        ..
    } = origin;
    let id = request.id.clone();
    let mrtr = MrtrRequest::from_params(request.params());
    let client_meta = request.client_meta();
    let (_progress_route, relay_owned) = prepare_progress(client_meta.as_ref(), &server);
    let client_meta = relay_owned.or(client_meta);
    let read = prepare_dispatch(
        request.router,
        request.live_router,
        DispatchTarget::Server(&server),
        request.cancel.as_ref(),
        !mrtr.is_empty(),
    )
    .and_then(|()| {
        request.router.read_resource_on_server(
            &server,
            &original,
            request.cancel.clone(),
            client_meta.as_ref(),
            (!mrtr.is_empty()).then_some(&mrtr),
        )
    });
    let mut result = match read {
        Ok(result) => result,
        Err(e) => return downstream_error(id, &server, &e),
    };
    if let Err(message) = defend_resource_result(
        request.router,
        request.reg,
        request.client,
        request.allowed,
        Some(&server),
        &original,
        &mut result,
    ) {
        return error(id, -32602, &message);
    }
    if expose {
        mcp_skills::expose_read_result(&server, &mut result, raw);
    }
    let hint = CacheHint::from_result(&result);
    success(
        id,
        cacheable_for_upstream(result, hint, request.cache_scoped),
    )
}

/// Why a skill file read must be refused, if it must. Runs the detectors on a
/// copy; the caller delivers the untouched original otherwise.
fn skill_file_refusal(reg: &Registry, server: &str, result: &Value) -> Option<&'static str> {
    let delivered = mcp_skills::content_bytes(result);
    let mut probe = result.clone();
    integrity::neutralize_untrusted_result(&mut probe);
    if mcp_skills::content_bytes(&probe) != delivered {
        return Some("it contains text forging Toolport's own voice");
    }
    if reg.content_defense_effective() || reg.block_on_injection_effective() {
        let block = reg.should_block_injection_for(server);
        let mut probe = result.clone();
        let label = integrity::sanitize_wrapper_label(server);
        if integrity::defend_content(&label, "resource", &mut probe, block).is_some() {
            return Some("content defense blocked it as a high-confidence injection");
        }
    }
    None
}

/// `resources/subscribe` and `resources/unsubscribe` (and each address of a
/// 2026-07-28 `subscriptions/listen`): the origin a skills address names, as
/// (server, the address that server uses). `Ok(None)` when no skills origin
/// is known, so the ordinary resource rules apply; `Err` is the ambiguity
/// response.
pub(super) fn subscription_origin(
    request: SkillsRequest<'_>,
) -> Result<Option<(String, String)>, Value> {
    let Some(uri) = request.uri() else {
        return Ok(None);
    };
    match request.resolve_address(uri, Kind::File) {
        Resolution::One(origin) => Ok(Some((origin.server, origin.original))),
        Resolution::Nothing => Ok(None),
        Resolution::Ambiguous(response) => Err(response),
    }
}

/// Whether `server` publishes `uri` as a resource template or a resource.
fn publishes(router: &Router, server: &str, uri: &str) -> bool {
    router
        .server_resource_templates(server)
        .iter()
        .any(|row| row.get("uriTemplate").and_then(Value::as_str) == Some(uri))
        || router
            .server_resources(server)
            .iter()
            .any(|row| row.get("uri").and_then(Value::as_str) == Some(uri))
}

/// `completion/complete` on a `ref/resource` in the skills namespace: the
/// owning server, the params with the address it uses, and whether the
/// client used a gateway address. `None` when the reference is not a skills
/// address, so the ordinary completion routing applies. A gateway address
/// that another in-scope server also publishes literally, or an original
/// address several servers publish, is ambiguous.
pub(super) fn completion_target(
    router: &Router,
    allowed: Option<&HashSet<String>>,
    params: &Value,
) -> Option<Result<(String, Value, bool), String>> {
    let reference = params.get("ref")?;
    if reference.get("type").and_then(Value::as_str) != Some("ref/resource") {
        return None;
    }
    let uri = reference.get("uri").and_then(Value::as_str)?;
    if !is_skill_scheme(uri) {
        return None;
    }
    let literal: Vec<String> = router
        .server_ids()
        .into_iter()
        .filter(|server| in_scope(server, allowed) && publishes(router, server, uri))
        .collect();
    let prefixed = mcp_skills::parse_exposed_uri(uri).filter(|(server, original)| {
        router.has_server(server)
            && in_scope(server, allowed)
            && publishes(router, server, original)
    });
    let forward = |original: &str| {
        let mut forwarded = params.clone();
        forwarded["ref"]["uri"] = json!(original);
        forwarded
    };
    let several = || {
        let mut candidates: Vec<String> = Vec::new();
        if let Some((server, original)) = &prefixed {
            candidates.push(mcp_skills::raw_uri(server, original));
        }
        candidates.extend(
            literal
                .iter()
                .map(|server| mcp_skills::expose_uri(server, uri)),
        );
        Err(format!(
            "several servers publish this address; use one of: {}",
            candidates
                .iter()
                .map(|candidate| integrity::sanitize_wrapper_label(candidate))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    };
    match (&prefixed, literal.as_slice()) {
        (Some((server, original)), []) => Some(Ok((server.clone(), forward(original), true))),
        (Some(_), _) => Some(several()),
        (None, [server]) => Some(Ok((server.clone(), forward(uri), false))),
        (None, []) => None,
        (None, _) => Some(several()),
    }
}

/// Completion values that are skill addresses of `server`, in gateway form,
/// for a client that completed a gateway address.
pub(super) fn expose_completion(server: &str, result: &mut Value) {
    if let Some(values) = result
        .pointer_mut("/completion/values")
        .and_then(Value::as_array_mut)
    {
        for value in values {
            if let Some(text) = value.as_str().filter(|text| is_skill_scheme(text)) {
                *value = json!(mcp_skills::expose_uri(server, text));
            }
        }
    }
}
