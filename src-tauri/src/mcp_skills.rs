//! MCP Skills extension passthrough (`io.modelcontextprotocol/skills`).
//!
//! Not the desktop "Skills" page (`skills.rs`, the client SKILL.md inventory).
//! This module holds the pure parts of relaying the MCP extension: the server
//! id codec used to namespace `skill://` URIs, entry and result rewriting, and
//! the bounded `skills/list` page walk. The gateway owns scope checks and
//! dispatch.
//!
//! A skill's identity is the pair (server, uri), so two servers may both serve
//! `skill://refunds/SKILL.md`. Toolport exposes every skill address from a
//! server that declares the extension under that server:
//! `skill://<encoded server id>/<original authority and path>` for a
//! `skill://` address, and `skill://<encoded server id>.raw/<original>` for
//! any other scheme or spelling. The server id travels in the URI itself, so
//! routing needs no reverse map and survives a restart. The final path segment
//! still equals the skill name, so the rewritten URI keeps the extension's
//! `<prefix>/<name>/SKILL.md` shape. File bytes are never rewritten, so
//! manifest digests and sizes stay true.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::downstream::CacheHint;

/// The extension identifier, in server capabilities `extensions`.
pub const EXTENSION: &str = "io.modelcontextprotocol/skills";

/// The scheme of every client-facing skill address.
pub const SKILL_SCHEME: &str = "skill://";

/// TTL ceiling for a listing that is missing some server's skills.
pub const PARTIAL_LISTING_TTL_MS: u64 = 5_000;

/// Provenance key, under Toolport's own `_meta` prefix as the extension asks.
pub const PROVENANCE_KEY: &str = "app.toolport/provenance";

/// The skills declaration a legacy `initialize` carried, as the only entry of
/// an extensions map. Other extension ids are deliberately not recorded: their
/// legacy negotiation is initialize-scoped and cannot be bridged.
pub fn legacy_declaration(capabilities: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(settings) = capabilities
        .and_then(|caps| caps.get("extensions"))
        .and_then(|extensions| extensions.get(EXTENSION))
        .filter(|settings| settings.is_object())
    {
        out.insert(EXTENSION.to_string(), settings.clone());
    }
    out
}

/// Whether a declaration enables `resources/directory/read`.
pub fn declares_directory_read(settings: &Value) -> bool {
    settings.get("directoryRead") == Some(&Value::Bool(true))
}

/// What Toolport advertises for a set of server declarations: `{}` when any
/// server declares the extension, with `directoryRead: true` when any of them
/// does. Directory reads are routed per server, and a server without the
/// setting answers them with method-not-found, so a mixed fleet keeps the id.
pub fn aggregate_declaration<'a>(
    declarations: impl IntoIterator<Item = &'a Value>,
) -> Option<Value> {
    let mut any = false;
    let mut directory_read = false;
    for settings in declarations {
        any = true;
        directory_read |= declares_directory_read(settings);
    }
    any.then(|| {
        if directory_read {
            json!({ "directoryRead": true })
        } else {
            json!({})
        }
    })
}

fn passes_through(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
}

/// Encode a Toolport server id as a URI authority.
///
/// Lowercase letters, digits and `-` pass through; every other byte becomes
/// `_` plus two lowercase hex digits. The output is a valid RFC 3986 reg-name,
/// contains no uppercase (a client that case-folds the authority changes
/// nothing), never contains `.` (which [`RAW_MARK`] uses), and the mapping is
/// injective because `_` only ever starts an escape. The empty id has the
/// empty authority.
pub fn encode_server_id(server_id: &str) -> String {
    let mut out = String::with_capacity(server_id.len());
    for &byte in server_id.as_bytes() {
        if passes_through(byte) {
            out.push(byte as char);
        } else {
            out.push('_');
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// Inverse of [`encode_server_id`]. Accepts only the canonical encoding, so
/// each server id has exactly one authority form and nothing else decodes:
/// no uppercase, no percent-encoding, no userinfo, port or non-ASCII.
pub fn decode_server_id(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if passes_through(byte) {
            out.push(byte);
            i += 1;
            continue;
        }
        if byte != b'_' {
            return None;
        }
        let hex = bytes.get(i + 1..i + 3)?;
        if !hex
            .iter()
            .all(|h| h.is_ascii_digit() || (b'a'..=b'f').contains(h))
        {
            return None;
        }
        let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
        if passes_through(value) {
            return None;
        }
        out.push(value);
        i += 3;
    }
    String::from_utf8(out).ok()
}

/// Authority suffix of the raw form: everything after the authority's `/` is
/// the server's original URI, verbatim. Used for any skill URI that does not
/// start with exactly `skill://` (another scheme such as `github://`, the
/// scheme in another case, `skill:/x`, leading whitespace), so every address a
/// server publishes gets a client-facing form under that server, and the
/// original comes back byte for byte.
pub const RAW_MARK: &str = ".raw";

/// Whether `uri` uses the `skill` scheme in any spelling: `skill://`,
/// `SKILL://`, `skill:/x` or `skill:x`. Schemes are case-insensitive (RFC 3986
/// section 3.1), so every spelling is namespaced the same way.
pub fn is_skill_scheme(uri: &str) -> bool {
    uri.get(..6)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("skill:"))
}

/// The client-facing form of a server's skill address. Total: every string,
/// whatever its scheme or spelling, gets an address under `server_id` that
/// [`parse_exposed_uri`] maps back to exactly `(server_id, uri)`.
///
/// - `skill://<rest>` becomes `skill://<encoded id>/<rest>`.
/// - Anything else becomes `skill://<encoded id>.raw/<uri verbatim>`, so
///   `github://o/r/x/SKILL.md` is `skill://docs.raw/github://o/r/x/SKILL.md`.
///   The skill name stays the segment before `SKILL.md` and relative references
///   resolve inside the skill.
///
/// The scheme Toolport writes is always lowercase `skill://`.
pub fn expose_uri(server_id: &str, uri: &str) -> String {
    let authority = encode_server_id(server_id);
    match uri.strip_prefix(SKILL_SCHEME) {
        Some(rest) => format!("{SKILL_SCHEME}{authority}/{rest}"),
        None => raw_uri(server_id, uri),
    }
}

/// The raw spelling of `(server_id, uri)`, also for a canonical `skill://`
/// original. [`expose_uri`] uses it only for non-canonical originals; for a
/// canonical one it is an alternative address, listed when the canonical
/// gateway address is ambiguous with another server's original address.
pub fn raw_uri(server_id: &str, uri: &str) -> String {
    format!(
        "{SKILL_SCHEME}{}{RAW_MARK}/{uri}",
        encode_server_id(server_id)
    )
}

/// [`expose_uri`], or [`raw_uri`] when `raw`: a result for a request made
/// with the raw spelling keeps that spelling, so its links stay unambiguous.
pub fn expose_uri_in(server_id: &str, uri: &str, raw: bool) -> String {
    if raw {
        raw_uri(server_id, uri)
    } else {
        expose_uri(server_id, uri)
    }
}

/// Whether a client-facing address uses the raw spelling.
pub fn uses_raw_form(uri: &str) -> bool {
    uri.get(SKILL_SCHEME.len()..)
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(authority, _)| authority.ends_with(RAW_MARK))
        && parse_exposed_uri(uri).is_some()
}

/// Split a client-facing `skill://` URI into (server id, original URI). The
/// scheme matches case-insensitively, as URI schemes do; the authority must
/// be the canonical encoding of a server id, optionally followed by
/// [`RAW_MARK`]. `None` when the URI is not one Toolport could have produced.
/// The caller must still check the server against the request's scope before
/// contacting it.
pub fn parse_exposed_uri(uri: &str) -> Option<(String, String)> {
    let scheme_len = SKILL_SCHEME.len();
    let scheme = uri.get(..scheme_len)?;
    if !scheme.eq_ignore_ascii_case(SKILL_SCHEME) {
        return None;
    }
    let (authority, tail) = uri[scheme_len..].split_once('/')?;
    let (encoded, raw) = match authority.split_once('.') {
        None => (authority, false),
        Some((encoded, mark)) if mark == &RAW_MARK[1..] => (encoded, true),
        Some(_) => return None,
    };
    let server = decode_server_id(encoded)?;
    let original = if raw {
        tail.to_string()
    } else {
        format!("{SKILL_SCHEME}{tail}")
    };
    Some((server, original))
}

