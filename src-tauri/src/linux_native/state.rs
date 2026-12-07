use crate::i18n::{tr, trf};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::gio;

use crate::registry::{self, Registry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActivityView {
    pub(super) timestamp_ms: u64,
    pub(super) internal: bool,
    pub(super) server: String,
    pub(super) tool: String,
    pub(super) client: Option<String>,
    pub(super) client_id: Option<String>,
    pub(super) client_label: Option<String>,
    /// The app hosting the client (`t3-code`), display only. Unknown hosts are dropped.
    pub(super) host: Option<String>,
    /// The host's thread id, kept only alongside a known host.
    pub(super) host_thread: Option<String>,
    pub(super) approval_decision: Option<String>,
    pub(super) cold: Option<bool>,
    pub(super) dispatch_ms: Option<u64>,
    pub(super) failure_kind: Option<String>,
    pub(super) run_id: Option<String>,
    pub(super) ok: bool,
    pub(super) held: bool,
    pub(super) duration_ms: Option<u64>,
    pub(super) error: Option<String>,
    /// Values pseudonymized in this call's result before the model saw them.
    /// `None` when the redaction pass did not run for this call.
    pub(super) pii_replaced: Option<u64>,
    /// The redaction pass ran but did not fully apply (session map full, or the
    /// result exceeded the scan cap) - some values reached the model in the clear.
    pub(super) pii_incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActivitySnapshot {
    pub(super) recent: Vec<ActivityView>,
    pub(super) security_events: Vec<serde_json::Value>,
    pub(super) search_traces: Vec<serde_json::Value>,
    pub(super) inspect_calls: Vec<serde_json::Value>,
    pub(super) call_count: usize,
    pub(super) error_count: usize,
    pub(super) average_duration_ms: Option<u64>,
    /// Signed net tokenizer count, excluding historical estimates.
    /// Exact MCP surface bytes are recorded separately; provider usage is unknown.
    pub(super) tokens_saved: i64,
    pub(super) savings_list_loads: u64,
    pub(super) savings_tokenized_loads: u64,
    pub(super) savings_full_tokens: u64,
    pub(super) savings_exposed_tokens: u64,
    pub(super) savings_discovery_tokens: u64,
    pub(super) savings_historical_loads: u64,
    pub(super) savings_historical_measured: u64,
    pub(super) savings_previous_tokens: i64,
    pub(super) savings_peak_catalog: u64,
    pub(super) savings_since_ts: u64,
    pub(super) savings_full_bytes: u64,
    pub(super) savings_exposed_bytes: u64,
    pub(super) savings_avoided_bytes: u64,
    pub(super) savings_extra_bytes: u64,
    pub(super) savings_measured_loads: u64,
    pub(super) savings_latest_catalog_ts: u64,
    pub(super) savings_latest_full_tools: u64,
    pub(super) savings_latest_exposed_tools: u64,
    pub(super) savings_latest_full_bytes: u64,
    pub(super) savings_latest_exposed_bytes: u64,
    pub(super) savings_discovery_count: u64,
    pub(super) savings_discovery_bytes: u64,
    pub(super) savings_legacy_tokens: u64,
    pub(super) savings_old_v2_tokens: u64,
    /// Every pinned tool's provenance, newest-changed first.
    pub(super) tool_identities: Vec<crate::integrity::ToolIdentity>,
    /// A damaged identity store affects this panel, not the rest of Activity.
    pub(super) tool_identities_error: Option<String>,
    /// Per-server aggregation of the full retained log (`audit::stats` rows),
    /// busiest first; each row carries its per-tool breakdown.
    pub(super) server_stats: Vec<serde_json::Value>,
    pub(super) telemetry_notices: Vec<String>,
    /// Why the audit log could not be read. The other panels still load, as in React.
    pub(super) audit_error: Option<String>,
    /// The audit read failed and the rows shown are the last ones read successfully.
    pub(super) audit_stale: bool,
    /// Why security events could not be read: unknown, never an all-clear.
    pub(super) security_error: Option<String>,
    /// The security read failed and the events shown are the last ones read successfully.
    pub(super) security_stale: bool,
    pub(super) search_traces_error: Option<String>,
    pub(super) inspect_error: Option<String>,
    /// Live inspection is on, so the inspector panel shows (React reads `liveInspect`).
    pub(super) live_inspect: bool,
    /// `Registry::tool_change_reviews_enabled`; true when the registry is unreadable.
    pub(super) tool_change_reviews: bool,
    /// `integrity::ActivitySafety::blocks_nothing`: Activity may say Safety is Off.
    pub(super) blocks_nothing: bool,
    /// `integrity::ActivitySafety::reviews_confirmed`: Activity may say protection is active.
    pub(super) reviews_confirmed: bool,
}

/// How many recent entries Activity reads and lists: React's `getAuditLog(200)`.
pub(super) const ACTIVITY_ROW_LIMIT: usize = 200;

impl ActivitySnapshot {
    fn from_entries(entries: Vec<serde_json::Value>, recent_limit: usize) -> Self {
        let mut duration_total = 0u64;
        let mut duration_count = 0u64;
        let mut error_count = 0usize;
        let mut call_count = 0usize;
        let mut calls = Vec::new();

        let names = crate::clients::CallerNames::for_entries(&entries);
        for entry in entries {
            let entry = crate::audit::activity_client_name(entry, &names);
            let call_ok = crate::audit::tool_call_ok(&entry);
            let is_approval = entry["kind"] == "approval";
            if call_ok.is_none() && !is_approval && entry["kind"] != "internal" {
                continue;
            }
            let duration_ms = entry
                .get(if is_approval { "heldMs" } else { "durationMs" })
                .and_then(serde_json::Value::as_u64);
            if let Some(ok) = call_ok {
                call_count += 1;
                if !ok {
                    error_count += 1;
                }
                if let Some(duration) = duration_ms {
                    duration_total = duration_total.saturating_add(duration);
                    duration_count += 1;
                }
            }
            if calls.len() < recent_limit {
                calls.push(ActivityView {
                    internal: entry["kind"] == "internal",
                    timestamp_ms: entry
                        .get("ts")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    server: activity_server(&entry),
                    tool: entry
                        .get("tool")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| tr("Unknown tool")),
                    client: entry["clientName"].as_str().map(str::to_string),
                    client_id: entry
                        .get("client")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    client_label: entry
                        .get("clientLabel")
                        .and_then(serde_json::Value::as_str)
                        .and_then(crate::approval::sanitize_client_label),
                    host: activity_host(&entry),
                    host_thread: activity_host(&entry)
                        .and(entry["hostThread"].as_str())
                        .and_then(crate::host_attribution::valid_thread),
                    cold: entry["cold"].as_bool(),
                    dispatch_ms: entry["dispatchMs"].as_u64(),
                    failure_kind: entry["failureKind"].as_str().map(str::to_string),
                    run_id: entry["runId"].as_str().map(str::to_string),
                    approval_decision: is_approval
                        .then(|| entry["decision"].as_str().unwrap_or("unknown").to_string()),
                    ok: call_ok.unwrap_or_else(|| entry["ok"].as_bool().unwrap_or(true)),
                    held: entry
                        .get("held")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    duration_ms,
                    error: entry
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(activity_error_text),
                    pii_replaced: entry.get("piiReplaced").and_then(serde_json::Value::as_u64),
                    pii_incomplete: entry
                        .get("piiIncomplete")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                });
            }
        }

        Self {
            call_count,
            recent: calls,
            security_events: Vec::new(),
            search_traces: Vec::new(),
            inspect_calls: Vec::new(),
            error_count,
            average_duration_ms: (duration_count > 0).then(|| duration_total / duration_count),
            tokens_saved: 0,
            savings_list_loads: 0,
            savings_tokenized_loads: 0,
            savings_full_tokens: 0,
            savings_exposed_tokens: 0,
            savings_discovery_tokens: 0,
            savings_historical_loads: 0,
            savings_historical_measured: 0,
            savings_previous_tokens: 0,
            savings_peak_catalog: 0,
            savings_since_ts: 0,
            savings_full_bytes: 0,
            savings_exposed_bytes: 0,
            savings_avoided_bytes: 0,
            savings_extra_bytes: 0,
            savings_measured_loads: 0,
            savings_latest_catalog_ts: 0,
            savings_latest_full_tools: 0,
            savings_latest_exposed_tools: 0,
            savings_latest_full_bytes: 0,
            savings_latest_exposed_bytes: 0,
            savings_discovery_count: 0,
            savings_discovery_bytes: 0,
            savings_legacy_tokens: 0,
            savings_old_v2_tokens: 0,
            tool_identities: Vec::new(),
            tool_identities_error: None,
            server_stats: Vec::new(),
            telemetry_notices: Vec::new(),
            audit_error: None,
            audit_stale: false,
            security_error: None,
            security_stale: false,
            search_traces_error: None,
            inspect_error: None,
            live_inspect: false,
            tool_change_reviews: true,
            blocks_nothing: false,
            reviews_confirmed: false,
        }
    }
}

fn activity_host(entry: &serde_json::Value) -> Option<String> {
    entry["host"]
        .as_str()
        .filter(|host| crate::host_attribution::valid_host(host))
        .map(str::to_owned)
}

fn activity_server(entry: &serde_json::Value) -> String {
    if let Some(server) = entry
        .get("server")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|server| !server.is_empty())
    {
        return server.to_string();
    }
    entry
        .get("tool")
        .and_then(serde_json::Value::as_str)
        .and_then(|tool| tool.split_once("__").map(|(server, _)| server.trim()))
        .filter(|server| !server.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| tr("Unknown server"))
}