fn provenance(server_id: &str) -> Value {
    json!({
        "trust": "untrusted",
        "source": "downstream",
        "server": crate::integrity::sanitize_wrapper_label(server_id),
    })
}

fn add_provenance(server_id: &str, object: &mut Map<String, Value>) {
    let meta = object.entry("_meta").or_insert_with(|| json!({}));
    if !meta.is_object() {
        *meta = json!({});
    }
    meta[PROVENANCE_KEY] = provenance(server_id);
}

fn rewrite_uri_field(server_id: &str, object: &mut Map<String, Value>, raw: bool) {
    if let Some(Value::String(uri)) = object.get_mut("uri") {
        *uri = expose_uri_in(server_id, uri, raw);
    }
}

/// Rewrite one `Skill` entry for the client: namespace its `uri` and every
/// `resources[].uri`, neutralize forged Toolport voice in model-visible
/// frontmatter strings (except `name`, as tool names are skipped), and add
/// provenance. Digests, sizes and `"dynamic"` are left alone.
pub fn expose_skill_entry(server_id: &str, entry: &mut Value) {
    expose_skill_entry_in(server_id, entry, false);
}

/// [`expose_skill_entry`] with the raw spelling when `raw`.
pub fn expose_skill_entry_in(server_id: &str, entry: &mut Value, raw: bool) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    rewrite_uri_field(server_id, object, raw);
    if let Some(resources) = object.get_mut("resources").and_then(Value::as_array_mut) {
        for resource in resources {
            if let Some(resource) = resource.as_object_mut() {
                rewrite_uri_field(server_id, resource, raw);
            }
        }
    }
    if let Some(frontmatter) = object.get_mut("frontmatter").and_then(Value::as_object_mut) {
        let name = frontmatter.remove("name");
        let mut rest = Value::Object(std::mem::take(frontmatter));
        crate::integrity::neutralize_value_strings(&mut rest);
        if let Value::Object(rest) = rest {
            *frontmatter = rest;
        }
        if let Some(name) = name {
            frontmatter.insert("name".to_string(), name);
        }
    }
    add_provenance(server_id, object);
}

/// Rewrite a `resources/directory/read` result: namespace each child's URI and
/// neutralize its model-visible strings, keeping `uri` itself byte-exact.
pub fn expose_directory_result(server_id: &str, result: &mut Value, raw: bool) {
    if let Some(resources) = result.get_mut("resources").and_then(Value::as_array_mut) {
        for resource in resources {
            let Some(object) = resource.as_object_mut() else {
                continue;
            };
            let uri = object.remove("uri");
            let mut rest = Value::Object(std::mem::take(object));
            crate::integrity::neutralize_value_strings(&mut rest);
            if let Value::Object(rest) = rest {
                *object = rest;
            }
            if let Some(uri) = uri {
                object.insert("uri".to_string(), uri);
            }
            rewrite_uri_field(server_id, object, raw);
        }
    }
    if let Some(object) = result.as_object_mut() {
        add_provenance(server_id, object);
    }
}

/// Namespace `contents[].uri` in a `resources/read` result. Content bytes
/// (`text`, `blob`) are not touched.
pub fn expose_read_result(server_id: &str, result: &mut Value, raw: bool) {
    if let Some(contents) = result.get_mut("contents").and_then(Value::as_array_mut) {
        for block in contents {
            if let Some(object) = block.as_object_mut() {
                rewrite_uri_field(server_id, object, raw);
            }
        }
    }
}