/// Group provenance rows by source server for display, preserving the incoming
/// newest-changed-first order both across groups and inside each one. An alias
/// that could not be attributed lands in an explicit "Unattributed" group rather
/// than being guessed or hidden.
pub(super) fn group_tool_identities(
    identities: &[crate::integrity::ToolIdentity],
) -> Vec<(String, Vec<crate::integrity::ToolIdentity>)> {
    let mut groups: Vec<(String, Vec<crate::integrity::ToolIdentity>)> = Vec::new();
    for identity in identities {
        let label = if identity.server_name.is_empty() {
            if identity.server_id.is_empty() {
                "Unattributed".to_string()
            } else {
                identity.server_id.clone()
            }
        } else {
            identity.server_name.clone()
        };
        match groups.iter_mut().find(|(name, _)| *name == label) {
            Some((_, members)) => members.push(identity.clone()),
            None => groups.push((label, vec![identity.clone()])),
        }
    }
    groups
}

/// The savings tile's number, compressed the way the shipping sidebar shows it.
pub(super) fn format_token_count(tokens: u64) -> String {
    if tokens >= 999_950_000_000 {
        format!("{:.1}T", tokens as f64 / 1_000_000_000_000.0)
    } else if tokens >= 999_950_000 {
        format!("{:.1}B", tokens as f64 / 1_000_000_000.0)
    } else if tokens >= 999_950 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// A failed call's error, read out of a JSON body when it is one. The whole
/// text: the expanded row wraps it, as React shows `error` in full (the audit
/// log already bounds its length).
fn activity_error_text(error: &str) -> String {
    serde_json::from_str::<serde_json::Value>(error)
        .ok()
        .and_then(|value| activity_error_message(&value).map(str::to_string))
        .unwrap_or_else(|| error.to_string())
        .trim()
        .to_string()
}

fn activity_error_message(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::Object(object) => {
            for key in ["message", "error", "detail"] {
                if let Some(message) = object.get(key).and_then(serde_json::Value::as_str) {
                    if !message.trim().is_empty() {
                        return Some(message);
                    }
                }
            }
            object.values().find_map(activity_error_message)
        }
        serde_json::Value::Array(values) => values.iter().find_map(activity_error_message),
        _ => None,
    }
}

pub(super) fn load_activity_snapshot() -> Result<ActivitySnapshot, String> {
    // Each panel reads on its own, as React's do: an unreadable audit log shows its
    // error where the calls go, while protection, discovery and identities still
    // show their real state.
    let (mut snapshot, audit_error) = match crate::audit::read_all() {
        Ok(mut entries) => {
            for entry in &mut entries {
                let server = activity_server(entry);
                let needs_server = entry
                    .get("server")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|server| server.trim().is_empty());
                if needs_server {
                    if let Some(object) = entry.as_object_mut() {
                        object.insert("server".to_string(), serde_json::Value::String(server));
                    }
                }
            }
            let server_stats = crate::audit::stats_for_entries(&entries)
                .get("servers")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut snapshot = ActivitySnapshot::from_entries(entries, ACTIVITY_ROW_LIMIT);
            snapshot.server_stats = server_stats;
            (snapshot, None)
        }
        // The same words the Tauri command rejects with, so both shells show one cause.
        Err(error) => (
            ActivitySnapshot::from_entries(Vec::new(), ACTIVITY_ROW_LIMIT),
            Some(format!("Couldn't read the activity log: {error}")),
        ),
    };
    snapshot.audit_error = audit_error;
    snapshot.telemetry_notices =
        crate::telemetry::activity_notices(&crate::telemetry::activity_health());
    match crate::integrity::review_events(2000) {
        Ok(events) => snapshot.security_events = events,
        Err(error) => {
            snapshot.security_error = Some(format!("could not read security events: {error}"))
        }
    }
    match crate::searchtrace::read_recent(100) {
        Ok(traces) => snapshot.search_traces = traces,
        Err(error) => {
            snapshot.search_traces_error = Some(format!("could not read discovery traces: {error}"))
        }
    }
    match crate::inspect::read_recent(50) {
        Ok(calls) => snapshot.inspect_calls = calls,
        Err(error) => {
            snapshot.inspect_error = Some(format!("could not read inspector captures: {error}"))
        }
    }
    let savings = crate::savings::try_summary()
        .map_err(|error| format!("could not read catalog telemetry: {error}"))?;
    let savings_number = |key: &str| {
        savings
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    snapshot.tokens_saved = savings
        .get("tokensSaved")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    snapshot.savings_list_loads = savings_number("listLoads");
    snapshot.savings_tokenized_loads = savings_number("tokenizedLoads");
    snapshot.savings_full_tokens = savings_number("fullTokens");
    snapshot.savings_exposed_tokens = savings_number("exposedTokens");
    snapshot.savings_discovery_tokens = savings_number("discoveryTokens");
    snapshot.savings_historical_loads = savings_number("historicalListLoads");
    snapshot.savings_historical_measured = savings_number("historicalMeasuredLoads");
    snapshot.savings_previous_tokens = savings["previousReportedTokensSaved"].as_i64().unwrap_or(0);
    snapshot.savings_peak_catalog = savings_number("peakCatalog");
    snapshot.savings_since_ts = savings_number("sinceTs");
    snapshot.savings_full_bytes = savings_number("fullSurfaceBytes");
    snapshot.savings_exposed_bytes = savings_number("exposedSurfaceBytes");
    snapshot.savings_avoided_bytes = savings_number("avoidedSurfaceBytes");
    snapshot.savings_extra_bytes = savings_number("extraExposedSurfaceBytes");
    snapshot.savings_measured_loads = savings_number("measuredLoads");
    snapshot.savings_latest_catalog_ts = savings_number("latestCatalogTs");
    snapshot.savings_latest_full_tools = savings_number("latestFullToolCount");
    snapshot.savings_latest_exposed_tools = savings_number("latestExposedToolCount");
    snapshot.savings_latest_full_bytes = savings_number("latestFullSurfaceBytes");
    snapshot.savings_latest_exposed_bytes = savings_number("latestExposedSurfaceBytes");
    snapshot.savings_discovery_count = savings_number("discoveryCount");
    snapshot.savings_discovery_bytes = savings_number("discoveryResponseBytes");
    snapshot.savings_legacy_tokens = savings_number("legacyEstimatedTokensAvoided");
    snapshot.savings_old_v2_tokens = savings_number("estimatedTokensAvoided");
    // Identity provenance has its own panel. A damaged pin or quarantine store
    // must show as unknown there without hiding retained calls and audit stats.
    match crate::registry::load()
        .map_err(|error| format!("could not read the registry for tool identities: {error}"))
        .and_then(|registry| {
            snapshot.live_inspect = registry.live_inspect;
            // The same source-aware decision React reads through `activity_safety`.
            let safety = crate::integrity::activity_safety();
            snapshot.tool_change_reviews = safety.tool_change_reviews;
            snapshot.blocks_nothing = safety.blocks_nothing;
            snapshot.reviews_confirmed = safety.reviews_confirmed;
            annotate_security_server_names(&mut snapshot.security_events, &registry.servers);
            crate::integrity::tool_identities(&registry.servers, &registry.profiles)
                .map_err(|error| format!("could not read the tool identity stores: {error}"))
        }) {
        Ok(identities) => {
            snapshot.tool_identities = identities;
        }
        Err(error) => snapshot.tool_identities_error = Some(error),
    }
    Ok(snapshot)
}