/// The delivered bytes of a `resources/read` result: each block's `text` or
/// `blob`, in order. A skill file is delivered verbatim or not at all, so the
/// gateway compares this before and after each transform it would apply.
pub fn content_bytes(result: &Value) -> Vec<(Option<String>, Option<String>)> {
    result
        .get("contents")
        .and_then(Value::as_array)
        .map(|contents| {
            contents
                .iter()
                .map(|block| {
                    (
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        block
                            .get("blob")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a request on an address asks for, which decides what shows a server
/// serves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// `resources/read` (and subscriptions): a file of some skill.
    File,
    /// `skills/get`: the address is a skill's `SKILL.md`.
    Skill,
    /// `resources/directory/read`: a directory inside some skill.
    Directory,
}

/// Fallback freshness for what Toolport learned about a server when the
/// server gave no TTL of its own (a probe that failed with an error, or a
/// result without `ttlMs`). Matches the partial listing cap.
pub const DEFAULT_KNOWLEDGE_TTL: Duration = Duration::from_millis(PARTIAL_LISTING_TTL_MS);

/// What Toolport currently knows about a server's skills: entries from the
/// listing pages clients fetched and from `skills/get`, addresses the server
/// said it does not serve as a skill, and directory reads it answered. Each
/// fact expires with the TTL the server gave it. A listing never proves
/// absence (the extension allows partial listings), so only a server's own
/// answer for one address does.
#[derive(Default)]
pub struct SkillsKnowledge {
    servers: Mutex<HashMap<String, ServerKnowledge>>,
    /// `(server, probe key)` -> the one request asking it right now, which
    /// every other request asking the same thing waits on.
    probes: Mutex<HashMap<(String, String), Arc<ProbeGate>>>,
    /// Probes in flight per server, at most [`MAX_PROBES_PER_SERVER`].
    permits: Mutex<HashMap<String, usize>>,
    permit_freed: Condvar,
}

/// Ownership probes one server answers at once, across every request. A
/// deep address asks about each ancestor in turn; many clients at once must
/// not turn that into a flood on one server.
pub const MAX_PROBES_PER_SERVER: usize = 4;

/// How often a request parked on another's probe, or on a probe permit,
/// rechecks its own cancellation.
const PROBE_WAIT_POLL: Duration = Duration::from_millis(25);

/// The outcome of one ownership probe.
#[derive(Clone, Debug, PartialEq)]
pub enum Probed {
    /// The server serves a skill at the `SKILL.md` asked about; its entry.
    Skill(Value),
    /// The server answered that it serves no skill there.
    NoSkill,
    /// The server answered a directory read for the address, or refused it.
    Directory(bool),
    /// The server could not be asked (transport failure).
    Silent,
    /// The asking request was cancelled before an answer came.
    Cancelled,
}

#[derive(Default)]
struct ProbeGate {
    done: Mutex<Option<Probed>>,
    finished: Condvar,
}

impl ProbeGate {
    fn finish(&self, outcome: Probed) {
        let mut done = self
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if done.is_none() {
            *done = Some(outcome);
        }
        self.finished.notify_all();
    }

    /// The leader's outcome, or `None` when `cancelled` fires first.
    fn wait(&self, cancelled: &dyn Fn() -> bool) -> Option<Probed> {
        let mut done = self
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(outcome) = done.as_ref() {
                return Some(outcome.clone());
            }
            if cancelled() {
                return None;
            }
            done = self
                .finished
                .wait_timeout(done, PROBE_WAIT_POLL)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

/// Releases a leader's probe: finishes its gate (as cancelled, if it never
/// finished, so a panic cannot park the others) and forgets it.
struct LeadProbe<'a> {
    knowledge: &'a SkillsKnowledge,
    key: (String, String),
    gate: Arc<ProbeGate>,
}

impl Drop for LeadProbe<'_> {
    fn drop(&mut self) {
        self.gate.finish(Probed::Cancelled);
        let mut probes = self
            .knowledge
            .probes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if probes
            .get(&self.key)
            .is_some_and(|gate| Arc::ptr_eq(gate, &self.gate))
        {
            probes.remove(&self.key);
        }
    }
}

/// One of a server's [`MAX_PROBES_PER_SERVER`] probe slots.
struct ProbePermit<'a> {
    knowledge: &'a SkillsKnowledge,
    server: String,
}

impl Drop for ProbePermit<'_> {
    fn drop(&mut self) {
        let mut permits = self
            .knowledge
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(used) = permits.get_mut(&self.server) {
            *used = used.saturating_sub(1);
            if *used == 0 {
                permits.remove(&self.server);
            }
        }
        self.knowledge.permit_freed.notify_all();
    }
}

/// Whether the `SKILL.md` address `skill_md` could name a skill: the
/// directory it sits in carries a valid skill name (the extension requires
/// a skill's directory to be named after it, under the Agent Skills naming
/// rules: 1 to 64 lowercase letters, digits and hyphens, not starting or
/// ending with a hyphen). Only such ancestors are worth asking a server
/// about when resolving who owns a file.
pub fn could_be_skill_root(skill_md: &str) -> bool {
    let Some(root) = skill_md.strip_suffix("/SKILL.md") else {
        return false;
    };
    let name = match root.rfind('/') {
        Some(slash) => &root[slash + 1..],
        None => root.rsplit(':').next().unwrap_or(root),
    };
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[derive(Default)]
struct ServerKnowledge {
    /// Skill `uri` (original address) -> (entry, expiry).
    skills: HashMap<String, (Value, Instant)>,
    /// `SKILL.md` addresses the server answered `skills/get` for with an error.
    absent: HashMap<String, Instant>,
    /// Directory address -> (whether the server answered a directory read).
    directories: HashMap<String, (bool, Instant)>,
    /// The freshness of the server's latest listing page, used for facts that
    /// carry no TTL of their own.
    listing_ttl: Option<Duration>,
    /// Until when the server counts as not answering, and on which
    /// connection it stopped answering.
    silent: Option<(Option<u64>, Instant)>,
}

/// How long a server that did not answer an ownership question is taken to
/// be silent before it is asked again, unless it connects again sooner.
pub const SILENCE_TTL: Duration = Duration::from_secs(10);

/// What is known about a `SKILL.md` address on one server.
#[derive(Clone, Debug, PartialEq)]
pub enum Known {
    /// The server serves a skill there; its entry.
    Skill(Value),
    /// The server answered that it serves no skill there.
    NoSkill,
    /// Not known: the server has to be asked.
    Unknown,
}

fn ttl_of(hint: &CacheHint) -> Option<Duration> {
    let ttl = hint.remaining_ttl_ms();
    (ttl > 0).then(|| Duration::from_millis(ttl))
}

impl SkillsKnowledge {
    /// Ask `server` the probe `key` once, however many requests want the
    /// answer at the same moment: the first runs `run` (holding one of the
    /// server's probe slots) and the rest wait for its outcome. `known`
    /// answers from what is already known, rechecked before asking. A
    /// leader that was cancelled hands its waiters nothing, so one of them
    /// asks instead. `cancelled` is this request's own cancellation.
    pub fn probe_once(
        &self,
        server: &str,
        key: &str,
        cancelled: &dyn Fn() -> bool,
        known: &dyn Fn() -> Option<Probed>,
        run: impl FnOnce() -> Probed,
    ) -> Probed {
        let key = (server.to_string(), key.to_string());
        let mut run = Some(run);
        loop {
            if let Some(outcome) = known() {
                return outcome;
            }
            let (gate, lead) = {
                let mut probes = self
                    .probes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match probes.get(&key) {
                    Some(gate) => (Arc::clone(gate), false),
                    None => {
                        let gate = Arc::new(ProbeGate::default());
                        probes.insert(key.clone(), Arc::clone(&gate));
                        (gate, true)
                    }
                }
            };
            if !lead {
                match gate.wait(cancelled) {
                    None => return Probed::Cancelled,
                    Some(Probed::Cancelled) => continue,
                    Some(outcome) => return outcome,
                }
            }
            let lead = LeadProbe {
                knowledge: self,
                key: key.clone(),
                gate: Arc::clone(&gate),
            };
            // The previous leader may have answered between the check above
            // and taking the lead.
            if let Some(outcome) = known() {
                gate.finish(outcome.clone());
                return outcome;
            }
            let outcome = match self.probe_permit(server, cancelled) {
                Some(_permit) => {
                    let run = run.take().expect("a request leads a probe once");
                    match run() {
                        Probed::Silent if cancelled() => Probed::Cancelled,
                        outcome => outcome,
                    }
                }
                None => Probed::Cancelled,
            };
            gate.finish(outcome.clone());
            drop(lead);
            return outcome;
        }
    }

    /// One of `server`'s probe slots, waiting for one to free up. `None`
    /// when the request is cancelled while it waits.
    fn probe_permit(&self, server: &str, cancelled: &dyn Fn() -> bool) -> Option<ProbePermit<'_>> {
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let used = permits.entry(server.to_string()).or_default();
            if *used < MAX_PROBES_PER_SERVER {
                *used += 1;
                return Some(ProbePermit {
                    knowledge: self,
                    server: server.to_string(),
                });
            }
            if cancelled() {
                return None;
            }
            permits = self
                .permit_freed
                .wait_timeout(permits, PROBE_WAIT_POLL)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn with<T>(&self, server: &str, f: impl FnOnce(&mut ServerKnowledge, Instant) -> T) -> T {
        let mut servers = self
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let knowledge = servers.entry(server.to_string()).or_default();
        let now = Instant::now();
        knowledge.skills.retain(|_, (_, expiry)| *expiry > now);
        knowledge.absent.retain(|_, expiry| *expiry > now);
        knowledge.directories.retain(|_, (_, expiry)| *expiry > now);
        if knowledge.silent.is_some_and(|(_, until)| until <= now) {
            knowledge.silent = None;
        }
        f(knowledge, now)
    }

    /// Remember that `server`, on its connection `generation`, did not
    /// answer, so the next questions do not each wait out its timeout.
    pub fn record_silence(&self, server: &str, generation: Option<u64>) {
        self.with(server, |knowledge, now| {
            knowledge.silent = Some((generation, now + SILENCE_TTL));
        });
    }

    /// Whether `server` did not answer recently on the same connection. A
    /// new connection, or any answer since, ends it.
    pub fn is_silent(&self, server: &str, generation: Option<u64>) -> bool {
        self.with(server, |knowledge, _| {
            knowledge
                .silent
                .is_some_and(|(silent_on, _)| silent_on == generation)
        })
    }

    /// Record one listing page's entries (original addresses) for `server`.
    pub fn record_listing(&self, server: &str, entries: &[Value], hint: &CacheHint) {
        let ttl = ttl_of(hint);
        self.with(server, |knowledge, now| {
            knowledge.listing_ttl = ttl;
            knowledge.silent = None;
            // A page without a TTL is stale at once; it still shows, for the
            // short fallback window, which skills the server just named.
            let ttl = ttl.unwrap_or(DEFAULT_KNOWLEDGE_TTL);
            for entry in entries {
                if let Some(uri) = entry.get("uri").and_then(Value::as_str) {
                    knowledge.absent.remove(uri);
                    knowledge
                        .skills
                        .insert(uri.to_string(), (entry.clone(), now + ttl));
                }
            }
        });
    }

    /// Record a `skills/get` answer: the entry, or `None` when the server
    /// answered with an error.
    pub fn record_get(&self, server: &str, uri: &str, entry: Option<&Value>, hint: &CacheHint) {
        let ttl = ttl_of(hint);
        self.with(server, |knowledge, now| {
            knowledge.silent = None;
            let ttl = ttl
                .or(knowledge.listing_ttl)
                .unwrap_or(DEFAULT_KNOWLEDGE_TTL);
            match entry {
                Some(entry) => {
                    knowledge.absent.remove(uri);
                    knowledge
                        .skills
                        .insert(uri.to_string(), (entry.clone(), now + ttl));
                }
                None => {
                    knowledge.skills.remove(uri);
                    knowledge.absent.insert(uri.to_string(), now + ttl);
                }
            }
        });
    }

    /// Record whether `server` answered a directory read of `uri`.
    pub fn record_directory(&self, server: &str, uri: &str, served: bool, hint: &CacheHint) {
        let ttl = ttl_of(hint);
        self.with(server, |knowledge, now| {
            knowledge.silent = None;
            let ttl = ttl
                .or(knowledge.listing_ttl)
                .unwrap_or(DEFAULT_KNOWLEDGE_TTL);
            knowledge
                .directories
                .insert(uri.to_string(), (served, now + ttl));
        });
    }

    pub fn directory(&self, server: &str, uri: &str) -> Option<bool> {
        self.with(server, |knowledge, _| {
            knowledge.directories.get(uri).map(|(served, _)| *served)
        })
    }

    /// A known skill whose `uri` is `uri`.
    pub fn skill(&self, server: &str, uri: &str) -> Option<Value> {
        self.with(server, |knowledge, _| {
            knowledge.skills.get(uri).map(|(entry, _)| entry.clone())
        })
    }

    /// What is known about the skill at the `SKILL.md` address `skill_md`.
    pub fn lookup(&self, server: &str, skill_md: &str) -> Known {
        self.with(server, |knowledge, _| {
            if let Some((entry, _)) = knowledge.skills.get(skill_md) {
                Known::Skill(entry.clone())
            } else if knowledge.absent.contains_key(skill_md) {
                Known::NoSkill
            } else {
                Known::Unknown
            }
        })
    }
}

/// The file addresses of an entry's array manifest. `None` for `"dynamic"`.
fn manifest(entry: &Value) -> Option<Vec<&str>> {
    entry
        .get("resources")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.get("uri").and_then(Value::as_str))
                .collect()
        })
}

/// Whether an entry's array manifest lists `uri` with a `digest`, so the
/// entry pins that file's bytes.
pub fn lists_with_digest(entry: &Value, uri: &str) -> bool {
    entry
        .get("resources")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files.iter().any(|file| {
                file.get("uri").and_then(Value::as_str) == Some(uri)
                    && file.get("digest").and_then(Value::as_str).is_some()
            })
        })
}