fn annotate_security_server_names(
    events: &mut [serde_json::Value],
    servers: &[crate::registry::ServerEntry],
) {
    for event in events {
        if let Some(server) = servers.iter().find(|server| {
            event["server"] == server.id
                || event["server"] == crate::router::sanitize_segment(&server.id)
        }) {
            event["server_name"] = serde_json::json!(server.name);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientGatewayState {
    Connected,
    Customized,
    Disconnected,
}

/// Detail inventory stays out of debug logs, just as it did before details existed.
/// The second field is what Import would add, each named as it would be saved, marked
/// when it came from a plugin, and with the connection id its review item carries.
/// The third lists, the same way, servers only the keychain could match to Toolport's.
#[derive(Clone)]
pub(super) struct ClientDetailData(
    pub(super) crate::clients::DetectedClient,
    pub(super) Vec<(crate::clients::McpServer, bool, String)>,
    pub(super) Vec<(crate::clients::McpServer, bool, String)>,
);
impl ClientDetailData {
    pub(super) fn new(client: crate::clients::DetectedClient) -> Self {
        Self(client, Vec::new(), Vec::new())
    }
}
impl std::fmt::Debug for ClientDetailData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ClientDetailData(<private>)")
    }
}
impl std::ops::Deref for ClientDetailData {
    type Target = crate::clients::DetectedClient;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub(super) struct ClientView {
    pub(super) detected: Option<ClientDetailData>,
    pub(super) imported_names: Vec<String>,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) app_present: bool,
    pub(super) config_exists: bool,
    pub(super) uses_connectors: bool,
    pub(super) server_count: usize,
    /// Config-file servers other than the gateway itself: what a one-shot
    /// migration would import and then move out of the client. Plugin-detected
    /// servers are excluded because migration leaves them untouched.
    pub(super) movable_server_count: usize,
    /// Servers the client lists besides Toolport's own entry, plugins included.
    pub(super) other_server_count: usize,
    pub(super) gateway_state: ClientGatewayState,
    pub(super) shared_http: bool,
    pub(super) legacy_bearer_argv: bool,
    pub(super) scope_id: Option<String>,
    pub(super) scope_name: Option<String>,
    pub(super) discovery_mode: Option<String>,
    /// The global mode a client without its own choice inherits, if the user has one.
    pub(super) inherited_discovery: Option<String>,
    pub(super) config_error: bool,
    pub(super) location_removable: bool,
    /// See [`crate::clients::DetectedClient::location_kept_by_t3_code`].
    pub(super) location_kept_by_t3_code: bool,
    /// Set when several Claude Code profiles are listed, to tell them apart.
    pub(super) claude_profile: Option<crate::clients::ClaudeProfile>,
    /// The T3 Code provider instances that use this config. Empty without T3 Code.
    pub(super) t3_code: Vec<crate::clients::T3CodeUse>,
}

/// The order Clients lists rows in, and so Connect all's steps: installed apps first, then
/// by Unicode lowercase name, then by id. React's `compareClientNames` is the same rule.
pub(super) fn client_order(left: &ClientView, right: &ClientView) -> std::cmp::Ordering {
    right
        .app_present
        .cmp(&left.app_present)
        .then_with(|| name_order(&left.name, &left.id, &right.name, &right.id))
}

/// Text Clients sorts by, such as a row's name or a profile's folder: by Unicode
/// lowercase, then by id. React's `compareClientNames` is the same rule.
pub(super) fn name_order(
    left: &str,
    left_id: &str,
    right: &str,
    right_id: &str,
) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left_id.cmp(right_id))
}

impl ClientView {
    pub(super) fn shared(&self) -> Option<&crate::clients::SharedEntry> {
        self.detected.as_ref()?.shared.as_ref()
    }

    pub(super) fn entry_owner_id(&self) -> &str {
        self.shared()
            .and_then(|shared| shared.carrier_id.as_deref())
            .unwrap_or(&self.id)
    }

    fn from_detected(client: crate::clients::DetectedClient) -> Self {
        Self {
            detected: Some(ClientDetailData::new(client.clone())),
            imported_names: Vec::new(),
            id: client.id,
            name: client.name,
            app_present: client.app_present,
            config_exists: client.config_exists,
            uses_connectors: client.uses_connectors,
            server_count: client.servers.len() + client.plugin_servers.len(),
            movable_server_count: client
                .servers
                .iter()
                .filter(|server| !crate::clients::detected_is_gateway(server))
                .count(),
            other_server_count: client
                .servers
                .iter()
                .filter(|server| !crate::clients::detected_is_gateway(server))
                .count()
                + client.plugin_servers.len(),
            gateway_state: match client.entry_state {
                crate::clients::GatewayEntryState::Managed => ClientGatewayState::Connected,
                crate::clients::GatewayEntryState::Customized => ClientGatewayState::Customized,
                crate::clients::GatewayEntryState::Absent => ClientGatewayState::Disconnected,
            },
            legacy_bearer_argv: client
                .servers
                .iter()
                .any(crate::clients::has_legacy_bearer_argv),
            shared_http: false,
            scope_id: None,
            scope_name: None,
            discovery_mode: None,
            inherited_discovery: None,
            config_error: client.error.is_some(),
            location_removable: client.location_removable,
            location_kept_by_t3_code: client.location_kept_by_t3_code,
            claude_profile: client.claude_profile,
            t3_code: client.t3_code,
        }
    }
}

pub(super) struct ClientSnapshot {
    pub(super) clients: Vec<ClientView>,
    pub(super) profiles: Vec<ProfileView>,
    pub(super) sessions: Vec<serde_json::Value>,
    pub(super) sessions_error: bool,
    /// T3 Code instances Toolport can't connect, for the T3 Code card.
    pub(super) t3_others: Vec<crate::clients::T3CodeOther>,
}

fn default_access_display_label(registry: &Registry) -> String {
    let name = registry
        .default_access_profile_id
        .as_deref()
        .or_else(|| {
            registry
                .default_access_legacy_policy
                .then_some(registry.default_access_context_id.as_deref())
                .flatten()
        })
        .and_then(|id| registry.profiles.iter().find(|profile| profile.id == id))
        .map(|profile| profile.name.as_str())
        .filter(|name| !name.trim().eq_ignore_ascii_case("default"));
    // "Default access" next to a set named "Default" reads as the same
    // choice, so the unnamed label says where the default comes from.
    name.map(|name| trf("Default access ({name})", &[("name", name)]))
        .unwrap_or_else(|| tr("Default access (from Settings)"))
}