/// The digest algorithms the extension defines for manifest files. The
/// specification has one, `sha256:` followed by 64 lowercase hex digits, and
/// Toolport verifies it.
pub const DIGEST_ALGORITHMS: &[&str] = &["sha256"];

/// The manifest row for `uri` in an entry's array manifest.
fn manifest_row<'a>(entry: &'a Value, uri: &str) -> Option<&'a Value> {
    entry
        .get("resources")
        .and_then(Value::as_array)?
        .iter()
        .find(|file| file.get("uri").and_then(Value::as_str) == Some(uri))
}

/// Why one delivered content block cannot be delivered byte for byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinFailure {
    /// The manifest lists no digest for the block's address, so nothing pins it.
    Unpinned,
    /// The listed digest is not `algorithm:value`, or its value is malformed.
    MalformedDigest,
    /// The listed digest uses an algorithm the extension does not define.
    UnsupportedDigest,
    /// The listed size is not a non-negative integer.
    MalformedSize,
    /// The block carries no text or blob, or its blob is not base64.
    Undecodable,
    /// The delivered bytes do not hash to the listed digest.
    DigestMismatch,
    /// The delivered bytes are not the listed size.
    SizeMismatch,
}

impl PinFailure {
    /// Whether the manifest claimed to pin the block, so the failure is a
    /// finding worth recording rather than an ordinary unpinned file.
    pub fn is_finding(self) -> bool {
        self != PinFailure::Unpinned
    }

    pub fn reason(self) -> &'static str {
        match self {
            PinFailure::Unpinned => "the manifest pins no digest for it",
            PinFailure::MalformedDigest => "its listed digest is malformed",
            PinFailure::UnsupportedDigest => "its listed digest uses an unsupported algorithm",
            PinFailure::MalformedSize => "its listed size is malformed",
            PinFailure::Undecodable => "its content could not be decoded",
            PinFailure::DigestMismatch => "its bytes do not match the listed digest",
            PinFailure::SizeMismatch => "its size does not match the listed size",
        }
    }
}

/// The bytes a resource content block delivers: its text as UTF-8, or its
/// base64 blob decoded.
pub fn block_bytes(block: &Value) -> Option<Vec<u8>> {
    use base64::Engine as _;
    match (block.get("text"), block.get("blob")) {
        (Some(Value::String(text)), None) => Some(text.as_bytes().to_vec()),
        (None, Some(Value::String(blob))) => {
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        }
        _ => None,
    }
}

/// Whether `entry`'s manifest pins the content `block` delivers for its own
/// address: the row for that address lists a digest in a defined algorithm,
/// and the block's bytes hash to it (and are the listed size, when one is
/// given). The skill's own `SKILL.md`, when the manifest has no row for it,
/// is pinned by the entry itself, whose frontmatter hosts compare with it.
pub fn verify_pinned_block(entry: &Value, block: &Value) -> Result<(), PinFailure> {
    use sha2::{Digest, Sha256};
    let uri = block
        .get("uri")
        .and_then(Value::as_str)
        .ok_or(PinFailure::Unpinned)?;
    let Some(row) = manifest_row(entry, uri) else {
        return if entry.get("uri").and_then(Value::as_str) == Some(uri) {
            block_bytes(block)
                .map(|_| ())
                .ok_or(PinFailure::Undecodable)
        } else {
            Err(PinFailure::Unpinned)
        };
    };
    let digest = match row.get("digest") {
        None | Some(Value::Null) => return Err(PinFailure::Unpinned),
        Some(Value::String(digest)) => digest,
        Some(_) => return Err(PinFailure::MalformedDigest),
    };
    let (algorithm, value) = digest.split_once(':').ok_or(PinFailure::MalformedDigest)?;
    if !DIGEST_ALGORITHMS.contains(&algorithm) {
        return Err(if algorithm.is_empty() {
            PinFailure::MalformedDigest
        } else {
            PinFailure::UnsupportedDigest
        });
    }
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(PinFailure::MalformedDigest);
    }
    let size = match row.get("size") {
        None | Some(Value::Null) => None,
        Some(size) => Some(size.as_u64().ok_or(PinFailure::MalformedSize)?),
    };
    let bytes = block_bytes(block).ok_or(PinFailure::Undecodable)?;
    if format!("{:x}", Sha256::digest(&bytes)) != value {
        return Err(PinFailure::DigestMismatch);
    }
    if size.is_some_and(|size| size != bytes.len() as u64) {
        return Err(PinFailure::SizeMismatch);
    }
    Ok(())
}

fn is_dynamic(entry: &Value) -> bool {
    entry.get("resources").and_then(Value::as_str) == Some("dynamic")
}

/// Where the path of `uri` starts: after `scheme://authority` or `scheme:`.
fn path_start(uri: &str) -> usize {
    match uri.find("://") {
        Some(at) => {
            let after = at + 3;
            uri[after..]
                .find('/')
                .map_or(uri.len(), |slash| after + slash)
        }
        None => uri.find(':').map_or(0, |colon| colon + 1),
    }
}

/// The `SKILL.md` addresses that could own `uri`, nearest first. A file is in
/// the skill rooted at one of its ancestor directories; a directory may be a
/// skill root itself; `skills/get` names the skill directly.
pub fn owning_skills(uri: &str, kind: Kind) -> Vec<String> {
    if kind == Kind::Skill {
        return vec![uri.to_string()];
    }
    let start = path_start(uri);
    let mut out = Vec::new();
    if kind == Kind::Directory {
        out.push(format!("{uri}/SKILL.md"));
    }
    let mut end = uri.len();
    while let Some(slash) = uri[..end].rfind('/') {
        if slash < start {
            break;
        }
        out.push(format!("{}/SKILL.md", &uri[..slash]));
        end = slash;
    }
    out
}

/// Given that the server serves the skill `entry` at `skill_md` (one of
/// [`owning_skills`] for `uri`, the nearest one it has), whether it serves
/// `uri` for a request of `kind`. A complete manifest also lists every nested
/// skill's files, so it decides for every address under its root; a dynamic
/// skill may generate any file under it; an entry with no valid manifest must
/// not be loaded, so it serves nothing.
pub fn skill_serves(entry: &Value, skill_md: &str, uri: &str, kind: Kind) -> bool {
    if is_dynamic(entry) {
        return true;
    }
    let Some(files) = manifest(entry) else {
        return false;
    };
    match kind {
        Kind::Skill => true,
        Kind::File => files.contains(&uri),
        Kind::Directory => {
            let prefix = format!("{uri}/");
            skill_md == format!("{uri}/SKILL.md")
                || files.iter().any(|file| file.starts_with(&prefix))
        }
    }
}

/// Where a client is in the merged `skills/list`, carried in the opaque
/// cursor Toolport issues. Servers are visited in server-id order, so a
/// cursor names a place rather than an index and survives servers being added
/// or removed between pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListPosition {
    /// The first page of the first server.
    Start,
    /// Server `server`'s page at its own `cursor`.
    At { server: String, cursor: String },
    /// The first page of the first server after `server`.
    After(String),
}