fn client_access_label(registry: &Registry, scope: Option<&str>) -> String {
    match scope.filter(|scope| !scope.is_empty()) {
        None => default_access_display_label(registry),
        Some(crate::registry::ALL_ENABLED_ACCESS) => tr("All enabled servers"),
        Some(reference) => {
            let name = registry
                .profiles
                .iter()
                .find(|p| p.id == reference || p.name == reference)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| trf("{name} (unavailable)", &[("name", reference)]));
            name
        }
    }
}

fn client_access_options(registry: &Registry) -> Vec<ProfileView> {
    let mut options = vec![
        ProfileView {
            id: String::new(),
            name: default_access_display_label(registry),
        },
        ProfileView {
            id: crate::registry::ALL_ENABLED_ACCESS.into(),
            name: tr("All enabled servers"),
        },
    ];
    options.extend(registry.profiles.iter().map(|profile| ProfileView {
        id: profile.id.clone(),
        name: profile.name.clone(),
    }));
    options
}

fn client_session_history() -> (Vec<serde_json::Value>, bool) {
    let since = gtk::glib::DateTime::now_local()
        .and_then(|now| {
            gtk::glib::DateTime::new(
                &now.timezone(),
                now.year(),
                now.month(),
                now.day_of_month(),
                0,
                0,
                0.0,
            )
        })
        .ok()
        .map(|day| day.to_unix().max(0) as u64 * 1000);
    match crate::audit::recent_client_activity(64, since) {
        Ok(sessions) => (sessions, false),
        Err(_) => (Vec::new(), true),
    }
}

#[cfg(test)]
#[test]
fn unreadable_session_history_is_optional_to_client_detection() {
    let _data = crate::registry::DataDirTestEnv::new("f3-history-unreadable");
    std::fs::create_dir(crate::audit::audit_path().unwrap()).unwrap();
    let (rows, error) = client_session_history();
    assert!(rows.is_empty());
    assert!(error);
}

/// Import candidates, counts and managed names under the one identity rule React gets
/// from `detect_clients`, never by matching names.
pub(super) fn apply_import_state(client: &mut ClientView, registry: &crate::registry::Registry) {
    let Some(detected) = client.detected.as_mut() else {
        return;
    };
    let configured = detected.servers.len();
    let slots = crate::clients::importable_server_slots(&detected.0, registry);
    // `movable_server_count` stays what the move migrates: every config server but
    // the gateway, in Toolport already or not, as React counts it.
    client.imported_names = crate::clients::managed_server_names(&detected.0, registry);
    detected.1 = slots
        .into_iter()
        .map(|(index, server, key)| (server, index >= configured, key))
        .collect();
    detected.2 = crate::clients::unconfirmed_server_slots(&detected.0, registry)
        .into_iter()
        .map(|(index, server, key)| (server, index >= configured, key))
        .collect();
}

pub(super) fn detect_client_views() -> Result<ClientSnapshot, String> {
    let mut clients = crate::clients::detect_clients_for_display()?;
    let registry = crate::registry::load()?;
    crate::clients::apply_entry_states(&mut clients, &registry.client_managed_entries);
    let shared_http_clients = registry
        .http_clients
        .iter()
        .filter_map(|client| client.id.strip_prefix("client:").map(str::to_string))
        .collect::<std::collections::HashSet<_>>();
    let mut clients = clients
        .into_iter()
        .map(ClientView::from_detected)
        .collect::<Vec<_>>();
    let all_access_id = registry.all_access_id();
    let default_access_id = registry.default_access_id();
    for client in &mut clients {
        apply_import_state(client, &registry);
        client.shared_http = shared_http_clients.contains(&client.id);
        let scope_owner = client.entry_owner_id();
        let discovery_mode = registry.client_discovery.get(scope_owner).cloned();
        client.scope_id = registry
            .client_scopes
            .get(scope_owner)
            .filter(|scope| {
                !scope.is_empty()
                    && !(scope.starts_with("@default-access:") && **scope == default_access_id)
            })
            .map(|scope| {
                if *scope == all_access_id {
                    crate::registry::ALL_ENABLED_ACCESS.to_string()
                } else {
                    scope.clone()
                }
            });
        client.scope_name = Some(client_access_label(&registry, client.scope_id.as_deref()));
        client.discovery_mode = discovery_mode;
        client.inherited_discovery = registry.chosen_global_discovery_mode().map(str::to_string);
    }
    clients.sort_by(client_order);
    let (sessions, sessions_error) = client_session_history();
    Ok(ClientSnapshot {
        clients,
        profiles: client_access_options(&registry),
        sessions,
        sessions_error,
        // Read off the main thread: it may look at an instance's home folder.
        t3_others: crate::clients::t3_code_other_instances(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerView {
    pub(super) origin_label: String,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) transport: String,
    pub(super) transport_id: String,
    pub(super) command: Option<String>,
    pub(super) args: Vec<String>,
    pub(super) launch: Option<crate::registry::LaunchConfig>,
    pub(super) url: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) inherit_env: bool,
    pub(super) hide_prompts: bool,
    pub(super) prefer_modern: bool,
    pub(super) secret_keys: Vec<String>,
    /// Nonsecret environment values, editable in Edit server.
    pub(super) plain_env: Vec<PlainEnvView>,
    pub(super) secret_references: std::collections::BTreeMap<String, String>,
    pub(super) client_credentials: Option<ClientCredentialsView>,
    pub(super) enabled: bool,
    pub(super) requires_review: bool,
    pub(super) team_route_removed: bool,
    /// An admin manages this server for the team: a member cannot edit,
    /// duplicate or remove it here.
    pub(super) team_managed: bool,
    /// Changes whenever anything a probe reads from the registry entry does.
    pub(super) probe_fingerprint: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlainEnvView {
    pub(super) key: String,
    pub(super) value: String,
    /// The saved sync choice, if any. `None` means sync's default applies.
    pub(super) portable: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClientCredentialsView {
    pub(super) client_id: String,
    pub(super) token_endpoint_auth_method: Option<String>,
    pub(super) scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RegistrySnapshot {
    pub(super) servers: Vec<ServerView>,
    pub(super) profiles: Vec<ProfileView>,
    pub(super) enabled_count: usize,
    pub(super) profile_count: usize,
    pub(super) active_profile_id: String,
    /// Whether this install is paired with a team. Drives the Team sidebar row,
    /// which has to appear the moment pairing writes the registry, not only on
    /// the next launch.
    pub(super) paired: bool,
    pub(super) personal_sync: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProfileView {
    pub(super) id: String,
    pub(super) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RegistryState {
    Ready(RegistrySnapshot),
    FirstRun,
    /// The registry exists but could not be read or parsed. Carries the cause.
    Unavailable(String),
    /// A newer Toolport wrote the registry. Carries the message to show.
    NewerVersion(String),
}

impl RegistrySnapshot {
    pub(super) fn from_registry(registry: Registry) -> Self {
        let active_profile_id = registry.active_profile_id();
        // Origin labels need only the registry's conflict map, not the disk
        // receipt timestamp. This conversion also runs after UI mutations.
        let sync_state = registry
            .team
            .as_ref()
            .and_then(|team| team.unknown_fields.get("personalSyncState"))
            .and_then(|value| {
                serde_json::from_value::<crate::personal_sync::SyncState>(value.clone()).ok()
            });
        let servers = registry
            .servers
            .iter()
            .filter(|server| !crate::clients::is_gateway_server(server))
            .map(|server| {
                let enabled = registry.server_enabled(&server.id);
                ServerView {
                    origin_label: if crate::personal_sync::is_personal(&registry) {
                        if crate::personal_sync::keep_local(server) {
                            tr("This machine only")
                        } else if sync_state.as_ref().is_some_and(|st| {
                            st.conflicts.contains_key(
                                server
                                    .unknown_fields
                                    .get("teamOriginalId")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or(&server.id),
                            )
                        }) {
                            tr("Sync conflict")
                        } else if !enabled && server.needs_team_enable_review() {
                            // Approved and on means reviewed, even though the
                            // gate would apply again to turning it back on.
                            tr("Needs review")
                        } else {
                            tr("Synced")
                        }
                    } else if server.source.as_deref().unwrap_or("").starts_with("team:") {
                        trf(
                            "Team · {name}",
                            &[(
                                "name",
                                &registry
                                    .team
                                    .as_ref()
                                    .and_then(|team| team.team_name.clone())
                                    .unwrap_or_else(|| tr("Shared")),
                            )],
                        )
                    } else {
                        tr("Personal")
                    },
                    id: server.id.clone(),
                    name: server.name.clone(),
                    transport: transport_label(&server.transport).to_string(),
                    transport_id: server.transport.clone(),
                    command: server.command.clone(),
                    args: server.args.clone(),
                    launch: server.launch.clone(),
                    url: server.url.clone(),
                    cwd: server.cwd.clone(),
                    inherit_env: server.inherit_env,
                    hide_prompts: server.hide_prompts,
                    prefer_modern: server.prefer_modern,
                    secret_references: server
                        .env
                        .iter()
                        .filter_map(|e| {
                            crate::secret_refs::reference_for(e)
                                .map(|r| (e.key.clone(), r.to_string()))
                        })
                        .chain(
                            server
                                .launch
                                .iter()
                                .flat_map(|l| &l.inputs)
                                .filter_map(|i| {
                                    crate::secret_refs::source(&i.unknown_fields)
                                        .ok()
                                        .flatten()
                                        .map(|r| (i.key.clone(), r.to_string()))
                                }),
                        )
                        .chain(
                            crate::secret_refs::headers(server)
                                .unwrap_or_default()
                                .into_iter()
                                .filter_map(|h| h.source.map(|r| (h.key, r.r#ref))),
                        )
                        .collect(),
                    secret_keys: server
                        .env
                        .iter()
                        .filter(|entry| entry.secret)
                        .map(|entry| entry.key.clone())
                        .chain(
                            crate::secret_refs::headers(server)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|h| {
                                    if h.source.is_some() {
                                        h.key
                                    } else {
                                        h.env.unwrap_or(h.key)
                                    }
                                }),
                        )
                        .collect(),
                    plain_env: server
                        .env
                        .iter()
                        .filter(|e| !e.secret && !e.unknown_fields.contains_key("source"))
                        .map(|e| PlainEnvView {
                            key: e.key.clone(),
                            value: e.value.clone().unwrap_or_default(),
                            portable: e
                                .unknown_fields
                                .get("portable")
                                .and_then(serde_json::Value::as_bool),
                        })
                        .collect(),
                    client_credentials: server.client_credentials.as_ref().map(|credentials| {
                        ClientCredentialsView {
                            client_id: credentials.client_id.clone(),
                            token_endpoint_auth_method: credentials
                                .token_endpoint_auth_method
                                .clone(),
                            scope: credentials.scope.clone(),
                        }
                    }),
                    enabled,
                    requires_review: !enabled && server.needs_team_enable_review(),
                    team_route_removed: !enabled
                        && server.unknown_fields.get("teamRouteRemoved")
                            == Some(&serde_json::json!(true)),
                    team_managed: crate::registry_controller::team_managed(&registry, server),
                    probe_fingerprint: probe_fingerprint(server),
                }
            })
            .collect::<Vec<_>>();
        let profiles = registry
            .profiles
            .iter()
            .map(|profile| ProfileView {
                id: profile.id.clone(),
                name: profile.name.clone(),
            })
            .collect();

        Self {
            enabled_count: servers.iter().filter(|server| server.enabled).count(),
            profile_count: registry.profiles.len(),
            active_profile_id,
            profiles,
            servers,
            paired: registry.team.is_some(),
            personal_sync: crate::personal_sync::is_personal(&registry),
        }
    }
}

fn probe_fingerprint(server: &crate::registry::ServerEntry) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_value(server)
        .map(|v| v.to_string())
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

pub(super) fn transport_label(transport: &str) -> &'static str {
    match transport {
        "stdio" => "Local stdio",
        "http" => "Remote HTTP",
        "sse" => "Remote SSE",
        _ => "Custom transport",
    }
}

/// Translate the presentation separately: canonical transport labels also
/// select branding fallbacks and must stay stable in ServerView/Catalog views.
pub(super) fn display_transport(transport: &str) -> String {
    match transport {
        "stdio" | "Local stdio" => tr("Local stdio"),
        "http" | "Remote HTTP" => tr("Remote HTTP"),
        "sse" | "Remote SSE" => tr("Remote SSE"),
        "Custom transport" => tr("Custom transport"),
        _ => transport.to_owned(),
    }
}

pub(super) fn load_read_only(path: Option<&Path>) -> RegistryState {
    let Some(path) = path else {
        return RegistryState::Unavailable("Could not resolve registry path".into());
    };
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RegistryState::FirstRun;
        }
        Err(error) => {
            eprintln!("toolport-gtk: could not read registry: {error}");
            return RegistryState::Unavailable(error.to_string());
        }
    };
    match registry::parse_registry_contents(&contents) {
        Ok(registry) => RegistryState::Ready(RegistrySnapshot::from_registry(registry)),
        Err(error) if registry::is_newer_version_error(&error) => {
            eprintln!("toolport-gtk: {error}");
            RegistryState::NewerVersion(error)
        }
        Err(error) => {
            eprintln!("toolport-gtk: could not parse registry: {error}");
            RegistryState::Unavailable(error)
        }
    }
}

pub(super) struct RegistryController {
    path: Option<PathBuf>,
    reader: Rc<super::io::SnapshotReader<RegistryState>>,
    monitors: RefCell<Vec<gio::FileMonitor>>,
}

impl RegistryController {
    pub(super) fn new(render: impl Fn(RegistryState) + 'static) -> Rc<Self> {
        let path = registry::resolved_path();
        let read_path = path.clone();
        Rc::new(Self {
            path,
            reader: super::io::SnapshotReader::new(
                move || load_read_only(read_path.as_deref()),
                render,
            ),
            monitors: RefCell::new(Vec::new()),
        })
    }

    pub(super) fn attach(self: &Rc<Self>, window: &adw::ApplicationWindow) {
        self.start_monitors();
        Self::reload_in_background(self);

        let controller = Rc::clone(self);
        super::io::on_window_closed(window, move || {
            controller.reader.stop();
            for monitor in controller.monitors.borrow_mut().drain(..) {
                monitor.cancel();
            }
        });
    }

    fn schedule_reload(controller: Weak<Self>) {
        let Some(controller) = controller.upgrade() else {
            return;
        };
        Self::reload_in_background(&controller);
    }

    /// Read and parse the registry off the GTK main thread. Registry file
    /// events arrive in bursts while other processes write, and a large
    /// registry must not stall the window.
    fn reload_in_background(controller: &Rc<Self>) {
        controller.reader.refresh();
    }

    pub(super) fn reload(self: &Rc<Self>) {
        Self::reload_in_background(self);
    }

    fn start_monitors(self: &Rc<Self>) {
        if !self.monitors.borrow().is_empty() {
            return;
        }
        let Some(path) = self.path.as_ref() else {
            return;
        };

        let mut monitors = Vec::new();
        if let Ok(monitor) = gio::File::for_path(path)
            .monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        {
            connect_reload(&monitor, Rc::downgrade(self));
            monitors.push(monitor);
        }
        if let Some(parent) = path.parent() {
            if let Ok(monitor) = gio::File::for_path(parent)
                .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            {
                let target = path.clone();
                let controller = Rc::downgrade(self);
                monitor.connect_changed(move |_, file, other_file, _| {
                    let changed_target = file.path().as_deref() == Some(target.as_path())
                        || other_file.and_then(gio::File::path).as_deref()
                            == Some(target.as_path());
                    if changed_target {
                        Self::schedule_reload(controller.clone());
                    }
                });
                monitors.push(monitor);
            }
        }
        *self.monitors.borrow_mut() = monitors;
    }
}

fn connect_reload(monitor: &gio::FileMonitor, controller: Weak<RegistryController>) {
    monitor.connect_changed(move |_, _, _, _| {
        RegistryController::schedule_reload(controller.clone());
    });
}

#[cfg(test)]
pub(super) mod tests {
    fn mcp(
        name: &str,
        command: Option<&str>,
        args: &[&str],
        url: Option<&str>,
    ) -> crate::clients::McpServer {
        crate::clients::McpServer {
            name: name.into(),
            transport: if url.is_some() { "http" } else { "stdio" }.into(),
            command: command.map(str::to_string),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            env_keys: Vec::new(),
            url: url.map(str::to_string),
        }
    }

    pub(in crate::linux_native) fn detected_fixture(
        servers: Vec<crate::clients::McpServer>,
        plugin_servers: Vec<crate::clients::McpServer>,
    ) -> crate::clients::DetectedClient {
        crate::clients::DetectedClient {
            discovery: crate::clients::discovery_capabilities("fixture"),
            id: "fixture".into(),
            name: "Fixture".into(),
            uses_connectors: false,
            location_removable: false,
            location_kept_by_t3_code: false,
            config_path: String::new(),
            config_exists: true,
            app_present: true,
            servers,
            plugin_servers,
            gateway_installed: false,
            entry_state: crate::clients::GatewayEntryState::Absent,
            error: None,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
        }
    }

    #[test]
    fn import_counts_and_names_follow_the_connection_not_the_name() {
        let mut registry = crate::registry::Registry::default();
        for (name, command, args) in [
            (
                "github",
                "npx",
                vec!["-y", "@modelcontextprotocol/server-github"],
            ),
            ("notes", "notes-mcp", vec![]),
        ] {
            let mut entry = crate::registry_controller::server_from_detected(
                &mcp(name, Some(command), &args, None),
                "other",
            );
            entry.id = name.into();
            registry.servers.push(entry);
        }
        // Imported earlier with its token moved to the keychain.
        let mut docs = crate::registry_controller::server_from_detected(
            &mcp("docs", None, &[], Some("https://docs.example.invalid/mcp")),
            "other",
        );
        docs.id = "docs".into();
        docs.unknown_fields.insert(
            "importedUrlKey".into(),
            crate::secrets::IMPORTED_URL_KEY.into(),
        );
        registry.servers.push(docs);
        let detected = detected_fixture(
            vec![
                mcp(
                    "docs",
                    None,
                    &[],
                    Some("https://docs.example.invalid/mcp?token=synthetic"),
                ),
                mcp(
                    "github",
                    None,
                    &[],
                    Some("https://api.githubcopilot.com/mcp/"),
                ),
                // Already in Toolport under another name.
                mcp("my-notes", Some("notes-mcp"), &[], None),
                mcp(
                    crate::clients::GATEWAY_ENTRY_NAME,
                    Some("toolport-gateway"),
                    &[],
                    None,
                ),
            ],
            vec![
                mcp("github", Some("npx"), &["-y", "@acme/github-mcp"], None),
                mcp("linear", Some("linear-mcp"), &[], None),
            ],
        );
        let mut client = super::ClientView::from_detected(detected);
        super::apply_import_state(&mut client, &registry);
        // "Move N servers" counts what the move migrates: every config server, those
        // already in Toolport and the one only the keychain could match too, as React
        // does. The gateway is not one.
        assert_eq!(client.movable_server_count, 3);
        assert_eq!(client.imported_names, ["my-notes"]);
        // Only the keychain could tell; listed for review, not imported or counted.
        let unconfirmed = &client.detected.as_ref().unwrap().2;
        assert_eq!(
            unconfirmed
                .iter()
                .map(|(server, plugin, _)| (server.name.as_str(), *plugin))
                .collect::<Vec<_>>(),
            [("docs", false)]
        );
        let importable = client
            .detected
            .as_ref()
            .unwrap()
            .1
            .iter()
            .map(|(server, plugin, _)| (server.name.as_str(), *plugin))
            .collect::<Vec<_>>();
        assert_eq!(
            importable,
            [
                ("github (2)", false),
                ("github (3)", true),
                ("linear", true)
            ]
        );
    }

    #[test]
    fn snapshot_conversion_does_not_open_the_sync_receipt() {
        let data = crate::registry::DataDirTestEnv::new("gtk-snapshot-no-io");
        let fifo = data.dir.join("registry.personal-sync-status.json");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the NUL-terminated path is a fixture-owned path and lives
        // throughout the call. A FIFO with no writer would block a disk read.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut registry = crate::registry::Registry {
            team: Some(
                serde_json::from_value(serde_json::json!({
                    "teamId":"fixture", "role":"admin", "serverUrl":"http://127.0.0.1:1",
                    "accountStatus":{"personalSync":true},
                    "personalSyncState":{"conflicts":{"one":{"name":"Remote"}}}
                }))
                .unwrap(),
            ),
            ..Default::default()
        };
        registry.servers.push(
            serde_json::from_value(serde_json::json!({
                "id":"one", "name":"One", "transport":"http", "url":"https://example.invalid/mcp",
                "env":[], "enabled":false, "source":"team:fixture", "personalSyncEntry":true
            }))
            .unwrap(),
        );
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            send.send(super::RegistrySnapshot::from_registry(registry))
                .unwrap()
        });
        let snapshot = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("snapshot conversion must not wait for the receipt FIFO");
        assert_eq!(snapshot.servers[0].origin_label, "Sync conflict");
    }

    /// A Run from a server's Tools tab, as the gateway records it: GTK names it
    /// as Toolport's Tools tab, not the process or the gateway it spawned.
    #[test]
    fn a_tools_tab_run_is_named_as_toolport() {
        let snapshot = super::ActivitySnapshot::from_entries(
            vec![serde_json::json!({
                "client": "adapter:toolport-tools-tab",
                "clientName": "toolport-gtk",
                "clientLabel": "toolport-gateway 2.3.6",
                "server": "slow", "tool": "echo", "ok": true, "durationMs": 9200,
            })],
            10,
        );
        let row = &snapshot.recent[0];
        assert_eq!(row.client.as_deref(), Some("Toolport Tools tab"));
        assert_eq!(row.client_label, None);
        let detail = super::super::activity_detail(row);
        assert!(detail.starts_with("Toolport Tools tab · "), "{detail}");
        assert!(!detail.contains("toolport-"), "{detail}");
    }

    #[test]
    fn historical_caller_paths_do_not_reach_native_rows_or_tooltips() {
        let snapshot = super::ActivitySnapshot::from_entries(
            vec![
                serde_json::json!({"client":"adapter:/home/private/customer.env", "clientLabel":"private/customer.env", "ok":true}),
            ],
            10,
        );
        let row = &snapshot.recent[0];
        assert_eq!(row.client.as_deref(), Some("[private]"));
        assert_eq!(row.client_label.as_deref(), Some("[private]"));
        assert!(row.client_id.is_none());
    }

    use super::*;
    use crate::registry::ServerEntry;

    #[test]
    fn activity_snapshot_distinguishes_missing_and_corrupt_telemetry() {
        let _guard = crate::registry::data_dir_test_lock();
        let dir = std::env::temp_dir().join(format!(
            "toolport-native-savings-read-{}",
            std::process::id()
        ));
        let _override = crate::registry::DataDirOverride::set(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = load_activity_snapshot().unwrap();
        assert_eq!(empty.savings_list_loads, 0);
        let path = dir.join("savings-v2.jsonl");
        std::fs::write(&path, "{broken\n").unwrap();
        assert!(load_activity_snapshot()
            .unwrap_err()
            .contains("could not read catalog telemetry"));
        std::fs::remove_file(path).unwrap();
        assert_eq!(load_activity_snapshot().unwrap().savings_list_loads, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn token_counts_compress_like_the_shipping_sidebar() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(950), "950");
        assert_eq!(format_token_count(12_340), "12.3k");
        assert_eq!(format_token_count(999_949), "999.9k");
        assert_eq!(format_token_count(4_500_000), "4.5M");
        for (value, expected) in [
            (999, "999"),
            (1_000, "1.0k"),
            (12_340, "12.3k"),
            (999_949, "999.9k"),
            (999_999, "1.0M"),
            (1_000_000, "1.0M"),
            (999_949_999, "999.9M"),
            (999_999_999, "1.0B"),
            (1_000_000_000, "1.0B"),
            (3_692_944_923, "3.7B"),
            (999_949_999_999, "999.9B"),
            (999_999_999_999, "1.0T"),
            (1_000_000_000_000, "1.0T"),
        ] {
            assert_eq!(format_token_count(value), expected);
        }
    }

    fn server(id: &str, name: &str, transport: &str) -> ServerEntry {
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: id.to_string(),
            name: name.to_string(),
            transport: transport.to_string(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: None,
            cwd: None,
            source: None,
            disabled_tools: Vec::new(),
            hide_prompts: false,
            prefer_modern: false,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    #[test]
    fn security_server_names_resolve_sanitized_dashed_ids() {
        let servers = vec![
            server("cloudflare-full-api", "Cloudflare (Full API)", "stdio"),
            server("team_linear-9e8960ea8459d20b", "Team Linear", "http"),
        ];
        let mut events = vec![
            serde_json::json!({"server":"cloudflare_full_api"}),
            serde_json::json!({"server":"team_linear_9e8960ea8459d20b"}),
        ];
        annotate_security_server_names(&mut events, &servers);
        assert_eq!(events[0]["server_name"], "Cloudflare (Full API)");
        assert_eq!(events[1]["server_name"], "Team Linear");
    }
    #[test]
    fn client_access_labels_show_migrated_default_all_and_missing_sets() {
        let mut registry = Registry::default();
        assert_eq!(
            client_access_label(&registry, None),
            "Default access (from Settings)"
        );
        registry.default_access_profile_id = Some("default".into());
        // The migrated set is named "Default": "Default access" beside it would
        // read as the same choice, so the label says where it comes from.
        assert_eq!(
            client_access_label(&registry, None),
            "Default access (from Settings)"
        );
        let options = client_access_options(&registry);
        assert_eq!(options[0].id, "");
        assert_eq!(options[0].name, "Default access (from Settings)");
        assert_eq!(options[1].id, "@all-enabled");
        registry.default_access_profile_id = None;
        registry.default_access_context_id = Some("default".into());
        registry.default_access_legacy_policy = true;
        assert_eq!(
            client_access_label(&registry, Some("")),
            "Default access (from Settings)"
        );
        assert_eq!(
            client_access_label(&registry, Some(crate::registry::ALL_ENABLED_ACCESS)),
            "All enabled servers"
        );
        assert_eq!(client_access_label(&registry, Some("default")), "Default");
        assert_eq!(
            client_access_label(&registry, Some("missing")),
            "missing (unavailable)"
        );
    }

    #[test]
    fn maps_only_non_secret_server_fields() {
        let mut registry = Registry::default();
        let mut local = server("local", "Files", "stdio");
        local.env.push(crate::registry::EnvVar {
            key: "TOKEN".into(),
            value: Some("must-not-enter-the-view".into()),
            secret: true,
            unknown_fields: Default::default(),
        });
        registry.servers.push(local);
        let mut remote = server("remote", "GitHub", "http");
        remote.hide_prompts = true;
        registry.servers.push(remote);
        registry.set_global_server_enabled("remote", true).unwrap();

        let fingerprints = registry
            .servers
            .iter()
            .map(probe_fingerprint)
            .collect::<Vec<_>>();
        let snapshot = RegistrySnapshot::from_registry(registry);

        assert_eq!(snapshot.enabled_count, 1);
        assert_eq!(snapshot.profile_count, 1);
        assert_eq!(
            snapshot.servers,
            vec![
                ServerView {
                    origin_label: tr("Personal"),
                    id: "local".into(),
                    name: "Files".into(),
                    transport: "Local stdio".into(),
                    transport_id: "stdio".into(),
                    command: None,
                    args: Vec::new(),
                    launch: None,
                    url: None,
                    cwd: None,
                    inherit_env: false,
                    hide_prompts: false,
                    prefer_modern: false,
                    secret_keys: vec!["TOKEN".into()],
                    plain_env: Vec::new(),
                    secret_references: Default::default(),
                    client_credentials: None,
                    enabled: false,
                    requires_review: false,
                    team_route_removed: false,
                    team_managed: false,
                    probe_fingerprint: fingerprints[0],
                },
                ServerView {
                    origin_label: tr("Personal"),
                    id: "remote".into(),
                    name: "GitHub".into(),
                    transport: "Remote HTTP".into(),
                    transport_id: "http".into(),
                    command: None,
                    args: Vec::new(),
                    launch: None,
                    url: None,
                    cwd: None,
                    inherit_env: false,
                    hide_prompts: true,
                    prefer_modern: false,
                    secret_keys: Vec::new(),
                    plain_env: Vec::new(),
                    secret_references: Default::default(),
                    client_credentials: None,
                    enabled: true,
                    requires_review: false,
                    team_route_removed: false,
                    team_managed: false,
                    probe_fingerprint: fingerprints[1],
                },
            ]
        );
    }

    #[test]
    fn removed_team_route_explanation_tracks_the_personal_switch() {
        let mut registry = Registry::default();
        let mut personal = server("personal", "Saved original", "http");
        personal
            .unknown_fields
            .insert("teamRouteRemoved".into(), serde_json::json!(true));
        registry.servers.push(personal);
        assert!(RegistrySnapshot::from_registry(registry.clone()).servers[0].team_route_removed);
        registry
            .set_global_server_enabled("personal", true)
            .unwrap();
        assert!(!RegistrySnapshot::from_registry(registry).servers[0].team_route_removed);
    }

    #[test]
    fn client_view_keeps_inventory_but_discards_config_details() {
        let detected = crate::clients::DetectedClient {
            id: "codex".into(),
            name: "Codex".into(),
            uses_connectors: false,
            location_removable: false,
            location_kept_by_t3_code: false,
            discovery: crate::clients::discovery_capabilities("codex"),
            config_path: "/private/config.toml".into(),
            config_exists: true,
            app_present: true,
            servers: vec![crate::clients::McpServer {
                name: "private".into(),
                transport: "stdio".into(),
                command: Some("secret-command".into()),
                args: vec!["secret-argument".into()],
                env_keys: vec!["SECRET_TOKEN".into()],
                url: None,
            }],
            plugin_servers: Vec::new(),
            gateway_installed: true,
            entry_state: crate::clients::GatewayEntryState::Managed,
            error: None,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
        };

        let view = ClientView::from_detected(detected);

        assert_eq!(view.server_count, 1);
        assert_eq!(view.gateway_state, ClientGatewayState::Connected);
        let rendered = format!("{view:?}");
        assert!(!rendered.contains("/private"));
        assert!(!rendered.contains("secret-command"));
        assert!(!rendered.contains("SECRET_TOKEN"));
    }

    #[test]
    fn activity_view_keeps_a_known_host_and_its_thread() {
        let snapshot = ActivitySnapshot::from_entries(
            vec![
                serde_json::json!({
                    "ts": 1, "server": "github", "tool": "a", "ok": true,
                    "clientName": "Claude Code", "host": "t3-code",
                    "hostThread": "465774fd-c52e-4b7e-9d5c-3f0f3a6f0a11"
                }),
                serde_json::json!({
                    "ts": 2, "server": "github", "tool": "b", "ok": true,
                    "clientName": "Codex", "host": "t3-code"
                }),
                serde_json::json!({
                    "ts": 3, "server": "github", "tool": "c", "ok": true,
                    "clientName": "Codex", "host": "elsewhere", "hostThread": "abc"
                }),
                serde_json::json!({
                    "ts": 4, "server": "github", "tool": "d", "ok": true,
                    "clientName": "Codex", "host": "t3-code", "hostThread": "bad id"
                }),
            ],
            100,
        );
        let hosts = snapshot
            .recent
            .iter()
            .map(|row| (row.host.as_deref(), row.host_thread.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            hosts,
            [
                (
                    Some("t3-code"),
                    Some("465774fd-c52e-4b7e-9d5c-3f0f3a6f0a11")
                ),
                (Some("t3-code"), None),
                (None, None),
                (Some("t3-code"), None),
            ]
        );
        assert_eq!(snapshot.recent[0].client.as_deref(), Some("Claude Code"));
    }

    #[test]
    fn activity_view_excludes_arguments_results_and_hashes() {
        let snapshot = ActivitySnapshot::from_entries(
            vec![serde_json::json!({
                "ts": 42,
                "server": "github",
                "tool": "create_issue",
                "ok": false,
                "durationMs": 125,
                "clientName": "Codex",
                "error": "permission denied",
                "args": { "token": "must-not-enter-the-view" },
                "result": "private-result",
                "argsHash": "private-hash"
            })],
            100,
        );

        assert_eq!(snapshot.call_count, 1);
        assert_eq!(snapshot.error_count, 1);
        assert_eq!(snapshot.average_duration_ms, Some(125));
        assert_eq!(snapshot.recent[0].client.as_deref(), Some("Codex"));
        let rendered = format!("{snapshot:?}");
        assert!(!rendered.contains("must-not-enter-the-view"));
        assert!(!rendered.contains("private-result"));
        assert!(!rendered.contains("private-hash"));
    }

    #[test]
    fn activity_summary_counts_all_calls_but_limits_recent_rows() {
        let entries = (0..105)
            .map(|index| {
                serde_json::json!({
                    "ts": index,
                    "server": "files",
                    "tool": "read",
                    "ok": index != 104,
                    "durationMs": 10
                })
            })
            .collect();

        let snapshot = ActivitySnapshot::from_entries(entries, 100);

        assert_eq!(snapshot.call_count, 105);
        assert_eq!(snapshot.recent.len(), 100);
        assert_eq!(snapshot.error_count, 1);
        assert_eq!(snapshot.average_duration_ms, Some(10));
    }

    #[test]
    fn p10c_approval_events_are_visible_without_inflating_calls_or_savings() {
        let mut entries = [
            "denied",
            "no_response",
            "withdrawn",
            "stale_state",
            "approved",
        ]
        .into_iter()
        .map(|decision| {
            serde_json::json!({
                "kind":"approval", "decision":decision, "server":"github",
                "tool":"delete_issue", "ok":false, "heldMs":90000,
                "client":"client:real", "clientName":"Claude Code", "clientLabel":"Claude Code 2.1"
            })
        })
        .collect::<Vec<_>>();
        entries.push(
            serde_json::json!({"server":"github", "tool":"list", "ok":true, "durationMs":10}),
        );
        entries.push(
            serde_json::json!({"server":"github", "tool":"list", "ok":false, "durationMs":30}),
        );
        let snapshot = ActivitySnapshot::from_entries(entries, 100);
        assert_eq!(snapshot.recent.len(), 7);
        assert_eq!(snapshot.call_count, 2);
        assert_eq!(snapshot.error_count, 1);
        assert_eq!(snapshot.average_duration_ms, Some(20));
        assert_eq!(snapshot.tokens_saved, 0);
        assert_eq!(
            snapshot.recent[0].approval_decision.as_deref(),
            Some("denied")
        );
        assert_eq!(snapshot.recent[0].client.as_deref(), Some("Claude Code"));
        assert_eq!(snapshot.recent[0].client_id.as_deref(), Some("client:real"));
        assert_eq!(snapshot.recent[0].duration_ms, Some(90000));
    }

    #[test]
    fn blank_activity_servers_use_the_qualified_tool_prefix() {
        let snapshot = ActivitySnapshot::from_entries(
            vec![serde_json::json!({
                "server": "",
                "tool": "cloudflare_full_api__create_pages_domain",
                "ok": false
            })],
            100,
        );

        assert_eq!(snapshot.recent[0].server, "cloudflare_full_api");
        assert_eq!(
            activity_server(&serde_json::json!({ "tool": "unqualified" })),
            "Unknown server"
        );
    }

    #[test]
    fn empty_activity_has_no_average_and_never_divides_by_zero() {
        let snapshot = ActivitySnapshot::from_entries(Vec::new(), 100);

        assert_eq!(snapshot.call_count, 0);
        assert_eq!(snapshot.average_duration_ms, None);
        assert!(snapshot.recent.is_empty());
    }

    #[test]
    fn activity_errors_keep_their_whole_text_for_the_expanded_row() {
        let error = format!("first line\n{}", "private-ish detail ".repeat(30));
        let text = activity_error_text(&error);

        assert_eq!(text, error.trim());
        assert!(!text.ends_with('…'));
        assert_eq!(
            activity_error_text(r#"{"errors":[{"message":"Authentication error"}]}"#),
            "Authentication error"
        );
    }

    #[test]
    fn read_only_load_does_not_change_registry_bytes() {
        let path = std::env::temp_dir().join(format!(
            "toolport-gtk-registry-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let registry = Registry::default();
        let original = serde_json::to_vec_pretty(&registry).unwrap();
        std::fs::write(&path, &original).unwrap();

        assert!(matches!(
            load_read_only(Some(&path)),
            RegistryState::Ready(_)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn later_reads_reflect_an_external_registry_change() {
        let path = std::env::temp_dir().join(format!(
            "toolport-gtk-refresh-registry-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let mut registry = Registry::default();
        std::fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();

        let RegistryState::Ready(initial) = load_read_only(Some(&path)) else {
            panic!("the initial registry should load");
        };
        assert!(initial.servers.is_empty());

        registry.servers.push(server("files", "Files", "stdio"));
        registry.set_global_server_enabled("files", true).unwrap();
        std::fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();

        let RegistryState::Ready(updated) = load_read_only(Some(&path)) else {
            panic!("the updated registry should load");
        };
        assert_eq!(updated.servers.len(), 1);
        assert_eq!(updated.enabled_count, 1);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_and_invalid_registries_are_not_silently_defaulted() {
        let missing = std::env::temp_dir().join(format!(
            "toolport-gtk-missing-registry-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        assert_eq!(load_read_only(Some(&missing)), RegistryState::FirstRun);

        let invalid = missing.with_file_name(format!(
            "toolport-gtk-invalid-registry-{}.json",
            std::process::id()
        ));
        std::fs::write(&invalid, b"{ invalid").unwrap();
        assert!(matches!(
            load_read_only(Some(&invalid)),
            RegistryState::Unavailable(cause) if !cause.is_empty()
        ));
        let _ = std::fs::remove_file(invalid);
    }

    #[test]
    fn a_newer_registry_schema_is_refused_not_shown() {
        let newer = std::env::temp_dir().join(format!(
            "toolport-gtk-newer-registry-{}.json",
            std::process::id()
        ));
        let contents = r#"{"version":99,"servers":[],"profiles":[],"activeProfileId":"default"}"#;
        std::fs::write(&newer, contents).unwrap();
        let RegistryState::NewerVersion(message) = load_read_only(Some(&newer)) else {
            panic!("a newer schema must not load as a snapshot");
        };
        assert!(registry::is_newer_version_error(&message), "{message}");
        assert_eq!(std::fs::read_to_string(&newer).unwrap(), contents);
        let _ = std::fs::remove_file(newer);
    }
}