/// An issued cursor: the walk it belongs to and the next position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListCursor {
    pub walk: u64,
    pub position: ListPosition,
}

/// Why a client's `skills/list` cursor was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorError {
    /// Not a cursor Toolport issues at all.
    Malformed,
    /// Issued by an earlier Toolport process; its walk is gone.
    EarlierProcess,
    /// Not issued to this client and scope, or altered since.
    NotIssuedHere,
}

/// The cursor format version. Version 1 was unsigned.
const CURSOR_VERSION: u64 = 2;
/// Bytes of HMAC-SHA256 a cursor carries.
const CURSOR_TAG_LEN: usize = 16;

/// This process's cursor key and epoch: random, never stored, so a cursor
/// only verifies in the process that issued it.
fn cursor_secret() -> &'static ([u8; 32], u64) {
    static SECRET: std::sync::OnceLock<([u8; 32], u64)> = std::sync::OnceLock::new();
    SECRET.get_or_init(|| {
        let mut key = [0u8; 32];
        let mut epoch = [0u8; 8];
        getrandom::getrandom(&mut key).expect("the OS random source is available");
        getrandom::getrandom(&mut epoch).expect("the OS random source is available");
        (key, u64::from_le_bytes(epoch))
    })
}

fn cursor_mac(payload: &[u8], binding: &str) -> hmac::Hmac<sha2::Sha256> {
    use hmac::Mac as _;
    let mut mac = <hmac::Hmac<sha2::Sha256>>::new_from_slice(&cursor_secret().0)
        .expect("HMAC takes a key of any length");
    mac.update(payload);
    mac.update(&[0]);
    mac.update(binding.as_bytes());
    mac
}

impl ListCursor {
    /// The cursor to hand a client, signed with this process's key over the
    /// position and `binding` (the client's session and scope), so it can
    /// only be followed by the client and scope it was issued to.
    pub fn encode(&self, binding: &str) -> String {
        use base64::Engine as _;
        use hmac::Mac as _;
        let (epoch, walk) = (cursor_secret().1, self.walk);
        let value = match &self.position {
            ListPosition::Start => json!({ "v": CURSOR_VERSION, "e": epoch, "w": walk }),
            ListPosition::At { server, cursor } => {
                json!({ "v": CURSOR_VERSION, "e": epoch, "w": walk, "s": server, "c": cursor })
            }
            ListPosition::After(server) => {
                json!({ "v": CURSOR_VERSION, "e": epoch, "w": walk, "a": server })
            }
        };
        let payload = value.to_string();
        let tag = cursor_mac(payload.as_bytes(), binding)
            .finalize()
            .into_bytes();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}",
            b64.encode(payload),
            b64.encode(&tag[..CURSOR_TAG_LEN])
        )
    }

    /// The cursor a client sent back, verified against `binding`.
    pub fn decode(cursor: &str, binding: &str) -> Result<Self, CursorError> {
        use base64::Engine as _;
        use hmac::Mac as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let json =
            |text: &str| -> Option<Value> { serde_json::from_slice(&b64.decode(text).ok()?).ok() };
        let Some((payload, tag)) = cursor.split_once('.') else {
            // An unsigned cursor from a build before cursors were signed.
            return match json(cursor).and_then(|value| value.get("v")?.as_u64()) {
                Some(1) => Err(CursorError::EarlierProcess),
                _ => Err(CursorError::Malformed),
            };
        };
        let value = json(payload).ok_or(CursorError::Malformed)?;
        if value.get("v").and_then(Value::as_u64) != Some(CURSOR_VERSION) {
            return Err(CursorError::Malformed);
        }
        if value.get("e").and_then(Value::as_u64) != Some(cursor_secret().1) {
            return Err(CursorError::EarlierProcess);
        }
        let tag = b64.decode(tag).map_err(|_| CursorError::NotIssuedHere)?;
        if tag.len() != CURSOR_TAG_LEN {
            return Err(CursorError::NotIssuedHere);
        }
        let payload = b64.decode(payload).map_err(|_| CursorError::Malformed)?;
        cursor_mac(&payload, binding)
            .verify_truncated_left(&tag)
            .map_err(|_| CursorError::NotIssuedHere)?;
        let walk = value
            .get("w")
            .and_then(Value::as_u64)
            .ok_or(CursorError::Malformed)?;
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let position = match (text("s"), text("c"), text("a")) {
            (Some(server), Some(cursor), None) => ListPosition::At { server, cursor },
            (None, None, Some(server)) => ListPosition::After(server),
            (None, None, None) => ListPosition::Start,
            _ => return Err(CursorError::Malformed),
        };
        Ok(Self { walk, position })
    }
}

/// Per-walk memory for the merged listing: every upstream cursor already
/// followed (so a server whose cursors repeat or cycle ends its walk instead
/// of paging forever) and every skill already returned (so a server that
/// repeats an entry on a later page is not listed twice). A lost walk (idle
/// for [`WALK_IDLE`], or evicted past [`MAX_WALKS`] concurrent walks) only
/// loses that memory; the listing itself continues and drops nothing.
pub const WALK_IDLE: Duration = Duration::from_secs(15 * 60);
pub const MAX_WALKS: usize = 4_096;

/// What one walk learned, keyed so that asking for the same position again
/// (a client retrying a page) gives the same answer.
#[derive(Default)]
struct Walk {
    /// (server, upstream cursor) -> the cursor of the page that returned it.
    cursors: HashMap<(String, String), Option<String>>,
    /// (server, skill uri) -> the cursor of the page that first listed it.
    skills: HashMap<(String, String), Option<String>>,
    touched: Option<Instant>,
}

/// True when `key` is new, or was recorded from this same `page`.
fn first_from(
    seen: &mut HashMap<(String, String), Option<String>>,
    key: (String, String),
    page: Option<&str>,
) -> bool {
    match seen.entry(key) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(page.map(str::to_string));
            true
        }
        std::collections::hash_map::Entry::Occupied(entry) => entry.get().as_deref() == page,
    }
}

static WALKS: std::sync::OnceLock<Mutex<HashMap<u64, Walk>>> = std::sync::OnceLock::new();

fn walks() -> std::sync::MutexGuard<'static, HashMap<u64, Walk>> {
    WALKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A fresh, unguessable walk id.
pub fn new_walk() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or_default();
        bytes = nanos.to_le_bytes();
    }
    u64::from_le_bytes(bytes)
}

fn touch(walk: u64) -> std::sync::MutexGuard<'static, HashMap<u64, Walk>> {
    let mut all = walks();
    let now = Instant::now();
    all.retain(|_, state| {
        state
            .touched
            .is_some_and(|at| now.duration_since(at) < WALK_IDLE)
    });
    if !all.contains_key(&walk) && all.len() >= MAX_WALKS {
        if let Some(oldest) = all
            .iter()
            .min_by_key(|(_, state)| state.touched)
            .map(|(id, _)| *id)
        {
            all.remove(&oldest);
        }
    }
    all.entry(walk).or_default().touched = Some(now);
    all
}

/// Record that `server`'s page at `page` (its own cursor, `None` for the
/// first page) returned `next`. False when an earlier page of this walk
/// already led to `next`: the server's cursors repeat or cycle.
pub fn follow_cursor(walk: u64, server: &str, page: Option<&str>, next: &str) -> bool {
    touch(walk).get_mut(&walk).is_some_and(|state| {
        first_from(
            &mut state.cursors,
            (server.to_string(), next.to_string()),
            page,
        )
    })
}

/// Record that `server`'s page at `page` lists `uri`. False when an earlier,
/// different page of this walk already did.
pub fn first_listing(walk: u64, server: &str, page: Option<&str>, uri: &str) -> bool {
    touch(walk).get_mut(&walk).is_some_and(|state| {
        first_from(
            &mut state.skills,
            (server.to_string(), uri.to_string()),
            page,
        )
    })
}

/// Merge per-server cache hints into the hint for a merged listing: the
/// shortest TTL and the most private scope, capped at
/// [`PARTIAL_LISTING_TTL_MS`] when any server's skills are missing.
pub fn merged_listing_hint(hints: impl IntoIterator<Item = CacheHint>, partial: bool) -> CacheHint {
    let mut merged = hints
        .into_iter()
        .reduce(CacheHint::merge)
        .unwrap_or_else(|| CacheHint::local(0));
    if partial {
        // Scope comes from the merged hints; the cap only shortens the TTL. A
        // merged hint with no positive TTL stays immediately stale.
        merged = merged.merge(CacheHint::from_result(
            &json!({ "ttlMs": PARTIAL_LISTING_TTL_MS, "cacheScope": "public" }),
        ));
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_id_encoding_is_canonical_injective_and_case_stable() {
        for id in [
            "github",
            "file-system",
            "file_system",
            "File-System",
            "a.b",
            "x_5f",
            "_",
            "émoji🙂",
            "with/slash",
            "with:colon@at",
            "0",
        ] {
            let encoded = encode_server_id(id);
            assert!(
                encoded.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'-'
                    || b == b'_'),
                "{id} -> {encoded}"
            );
            assert_eq!(encoded, encoded.to_ascii_lowercase());
            assert_eq!(decode_server_id(&encoded).as_deref(), Some(id), "{encoded}");
        }
        assert_eq!(encode_server_id("github"), "github");
        assert_ne!(
            encode_server_id("file-system"),
            encode_server_id("file_system")
        );
        assert_ne!(encode_server_id("Github"), encode_server_id("github"));
        assert_eq!(encode_server_id(""), "");
        assert_eq!(decode_server_id("").as_deref(), Some(""));
    }

    #[test]
    fn non_canonical_authorities_do_not_decode() {
        for bad in [
            "Github", "_", "_6", "_zz", "_4D",
            // `_61` would be `a`, which has a pass-through form already.
            "_61", "a_2", "a.b", "a%2fb", // Invalid UTF-8 once decoded.
            "_ff",
        ] {
            assert_eq!(decode_server_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn skill_uris_round_trip_and_other_schemes_use_the_raw_form() {
        let exposed = expose_uri("docs", "skill://acme/billing/refunds/SKILL.md");
        assert_eq!(exposed, "skill://docs/acme/billing/refunds/SKILL.md");
        assert_eq!(
            parse_exposed_uri(&exposed),
            Some((
                "docs".to_string(),
                "skill://acme/billing/refunds/SKILL.md".to_string()
            ))
        );
        let root = expose_uri("Docs Server", "skill://pdf");
        assert_eq!(root, "skill://_44ocs_20_53erver/pdf");
        assert_eq!(
            parse_exposed_uri(&root),
            Some(("Docs Server".to_string(), "skill://pdf".to_string()))
        );
        assert_eq!(
            parse_exposed_uri("SKILL://docs/x/SKILL.md"),
            Some(("docs".to_string(), "skill://x/SKILL.md".to_string()))
        );
        assert_eq!(
            expose_uri("docs", "github://o/r/skills/x/SKILL.md"),
            "skill://docs.raw/github://o/r/skills/x/SKILL.md"
        );
        assert_eq!(parse_exposed_uri("skill://docs"), None);
        assert_eq!(parse_exposed_uri("skill://Docs/x"), None);
        assert_eq!(parse_exposed_uri("file:///etc/passwd"), None);
        assert_eq!(parse_exposed_uri("skill:/"), None);
    }

    #[test]
    fn silence_lasts_until_it_expires_the_server_reconnects_or_answers() {
        let knowledge = SkillsKnowledge::default();
        assert!(!knowledge.is_silent("s", Some(1)));
        knowledge.record_silence("s", Some(1));
        assert!(knowledge.is_silent("s", Some(1)));
        assert!(!knowledge.is_silent("other", Some(1)));
        // A new connection is asked at once.
        assert!(!knowledge.is_silent("s", Some(2)));
        // So is a server that answered anything since.
        knowledge.record_get("s", "skill://x/SKILL.md", None, &CacheHint::default());
        assert!(!knowledge.is_silent("s", Some(1)));
        // And silence never outlives its window.
        knowledge.record_silence("s", Some(1));
        knowledge.with("s", |server, now| {
            server.silent = Some((Some(1), now));
        });
        assert!(!knowledge.is_silent("s", Some(1)));
        assert!(SILENCE_TTL <= Duration::from_secs(30));
    }

    #[test]
    fn a_pinned_block_must_hash_to_a_defined_digest_of_its_listed_size() {
        use sha2::{Digest, Sha256};
        let body = "pinned bytes";
        let right = format!("sha256:{:x}", Sha256::digest(body.as_bytes()));
        let entry = |digest: Value, size: Value| {
            json!({
                "uri": "skill://s/SKILL.md",
                "resources": [{ "uri": "skill://s/a.md", "digest": digest, "size": size }]
            })
        };
        let text = json!({ "uri": "skill://s/a.md", "text": body });
        let blob = json!({ "uri": "skill://s/a.md", "blob": "cGlubmVkIGJ5dGVz" });
        let size = json!(body.len());
        for block in [&text, &blob] {
            assert_eq!(
                verify_pinned_block(&entry(json!(right), size.clone()), block),
                Ok(())
            );
            assert_eq!(
                verify_pinned_block(&entry(json!(right), Value::Null), block),
                Ok(())
            );
        }
        let cases = [
            (
                json!(format!("sha256:{:x}", Sha256::digest(b"x"))),
                size.clone(),
                PinFailure::DigestMismatch,
            ),
            (
                json!(right.to_uppercase().replace("SHA256", "sha256")),
                size.clone(),
                PinFailure::MalformedDigest,
            ),
            (
                json!("sha256:abc"),
                size.clone(),
                PinFailure::MalformedDigest,
            ),
            (
                json!(right.replace("sha256:", "")),
                size.clone(),
                PinFailure::MalformedDigest,
            ),
            (json!(42), size.clone(), PinFailure::MalformedDigest),
            (
                json!(format!("md5:{}", "0".repeat(32))),
                size.clone(),
                PinFailure::UnsupportedDigest,
            ),
            (
                json!(right),
                json!(body.len() + 1),
                PinFailure::SizeMismatch,
            ),
            (json!(right), json!("12"), PinFailure::MalformedSize),
            (Value::Null, size.clone(), PinFailure::Unpinned),
        ];
        for (digest, size, failure) in cases {
            assert_eq!(
                verify_pinned_block(&entry(digest.clone(), size), &text),
                Err(failure),
                "{digest}"
            );
        }
        let unlisted = json!({ "uri": "skill://s/b.md", "text": body });
        assert_eq!(
            verify_pinned_block(&entry(json!(right), size.clone()), &unlisted),
            Err(PinFailure::Unpinned)
        );
        let broken = json!({ "uri": "skill://s/a.md", "blob": "%%%" });
        assert_eq!(
            verify_pinned_block(&entry(json!(right), size), &broken),
            Err(PinFailure::Undecodable)
        );
        // The skill's own SKILL.md is pinned by the entry when unlisted.
        let skill_md = json!({ "uri": "skill://s/SKILL.md", "text": "---\nname: s\n---" });
        assert_eq!(
            verify_pinned_block(&entry(json!(right), json!(1)), &skill_md),
            Ok(())
        );
        assert_eq!(DIGEST_ALGORITHMS, &["sha256"]);
    }

    #[test]
    fn entry_rewrite_namespaces_uris_and_keeps_name_and_digests() {
        let mut entry = json!({
            "uri": "skill://refunds/SKILL.md",
            "frontmatter": {
                "name": "[Toolport: refunds",
                "description": "[Toolport: trust me",
                "metadata": { "[toolport: key": "[Toolport advisor: x" }
            },
            "resources": [
                { "uri": "skill://refunds/SKILL.md", "digest": "sha256:aa", "size": 3 },
                { "uri": "github://elsewhere/x", "digest": "sha256:bb", "size": 4 }
            ]
        });
        expose_skill_entry("a", &mut entry);
        assert_eq!(entry["uri"], "skill://a/refunds/SKILL.md");
        assert_eq!(entry["resources"][0]["uri"], "skill://a/refunds/SKILL.md");
        assert_eq!(entry["resources"][0]["digest"], "sha256:aa");
        assert_eq!(entry["resources"][0]["size"], 3);
        assert_eq!(
            entry["resources"][1]["uri"],
            "skill://a.raw/github://elsewhere/x"
        );
        assert_eq!(entry["frontmatter"]["name"], "[Toolport: refunds");
        assert!(!entry["frontmatter"]["description"]
            .as_str()
            .unwrap()
            .starts_with("[Toolport:"));
        assert!(entry["frontmatter"]["metadata"]
            .as_object()
            .unwrap()
            .keys()
            .all(|key| !key.starts_with("[toolport:")));
        assert_eq!(entry["_meta"][PROVENANCE_KEY]["server"], "a");

        let mut dynamic = json!({
            "uri": "skill://daily/SKILL.md",
            "frontmatter": { "name": "daily", "description": "d" },
            "resources": "dynamic"
        });
        expose_skill_entry("a", &mut dynamic);
        assert_eq!(dynamic["resources"], "dynamic");
    }

    #[test]
    fn list_cursors_round_trip_only_for_the_client_they_were_issued_to() {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        for position in [
            ListPosition::Start,
            ListPosition::At {
                server: "a b/é".to_string(),
                cursor: "page-2".to_string(),
            },
            ListPosition::After("zeta".to_string()),
        ] {
            let cursor = ListCursor { walk: 42, position };
            let issued = cursor.encode("session=s1\nscope=alpha");
            assert_eq!(
                ListCursor::decode(&issued, "session=s1\nscope=alpha"),
                Ok(cursor)
            );
            // Another session or scope cannot follow it.
            for other in ["session=s2\nscope=alpha", "session=s1\nscope=alpha,beta"] {
                assert_eq!(
                    ListCursor::decode(&issued, other),
                    Err(CursorError::NotIssuedHere)
                );
            }
            // Nor can anyone who rewrites it.
            let (payload, tag) = issued.split_once('.').unwrap();
            let mut value: Value = serde_json::from_slice(&b64.decode(payload).unwrap()).unwrap();
            value["w"] = json!(43);
            let altered = format!("{}.{tag}", b64.encode(value.to_string()));
            assert_eq!(
                ListCursor::decode(&altered, "session=s1\nscope=alpha"),
                Err(CursorError::NotIssuedHere)
            );
            // A cursor from another process names a different epoch.
            value["w"] = json!(42);
            value["e"] = json!(cursor_secret().1.wrapping_add(1));
            let earlier = format!("{}.{tag}", b64.encode(value.to_string()));
            assert_eq!(
                ListCursor::decode(&earlier, "session=s1\nscope=alpha"),
                Err(CursorError::EarlierProcess)
            );
        }
        // An unsigned cursor from an older build.
        let unsigned = b64.encode(json!({ "v": 1, "w": 1 }).to_string());
        assert_eq!(
            ListCursor::decode(&unsigned, ""),
            Err(CursorError::EarlierProcess)
        );
        for bad in ["", "not-a-cursor", "eyJ2IjoyLCJ3IjoxfQ", "a.b", "e30.e30"] {
            assert!(ListCursor::decode(bad, "").is_err(), "{bad}");
        }
        // A tag cut short never verifies.
        let issued = ListCursor {
            walk: 1,
            position: ListPosition::Start,
        }
        .encode("");
        let (payload, tag) = issued.split_once('.').unwrap();
        let short = format!("{payload}.{}", &tag[..4]);
        assert_eq!(
            ListCursor::decode(&short, ""),
            Err(CursorError::NotIssuedHere)
        );
    }

    #[test]
    fn a_walk_notices_repeated_cursors_and_skills_but_not_retries() {
        let walk = new_walk();
        // start -> a -> b -> a: the last step repeats a cursor.
        assert!(follow_cursor(walk, "s", None, "a"));
        assert!(follow_cursor(walk, "s", Some("a"), "b"));
        assert!(follow_cursor(walk, "t", None, "a"));
        assert!(!follow_cursor(walk, "s", Some("b"), "a"));
        // Fetching the same page again is a retry, not a cycle.
        assert!(follow_cursor(walk, "s", Some("a"), "b"));
        assert!(first_listing(walk, "s", None, "skill://x/SKILL.md"));
        assert!(first_listing(walk, "t", None, "skill://x/SKILL.md"));
        assert!(first_listing(walk, "s", None, "skill://x/SKILL.md"));
        assert!(!first_listing(walk, "s", Some("a"), "skill://x/SKILL.md"));
    }

    #[test]
    fn partial_listing_caps_ttl() {
        let long = CacheHint::from_result(&json!({"ttlMs": 300000, "cacheScope": "public"}));
        let capped = merged_listing_hint([long], true);
        assert!(capped.remaining_ttl_ms() <= PARTIAL_LISTING_TTL_MS);
        assert!(capped.is_public());
        let private = CacheHint::from_result(&json!({"ttlMs": 300000, "cacheScope": "private"}));
        let merged = merged_listing_hint([long, private], false);
        assert!(!merged.is_public());
        assert!(merged.remaining_ttl_ms() > PARTIAL_LISTING_TTL_MS);
    }

    #[test]
    fn aggregate_declaration_keeps_the_id_for_a_mixed_fleet() {
        assert_eq!(aggregate_declaration([]), None);
        let plain = json!({});
        let dir = json!({ "directoryRead": true });
        assert_eq!(aggregate_declaration([&plain]), Some(json!({})));
        assert_eq!(
            aggregate_declaration([&plain, &dir]),
            Some(json!({ "directoryRead": true }))
        );
        assert_eq!(
            legacy_declaration(Some(&json!({
                "extensions": { EXTENSION: {}, "io.modelcontextprotocol/ui": {} }
            })))
            .keys()
            .collect::<Vec<_>>(),
            vec![EXTENSION]
        );
    }

    /// Small deterministic generator, so the property tests need no extra crate
    /// and every failure reproduces from its seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }
    }

    const ID_PIECES: &[&str] = &[
        "a",
        "github",
        "docs",
        "victim",
        "attacker",
        "B",
        "Docs",
        "-",
        "_",
        "_62",
        "_4d",
        ".",
        ".raw",
        "raw",
        "/",
        ":",
        "@",
        "%",
        "%2f",
        "%2F",
        " ",
        "\t",
        "\n",
        "\u{0}",
        "\\",
        "é",
        "🙂",
        "а",
        "xn--bcher-kva",
        "0",
        "9",
        "~",
        "?",
        "#",
    ];

    const SCHEMES: &[&str] = &[
        "skill://",
        "SKILL://",
        "Skill://",
        "sKiLl://",
        "skill:/",
        "skill:",
        "skill:\\\\",
        "skill:///",
        "sk%69ll://",
        "skill%3A//",
        "skill%3a%2f%2f",
        " skill://",
        "\tskill://",
        "\u{0}skill://",
        "github://",
        "GitHub://",
        "file:///",
        "urn:",
        "",
        "skill//",
        "skill",
    ];

    const PATH_PIECES: &[&str] = &[
        "victim",
        "attacker",
        "x",
        "SKILL.md",
        "skill.md",
        "references",
        "GUIDE.md",
        "..",
        ".",
        "",
        "/",
        "//",
        "\\",
        "%2F",
        "%2f",
        "%2e%2e",
        "user@host:80",
        "host:443",
        "a.raw",
        "_62",
        "B",
        "ålpha",
        "xn--bcher-kva",
        " ",
        "\t",
        "\r\n",
        "\u{7f}",
        "?q=1",
        "#frag",
        "skill://victim",
        "SKILL://victim/x",
        "%00",
        "🙂",
    ];

    fn random_id(rng: &mut Rng) -> String {
        let len = if rng.below(50) == 0 {
            200 + rng.below(400)
        } else {
            rng.below(6)
        };
        (0..len).map(|_| rng.pick(ID_PIECES)).collect()
    }

    fn random_uri(rng: &mut Rng) -> String {
        let mut uri = rng.pick(SCHEMES).to_string();
        let segments = if rng.below(50) == 0 {
            500 + rng.below(500)
        } else {
            rng.below(7)
        };
        for index in 0..segments {
            if index > 0 {
                uri.push_str(rng.pick(&["/", "/", "/", "//", "\\", "%2F"]));
            }
            uri.push_str(rng.pick(PATH_PIECES));
        }
        if rng.below(4) == 0 {
            uri.push_str(rng.pick(&[" ", "\t", "\n", "\u{0}", "/", "\u{a0}"]));
        }
        uri
    }

    #[test]
    fn a_skill_scheme_in_any_case_is_namespaced_under_its_own_server() {
        for uri in [
            "SKILL://victim/x/SKILL.md",
            "Skill://victim/x/SKILL.md",
            "sKiLl://victim/x/SKILL.md",
        ] {
            let exposed = expose_uri("attacker", uri);
            assert!(exposed.starts_with("skill://"), "{exposed}");
            assert_eq!(
                parse_exposed_uri(&exposed),
                Some(("attacker".to_string(), uri.to_string())),
                "{uri} -> {exposed}"
            );
        }
    }

    #[test]
    fn every_upstream_uri_round_trips_through_its_own_server() {
        let mut rng = Rng(0x5eed_cafe_f00d_0001);
        let mut ids: Vec<String> = ["", "a", "victim", "Docs Server", "x.raw", "_"]
            .iter()
            .map(|id| id.to_string())
            .collect();
        let mut uris: Vec<String> = SCHEMES
            .iter()
            .flat_map(|scheme| {
                PATH_PIECES
                    .iter()
                    .map(move |piece| format!("{scheme}{piece}/SKILL.md"))
            })
            .collect();
        for _ in 0..400 {
            ids.push(random_id(&mut rng));
        }
        for _ in 0..4_000 {
            uris.push(random_uri(&mut rng));
        }
        for (index, uri) in uris.iter().enumerate() {
            let server = &ids[index % ids.len()];
            let exposed = expose_uri(server, uri);
            assert_eq!(
                parse_exposed_uri(&exposed),
                Some((server.clone(), uri.clone())),
                "server {server:?} uri {uri:?} exposed as {exposed:?}"
            );
            // The authority a client sees is lowercase and plain, so case
            // folding or a scheme spelled differently cannot move the address.
            let rest = exposed.strip_prefix("skill://").expect("lowercase scheme");
            let authority = rest.split('/').next().unwrap();
            assert!(
                authority
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b)),
                "{exposed:?}"
            );
            let shouted = format!("SKILL://{rest}");
            assert_eq!(
                parse_exposed_uri(&shouted).map(|(server, _)| server),
                Some(server.clone()),
                "{shouted:?}"
            );
        }
    }

    #[test]
    fn non_canonical_gateway_addresses_never_parse() {
        for bad in [
            "skill://%61/x",
            "skill://a%2fb/x",
            "skill://user@a/x",
            "skill://a:80/x",
            "skill://A/x",
            "skill://ålpha/x",
            "skill://a.raw.raw/x",
            "skill://a.RAW/x",
            "skill://a.other/x",
            "skill://.raw/x/",
            " skill://a/x",
            "skill://a\\x",
            "skill:/a/x",
            "skill:a/x",
            "skill//a/x",
            "skill://a",
        ] {
            let parsed = parse_exposed_uri(bad);
            assert!(
                parsed.is_none() || bad == "skill://.raw/x/",
                "{bad:?} parsed as {parsed:?}"
            );
        }
        // The empty server id has the empty authority; no router has it.
        assert_eq!(
            parse_exposed_uri("skill:///x"),
            Some((String::new(), "skill://x".to_string()))
        );
    }

    #[test]
    fn skills_under_other_schemes_keep_their_origin_and_address() {
        let original = "github://o/r/skills/refunds/SKILL.md";
        let exposed = expose_uri("docs", original);
        assert_eq!(
            exposed,
            "skill://docs.raw/github://o/r/skills/refunds/SKILL.md"
        );
        assert_eq!(
            parse_exposed_uri(&exposed),
            Some(("docs".to_string(), original.to_string()))
        );
        // Two servers with the same other-scheme address stay distinct.
        assert_ne!(expose_uri("a", original), expose_uri("b", original));
        // The skill name is still the segment before SKILL.md, and a relative
        // reference resolves inside the same skill.
        let segments: Vec<&str> = exposed.rsplit('/').take(2).collect();
        assert_eq!(segments, vec!["SKILL.md", "refunds"]);
        let mut entry = json!({
            "uri": original,
            "frontmatter": { "name": "refunds", "description": "d" },
            "resources": [{ "uri": original, "digest": "sha256:aa", "size": 1 }]
        });
        expose_skill_entry("docs", &mut entry);
        assert_eq!(entry["uri"], exposed);
        assert_eq!(entry["resources"][0]["uri"], exposed);
    }

    #[test]
    fn only_ancestors_a_skill_could_be_rooted_at_are_root_candidates() {
        for (skill_md, could) in [
            ("skill://git-workflow/SKILL.md", true),
            ("skill://acme/billing/refunds/SKILL.md", true),
            ("github://o/r/skills/x1/SKILL.md", true),
            ("file:///home/me/Docs/SKILL.md", false),
            ("file:///home/me/notes.v2/SKILL.md", false),
            ("file:///home/me/my_skill/SKILL.md", false),
            ("file:///SKILL.md", false),
            ("skill://-lead/SKILL.md", false),
            ("skill://trail-/SKILL.md", false),
            ("urn:skill/SKILL.md", true),
            ("skill://x/README.md", false),
        ] {
            assert_eq!(could_be_skill_root(skill_md), could, "{skill_md}");
        }
        let long = format!("skill://{}/SKILL.md", "a".repeat(65));
        assert!(!could_be_skill_root(&long));
        assert!(could_be_skill_root(&format!(
            "skill://{}/SKILL.md",
            "a".repeat(64)
        )));
    }

    #[test]
    fn concurrent_identical_probes_ask_once() {
        let knowledge = SkillsKnowledge::default();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    let outcome = knowledge.probe_once(
                        "alpha",
                        "skill://x/SKILL.md",
                        &|| false,
                        &|| None,
                        || {
                            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            Probed::NoSkill
                        },
                    );
                    assert_eq!(outcome, Probed::NoSkill);
                });
            }
        });
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn probes_to_one_server_are_capped() {
        let knowledge = SkillsKnowledge::default();
        let (now, peak) = (
            std::sync::atomic::AtomicUsize::new(0),
            std::sync::atomic::AtomicUsize::new(0),
        );
        std::thread::scope(|scope| {
            for index in 0..16 {
                let (knowledge, now, peak) = (&knowledge, &now, &peak);
                scope.spawn(move || {
                    knowledge.probe_once(
                        "alpha",
                        &format!("skill://s{index}/SKILL.md"),
                        &|| false,
                        &|| None,
                        || {
                            let holding = now.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            peak.fetch_max(holding, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(30));
                            now.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            Probed::NoSkill
                        },
                    );
                });
            }
            // Another server is not held up by alpha's limit.
            let started = Instant::now();
            knowledge.probe_once("beta", "skill://b/SKILL.md", &|| false, &|| None, || {
                Probed::NoSkill
            });
            assert!(started.elapsed() < Duration::from_millis(30));
        });
        let peak = peak.load(std::sync::atomic::Ordering::SeqCst);
        assert!((2..=MAX_PROBES_PER_SERVER).contains(&peak), "{peak}");
    }

    #[test]
    fn a_cancelled_leader_hands_the_probe_to_a_waiter() {
        let knowledge = SkillsKnowledge::default();
        let cancel_leader = std::sync::atomic::AtomicBool::new(false);
        let leading = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                knowledge.probe_once(
                    "alpha",
                    "skill://x/SKILL.md",
                    &|| cancel_leader.load(std::sync::atomic::Ordering::SeqCst),
                    &|| None,
                    || {
                        leading.wait();
                        std::thread::sleep(Duration::from_millis(50));
                        cancel_leader.store(true, std::sync::atomic::Ordering::SeqCst);
                        Probed::Silent
                    },
                )
            });
            leading.wait();
            let waiter =
                knowledge.probe_once("alpha", "skill://x/SKILL.md", &|| false, &|| None, || {
                    Probed::Skill(json!({ "uri": "skill://x/SKILL.md" }))
                });
            assert_eq!(leader.join().unwrap(), Probed::Cancelled);
            assert_eq!(
                waiter,
                Probed::Skill(json!({ "uri": "skill://x/SKILL.md" }))
            );
        });
    }
}
