//! Client adapter layer.
//!
//! Each supported MCP client stores its servers in its own file, in its own
//! location, in its own format. This module knows how to find each client's
//! config and read its servers into one canonical shape, so the rest of the
//! app never has to care about per-client differences.
//!
//! Security note: we surface env-variable *names* but never their *values*.
//! Those values are secrets (API keys, tokens) and must not leak to the UI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::registry::{ManagedEntry, ServerEntry};

pub(crate) mod backup_local;
#[cfg(windows)]
pub(crate) mod backup_permissions;
pub(crate) mod backup_storage;
pub(crate) mod backup_vault;
mod claude_add;
mod claude_profiles;
pub use claude_profiles::ClaudeProfile;
mod diagnostics;
mod disconnect;
mod recovery_values;
pub(crate) use disconnect::for_purge as disconnect_all_for_purge;
pub use disconnect::{all as disconnect_all, ClientResult as DisconnectResult};
mod codewhale;
mod discovery;
mod dsh;
mod locations;
mod reasonix;
pub(crate) mod reasonix_paths;
mod synced;
mod t3code;
mod vibe;
pub use discovery::{chosen_mode as chosen_discovery_mode, DiscoveryCapabilities};
pub(crate) use locations::folder_key as claude_profile_key;
#[cfg(feature = "test-support")]
pub use locations::measure_scan as measure_client_location_scan;
pub use locations::{
    add_client_location, client_location_types, remove_client_location, ClientLocationType,
};
#[cfg(test)]
mod gateway_path_tests;
pub use t3code::{
    other_instances as t3_code_other_instances, revision as t3_code_revision, T3CodeGap,
    T3CodeOther, T3CodeUse,
};
#[cfg(test)]
mod legacy_shared_http_tests;
mod moved;
mod mutation;
mod nullclaw;
#[cfg(test)]
mod paths_tests;
pub mod recovery;
mod relocate;
mod restore;
pub(crate) mod shared;
mod toml_preservation;
#[cfg(test)]
mod typed_entries_tests;
pub(crate) use restore::after_capture_conflict as record_config_capture_conflict;
pub(crate) use restore::after_rollback as record_config_rollback;
#[cfg(test)]
mod codex_settings_tests;
#[cfg(test)]
mod data_dir_pin_tests;
pub(crate) mod nanobot;
pub(crate) mod openclaw;
mod openhands;
mod picoclaw;
#[cfg(test)]
mod round3_tests;
#[cfg(test)]
mod round4_tests;
#[cfg(test)]
mod round5_tests;
mod rovo;
mod zcode;

/// One MCP server, normalized across every client format.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServer {
    pub name: String,
    /// "stdio" | "http" | "sse" | "unknown"
    pub transport: String,
    #[serde(serialize_with = "crate::import_credentials::serialize_command")]
    pub command: Option<String>,
    #[serde(serialize_with = "crate::import_credentials::serialize_args")]
    pub args: Vec<String>,
    /// Names of env vars only. Values are deliberately omitted (secrets).
    pub env_keys: Vec<String>,
    #[serde(serialize_with = "crate::import_credentials::serialize_url")]
    pub url: Option<String>,
}

/// Ownership of the gateway entry under our name in a client config (SOU-406).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum GatewayEntryState {
    /// We wrote it (or pre-record install that still looks like our binary).
    Managed,
    /// An identity-matching entry exists but is not what we last wrote (or, with
    /// no ownership record, its command is not a Toolport gateway binary).
    Customized,
    /// No identity-matching gateway entry.
    Absent,
}

/// The result of probing a single client on this machine.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedClient {
    pub id: String,
    pub name: String,
    /// True for clients that manage servers through a UI/account connector system
    /// (Claude Desktop) rather than the local config file. Their file-based count
    /// is misleading, so the UI shows a connector indicator instead.
    pub uses_connectors: bool,
    pub location_removable: bool,
    /// A T3 Code home T3 Code still lists, so it cannot be forgotten yet. The shells show
    /// Remove location disabled with why instead of hiding it.
    pub location_kept_by_t3_code: bool,
    pub discovery: DiscoveryCapabilities,
    pub config_path: String,
    pub config_exists: bool,
    /// Whether the client app appears installed on this machine, independent of
    /// whether it has an MCP config yet. Inferred from the existence of the
    /// client's own data directory (the config file's parent). Lets us tell
    /// "installed but no servers" apart from "not installed at all", so we don't
    /// label a present client "not found" or write a config into a client that
    /// isn't here.
    pub app_present: bool,
    pub servers: Vec<McpServer>,
    /// Servers that live outside the main config file but are still readable
    /// (e.g. Cursor plugin servers). Read-only inventory - managed by the client.
    pub plugin_servers: Vec<McpServer>,
    /// Whether the Toolport gateway is currently installed in this client's config.
    pub gateway_installed: bool,
    /// First-class ownership of that entry: managed by us, hand-customized, or
    /// absent (SOU-406). Computed with the registry ownership record when present.
    pub entry_state: GatewayEntryState,
    /// Set when the config exists but could not be read or parsed.
    #[serde(serialize_with = "serialize_config_error")]
    pub error: Option<String>,
    /// Set when several Claude Code profiles are listed, to tell them apart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_profile: Option<ClaudeProfile>,
    /// The T3 Code provider instances that use this config. Empty without T3 Code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub t3_code: Vec<T3CodeUse>,
    /// Set when this client's config file holds one Toolport entry for several clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<SharedEntry>,
}

impl DetectedClient {
    /// Whether this client counts as present on the machine. Clients whose config file
    /// sits at a generic home path (such as Visual Studio's `%USERPROFILE%\.mcp.json`)
    /// require their install marker rather than treating any file at that path as an install.
    pub fn is_present(&self) -> bool {
        if requires_install_marker(&self.id) {
            self.app_present
        } else {
            self.app_present || self.config_exists
        }
    }
}

/// A joined client shows whose entry it uses; the carrier lists who stays on it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedEntry {
    pub joined: bool,
    pub with: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carrier_id: Option<String>,
}

fn serialize_config_error<S: serde::Serializer>(
    error: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    error
        .as_ref()
        .map(|_| "Could not read this client config. Check its syntax and file permissions.")
        .serialize(serializer)
}

/// How a given client stores its server list.
#[derive(Clone, Copy, Serialize, serde::Deserialize)]
enum Format {
    /// JSON with a top-level `mcpServers` object (Claude Desktop, Windsurf, ...).
    JsonMcpServers,
    /// Cursor's `mcpServers` object. Standard shape, but Cursor documents `type` as a
    /// required field, so stdio entries carry `"type": "stdio"`.
    JsonCursorMcpServers,
    /// GitHub Copilot CLI's `mcpServers` object. Entries use the standard JSON
    /// shape but require a `tools` allowlist; Toolport enables every gateway tool.
    JsonCopilotMcpServers,
    /// Factory Droid's `mcpServers` object. Standard JSON shape, but every
    /// entry requires a `"type"` field ("stdio" for local servers).
    JsonDroidMcpServers,
    /// Amp's shared settings file stores servers under the literal dotted
    /// top-level key `amp.mcpServers` (not a nested `amp` object).
    JsonAmpMcpServers,
    /// NullClaw stores a top-level mcp_servers map in its shared config.json.
    JsonNullClawMcpServers,
    /// Qwen Code's top-level `mcpServers` object. Stdio entries use the standard
    /// command/args/env shape, while remote entries distinguish SSE (`url`) from
    /// streamable HTTP (`httpUrl`) and store credentials under `headers`.
    JsonQwenMcpServers,
    /// Kimi Code's top-level `mcpServers` object (`~/.kimi-code/mcp.json`).
    /// Stdio entries use the standard command/args/env shape; remote entries are
    /// streamable HTTP unless they carry `transport: "sse"` (Kimi ignores the
    /// `type` hint other clients use), and bearer auth is declared via
    /// `bearerTokenEnvVar` naming a shell env var that holds the token.
    JsonKimiMcpServers,
    /// Rovo stores the transport explicitly on local and remote entries.
    JsonRovoMcpServers,
    /// Auggie and Qoder CLI store `mcpServers` alongside other user settings.
    /// Reject a non-object root instead of replacing it.
    JsonAuggieMcpServers,
    /// ZCode CLI and desktop share the user config's nested `mcp.servers` map.
    JsonZCodeMcp,
    /// JSON with a top-level `servers` object (VS Code). VS Code requires `type` on
    /// every entry, `"stdio"` for a local command.
    JsonServers,
    /// JSON with a top-level `mcp` object (Crush).
    JsonMcp,
    /// JSON/JSONC with a top-level `mcp` object (OpenCode, Kilo Code). Local
    /// entries store the full argv in `command` and env vars in `environment`;
    /// remote entries use `type: "remote"` plus `url` and optional `headers`.
    JsonOpenCodeMcp,
    /// JSONC with a top-level `context_servers` object (Zed). Same per-server shape
    /// as mcpServers; the file is read leniently (comments + trailing commas) and
    /// never wiped on a parse failure (it holds the user's whole editor config).
    JsonContextServers,
    /// TOML with `[mcp_servers.<name>]` tables (Codex CLI).
    TomlMcpServers,
    /// YAML with a top-level `extensions` map (Goose). Each entry is an
    /// `{enabled, type, name, cmd, args, envs, ...}` record; `cmd`/`envs` (not
    /// `command`/`env`) and a `type` tag distinguish it from mcpServers. The file
    /// also holds the user's model config, so it's read leniently and never wiped.
    YamlExtensions,
    /// YAML with a top-level `mcp_servers` map (Hermes). Each entry has
    /// `command`/`args` (stdio) or `url` (http/sse), with optional `headers`,
    /// `timeout`, `connect_timeout`, etc. The file also holds user model/config.
    YamlMcpServers,
    /// YAML with a top-level `mcpServers` list (Continue).
    /// Each entry is a server object with fields like `name`, `command`,
    /// `args`, `env`, `type`, `url`, etc.
    YamlMcpServersList,
    /// DeepSeek Harness Cordis patch file: a top-level YAML list of loader rows,
    /// MCP servers being `@deepseek-ai/dsh-mcp-client` entries in `insert` rows.
    /// Edited on the text so comments and `!!js` expressions survive; see `dsh`.
    YamlDshPatch,
    /// Reasonix's global `config.toml`: `[[plugins]]` tables named by `name`,
    /// edited with `toml_edit`; see `reasonix`.
    TomlReasonixPlugins,
    /// Mistral Vibe's `config.toml`: `[[mcp_servers]]` tables named by `name`,
    /// each with a `transport`, edited like Reasonix's; see `vibe`.
    TomlVibeMcpServers,
    /// Codewhale's strict JSON `mcp.json`, servers under `servers` or the
    /// `mcpServers` alias (never both); see `codewhale`.
    JsonCodewhaleServers,
    /// OpenClaw's JSON5 gateway config, servers under the nested `mcp.servers`
    /// map with an explicit `transport`; see `openclaw`.
    JsonOpenClawMcp,
    /// The OpenHands CLI's strict JSON `mcp.json`, fastmcp's `mcpServers` map
    /// with an explicit `transport` for remote servers; see `openhands`.
    JsonOpenHandsMcpServers,
    /// nanobot's strict JSON `config.json`, servers under the nested
    /// `tools.mcpServers` map with nanobot's `type` names; see `nanobot`.
    JsonNanobotMcp,
    /// PicoClaw's strict JSON `config.json`, servers under `tools.mcp.servers`,
    /// each with its own `enabled` beside the global `tools.mcp.enabled`; see
    /// `picoclaw`.
    JsonPicoClawMcp,
}

struct CombinedToolNameBudget {
    total: usize,
    separator: usize,
}

/// The tool names a client accepts, when they are narrower than the default.
struct ToolNameRule {
    combined_budget: Option<CombinedToolNameBudget>,
    /// The client rejects a tool name containing `__`; see [`crate::router::AliasRule`].
    dashed: bool,
}

struct ClientDef {
    id: &'static str,
    name: &'static str,
    location: Option<locations::ClientLocation>,
    format: Format,
    discovery: DiscoveryCapabilities,
    tool_names: Option<ToolNameRule>,
    uses_connectors: bool,
    /// Resolves the absolute config path for the current OS, if determinable.
    path: fn() -> Option<PathBuf>,
    /// Optional scan for servers stored outside the main config file but still
    /// readable (e.g. Cursor plugin manifests).
    plugin_scan: Option<fn() -> Vec<McpServer>>,
}

impl ClientDef {
    fn client_id(&self) -> &str {
        self.location
            .as_ref()
            .map(|row| row.id.as_str())
            .unwrap_or(self.id)
    }
}

fn supported_on(id: &str, platform: Platform) -> bool {
    match id {
        "visual-studio" => matches!(platform, Platform::Windows),
        "copilot-xcode" => matches!(platform, Platform::MacOs),
        _ => true,
    }
}

fn supported_on_current_os(id: &str) -> bool {
    supported_on(id, Platform::current())
}

fn machine_defs(include_detected: bool) -> Vec<ClientDef> {
    let mut definitions: Vec<ClientDef> = defs()
        .into_iter()
        .filter(|def| supported_on_current_os(def.id))
        .collect();
    let locations = if include_detected {
        locations::all()
    } else {
        locations::saved().unwrap_or_default()
    };
    for location in locations {
        if let Some(mut def) = defs()
            .into_iter()
            .find(|def| def.id == location.client_type && supported_on_current_os(def.id))
        {
            def.location = Some(location);
            definitions.push(def);
        }
    }
    unique_config_definitions(definitions)
}

// The main configured path keeps its existing identity and ownership. A file
// must never be maintained through both a main and a location client ID.
fn unique_config_definitions(mut definitions: Vec<ClientDef>) -> Vec<ClientDef> {
    let main_paths: Vec<_> = definitions
        .iter()
        .filter(|def| def.location.is_none())
        .filter_map(|def| {
            resolved_definition_path(def)
                .ok()
                .map(|path| (def.id, std::fs::canonicalize(&path).unwrap_or(path)))
        })
        .collect();
    let mut seen = Vec::new();
    definitions.retain(|def| {
        let Ok(path) = resolved_definition_path(def) else {
            return true;
        };
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let identity = (def.id, path);
        if def.location.is_some() && main_paths.contains(&identity) {
            return false;
        }
        if def.location.is_some() && seen.contains(&identity) {
            return false;
        }
        seen.push(identity);
        true
    });
    definitions
}

/// Resolve Auto without changing serialized per-client overrides. The global default
/// remains for anonymous connections; identified clients use their capability table.
pub fn client_discovery_mode(registry: &crate::registry::Registry, id: &str) -> &'static str {
    let mode = registry
        .client_discovery_mode(id)
        .or_else(|| {
            id.strip_prefix("client:")
                .and_then(|adapter| registry.client_discovery_mode(adapter))
        })
        // A global mode the user chose beats the client's built-in default.
        .or_else(|| registry.chosen_global_discovery_mode());
    discovery_capabilities(id).resolve_mode(mode)
}

/// Auto's small-catalog Full limit for this client, or `None` when a per-client
/// or global choice decides the mode instead of Auto.
pub fn auto_full_max_tools(registry: &crate::registry::Registry, id: &str) -> Option<usize> {
    let id = id.strip_prefix("adapter:").unwrap_or(id);
    let chosen = registry
        .client_discovery_mode(id)
        .or_else(|| {
            id.strip_prefix("client:")
                .and_then(|adapter| registry.client_discovery_mode(adapter))
        })
        .or_else(|| registry.chosen_global_discovery_mode());
    discovery_capabilities(id).auto_full_max_tools_for(chosen)
}

pub fn discovery_capabilities(id: &str) -> DiscoveryCapabilities {
    // Adapter routing wraps legacy client IDs too. Only the capability lookup
    // uses this spelling; authorization and result ownership keep the wire ID.
    let id = id.strip_prefix("adapter:").unwrap_or(id);
    discovery::capabilities(
        id.strip_prefix("client:")
            .unwrap_or(id)
            .split('@')
            .next()
            .unwrap_or(id),
    )
}

/// Client limits apply to the registered server key, profile separator overhead and alias.
pub fn client_tool_name_limit(id: Option<&str>, registered_key: &str) -> usize {
    client_alias_rule(id, registered_key).limit
}

/// How the gateway spells tool aliases for one client.
pub fn client_alias_rule(id: Option<&str>, registered_key: &str) -> crate::router::AliasRule {
    let id = id.unwrap_or("");
    let id = id.strip_prefix("adapter:").unwrap_or(id);
    let id = id.strip_prefix("client:").unwrap_or(id);
    let id = id.split('@').next().unwrap_or(id);
    let Some(rule) = defs()
        .into_iter()
        .find(|profile| profile.id == id)
        .and_then(|profile| profile.tool_names)
    else {
        return crate::router::AliasRule::default();
    };
    crate::router::AliasRule {
        limit: rule
            .combined_budget
            .map(|combined| {
                combined
                    .total
                    .saturating_sub(registered_key.len() + combined.separator)
                    .min(64)
            })
            .unwrap_or(64),
        dashed: rule.dashed,
    }
}

/// The name Toolport uses for its own entry when installed into a client config.
/// This is the user-visible label the entry shows up as inside every client (e.g.
/// Claude Desktop lists it as this). Wire identifiers now prefer `TOOLPORT_*`
/// (with `CONDUIT_*` still accepted). Bundle id and keychain access-group stay
/// on the pre-rename identity so OS installs/updates keep working. See
/// [`LEGACY_GATEWAY_ENTRY_NAME`] for the entry-name migration path.
pub const GATEWAY_ENTRY_NAME: &str = "toolport";

/// Settings Toolport writes into its own Codex entry, each only when the user has not
/// set it (or an alias Codex reads for it). A value the user wrote, either way, stays.
/// Grok shares Codex's TOML format but gets none of these.
///
/// Codex defaults, read from openai/codex `codex-rs/codex-mcp/src/rmcp_client.rs` on
/// 2026-11-15: startup 30 s (10 s before rust-v0.118.0, #16080) and tool calls 300 s
/// (60 s before rust-v0.105.0, then 120 s until rust-v0.141.0, #28234). Codex's config
/// reference still says 10 s and 60 s. Older Codex builds keep the old defaults.
///
/// - `supports_parallel_tool_calls = true`: Codex runs a server's calls one at a time
///   by default. The stdio adapter dispatches each request on its own worker and the
///   daemon serves each on its own thread, with server-to-client requests and approval
///   prompts matched by id, so overlapping calls are safe. Applies to the shared HTTP
///   entry too, which reaches the same daemon dispatch.
/// - `startup_timeout_sec = 75`: Codex waits 30 s (10 s on older builds) for initialize
///   and the first tool list. A cold adapter can spend up to 20 s on daemon election
///   (`daemon::ELECTION_TIMEOUT`), 10 s waiting for the daemon (`daemon::READY_TIMEOUT`),
///   30 s on a private gateway when the daemon is wedged
///   (`PRIVATE_GATEWAY_READY_TIMEOUT`), then 8 s holding the first full list for
///   Codex's servers (`cold_full_list_wait_ms`): 68 s, plus margin. `startup_timeout_ms`
///   counts as set because Codex prefers the `_sec` key over it. Not written for the
///   shared HTTP entry: the app already serves it, so only the 8 s list wait applies.
/// - `tool_timeout_sec = 600`: Codex fails a call after 300 s (60 s on older builds).
///   Through Toolport a call can wait 120 s for a human approval
///   (`approval::DEFAULT_TIMEOUT_SECS`) and then run its own downstream call, an upstream
///   elicitation can wait 120 s (`UPSTREAM_INTERACTIVE_TIMEOUT`), a script runs up to its
///   60 s wall clock plus the calls it makes, and a server's `requestTimeoutMs` may be
///   longer still. The adapter fails any one request at 600 s (`REQUEST_TIMEOUT` in
///   `stdio_adapter.rs`), so a longer Codex limit could never help and a shorter one can
///   cut off a call Toolport would finish. Applies to the shared HTTP entry too.
const CODEX_GATEWAY_SETTINGS: &[CodexSetting] = &[
    CodexSetting {
        key: "supports_parallel_tool_calls",
        aliases: &[],
        value: CodexValue::Bool(true),
        http: true,
    },
    CodexSetting {
        key: "startup_timeout_sec",
        aliases: &["startup_timeout_ms"],
        value: CodexValue::Seconds(75),
        http: false,
    },
    CodexSetting {
        key: "tool_timeout_sec",
        aliases: &[],
        value: CodexValue::Seconds(600),
        http: true,
    },
];

struct CodexSetting {
    key: &'static str,
    /// Other keys Codex reads for the same setting; any of them counts as set.
    aliases: &'static [&'static str],
    value: CodexValue,
    /// Whether the setting is written for the shared HTTP (`url`) entry.
    http: bool,
}

#[derive(Clone, Copy)]
enum CodexValue {
    Bool(bool),
    Seconds(i64),
}

impl CodexValue {
    fn json(self) -> serde_json::Value {
        match self {
            CodexValue::Bool(value) => value.into(),
            CodexValue::Seconds(value) => value.into(),
        }
    }

    fn toml(self) -> toml_edit::Value {
        match self {
            CodexValue::Bool(value) => value.into(),
            CodexValue::Seconds(value) => value.into(),
        }
    }
}

/// Keys a client saves into a server's entry, such as Pi's tool settings,
/// Antigravity's `disabled` switch and ForgeCode's `disable` and `timeout`.
/// Rewrites keep these settings. They don't count as manual edits, and
/// Disconnect removes them with the entry.
fn client_entry_settings(client_id: &str) -> &'static [&'static str] {
    match client_id.split('@').next().unwrap_or(client_id) {
        "pi" => &[
            "enabled",
            "exposure",
            "toolExposure",
            "lifecycle",
            "idleTimeout",
        ],
        "antigravity" => &["disabled"],
        "forgecode" => &["disable", "timeout"],
        _ => &[],
    }
}

/// `entry` with the [`client_entry_settings`] the client saved into Toolport's current
/// entry in `path`. Any other client, or a file without such an entry, gets `entry` as
/// it is.
fn with_client_settings(
    client_id: &str,
    format: Format,
    path: &Path,
    entry: &ServerEntry,
) -> ServerEntry {
    let mut entry = entry.clone();
    let keys = client_entry_settings(client_id);
    if keys.is_empty() || !matches!(format, Format::JsonMcpServers) {
        return entry;
    }
    let Some(root) = read_config_file(path)
        .ok()
        .and_then(|text| mutation::value(format, Some(&text)).ok())
    else {
        return entry;
    };
    let Some(prior) = root["mcpServers"].as_object().and_then(|servers| {
        servers
            .get(GATEWAY_ENTRY_NAME)
            .filter(|value| gateway_edit_matches(GATEWAY_ENTRY_NAME, value["command"].as_str()))
            .or_else(|| {
                servers
                    .iter()
                    .find(|(name, value)| gateway_edit_matches(name, value["command"].as_str()))
                    .map(|(_, value)| value)
            })
    }) else {
        return entry;
    };
    copy_client_settings(&mut entry, prior, keys);
    entry
}

fn copy_client_settings(entry: &mut ServerEntry, prior: &serde_json::Value, keys: &[&str]) {
    for key in keys {
        if let Some(value) = prior.get(*key) {
            entry.unknown_fields.insert(key.to_string(), value.clone());
        }
    }
}

/// Codex, including a Codex home added as a location (`codex@<key>`).
fn is_codex_client(client_id: &str) -> bool {
    client_id == "codex" || client_id.starts_with("codex@")
}

/// The Codex settings for a stdio (`http == false`) or shared HTTP entry.
fn codex_settings(http: bool) -> impl Iterator<Item = &'static CodexSetting> {
    CODEX_GATEWAY_SETTINGS
        .iter()
        .filter(move |setting| !http || setting.http)
}

/// Every Codex setting key for the transport, which is what the ownership record holds
/// once Toolport has handled the entry.
fn codex_setting_keys(http: bool) -> Vec<String> {
    codex_settings(http)
        .map(|setting| setting.key.to_string())
        .collect()
}

/// Client-specific keys a fresh gateway entry carries beyond command, args and env.
fn gateway_entry_client_fields(client_id: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    if is_codex_client(client_id) {
        for setting in codex_settings(false) {
            fields.insert(setting.key.to_string(), setting.value.json());
        }
    }
    fields
}

/// The Codex settings a gateway entry asks for, with the keys that count as already set.
fn codex_settings_for(
    entry: &ServerEntry,
) -> impl Iterator<Item = (&'static str, &'static [&'static str], toml_edit::Value)> + '_ {
    CODEX_GATEWAY_SETTINGS.iter().filter_map(move |setting| {
        let value = match entry.unknown_fields.get(setting.key)? {
            serde_json::Value::Bool(value) => toml_edit::Value::from(*value),
            serde_json::Value::Number(value) => toml_edit::Value::from(value.as_i64()?),
            _ => return None,
        };
        Some((setting.key, setting.aliases, value))
    })
}

/// The Codex settings a gateway entry in `config_text` lacks and Toolport has not
/// handled before (`handled`, from the ownership record). A key the user deleted after
/// Toolport wrote it is handled, so it is never added back. Unparseable text or a
/// missing entry lacks nothing, so this never forces a rewrite on its own.
fn codex_entry_missing_settings(
    client_id: &str,
    entry_name: &str,
    config_text: Option<&str>,
    handled: &[String],
    http: bool,
) -> Vec<&'static CodexSetting> {
    if !is_codex_client(client_id) {
        return Vec::new();
    }
    let Some(doc) = config_text.and_then(|text| text.parse::<toml::Table>().ok()) else {
        return Vec::new();
    };
    let Some(entry) = doc
        .get("mcp_servers")
        .and_then(|servers| servers.get(entry_name))
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    let present = |setting: &CodexSetting| {
        entry.contains_key(setting.key)
            || setting
                .aliases
                .iter()
                .any(|alias| entry.contains_key(*alias))
    };
    // No record of what Toolport handled (an install from before it kept one, or a
    // reset or restored data dir): if the entry carries any of these settings, the
    // missing ones were removed on purpose. Only an entry with none of them, which is
    // what every earlier Toolport wrote, gets them, once.
    if handled.is_empty() && CODEX_GATEWAY_SETTINGS.iter().any(present) {
        return Vec::new();
    }
    codex_settings(http)
        .filter(|setting| !handled.iter().any(|key| key == setting.key) && !present(setting))
        .collect()
}

/// The Codex settings a connect will add to the client's Toolport entry, as the TOML
/// lines the review shows before the user confirms. A connect writes each one only
/// when it is not set, so a setting already in the entry is left out.
pub(crate) fn codex_gateway_settings_preview(
    client_id: &str,
    config_text: Option<&str>,
) -> Vec<String> {
    if !is_codex_client(client_id) {
        return Vec::new();
    }
    let entry = config_text
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|doc| {
            doc.get("mcp_servers")?
                .get(GATEWAY_ENTRY_NAME)?
                .as_table()
                .cloned()
        })
        .unwrap_or_default();
    codex_settings(false)
        .filter(|setting| {
            !entry.contains_key(setting.key)
                && !setting
                    .aliases
                    .iter()
                    .any(|alias| entry.contains_key(*alias))
        })
        .map(|setting| format!("{} = {}", setting.key, setting.value.toml()))
        .collect()
}

/// [`codex_gateway_settings_preview`] for a client's current config file.
pub fn codex_gateway_settings_for_connect(client_id: &str) -> Vec<String> {
    let text = find_def(client_id)
        .and_then(|def| resolved_definition_path(&def).ok())
        .and_then(|path| read_config_file(&path).ok());
    codex_gateway_settings_preview(client_id, text.as_deref())
}

/// The ownership record with every Codex setting for its transport marked as handled,
/// or `None` when it already is (or the client is not Codex).
fn codex_settings_marked(client_id: &str, record: &ManagedEntry) -> Option<ManagedEntry> {
    if !is_codex_client(client_id) {
        return None;
    }
    let keys = codex_setting_keys(record.transport == "sharedHttp");
    if keys.iter().all(|key| record.codex_settings.contains(key)) {
        return None;
    }
    let mut marked = record.clone();
    for key in keys {
        if !marked.codex_settings.contains(&key) {
            marked.codex_settings.push(key);
        }
    }
    Some(marked)
}

/// [`gateway_entry_needs_rewrite`], plus a Codex entry that lacks one of
/// [`CODEX_GATEWAY_SETTINGS`] Toolport has not handled yet. The provenance gate applies
/// to both.
fn client_gateway_entry_needs_rewrite(
    client_id: &str,
    entry_name: &str,
    stored_command: &str,
    current: &str,
    config_text: Option<&str>,
    handled: &[String],
    record: Option<&ManagedEntry>,
) -> bool {
    gateway_entry_needs_rewrite(entry_name, stored_command, current, config_text)
        || data_dir_pin_is_stale(
            client_id,
            || find_def(client_id).map(|def| def.format),
            entry_name,
            stored_command,
            config_text,
            record,
        )
        || (command_is_gateway_binary(stored_command)
            && !codex_entry_missing_settings(client_id, entry_name, config_text, handled, false)
                .is_empty())
}

/// Add the Codex settings a Toolport-managed shared HTTP entry lacks, preserving the
/// transport and everything else in the entry. Returns the updated ownership record
/// when anything changed (the file, or only the record's handled list).
fn repair_codex_http_settings(
    client: &DetectedClient,
    record: &ManagedEntry,
) -> Result<Option<ManagedEntry>, String> {
    if !is_codex_client(&client.id) || !client.config_exists || client.error.is_some() {
        return Ok(None);
    }
    let Some(entry) = gateway_entry_for_client(&client.id, &client.servers) else {
        return Ok(None);
    };
    if entry_state_for(Some(entry), Some(record)) != GatewayEntryState::Managed {
        return Ok(None);
    }
    let def = find_def(&client.id).ok_or("Unknown client")?;
    let path = resolved_definition_path(&def)?;
    let entry_name = entry.name.clone();
    let missing = codex_entry_missing_settings(
        &client.id,
        &entry_name,
        read_config_file(&path).ok().as_deref(),
        &record.codex_settings,
        true,
    );
    if missing.is_empty() {
        return Ok(codex_settings_marked(&client.id, record));
    }
    mutation::run(&client.id, &path, def.format, || {
        let fresh = read_client(&def);
        if entry_state_for(
            gateway_entry_for_client(&client.id, &fresh.servers),
            Some(record),
        ) != GatewayEntryState::Managed
        {
            return Err("Client gateway changed during repair; leaving it untouched".into());
        }
        backup_file(&client.id, &path)?;
        let mut doc = load_toml_document(&path)?;
        for setting in &missing {
            toml_preservation::insert_if_absent(
                &mut doc,
                &entry_name,
                setting.key,
                setting.aliases,
                setting.value.toml(),
            );
        }
        atomic_write(&path, &doc.to_string())
    })?;
    Ok(codex_settings_marked(&client.id, record))
}

/// The name Toolport wrote before the SOU-318 rename. Existing installs still have
/// their entry named this; [`gateway_identity_matches`] keeps recognizing it so we
/// detect, de-duplicate, and (via [`repoint_stale_gateways`]) migrate those entries
/// to [`GATEWAY_ENTRY_NAME`] on launch. Do not remove — dropping it would make old
/// entries invisible and leak a second, orphaned gateway into client configs.
const LEGACY_GATEWAY_ENTRY_NAME: &str = "conduit";

/// Match the current entry name, the pre-rename `conduit` name still present in
/// existing installs, and both current and pre-rename gateway binary names.
fn gateway_identity_matches(id: &str, name: &str, command: Option<&str>) -> bool {
    let has_gateway_name = |value: &str| {
        value.eq_ignore_ascii_case(GATEWAY_ENTRY_NAME)
            || value.eq_ignore_ascii_case(LEGACY_GATEWAY_ENTRY_NAME)
    };

    has_gateway_name(id) || has_gateway_name(name) || command.is_some_and(command_is_gateway_binary)
}

// Added locations do not establish ownership from binary identity alone. Prefer the current slot, then its legacy name.
fn owned_gateway_name<'a>(names: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let names: Vec<_> = names.collect();
    [GATEWAY_ENTRY_NAME, LEGACY_GATEWAY_ENTRY_NAME]
        .into_iter()
        .find_map(|owned| {
            names
                .iter()
                .copied()
                .find(|name| name.eq_ignore_ascii_case(owned))
        })
}

fn owned_gateway_entry(servers: &[McpServer]) -> Option<&McpServer> {
    let name = owned_gateway_name(servers.iter().map(|server| server.name.as_str()))?;
    servers.iter().find(|server| server.name == name)
}

// Main clients and saved automatic v1 Claude profiles keep binary ownership.
// New locations only own reserved names, even if other entries use our binary.
fn gateway_entry_for_client<'a>(id: &str, servers: &'a [McpServer]) -> Option<&'a McpServer> {
    owned_gateway_entry(servers).or_else(|| {
        locations::legacy_gateway_ownership(id)
            .then(|| servers.iter().find(|server| detected_is_gateway(server)))
            .flatten()
    })
}

fn gateway_edit_matches(name: &str, command: Option<&str>) -> bool {
    gateway_identity_matches(
        name,
        name,
        if mutation::legacy_gateway_ownership() {
            command
        } else {
            None
        },
    )
}

/// Whether a registry entry refers to Toolport's own gateway. The gateway must
/// never proxy itself (that recurses), and import must never pull it in.
pub fn is_gateway_server(server: &ServerEntry) -> bool {
    gateway_identity_matches(&server.id, &server.name, server.command.as_deref())
}

/// An existing Shared HTTP shim with a literal bearer credential needs review.
pub fn has_legacy_bearer_argv(server: &McpServer) -> bool {
    detected_is_gateway(server)
        && server
            .command
            .iter()
            .chain(server.args.iter())
            .any(|part| part.contains("mcp-remote"))
        && server.args.iter().any(|arg| {
            let lower = arg.to_ascii_lowercase();
            lower
                .split_once("authorization:")
                .is_some_and(|(_, value)| {
                    value
                        .trim_start()
                        .strip_prefix("bearer")
                        .is_some_and(|token| {
                            token.starts_with(char::is_whitespace)
                                && !token.trim().is_empty()
                                && !token.contains("${")
                        })
                })
        })
}

/// Whether a server read out of a client's own config (a detected [`McpServer`]) is
/// Toolport's own gateway entry. Recognizes the pre-rename `conduit` name too, so a
/// "migrate" run doesn't import a legacy gateway entry back into the registry as if
/// it were a real server.
pub fn detected_is_gateway(server: &McpServer) -> bool {
    gateway_identity_matches(&server.name, &server.name, server.command.as_deref())
}

// Cargo puts integration-test executables under deps (before 1.100) or
// build/<package>/<hash>/out (1.100 and later); shipped test-support binaries
// remain usable without fixture roots. Guard before any host resolver
// or ambient client-path override can read outside an in-process fixture.
#[cfg(all(not(test), feature = "test-support"))]
fn assert_integration_test_root() {
    static INTEGRATION_TEST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let integration_test = INTEGRATION_TEST.get_or_init(|| {
        std::env::current_exe().ok().is_some_and(|exe| {
            matches!(
                exe.parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str()),
                Some("deps" | "out")
            )
        })
    });
    assert!(
        !integration_test || crate::fixture_paths::dir("home").is_some(),
        "in-process integration tests require TOOLPORT_TEST_ROOT before client discovery"
    );
}

pub(crate) fn home() -> Option<PathBuf> {
    #[cfg(all(not(test), feature = "test-support"))]
    assert_integration_test_root();
    #[cfg(test)]
    if let Some(path) = TEST_HOME.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    #[cfg(test)]
    {
        Some(test_paths::home())
    }
    #[cfg(all(not(test), feature = "test-support"))]
    if let Some(path) = crate::fixture_paths::dir("home") {
        return Some(path);
    }
    #[cfg(not(test))]
    dirs::home_dir()
}

#[cfg(test)]
thread_local! { static TEST_HOME: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) }; }

#[cfg(test)]
pub(crate) struct TestHome(Option<PathBuf>);
#[cfg(test)]
impl TestHome {
    pub(crate) fn set(path: &Path) -> Self {
        Self(TEST_HOME.with(|slot| slot.replace(Some(path.to_path_buf()))))
    }
}
#[cfg(test)]
impl Drop for TestHome {
    fn drop(&mut self) {
        TEST_HOME.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}

#[cfg(test)]
mod test_paths;

fn client_path_env(key: &str) -> Option<std::ffi::OsString> {
    #[cfg(all(not(test), feature = "test-support"))]
    assert_integration_test_root();
    #[cfg(test)]
    {
        test_paths::env(key)
    }
    #[cfg(not(test))]
    std::env::var_os(key)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn client_config_dir() -> Option<PathBuf> {
    #[cfg(all(not(test), feature = "test-support"))]
    assert_integration_test_root();
    #[cfg(test)]
    {
        test_paths::dir("XDG_CONFIG_HOME", || home().unwrap().join(".config"))
    }
    #[cfg(all(not(test), feature = "test-support"))]
    if let Some(path) = crate::fixture_paths::dir("config") {
        return Some(path);
    }
    #[cfg(not(test))]
    dirs::config_dir()
}

fn client_data_dir() -> Option<PathBuf> {
    #[cfg(all(not(test), feature = "test-support"))]
    assert_integration_test_root();
    #[cfg(test)]
    {
        test_paths::dir("XDG_DATA_HOME", || home().unwrap().join(".local/share"))
    }
    #[cfg(all(not(test), feature = "test-support"))]
    if let Some(path) = crate::fixture_paths::dir("data") {
        return Some(path);
    }
    #[cfg(not(test))]
    dirs::data_dir()
}

fn client_local_data_dir() -> Option<PathBuf> {
    #[cfg(all(not(test), feature = "test-support"))]
    assert_integration_test_root();
    #[cfg(test)]
    {
        test_paths::dir("LOCALAPPDATA", || home().unwrap().join("AppData/Local"))
    }
    #[cfg(all(not(test), feature = "test-support"))]
    if let Some(path) = crate::fixture_paths::dir("local-data") {
        return Some(path);
    }
    #[cfg(not(test))]
    dirs::data_local_dir()
}

/// OS family for cross-platform path expectations. Production code uses
/// `Platform::current()`; unit tests iterate all three to lock in paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    fn current() -> Self {
        #[cfg(windows)]
        {
            Platform::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Platform::MacOs
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            Platform::Linux
        }
    }

    // Names every variant, so a single-platform build doesn't see MacOs/Linux as
    // "never constructed"; the cross-platform path tests iterate it.
    #[allow(dead_code)]
    const ALL: [Platform; 3] = [Platform::Windows, Platform::MacOs, Platform::Linux];
}

/// Roaming app config dir: `%APPDATA%` on Windows, `~/Library/Application
/// Support` on macOS, `~/.config` on Linux.
///
/// On Windows it's anchored to the user profile (`~/AppData/Roaming`) rather than
/// `dirs::config_dir()`, matching how the registry path is anchored. Note the
/// path *spelling* alone does not escape MSIX virtualization: inside a packaged
/// app's container the filesystem filter redirects `AppData\Roaming` opens to the
/// package's LocalCache shadow regardless of how the path was derived (see
/// `registry::conduit_dir`, which detects the container and de-virtualizes).
/// This helper runs in the Toolport app, which is never containerized, so the
/// natural path is correct here.
fn roaming_config_dir(home: &std::path::Path, platform: Platform) -> PathBuf {
    match platform {
        Platform::Windows => home.join("AppData").join("Roaming"),
        Platform::MacOs => home.join("Library").join("Application Support"),
        Platform::Linux => home.join(".config"),
    }
}

/// App data dir (`dirs::data_dir()`), parameterized for cross-platform tests.
fn app_data_dir(home: &std::path::Path, platform: Platform) -> PathBuf {
    match platform {
        Platform::Windows | Platform::MacOs => roaming_config_dir(home, platform),
        Platform::Linux => home.join(".local").join("share"),
    }
}

/// Resolve a client's config file path for a given home dir and platform.
fn resolve_client_config_path(
    client_id: &str,
    home: &std::path::Path,
    platform: Platform,
) -> Option<PathBuf> {
    let config = roaming_config_dir(home, platform);
    let data = app_data_dir(home, platform);
    let path = match client_id {
        "claude-desktop" => config.join("Claude").join("claude_desktop_config.json"),
        "cursor" => home.join(".cursor").join("mcp.json"),
        "droid" => home.join(".factory").join("mcp.json"),
        "crush" => home.join(".config").join("crush").join("crush.json"),
        "boltai" => home.join(".boltai").join("mcp.json"),
        "pi" => home.join(".pi").join("agent").join("mcp.json"),
        "omp" => home.join(".omp").join("agent").join("mcp.json"),
        "vscode" => config.join("Code").join("User").join("mcp.json"),
        "vscode-insiders" => config.join("Code - Insiders").join("User").join("mcp.json"),
        "visual-studio" => match platform {
            Platform::Windows => home.join(".mcp.json"),
            Platform::MacOs | Platform::Linux => return None,
        },
        "copilot-xcode" => match platform {
            // Hardcoded in the app; `XDG_CONFIG_HOME` does not move it.
            Platform::MacOs => home
                .join(".config")
                .join("github-copilot")
                .join("xcode")
                .join("mcp.json"),
            Platform::Windows | Platform::Linux => return None,
        },
        "amp" => home.join(".config").join("amp").join("settings.json"),
        // Devin Desktop (formerly Windsurf) and the Devin CLI read one shared file.
        // `~/.codeium/windsurf/mcp_config.json` only feeds Cascade's optional
        // discovery now; see `resolve_legacy_config_paths`.
        "windsurf" | "devin-cli" => match platform {
            Platform::Windows => config.join("devin").join("mcp_config.json"),
            Platform::MacOs | Platform::Linux => {
                home.join(".config").join("devin").join("mcp_config.json")
            }
        },
        "opencode" => home.join(".config").join("opencode").join("opencode.json"),
        "kilo-code" => home.join(".config").join("kilo").join("kilo.jsonc"),
        "grok" => home.join(".grok").join("config.toml"),
        "codex" => home.join(".codex").join("config.toml"),
        "github-copilot-cli" => home.join(".copilot").join("mcp-config.json"),
        "claude-code" => home.join(".claude.json"),
        "dcode" => home.join(".deepagents").join(".mcp.json"),
        "gemini-cli" => home.join(".gemini").join("settings.json"),
        "qwen-code" => home.join(".qwen").join("settings.json"),
        "junie" => home.join(".junie").join("mcp").join("mcp.json"),
        "antigravity" => home.join(".gemini").join("config").join("mcp_config.json"),
        // Cline 4.1 (extension and CLI); see `resolve_cline_path` for the old file.
        "cline" => home
            .join(".cline")
            .join("data")
            .join("settings")
            .join("cline_mcp_settings.json"),
        "roo-code" => config
            .join("Code")
            .join("User")
            .join("globalStorage")
            .join("rooveterinaryinc.roo-cline")
            .join("settings")
            .join("mcp_settings.json"),
        "warp" => home.join(".warp").join(".mcp.json"),
        "amazon-q" => home.join(".aws").join("amazonq").join("mcp.json"),
        "kiro" => home.join(".kiro").join("settings").join("mcp.json"),
        "auggie" => home.join(".augment").join("settings.json"),
        "qoder-cli" => home.join(".qoder").join("settings.json"),
        "kimi-code" => home.join(".kimi-code").join("mcp.json"),
        "deepseek-harness" => home.join(".dsh").join("cordis.patch.yml"),
        // Codewhale resolves `~/.codewhale` from HOME/USERPROFILE on every platform.
        "codewhale" => home.join(".codewhale").join("mcp.json"),
        // Reasonix uses os.UserConfigDir on Windows (%APPDATA%\reasonix).
        "reasonix" => match platform {
            Platform::Windows => config.join("reasonix").join("config.toml"),
            Platform::MacOs | Platform::Linux => home.join(".reasonix").join("config.toml"),
        },
        // Mistral Vibe uses `~/.vibe` on every platform.
        "mistral-vibe" => home.join(".vibe").join("config.toml"),
        "zcode" => home.join(".zcode").join("cli").join("config.json"),
        // OpenClaw resolves `~/.openclaw` from the user's home on every platform.
        "openclaw" => home.join(".openclaw").join("openclaw.json"),
        "openhands" => home.join(".openhands").join("mcp.json"),
        "rovo-dev" => home.join(".rovodev").join("mcp.json"),
        "rovo" => home.join(".rovo").join("mcp.json"),
        "nanobot" => home.join(".nanobot").join("config.json"),
        "picoclaw" => home.join(".picoclaw").join("config.json"),
        "command-code" => home.join(".commandcode").join("mcp.json"),
        "workbuddy" => home.join(".workbuddy").join("mcp.json"),
        "workbuddy-ai" => home.join(".workbuddy-ai").join("mcp.json"),
        "codebuddy-code" => home.join(".codebuddy").join(".mcp.json"),
        "forgecode" => home.join(".forge").join(".mcp.json"),
        "aiderdesk" => home.join(".aider-desk").join("mcp-servers.json"),
        "cortex-code" => home.join(".snowflake").join("cortex").join("mcp.json"),
        "nullclaw" => home.join(".nullclaw").join("config.json"),
        "tabnine" => home.join(".tabnine").join("mcp_servers.json"),
        "tabnine-cli" => home.join(".tabnine").join("agent").join("settings.json"),
        "lm-studio" => home.join(".lmstudio").join("mcp.json"),
        "jan" => data.join("Jan").join("data").join("mcp_config.json"),
        "zed" => match platform {
            Platform::Windows => config.join("Zed").join("settings.json"),
            Platform::MacOs | Platform::Linux => {
                home.join(".config").join("zed").join("settings.json")
            }
        },
        "continue" => home.join(".continue").join("config.yaml"),
        "goose" => match platform {
            Platform::Windows => config
                .join("Block")
                .join("goose")
                .join("config")
                .join("config.yaml"),
            // Goose uses etcetera's XDG strategy on macOS too, so it never reads
            // `~/Library/Application Support/Block/goose` (older Toolport wrote there).
            Platform::MacOs | Platform::Linux => {
                home.join(".config").join("goose").join("config.yaml")
            }
        },
        "anythingllm" => match platform {
            Platform::Windows => config
                .join("anythingllm-desktop")
                .join("storage")
                .join("plugins")
                .join("anythingllm_mcp_servers.json"),
            Platform::MacOs => home
                .join("Library")
                .join("Application Support")
                .join("anythingllm-desktop")
                .join("storage")
                .join("plugins")
                .join("anythingllm_mcp_servers.json"),
            Platform::Linux => home
                .join(".config")
                .join("anythingllm-desktop")
                .join("storage")
                .join("plugins")
                .join("anythingllm_mcp_servers.json"),
        },
        // The Windows build always reads %LOCALAPPDATA%\hermes; see `resolve_hermes_path`.
        "hermes" => match platform {
            Platform::Windows => home
                .join("AppData")
                .join("Local")
                .join("hermes")
                .join("config.yaml"),
            Platform::MacOs | Platform::Linux => home.join(".hermes").join("config.yaml"),
        },
        "witsy" => config.join("Witsy").join("settings.json"),
        _ => return None,
    };
    Some(path)
}

/// Claude Code relocates its whole config tree - `.claude.json` included - when
/// `CLAUDE_CONFIG_DIR` is set, so the default `~/.claude.json` is not always the
/// file it reads.
///
/// Resolving only the default is not a cosmetic miss: Toolport rewrites the
/// gateway path in this file on every upgrade, so a relocated config keeps
/// pinning whichever versioned binary was current when it was written. The
/// client then respawns that obsolete gateway forever, and the "app is still
/// launching an old gateway" reaper cannot win - it stops the process, and the
/// config Toolport never updated starts it again.
///
/// Taken from Toolport's own environment, which covers a user who exports the
/// variable. It does NOT cover a launcher that sets the variable only for the
/// child process it spawns - Toolport cannot see that, and such a config stays
/// stale. Kept split from the pure path table so tests stay env-free.
fn claude_config_dir_override() -> Option<PathBuf> {
    claude_config_dir_from(client_path_env("CLAUDE_CONFIG_DIR"))
}

/// An env-supplied directory is only used when it is an absolute path.
/// Empty or relative values are a misconfiguration, not an instruction to
/// write relative to Toolport's cwd. Shared by `CLAUDE_CONFIG_DIR`,
/// `CODEX_HOME`, `GEMINI_CLI_HOME`, `GROK_HOME`, and `QWEN_HOME` (SBS-885).
///
/// A literal `~` is NOT a home reference here. Every one of those clients except
/// Qwen Code uses its env value verbatim (Codex `find_codex_home_from_env`, Grok
/// `resolve_grok_home_from`, Gemini CLI `homedir()`), so a value the shell left
/// unexpanded is already broken for the client itself and the default path is the
/// closer guess. Qwen Code expands it, so `qwen_home_from` runs the value through
/// [`expand_leading_tilde`] first.
fn absolute_env_dir(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let dir = PathBuf::from(raw?);
    dir.is_absolute().then_some(dir)
}

/// Expand a leading `~`, `~/`, or `~\` against the home directory.
///
/// Only for env vars whose owning client performs the same expansion; see
/// [`absolute_env_dir`] for why the rest keep the value verbatim. A bare `~work`
/// has no separator and is not a home reference, which matches the client. A
/// non-UTF-8 value, or one read with no home directory available, passes through
/// untouched so the caller's absolute check still sees the original.
fn expand_leading_tilde(raw: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    let raw = raw?;
    let Some(text) = raw.to_str() else {
        return Some(raw);
    };
    let rest = if text == "~" {
        ""
    } else if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix(r"~\")) {
        // Every further separator has to go too. `~//work/qwen` leaves `/work/qwen`,
        // which `PathBuf::join` reads as rooted and substitutes for the home dir
        // instead of appending to it, so the value escapes home entirely.
        rest.trim_start_matches(['/', '\\'])
    } else {
        return Some(raw);
    };
    let Some(home) = home() else {
        return Some(raw);
    };
    let expanded = if rest.is_empty() {
        home
    } else {
        home.join(rest)
    };
    Some(expanded.into_os_string())
}

/// The env-free half of [`claude_config_dir_override`], so the validation rules
/// are testable without mutating process environment from a parallel test.
fn claude_config_dir_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(raw)
}

/// The `.claude.json` a Claude Code process reads, given its config dir.
fn claude_code_config_path(config_dir: &std::path::Path) -> PathBuf {
    config_dir.join(".claude.json")
}

/// Goose relocates its whole tree — `config/config.yaml` and
/// `config/.goosehints` included — when `GOOSE_PATH_ROOT` is an absolute path
/// (SBS-899). Relative or empty values are a misconfiguration, not an
/// instruction to write relative to Toolport's cwd. Matches Goose's own
/// `Paths::validated_path_root`.
fn goose_path_root_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let dir = PathBuf::from(raw.filter(|p| !p.is_empty())?);
    dir.is_absolute().then_some(dir)
}

fn goose_config_under_root(root: &Path) -> PathBuf {
    root.join("config").join("config.yaml")
}

fn goose_hints_under_root(root: &Path) -> PathBuf {
    root.join("config").join(".goosehints")
}

fn rules_sentinel_block(
    path: PathBuf,
    scope: crate::instructions::Scope,
) -> crate::instructions::Target {
    crate::instructions::Target {
        path,
        strategy: crate::instructions::Strategy::SentinelBlock,
        scope,
        char_cap: None,
        blocked_if_present: None,
    }
}

/// Every `.claude.json` on this machine that some Claude Code process may read.
///
/// [`claude_config_dir_override`] resolves the ONE config Toolport reads and writes,
/// which is correct for connecting a client but wrong for maintaining one. A machine
/// routinely has several: `CLAUDE_CONFIG_DIR` is usually exported per-shell or set by
/// a launcher for one profile (a personal `~/.claude` beside a work `~/.claude-work`),
/// so whichever one Toolport did not resolve today keeps pinning whatever gateway
/// binary was current the day it was written. Pruning deliberately keeps recent
/// binaries, so that client goes on respawning superseded gateway code indefinitely,
/// and the reaper cannot win: it stops the process and the config Toolport never
/// updated starts it again. That is the failure this list exists to close.
///
/// Discovery is deliberately narrow: the documented default, the override, and
/// `.claude*` siblings directly under home. Legacy profiles retain v1 symlink support.
fn claude_code_config_paths() -> Vec<PathBuf> {
    try_claude_code_config_paths().unwrap_or_else(|error| {
        let msg = format!("toolport: could not scan secondary Claude Code configs: {error}");
        eprintln!("{msg}");
        crate::gatewaylog::append(&msg);
        Vec::new()
    })
}

fn try_claude_code_config_paths() -> Result<Vec<PathBuf>, String> {
    let home = home().ok_or("Could not resolve home for Claude Code configs")?;
    let configured = client_config_path("claude-code");
    let dirs = legacy_claude_profile_dirs(&home)?;
    let mut paths = Vec::new();
    for path in claude_code_config_paths_from(&home, claude_config_dir_override().as_deref(), &dirs)
    {
        let legacy = path == home.join(".claude.json")
            || configured.as_ref() == Some(&path)
            || path
                .parent()
                .and_then(|folder| folder.file_name())
                .and_then(|name| name.to_str())
                .is_some_and(legacy_claude_profile_name);
        if !legacy {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
                Ok(_) if !locations::automatic_path_is_safe(&home, &path) => {
                    return Err("Could not validate automatic Claude Code config".into())
                }
                Ok(_) => {}
            }
        }
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => paths.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err("Claude Code config is not an ordinary file".into()),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(paths)
}

/// Name-first, shallow discovery. Symlink directories are excluded so automatic
/// discovery never follows a profile outside home. Config contents are not read.
pub(crate) fn claude_profile_name(name: &str) -> bool {
    name == ".claude" || profile_folder_name(name, ".claude")
}

/// `<base>2`, `<base>-work`, `<base>_personal`: another profile folder beside `<base>`, not
/// a backup of one. T3 Code's docs name the underscore form (`~/.claude_personal`,
/// `~/.codex_personal`).
pub(crate) fn profile_folder_name(name: &str, base: &str) -> bool {
    let Some(suffix) = name.strip_prefix(base) else {
        return false;
    };
    if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let Some(label) = suffix
        .strip_prefix('-')
        .or_else(|| suffix.strip_prefix('_'))
        .filter(|label| !label.is_empty())
    else {
        return false;
    };
    let lower = label.to_ascii_lowercase();
    ![
        "backup", "bak", "old", "orig", "save", "saved", "tmp", "temp",
    ]
    .iter()
    .any(|word| lower.split(['-', '.', '_']).any(|part| part == *word))
}

fn legacy_claude_profile_name(name: &str) -> bool {
    name == ".claude" || name.starts_with(".claude-")
}

fn legacy_claude_profile_dirs(home: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(home) {
        Ok(entries) => entries,
        // An absent home has no sibling profiles. The caller still checks the
        // default config and any explicit override; real scan errors stay fatal.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !legacy_claude_profile_name(&name) && !claude_profile_name(&name) {
            continue;
        }
        if !legacy_claude_profile_name(&name)
            && entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_symlink()
        {
            continue;
        }
        match std::fs::metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => names.push(name),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(names)
}

/// Settings upkeep is best-effort per profile. A broken sibling must not hide
/// healthy settings before startup cleanup writes its run-once markers.
fn legacy_claude_settings_dirs(home: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(home).map_err(|error| error.to_string())?;
    Ok(entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !legacy_claude_profile_name(&name) && !claude_profile_name(&name) {
                return None;
            }
            if !legacy_claude_profile_name(&name) && entry.file_type().ok()?.is_symlink() {
                return None;
            }
            entry.path().is_dir().then_some(name)
        })
        .collect())
}

fn claude_profile_dirs(home: &Path) -> Result<Vec<String>, String> {
    claude_profile_dirs_with_links(home, false)
}

fn claude_profile_dirs_with_links(home: &Path, follow_links: bool) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(home).map_err(|e| e.to_string())?;
    Ok(entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !claude_profile_name(&name) {
                return None;
            }
            let kind = entry.file_type().ok()?;
            if !kind.is_dir() && !(follow_links && kind.is_symlink() && entry.path().is_dir()) {
                return None;
            }
            Some(name)
        })
        .collect())
}

/// The env- and filesystem-free half of [`claude_code_config_paths`], so ordering and
/// de-duplication are testable without a home directory full of fixtures.
///
/// `home_dirs` is the set of directory names directly under `home`. Order matters: the
/// resolved config comes first so a caller that only wants "the one we manage" can take
/// the head, and the rest follow in a stable order.
fn claude_code_config_paths_from(
    home: &std::path::Path,
    override_dir: Option<&std::path::Path>,
    home_dirs: &[String],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |path: PathBuf, out: &mut Vec<PathBuf>| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    if let Some(dir) = override_dir {
        push(claude_code_config_path(dir), &mut out);
    }
    // The documented default is a FILE at the home root, not `.claude/.claude.json`.
    push(home.join(".claude.json"), &mut out);
    let mut siblings: Vec<&String> = home_dirs
        .iter()
        .filter(|name| legacy_claude_profile_name(name) || claude_profile_name(name))
        .collect();
    // read_dir order is unspecified; sort so the log and any diagnostics are stable.
    siblings.sort();
    for name in siblings {
        push(claude_code_config_path(&home.join(name)), &mut out);
    }
    out
}

/// The `settings.json` a Claude Code process reads, given its config dir. This is the
/// file that carries `hooks`, which `.claude.json` does not.
fn claude_settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join("settings.json")
}

/// Every Claude Code profile's `settings.json` on this machine.
///
/// Same discovery, and the same reason, as [`claude_code_config_paths`]: a machine
/// routinely has `~/.claude` beside `~/.claude-work`, chosen per shell by
/// `CLAUDE_CONFIG_DIR`. A caller that writes into only the profile Toolport resolved
/// today is blind to every session run under any other one, and would under-report
/// silently rather than visibly (SBS-822).
///
/// Two deliberate differences from the config list:
///
///   * The default lives at `~/.claude/settings.json`, a file inside the profile
///     directory, not `~/.claude.json` at the home root.
///   * Paths are kept when the file does not exist yet, because a profile that has
///     never had settings written still needs an entry point; the caller creates it.
///     What IS required is that the profile directory exists, so a stale
///     `CLAUDE_CONFIG_DIR` cannot make Toolport conjure a profile that Claude Code
///     has never used.
pub(crate) fn claude_settings_paths() -> Vec<PathBuf> {
    let Some(home) = home() else {
        return Vec::new();
    };
    let dirs = match legacy_claude_settings_dirs(&home) {
        Ok(dirs) => dirs,
        Err(error) => {
            let msg = format!(
                "toolport: could not scan {} for Claude Code profiles: {error}",
                home.display()
            );
            eprintln!("{msg}");
            crate::gatewaylog::append(&msg);
            Vec::new()
        }
    };
    claude_settings_paths_from(&home, claude_config_dir_override().as_deref(), &dirs)
        .into_iter()
        .filter(|p| p.parent().map(Path::is_dir).unwrap_or(false))
        .collect()
}

/// The env- and filesystem-free half of [`claude_settings_paths`], so ordering and
/// de-duplication are testable without a home directory full of fixtures.
fn claude_settings_paths_from(
    home: &Path,
    override_dir: Option<&Path>,
    home_dirs: &[String],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |path: PathBuf, out: &mut Vec<PathBuf>| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    if let Some(dir) = override_dir {
        push(claude_settings_path(dir), &mut out);
    }
    push(claude_settings_path(&home.join(".claude")), &mut out);
    let mut siblings: Vec<&String> = home_dirs
        .iter()
        .filter(|name| legacy_claude_profile_name(name) || claude_profile_name(name))
        .collect();
    // read_dir order is unspecified; sort so the log and any diagnostics are stable.
    siblings.sort();
    for name in siblings {
        push(claude_settings_path(&home.join(name)), &mut out);
    }
    out
}

/// Read one agent settings file as a value, plus its original text.
///
/// A missing file is an empty object: the caller is about to create it. Any other
/// read failure, and any syntax error, is an `Err` so a caller cannot silently
/// replace a file it could not understand (the failure mode behind SBS-873 and
/// friends). The original text is returned so the write can go back through the
/// JSONC CST and keep the user's comments.
pub(crate) fn read_settings_json(
    path: &Path,
) -> Result<(serde_json::Value, Option<String>), String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((serde_json::Value::Object(serde_json::Map::new()), None));
        }
        Err(e) => return Err(format!("could not stat {}: {e}", path.display())),
        Ok(_) => {}
    }
    let text = read_config_file(path)?;
    let value = parse_json_value(&text)?;
    Ok((value, Some(text)))
}

/// Write an agent settings file after backing up whatever was there.
///
/// Rewrites only the `hooks` key through the JSONC CST ([`atomic_write_json_config`]),
/// so comments, trailing commas, and the formatting of every other setting survive.
/// A duplicate top-level `hooks` key is a hard refusal that leaves the file untouched.
pub(crate) fn write_settings_json(
    path: &Path,
    original: Option<&str>,
    root: &serde_json::Value,
) -> Result<(), String> {
    write_settings_key(path, original, root, "hooks")
}

/// [`write_settings_json`] for a caller that owns a different top-level key (the
/// permission policy owns `permissions`). Same backup, same CST rewrite of only that key.
pub(crate) fn write_settings_key(
    path: &Path,
    original: Option<&str>,
    root: &serde_json::Value,
    key: &str,
) -> Result<(), String> {
    write_settings_key_for("claude-code", path, original, root, key)
}

/// [`write_settings_key`] for another client's JSON settings file (the Cursor guard writes
/// `~/.cursor/hooks.json`); the backup is filed under that client.
pub(crate) fn write_settings_key_for(
    client_id: &str,
    path: &Path,
    original: Option<&str>,
    root: &serde_json::Value,
    key: &str,
) -> Result<(), String> {
    mutation::settings(client_id, path, || {
        let (mut latest, source) = read_settings_json(path)?;
        let before = original
            .map(parse_json_value)
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        if latest.get(key) != before.get(key) {
            return Err(format!(
                "Client config conflict at {}: '{key}' changed. Config unchanged.",
                path.display()
            ));
        }
        let object = latest
            .as_object_mut()
            .ok_or("Client settings must be an object")?;
        match root.get(key) {
            Some(value) => {
                object.insert(key.into(), value.clone());
            }
            None => {
                object.remove(key);
            }
        }
        if source.is_some() {
            backup_file_named(client_id, path, &claude_settings_backup_name(path))?;
        }
        atomic_write(path, &render_settings_key(source.as_deref(), &latest, key)?)
    })
}

/// Rewrite one top-level key through the CST, or delete it when absent from `root`.
pub(crate) fn render_settings_key(
    original: Option<&str>,
    root: &serde_json::Value,
    key: &str,
) -> Result<String, String> {
    match (original, root.get(key)) {
        // The key is gone, which is what uninstall produces. `render_json_config`
        // only rewrites a key it can still find, so this case would fall through to a
        // pretty-print of the whole file and strip every comment in it. Delete the key
        // through the CST instead.
        (Some(src), None) if !src.trim().is_empty() => remove_json_key_preserving(src, key),
        _ => render_json_config(original, root, key),
    }
}

/// Give each profile's `settings.json` its own backup identity, so one profile's
/// backups can never overwrite or prune another's.
///
/// Hashes the FULL path, exactly like [`secondary_claude_backup_name`] and for the same
/// reason: the parent directory's leaf name is not unique. `~/.claude` and a
/// `CLAUDE_CONFIG_DIR` of `D:\work\.claude` share the leaf `.claude`, so a leaf-based
/// identity makes both profiles share one backup series and `prune_backups` then deletes
/// one profile's only recovery copies to stay inside `CONFIG_BACKUP_GENERATIONS`
/// (SBS-822 review).
fn claude_settings_backup_name(path: &Path) -> String {
    let digest = crate::registry::sha256_hex(&path.to_string_lossy());
    format!("claude-settings-{}.json", &digest[..16])
}

fn client_config_path(client_id: &str) -> Option<PathBuf> {
    client_config_path_with_home(client_id, home())
}

/// [`client_config_path`] with the home directory passed in, so a test can drive the
/// `$HOME`-unavailable case on any platform (`dirs::home_dir` reads a known folder on
/// Windows, so it cannot be unset from a test).
fn client_config_path_with_home(client_id: &str, home: Option<PathBuf>) -> Option<PathBuf> {
    // An absolute `GOOSE_PATH_ROOT` names the live config outright, so it resolves even
    // when there is no home directory to fall back to. This mirrors `codex_path`, which
    // checks `CODEX_HOME` before it ever calls this (SBS-885), and it keeps the config
    // path in step with `client_rules_target`: without it Connect could write Goose Team
    // Instructions under the root but fail to find the config beside them (SBS-899).
    if client_id == "goose" {
        if let Some(root) = goose_path_root_from(client_path_env("GOOSE_PATH_ROOT")) {
            return Some(goose_config_under_root(&root));
        }
    }
    if client_id == "dcode" {
        return resolve_deep_agents_code_path(home.as_deref(), client_path_env("DEEPAGENTS_HOME"));
    }
    let home = home?;
    if client_id == "claude-code" {
        if let Some(dir) = claude_config_dir_override() {
            return Some(claude_code_config_path(&dir));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        resolve_client_config_path_linux(client_id, &home)
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    resolve_client_config_path_env(client_id, &home, Platform::current(), &client_path_env)
}

/// `XDG_CONFIG_HOME` when it is an absolute path, else `~/.config`. This is the
/// rule both `dirs` (Linux) and etcetera's XDG strategy (Goose, on every Unix) use;
/// a relative value is ignored by them, so it is ignored here too.
fn xdg_config_home(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    absolute_env_dir(env("XDG_CONFIG_HOME")).unwrap_or_else(|| home.join(".config"))
}

fn xdg_data_home(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    absolute_env_dir(env("XDG_DATA_HOME")).unwrap_or_else(|| home.join(".local").join("share"))
}

/// [`resolve_client_config_path`] with the location env vars a client reads applied,
/// for one platform. macOS and Windows production use it with the real environment;
/// the cross-platform tests drive it with a fixture environment. Linux production
/// takes the same answers through `dirs` in [`resolve_client_config_path_linux`].
#[cfg_attr(all(unix, not(target_os = "macos"), not(test)), allow(dead_code))]
fn resolve_client_config_path_env(
    client_id: &str,
    home: &Path,
    platform: Platform,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let path = match (client_id, platform) {
        (_, Platform::Linux) => {
            return resolve_client_config_path_linux_in(
                client_id,
                home,
                &xdg_config_home(home, env),
                &xdg_data_home(home, env),
            )
        }
        // Goose (etcetera's XDG strategy) and the Devin apps follow XDG_CONFIG_HOME
        // on macOS as well as Linux.
        ("goose", Platform::MacOs) => xdg_config_home(home, env).join("goose").join("config.yaml"),
        ("windsurf" | "devin-cli", Platform::MacOs) => xdg_config_home(home, env)
            .join("devin")
            .join("mcp_config.json"),
        _ => return resolve_client_config_path(client_id, home, platform),
    };
    Some(path)
}

/// Linux production paths honor `XDG_CONFIG_HOME` / `XDG_DATA_HOME` via `dirs`.
#[cfg(all(unix, not(target_os = "macos")))]
fn resolve_client_config_path_linux(client_id: &str, home: &std::path::Path) -> Option<PathBuf> {
    let config = client_config_dir().unwrap_or_else(|| home.join(".config"));
    let data = client_data_dir().unwrap_or_else(|| home.join(".local").join("share"));
    resolve_client_config_path_linux_in(client_id, home, &config, &data)
}

/// The Linux table, given the resolved XDG config and data dirs.
fn resolve_client_config_path_linux_in(
    client_id: &str,
    home: &Path,
    config: &Path,
    data: &Path,
) -> Option<PathBuf> {
    let path = match client_id {
        "claude-desktop" => config.join("Claude").join("claude_desktop_config.json"),
        "cursor" => home.join(".cursor").join("mcp.json"),
        "droid" => home.join(".factory").join("mcp.json"),
        "crush" => config.join("crush").join("crush.json"),
        "boltai" => home.join(".boltai").join("mcp.json"),
        "pi" => home.join(".pi").join("agent").join("mcp.json"),
        "omp" => home.join(".omp").join("agent").join("mcp.json"),
        "vscode" => config.join("Code").join("User").join("mcp.json"),
        "vscode-insiders" => config.join("Code - Insiders").join("User").join("mcp.json"),
        // Visual Studio is Windows-only.
        "visual-studio" => return None,
        // Xcode is macOS-only.
        "copilot-xcode" => return None,
        // Amp documents this literal home-relative location on Linux.
        "amp" => home.join(".config").join("amp").join("settings.json"),
        "windsurf" | "devin-cli" => config.join("devin").join("mcp_config.json"),
        // OpenCode and Kilo Code document literal home-relative paths on every
        // platform; unlike most Linux clients they do not follow XDG_CONFIG_HOME.
        "opencode" => home.join(".config").join("opencode").join("opencode.json"),
        "kilo-code" => home.join(".config").join("kilo").join("kilo.jsonc"),
        "grok" => home.join(".grok").join("config.toml"),
        "codex" => home.join(".codex").join("config.toml"),
        "github-copilot-cli" => home.join(".copilot").join("mcp-config.json"),
        "claude-code" => home.join(".claude.json"),
        "dcode" => home.join(".deepagents").join(".mcp.json"),
        "gemini-cli" => home.join(".gemini").join("settings.json"),
        "qwen-code" => home.join(".qwen").join("settings.json"),
        "junie" => home.join(".junie").join("mcp").join("mcp.json"),
        "antigravity" => home.join(".gemini").join("config").join("mcp_config.json"),
        // Cline 4.1 (extension and CLI); see `resolve_cline_path` for the old file.
        "cline" => home
            .join(".cline")
            .join("data")
            .join("settings")
            .join("cline_mcp_settings.json"),
        "roo-code" => config
            .join("Code")
            .join("User")
            .join("globalStorage")
            .join("rooveterinaryinc.roo-cline")
            .join("settings")
            .join("mcp_settings.json"),
        "warp" => home.join(".warp").join(".mcp.json"),
        "amazon-q" => home.join(".aws").join("amazonq").join("mcp.json"),
        "kiro" => home.join(".kiro").join("settings").join("mcp.json"),
        "auggie" => home.join(".augment").join("settings.json"),
        "qoder-cli" => home.join(".qoder").join("settings.json"),
        "kimi-code" => home.join(".kimi-code").join("mcp.json"),
        "deepseek-harness" => home.join(".dsh").join("cordis.patch.yml"),
        // Codewhale resolves `~/.codewhale` from HOME/USERPROFILE on every platform.
        "codewhale" => home.join(".codewhale").join("mcp.json"),
        "reasonix" => home.join(".reasonix").join("config.toml"),
        "mistral-vibe" => home.join(".vibe").join("config.toml"),
        "zcode" => home.join(".zcode").join("cli").join("config.json"),
        // OpenClaw resolves `~/.openclaw` from the user's home on every platform.
        "openclaw" => home.join(".openclaw").join("openclaw.json"),
        "openhands" => home.join(".openhands").join("mcp.json"),
        "rovo-dev" => home.join(".rovodev").join("mcp.json"),
        "rovo" => home.join(".rovo").join("mcp.json"),
        "nanobot" => home.join(".nanobot").join("config.json"),
        "picoclaw" => home.join(".picoclaw").join("config.json"),
        "command-code" => home.join(".commandcode").join("mcp.json"),
        "workbuddy" => home.join(".workbuddy").join("mcp.json"),
        "workbuddy-ai" => home.join(".workbuddy-ai").join("mcp.json"),
        "codebuddy-code" => home.join(".codebuddy").join(".mcp.json"),
        "forgecode" => home.join(".forge").join(".mcp.json"),
        "aiderdesk" => home.join(".aider-desk").join("mcp-servers.json"),
        "cortex-code" => home.join(".snowflake").join("cortex").join("mcp.json"),
        "nullclaw" => home.join(".nullclaw").join("config.json"),
        "tabnine" => home.join(".tabnine").join("mcp_servers.json"),
        "tabnine-cli" => home.join(".tabnine").join("agent").join("settings.json"),
        "lm-studio" => home.join(".lmstudio").join("mcp.json"),
        "jan" => data.join("Jan").join("data").join("mcp_config.json"),
        "zed" => config.join("zed").join("settings.json"),
        "goose" => config.join("goose").join("config.yaml"),
        "anythingllm" => config
            .join("anythingllm-desktop")
            .join("storage")
            .join("plugins")
            .join("anythingllm_mcp_servers.json"),
        "continue" => home.join(".continue").join("config.yaml"),
        "hermes" => home.join(".hermes").join("config.yaml"),
        "witsy" => config.join("Witsy").join("settings.json"),
        _ => return None,
    };
    Some(path)
}

/// Resolve where a client reads its GLOBAL agent-rules file, for one [`crate::instructions::Scope`]
/// (Team Instructions spec "W2"; personal rules in the `agent-rules` spec). The scope only changes
/// the file NAME under [`crate::instructions::Strategy::OwnedFile`] — sentinel clients share one
/// file and are separated by their markers instead, so both scopes resolve to the same path there
/// by design.
/// This is DISTINCT from the client's MCP-config path — e.g. Claude Code's config is
/// `~/.claude.json` but its rules live under `~/.claude/rules/`. `None` means the client has
/// no global-rules location we write: either its globals are UI/cloud-stored (Cursor, Warp),
/// or it's covered transitively by another client's file (Antigravity reads Gemini's
/// `GEMINI.md`; VS Code Copilot reads Claude Code's `~/.claude` rules). Most of these
/// paths are home-anchored. Goose and Zed on Linux follow `XDG_CONFIG_HOME` via
/// [`client_rules_target`] / `dirs::config_dir()`, matching [`client_config_path`]
/// (SBS-899 / #757). Goose also honours absolute `GOOSE_PATH_ROOT`, which relocates
/// both `config/config.yaml` and `config/.goosehints`. See the spec's adapter table
/// for citations.
fn resolve_rules_target(
    client_id: &str,
    home: &std::path::Path,
    platform: Platform,
    scope: crate::instructions::Scope,
) -> Option<crate::instructions::Target> {
    use crate::instructions::{Strategy, Target};
    let config = roaming_config_dir(home, platform);
    // `dir` is the client's rules DIRECTORY; the file name inside it is the scope's, so a team
    // file and a personal file sit side by side and the client loads both.
    let owned = |dir: PathBuf| Target {
        path: dir.join(scope.owned_file_name()),
        strategy: Strategy::OwnedFile,
        scope,
        char_cap: None,
        blocked_if_present: None,
    };
    let block = |path: PathBuf| Target {
        path,
        strategy: Strategy::SentinelBlock,
        scope,
        char_cap: None,
        blocked_if_present: None,
    };
    let target = match client_id {
        // Strategy A — Toolport owns a whole file in the client's rules DIRECTORY.
        // Claude Code's `~/.claude/rules/` is also read by VS Code: its custom-instructions
        // docs list "User profile: ~/.copilot/instructions or ~/.claude/rules" as a user-level
        // location (verified 2026-08-22, SBS-916), so both map here; path-dedup writes it once
        // when both are installed and a standalone VS Code install is still covered.
        "claude-code" | "vscode" => owned(home.join(".claude").join("rules")),
        "kiro" => owned(home.join(".kiro").join("steering")),
        "roo-code" => owned(home.join(".roo").join("rules")),
        "cline" => owned(home.join("Documents").join("Cline").join("Rules")),
        // Strategy B — Toolport owns only the sentinel span in a shared global file.
        // Default home only. `client_rules_target` relocates Codex / Gemini CLI
        // when `CODEX_HOME` / `GEMINI_CLI_HOME` is an absolute path (SBS-885).
        "codex" => codex_rules_target(&home.join(".codex"), scope),
        // Gemini CLI and Antigravity share `~/.gemini/GEMINI.md` at the default
        // home so a standalone install of EITHER is covered, and
        // `apply_instructions`' path-dedup writes it once when both are present.
        // A relocated Gemini CLI home is handled in `client_rules_target` and
        // does not move Antigravity (`GEMINI_CLI_HOME` is CLI-only).
        "gemini-cli" | "antigravity" => block(home.join(".gemini").join("GEMINI.md")),
        "windsurf" => Target {
            path: home
                .join(".codeium")
                .join("windsurf")
                .join("memories")
                .join("global_rules.md"),
            strategy: Strategy::SentinelBlock,
            scope,
            char_cap: Some(6000), // Devin Desktop's Cascade agent hard-caps the global rules file.
            blocked_if_present: None,
        },
        "devin-cli" => match platform {
            Platform::Windows => block(config.join("devin").join("AGENTS.md")),
            Platform::MacOs | Platform::Linux => {
                block(home.join(".config").join("devin").join("AGENTS.md"))
            }
        },
        // Sibling of config.yaml. Windows uses the etcetera config dir
        // (%APPDATA%\\Block\\goose\\config); macOS/Linux default to ~/.config/goose
        // (Goose's documented XDG location). Production Linux overlays XDG via
        // client_rules_target; GOOSE_PATH_ROOT is handled there too.
        "goose" => match platform {
            Platform::Windows => block(
                config
                    .join("Block")
                    .join("goose")
                    .join("config")
                    .join(".goosehints"),
            ),
            Platform::MacOs | Platform::Linux => {
                block(home.join(".config").join("goose").join(".goosehints"))
            }
        },
        "pi" => block(home.join(".pi").join("agent").join("AGENTS.md")),
        "omp" => block(home.join(".omp").join("agent").join("AGENTS.md")),
        "command-code" => block(home.join(".commandcode").join("AGENTS.md")),
        // dsh loads `$DSH_HOME/AGENTS.md` first in its user-global chain.
        "deepseek-harness" => block(home.join(".dsh").join("AGENTS.md")),
        "openclaw" => block(home.join(".openclaw").join("workspace").join("AGENTS.md")),
        // OpenHands has no global AGENTS.md; a plain Markdown file in a user skills
        // folder loads as always-on context. The legacy microagents folder keeps it
        // off the Skills page.
        "openhands" => owned(home.join(".openhands").join("microagents")),
        "nanobot" => block(home.join(".nanobot").join("workspace").join("AGENTS.md")),
        // Codewhale prepends its first existing global instruction file to the
        // project's context, whose instructions take precedence. Write that file;
        // a new earlier file would hide the user's global instructions.
        "codewhale" => {
            let chain = [".codewhale", ".agents", ".deepseek"];
            let found = ["AGENTS.md", "instructions.md"]
                .iter()
                .flat_map(|file| chain.iter().map(move |dir| home.join(dir).join(file)))
                .find(|path| path.is_file());
            block(found.unwrap_or_else(|| home.join(".codewhale").join("AGENTS.md")))
        }
        // Reasonix loads REASONIX.md, AGENTS.md and CLAUDE.md from its state
        // root, which is its home by default.
        "reasonix" => match platform {
            Platform::Windows => block(config.join("reasonix").join("AGENTS.md")),
            Platform::MacOs | Platform::Linux => block(home.join(".reasonix").join("AGENTS.md")),
        },
        "zed" => match platform {
            Platform::Windows => block(config.join("Zed").join("AGENTS.md")),
            Platform::MacOs | Platform::Linux => {
                block(home.join(".config").join("zed").join("AGENTS.md"))
            }
        },
        _ => return None,
    };
    Some(target)
}

/// Codex rules live next to `config.toml` under `CODEX_HOME` (default `~/.codex`).
/// `AGENTS.override.md` in that same directory, if present, makes Codex ignore
/// `AGENTS.md` entirely — for either scope, since both share the one file.
fn codex_rules_target(
    codex_home: &Path,
    scope: crate::instructions::Scope,
) -> crate::instructions::Target {
    crate::instructions::Target {
        path: codex_home.join("AGENTS.md"),
        strategy: crate::instructions::Strategy::SentinelBlock,
        scope,
        char_cap: None,
        blocked_if_present: Some(codex_home.join("AGENTS.override.md")),
    }
}

/// Gemini CLI rules follow `GEMINI_CLI_HOME` the same way settings
/// do: the env replaces the process home, then `.gemini/` is still appended.
fn gemini_cli_rules_target(
    cli_home: &Path,
    scope: crate::instructions::Scope,
) -> crate::instructions::Target {
    crate::instructions::Target {
        path: cli_home.join(".gemini").join("GEMINI.md"),
        strategy: crate::instructions::Strategy::SentinelBlock,
        scope,
        char_cap: None,
        blocked_if_present: None,
    }
}

/// The rules-file target for a client on the current machine for one
/// [`crate::instructions::Scope`], or `None` if unsupported / transitively covered. Mirrors
/// [`client_config_path`]: Goose/Zed on Linux honor `XDG_CONFIG_HOME`, and Goose honors absolute
/// `GOOSE_PATH_ROOT` (SBS-899).
pub fn client_rules_target(
    client_id: &str,
    scope: crate::instructions::Scope,
) -> Option<crate::instructions::Target> {
    if let Some(location) = locations::lookup(client_id) {
        locations::validate(&location).ok()?;
        let folder = location.config_path.parent()?;
        return match location.client_type.as_str() {
            "claude-code" => Some(crate::instructions::Target {
                path: folder.join("rules").join(scope.owned_file_name()),
                strategy: crate::instructions::Strategy::OwnedFile,
                scope,
                char_cap: None,
                blocked_if_present: None,
            }),
            "codex" => Some(codex_rules_target(folder, scope)),
            "gemini-cli" => Some(gemini_cli_rules_target(folder, scope)),
            "goose" => Some(rules_sentinel_block(folder.join(".goosehints"), scope)),
            "zed" | "devin-cli" | "pi" | "omp" | "command-code" => {
                Some(rules_sentinel_block(folder.join("AGENTS.md"), scope))
            }
            _ => None,
        };
    }
    // Honor relocate envs even when `$HOME` is unset: the live file is under
    // the override, not the default home table (SBS-885, SBS-899).
    if client_id == "goose" {
        if let Some(root) = goose_path_root_from(client_path_env("GOOSE_PATH_ROOT")) {
            return Some(rules_sentinel_block(goose_hints_under_root(&root), scope));
        }
    }
    if client_id == "codex" {
        if let Some(dir) = codex_home_from(client_path_env("CODEX_HOME")) {
            return Some(codex_rules_target(&dir, scope));
        }
    }
    if client_id == "gemini-cli" {
        if let Some(dir) = gemini_cli_home_from(client_path_env("GEMINI_CLI_HOME")) {
            return Some(gemini_cli_rules_target(&dir, scope));
        }
    }
    if client_id == "deepseek-harness" {
        if let Some(dir) = dsh_home_from(client_path_env("DSH_HOME")) {
            return Some(rules_sentinel_block(dir.join("AGENTS.md"), scope));
        }
    }
    if client_id == "nanobot" {
        // The agent workspace's AGENTS.md, which nanobot loads with SOUL.md and
        // USER.md at the start of every session.
        return home()
            .as_deref()
            .and_then(nanobot::workspace)
            .map(|workspace| rules_sentinel_block(workspace.join("AGENTS.md"), scope));
    }
    if client_id == "openclaw" {
        // The default agent's workspace AGENTS.md, loaded at the start of
        // every session.
        let dirs = openclaw_dirs().filter(|dirs| !dirs.relative && dirs.workspace_known)?;
        return Some(rules_sentinel_block(
            dirs.workspace.join("AGENTS.md"),
            scope,
        ));
    }
    // pi and Oh My Pi load AGENTS.md from the agent dir their mcp.json lives in.
    if client_id == "pi" {
        let dir = pi_agent_dir(&home()?, &client_path_env);
        return Some(rules_sentinel_block(dir.join("AGENTS.md"), scope));
    }
    if client_id == "omp" {
        let dir = omp_agent_dir(&home()?, &client_path_env);
        return Some(rules_sentinel_block(dir.join("AGENTS.md"), scope));
    }
    if client_id == "reasonix" {
        let home = home()?;
        let reasonix = reasonix_home_dir()?;
        let env = |key: &str| client_path_env(key).and_then(|v| v.into_string().ok());
        let state = reasonix_paths::state_root(&home, &reasonix, &env);
        return Some(rules_sentinel_block(state.join("AGENTS.md"), scope));
    }
    let home = home()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    if matches!(client_id, "goose" | "zed" | "devin-cli") {
        let config = client_config_dir().unwrap_or_else(|| home.join(".config"));
        let path = match client_id {
            "goose" => config.join("goose").join(".goosehints"),
            "zed" => config.join("zed").join("AGENTS.md"),
            "devin-cli" => config.join("devin").join("AGENTS.md"),
            _ => unreachable!("guarded by matches! above"),
        };
        return Some(rules_sentinel_block(path, scope));
    }
    // Goose and Devin follow XDG_CONFIG_HOME on macOS too, as their configs do.
    #[cfg(target_os = "macos")]
    if matches!(client_id, "goose" | "devin-cli") {
        let config = xdg_config_home(&home, &client_path_env);
        let path = match client_id {
            "goose" => config.join("goose").join(".goosehints"),
            _ => config.join("devin").join("AGENTS.md"),
        };
        return Some(rules_sentinel_block(path, scope));
    }
    resolve_rules_target(client_id, &home, Platform::current(), scope)
}

fn claude_desktop_path() -> Option<PathBuf> {
    let real = client_config_path("claude-desktop")?;
    if Platform::current() != Platform::Windows {
        return Some(real);
    }
    let local = absolute_env_dir(client_path_env("LOCALAPPDATA"))
        .or_else(client_local_data_dir)
        .or_else(|| Some(home()?.join("AppData").join("Local")))?;
    Some(resolve_claude_desktop_path(real, &local))
}

/// Claude Desktop's Roaming config can live at the real `%APPDATA%\Claude` and/or in
/// a `Claude*` MSIX package's virtualized `LocalCache`. The real file wins when it
/// exists; a package copy is used only when it is the only one. Which file the Store
/// build reads when both exist is unverified, so Toolport never moves an entry
/// between them.
fn resolve_claude_desktop_path(real: PathBuf, local_app_data: &Path) -> PathBuf {
    if real.exists() {
        return real;
    }
    claude_desktop_msix_configs(local_app_data)
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or(real)
}

/// Claude Desktop's config inside every installed `Claude*` MSIX package, in a stable
/// order, whether or not the file exists yet.
fn claude_desktop_msix_configs(local_app_data: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(local_app_data.join("Packages")) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("Claude"))
        .map(|entry| {
            entry
                .path()
                .join("LocalCache")
                .join("Roaming")
                .join("Claude")
                .join("claude_desktop_config.json")
        })
        .collect();
    paths.sort();
    paths
}

fn crush_override_path(config_dir: Option<std::ffi::OsString>) -> Option<PathBuf> {
    config_dir
        .filter(|p| !p.is_empty())
        .map(|dir| PathBuf::from(dir).join("crush.json"))
}

fn resolve_crush_path(
    home: &Path,
    config_override: Option<std::ffi::OsString>,
    xdg_config_home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = crush_override_path(config_override) {
        return path;
    }
    xdg_config_home
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("crush")
        .join("crush.json")
}

/// Crush v0.88.0 resolves its global config through CRUSH_GLOBAL_CONFIG, then
/// XDG_CONFIG_HOME, and finally ~/.config on every OS. On Windows,
/// `%LOCALAPPDATA%\crush\crush.json` is now Crush's machine-owned state file, not a
/// config it reads for servers, so Toolport never writes it; an entry older Toolport
/// left there is moved by `relocate`.
fn crush_path() -> Option<PathBuf> {
    let home = home()?;
    if let Some(path) = crush_override_path(client_path_env("CRUSH_GLOBAL_CONFIG")) {
        return Some(path);
    }
    Some(resolve_crush_path(
        &home,
        None,
        client_path_env("XDG_CONFIG_HOME"),
    ))
}

/// Amp reads `~/.config/amp/settings.json` or `settings.jsonc`. The `.json` file wins
/// when both exist (the documented primary name); a `.jsonc`-only setup is written
/// in place instead of gaining a second, competing `settings.json`.
fn amp_path() -> Option<PathBuf> {
    client_path_env("AMP_SETTINGS_FILE")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| client_config_path("amp").map(prefer_existing_jsonc))
}

fn prefer_existing_jsonc(json: PathBuf) -> PathBuf {
    let jsonc = json.with_extension("jsonc");
    if !json.exists() && jsonc.is_file() {
        jsonc
    } else {
        json
    }
}

/// Codex reads `$CODEX_HOME/config.toml` when `CODEX_HOME` is set, otherwise
/// `~/.codex/config.toml`. The env *is* the Codex home directory, not its
/// parent. Empty or relative values fall back: resolving them would depend
/// on Toolport's cwd, which is not where Codex looks (SBS-885).
fn codex_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(raw)
}

fn codex_config_path(codex_home: &Path) -> PathBuf {
    codex_home.join("config.toml")
}

fn codex_path() -> Option<PathBuf> {
    if let Some(dir) = codex_home_from(client_path_env("CODEX_HOME")) {
        return Some(codex_config_path(&dir));
    }
    client_config_path("codex")
}

/// GitHub Copilot CLI stores user-level MCP servers under `COPILOT_HOME`,
/// defaulting to `~/.copilot/mcp-config.json` on every supported platform.
fn github_copilot_cli_path() -> Option<PathBuf> {
    client_path_env("COPILOT_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|home| home.join("mcp-config.json"))
        .or_else(|| client_config_path("github-copilot-cli"))
}

/// Grok Build stores MCP servers in `$GROK_HOME/config.toml` (default
/// `~/.grok/config.toml`) under `[mcp_servers.<name>]` - the same TOML
/// shape as Codex. `GROK_HOME` is the same relocate class as `CODEX_HOME`
/// (SBS-885). It also reads Claude Code's config as a fallback, but writing
/// our own explicit entry is what makes the gateway reliably visible
/// (`grok mcp list` doesn't surface the Claude-config pickup).
fn grok_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(raw)
}

fn grok_config_path(grok_home: &Path) -> PathBuf {
    grok_home.join("config.toml")
}

fn grok_path() -> Option<PathBuf> {
    if let Some(dir) = grok_home_from(client_path_env("GROK_HOME")) {
        return Some(grok_config_path(&dir));
    }
    client_config_path("grok")
}

/// Gemini CLI treats `GEMINI_CLI_HOME` as a replacement *home directory*,
/// then still appends `.gemini/`. Settings live at
/// `$GEMINI_CLI_HOME/.gemini/settings.json`. Empty or relative values fall
/// back the same way `CLAUDE_CONFIG_DIR` does (SBS-885).
fn gemini_cli_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(raw)
}

fn gemini_cli_settings_path(cli_home: &Path) -> PathBuf {
    cli_home.join(".gemini").join("settings.json")
}

fn gemini_cli_path() -> Option<PathBuf> {
    if let Some(dir) = gemini_cli_home_from(client_path_env("GEMINI_CLI_HOME")) {
        return Some(gemini_cli_settings_path(&dir));
    }
    client_config_path("gemini-cli")
}

/// Qwen Code stores user-scoped settings at `~/.qwen/settings.json`.
/// `QWEN_HOME` relocates that directory (`$QWEN_HOME/settings.json`), the
/// same class as `CODEX_HOME` (SBS-885). Qwen itself also accepts a
/// relative `QWEN_HOME` resolved against cwd; we do not, because Toolport's
/// cwd is not Qwen's.
///
/// A leading `~` IS honored, unlike the sibling relocate envs: Qwen's
/// `Storage.resolvePath` expands `~`, `~/`, and `~\` against `os.homedir()`
/// before any cwd resolve, so `$expanded/settings.json` is the live file. An
/// unquoted `export QWEN_HOME=~/work` is expanded by the shell before Toolport
/// sees it, but a quoted export, a PowerShell `$env:QWEN_HOME`, and a Windows
/// user-env value all stay literal. Dropping those left Connect, migrate, and
/// the launch re-point writing `~/.qwen/settings.json` while Qwen read the
/// expanded home.
fn qwen_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(expand_leading_tilde(raw))
}

fn qwen_settings_path(qwen_home: &Path) -> PathBuf {
    qwen_home.join("settings.json")
}

fn qwen_code_path() -> Option<PathBuf> {
    if let Some(dir) = qwen_home_from(client_path_env("QWEN_HOME")) {
        return Some(qwen_settings_path(&dir));
    }
    client_config_path("qwen-code")
}

/// Google Antigravity (IDE and CLI) reads MCP servers from
/// `~/.gemini/config/mcp_config.json` on every OS. Earlier builds used
/// `antigravity-ide` and `antigravity` subdirs, and Toolport used to pick whichever of
/// the three had content, which could keep it writing a file current Antigravity no
/// longer reads. Those files are now only cleaned up (see `relocate`).
fn antigravity_path() -> Option<PathBuf> {
    client_config_path("antigravity")
}

fn roo_code_path() -> Option<PathBuf> {
    client_config_path("roo-code")
}

fn resolve_opencode_config_path(json_path: PathBuf) -> Result<PathBuf, String> {
    let jsonc_path = json_path.with_extension("jsonc");
    match (json_path.exists(), jsonc_path.exists()) {
        (true, true) => Err(format!(
            "Both {} and {} exist. OpenCode config is ambiguous; remove or rename one before Toolport changes it.",
            json_path.display(),
            jsonc_path.display()
        )),
        (false, true) => Ok(jsonc_path),
        _ => Ok(json_path),
    }
}

fn resolved_definition_path(def: &ClientDef) -> Result<PathBuf, String> {
    if let Some(location) = &def.location {
        locations::validate(location)?;
    } else if matches!(def.format, Format::JsonRovoMcpServers) {
        return rovo::path(def.id);
    }
    let path = def
        .location
        .as_ref()
        .map(|location| location.config_path.clone())
        .or_else(|| (def.path)())
        .ok_or("Could not resolve a config path on this OS")?;
    // An explicit OPENCODE_CONFIG file is used as named.
    if def.id == "opencode" && path.file_name().is_some_and(|name| name == "opencode.json") {
        resolve_opencode_config_path(path)
    } else {
        Ok(path)
    }
}

/// Kimi Code (Moonshot AI) user-level MCP config: `~/.kimi-code/mcp.json`
/// (`mcpServers`). Kimi merges a per-project `.kimi-code/mcp.json` over it on
/// startup; we manage the user-level file so the gateway is available
/// everywhere. `KIMI_CODE_HOME` relocates the whole data root, mcp.json
/// included. The data root is created by the CLI itself, so the default
/// parent-dir presence check detects the install.
fn kimi_code_path() -> Option<PathBuf> {
    client_path_env("KIMI_CODE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .map(|root| root.join("mcp.json"))
        .or_else(|| client_config_path("kimi-code"))
}

/// DeepSeek Harness reads `$DSH_HOME/cordis.patch.yml` (default `~/.dsh`) over
/// every profile. dsh expands a leading `~` in `DSH_HOME` and treats a blank
/// value as unset; a relative value resolves against dsh's own working directory,
/// which Toolport cannot know, so it falls back to the default like the other
/// relocatable homes.
fn dsh_path() -> Option<PathBuf> {
    if let Some(dir) = dsh_home_from(client_path_env("DSH_HOME")) {
        return Some(dir.join("cordis.patch.yml"));
    }
    client_config_path("deepseek-harness")
}

fn dsh_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(expand_leading_tilde(raw))
}

/// Reasonix reads `config.toml` from `REASONIX_HOME` when set (trimmed, `~`
/// expanded), else `~/.reasonix` (macOS, Linux) or `%APPDATA%\\reasonix`
/// (Windows). A relative value resolves against Reasonix's own working
/// directory, which Toolport cannot know, so it falls back to the default.
///
/// Without `REASONIX_HOME`, a missing home file means Reasonix loads the first
/// existing legacy `config.toml` and migrates it on its next start; see
/// [`reasonix_legacy_configs`]. The rules state root stays the home either way.
fn reasonix_path() -> Option<PathBuf> {
    if let Some(dir) = reasonix_home_from(client_path_env("REASONIX_HOME")) {
        return Some(dir.join("config.toml"));
    }
    let primary = client_config_path("reasonix")?;
    if primary.exists() {
        return Some(primary);
    }
    let home = home()?;
    Some(
        reasonix_legacy_configs(&home, Platform::current(), &client_path_env)
            .into_iter()
            .find(|path| path.is_file())
            .unwrap_or(primary),
    )
}

/// Reasonix's home directory: `REASONIX_HOME`, else the platform default.
fn reasonix_home_dir() -> Option<PathBuf> {
    if let Some(dir) = reasonix_home_from(client_path_env("REASONIX_HOME")) {
        return Some(dir);
    }
    client_config_path("reasonix")?
        .parent()
        .map(Path::to_path_buf)
}

fn reasonix_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    trimmed_env_dir(raw)
}

/// Mistral Vibe reads `config.toml` from `VIBE_HOME` when set (`~` expanded), else
/// `~/.vibe` on every platform (`get_vibe_home` in `vibe/utils/vibe_home.py`). An empty
/// value counts as unset. A relative one resolves against Vibe's own working
/// directory, which Toolport cannot know, so it falls back to the default.
fn vibe_path() -> Option<PathBuf> {
    if let Some(dir) = vibe_home_from(client_path_env("VIBE_HOME")) {
        return Some(dir.join("config.toml"));
    }
    client_config_path("mistral-vibe")
}

fn vibe_home_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    absolute_env_dir(expand_leading_tilde(raw))
}

/// A path setting that is trimmed and `~` expanded, kept only when absolute.
fn trimmed_env_dir(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let raw = raw?;
    let trimmed = raw.to_str().map_or(raw.clone(), |text| text.trim().into());
    absolute_env_dir(expand_leading_tilde(Some(trimmed)))
}

/// Codewhale's `mcp.json`, resolved as Codewhale does: `CODEWHALE_MCP_CONFIG`
/// (or the legacy `DEEPSEEK_MCP_CONFIG`), else `mcp_config_path` in its
/// config.toml, else the file in its state home. The first override that is set
/// wins even when blank, and the value is not trimmed, so a blank or relative
/// one falls back to the default, as it does in Codewhale.
fn codewhale_path() -> Option<PathBuf> {
    let configured = ["CODEWHALE_MCP_CONFIG", "DEEPSEEK_MCP_CONFIG"]
        .into_iter()
        .find_map(client_path_env)
        .map(Some)
        .unwrap_or_else(|| {
            let config = ["CODEWHALE_CONFIG_PATH", "DEEPSEEK_CONFIG_PATH"]
                .into_iter()
                .find_map(|key| trimmed_env_dir(client_path_env(key)))
                .or_else(|| codewhale_state_path("config.toml"))?;
            let text = std::fs::read_to_string(config).ok()?;
            let value: toml::Value = toml::from_str(&text).ok()?;
            value
                .get("mcp_config_path")
                .and_then(toml::Value::as_str)
                .map(std::ffi::OsString::from)
        });
    absolute_env_dir(expand_leading_tilde(configured)).or_else(|| codewhale_state_path("mcp.json"))
}

/// OpenClaw's directories from the environment, or `None` without a home.
fn openclaw_dirs() -> Option<openclaw::Dirs> {
    let env = |key: &str| {
        let raw = client_path_env(key)?;
        let text = raw.to_str()?.trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    Some(openclaw::dirs(&home()?, &env))
}

/// OpenClaw's `openclaw.json`: `OPENCLAW_CONFIG_PATH`, else the one in its
/// state dir (`OPENCLAW_STATE_DIR`, else `~/.openclaw` or the legacy
/// `~/.clawdbot`), with `OPENCLAW_HOME` standing in for the home.
fn openclaw_path() -> Option<PathBuf> {
    openclaw_dirs()
        .filter(|dirs| !dirs.relative)
        .map(|dirs| dirs.config)
}

/// The OpenHands CLI's `mcp.json` in `OPENHANDS_PERSISTENCE_DIR`, else
/// `~/.openhands`. OpenHands uses the variable as written, so a relative (or
/// blank) one depends on its working directory and leaves the client unresolved.
fn openhands_path() -> Option<PathBuf> {
    openhands_dir().map(|dir| dir.join("mcp.json"))
}

fn openhands_dir() -> Option<PathBuf> {
    match client_path_env("OPENHANDS_PERSISTENCE_DIR") {
        Some(raw) => absolute_env_dir(Some(raw)),
        None => Some(home()?.join(".openhands")),
    }
}

/// A file in Codewhale's state home: `$CODEWHALE_HOME`, else `~/.codewhale`,
/// or the legacy `~/.deepseek` when only that one has the file.
fn codewhale_state_path(name: &str) -> Option<PathBuf> {
    if let Some(dir) = trimmed_env_dir(client_path_env("CODEWHALE_HOME")) {
        return Some(dir.join(name));
    }
    let home = home()?;
    let primary = home.join(".codewhale").join(name);
    let legacy = home.join(".deepseek").join(name);
    if !primary.exists() && legacy.exists() {
        return Some(legacy);
    }
    Some(primary)
}

/// Goose keeps extensions (its MCP servers) in config.yaml. It resolves the dir
/// via `etcetera::choose_app_strategy("Block/goose")`, which is the XDG strategy on
/// Linux AND macOS (`$XDG_CONFIG_HOME/goose`, else `~/.config/goose`) and
/// `%APPDATA%\Block\goose\config` on Windows (confirmed against a real install).
/// Older Toolport wrote `~/Library/Application Support/Block/goose/config.yaml` on
/// macOS, which Goose never reads; `relocate` moves an entry left there.
fn goose_path() -> Option<PathBuf> {
    client_config_path("goose")
}

/// Hermes keeps MCP servers in `config.yaml` under the `mcp_servers:` key. The file
/// is YAML and also holds the user's model and platform toolsets config, so it's read
/// leniently and never wiped on a parse failure.
fn hermes_path() -> Option<PathBuf> {
    let home = home()?;
    Some(resolve_hermes_path(
        &home,
        Platform::current(),
        &client_path_env,
    ))
}

/// Hermes' own rule (`hermes_constants.get_hermes_home`): `HERMES_HOME` (trimmed, `~`
/// expanded), else `%LOCALAPPDATA%\hermes` on Windows and `~/.hermes` elsewhere, the
/// directory name carrying `HERMES_DATA_DIR_SUFFIX`. The Windows build always uses
/// `%LOCALAPPDATA%`; older Toolport preferred an existing `~\.hermes` there, which
/// Hermes never reads, so that file is only cleaned up now (see `relocate`). A
/// relative `HERMES_HOME` depends on Hermes' working directory, so it falls back.
fn resolve_hermes_path(
    home: &Path,
    platform: Platform,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    let text = |key: &str| env(key).and_then(|value| value.into_string().ok());
    if let Some(dir) = text("HERMES_HOME")
        .map(|raw| raw.trim().to_string())
        .and_then(|raw| expand_tilde_in(home, &raw))
    {
        return dir.join("config.yaml");
    }
    let suffix = text("HERMES_DATA_DIR_SUFFIX").unwrap_or_default();
    match platform {
        Platform::Windows => text("LOCALAPPDATA")
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join(format!("hermes{suffix}"))
            .join("config.yaml"),
        Platform::MacOs | Platform::Linux => {
            home.join(format!(".hermes{suffix}")).join("config.yaml")
        }
    }
}

/// `~`, `~/x` or `~\x` against `home`, else the value itself; `None` unless absolute.
fn expand_tilde_in(home: &Path, raw: &str) -> Option<PathBuf> {
    let path = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\")) {
        home.join(rest.trim_start_matches(['/', '\\']))
    } else {
        PathBuf::from(raw)
    };
    (!raw.is_empty() && path.is_absolute()).then_some(path)
}

/// A trimmed, absolute env value. Clients that use a relative value resolve it against
/// their own working directory, which Toolport cannot know.
fn absolute_trimmed(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    key: &str,
) -> Option<PathBuf> {
    let raw = env(key)?.into_string().ok()?;
    let path = PathBuf::from(raw.trim());
    path.is_absolute().then_some(path)
}

fn cline_path() -> Option<PathBuf> {
    let home = home()?;
    Some(resolve_cline_path(
        &home,
        Platform::current(),
        &client_path_env,
    ))
}

/// Cline 4.1 (extension and CLI) reads `~/.cline/data/settings/cline_mcp_settings.json`,
/// relocated by `CLINE_MCP_SETTINGS_PATH` (the file), `CLINE_DATA_DIR` or `CLINE_DIR`.
/// It merges the old VS Code storage file in once and then ignores it.
///
/// Until the new settings file exists, the old file is the one an installed pre-4.1
/// extension reads, and writing it works for both versions: an older Cline reads it,
/// and 4.1 carries the entry over on its first start. A `~/.cline` folder alone is not
/// evidence (the CLI and shared rules create it while an older extension still reads
/// its storage). Once the new file exists it is the target, and the old entry is kept
/// and written too unless `relocate` has evidence the extension moved.
fn resolve_cline_path(
    home: &Path,
    platform: Platform,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(file) = absolute_trimmed(env, "CLINE_MCP_SETTINGS_PATH") {
        return file;
    }
    let data_override = absolute_trimmed(env, "CLINE_DATA_DIR");
    let dir_override = absolute_trimmed(env, "CLINE_DIR");
    let cline_dir = dir_override.clone().unwrap_or_else(|| home.join(".cline"));
    let current = data_override
        .clone()
        .unwrap_or_else(|| cline_dir.join("data"))
        .join("settings")
        .join("cline_mcp_settings.json");
    if data_override.is_some() || dir_override.is_some() {
        return current;
    }
    let legacy = cline_legacy_settings_path(home, platform, env);
    let extension_storage = legacy.parent().and_then(Path::parent);
    if !current.exists()
        && !relocate::cline_moved(home)
        && extension_storage.is_some_and(Path::is_dir)
    {
        return legacy;
    }
    current
}

/// The pre-4.1 Cline file in VS Code's extension storage.
fn cline_legacy_settings_path(
    home: &Path,
    platform: Platform,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    let config = match platform {
        Platform::Linux => xdg_config_home(home, env),
        Platform::Windows | Platform::MacOs => roaming_config_dir(home, platform),
    };
    config
        .join("Code")
        .join("User")
        .join("globalStorage")
        .join("saoudrizwan.claude-dev")
        .join("settings")
        .join("cline_mcp_settings.json")
}

/// pi reads `<agent dir>/mcp.json`, the agent dir being `PI_CODING_AGENT_DIR` (with
/// `~` expanded) or `~/.pi/agent`.
fn pi_agent_dir(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    env("PI_CODING_AGENT_DIR")
        .and_then(|value| value.into_string().ok())
        .and_then(|raw| expand_tilde_in(home, &raw))
        .unwrap_or_else(|| home.join(".pi").join("agent"))
}

fn pi_path() -> Option<PathBuf> {
    Some(pi_agent_dir(&home()?, &client_path_env).join("mcp.json"))
}

/// Oh My Pi's agent dir (`packages/utils/src/dirs.ts`): a profile from `OMP_PROFILE`
/// (or `PI_PROFILE` when that is unset) selects `~/<config>/profiles/<name>/agent`;
/// otherwise an absolute `PI_CODING_AGENT_DIR`, else `~/<config>/agent`. `<config>` is
/// `PI_CONFIG_DIR`, a directory NAME under home, defaulting to `.omp`.
fn omp_agent_dir(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let text = |key: &str| env(key).and_then(|value| value.into_string().ok());
    let config = text("PI_CONFIG_DIR")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| ".omp".into());
    let root = home.join(config);
    let profile = text("OMP_PROFILE")
        .or_else(|| text("PI_PROFILE"))
        .map(|name| name.trim().to_string())
        .filter(|name| {
            let bytes = name.as_bytes();
            name != "default"
                && (1..=64).contains(&bytes.len())
                && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
                && bytes.iter().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        });
    if let Some(profile) = profile {
        return root.join("profiles").join(profile).join("agent");
    }
    absolute_env_dir(env("PI_CODING_AGENT_DIR")).unwrap_or_else(|| root.join("agent"))
}

fn omp_path() -> Option<PathBuf> {
    Some(omp_agent_dir(&home()?, &client_path_env).join("mcp.json"))
}

/// `XDG_CONFIG_HOME` as the Node `xdg-basedir` package reads it (OpenCode, Kilo): on
/// every OS, falling back to `~/.config`. A relative value is the client's cwd, so it
/// falls back here.
fn node_xdg_config(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    absolute_trimmed(env, "XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
}

fn opencode_path() -> Option<PathBuf> {
    Some(resolve_opencode_path(&home()?, &client_path_env))
}

/// OpenCode loads `OPENCODE_CONFIG` (a file) over its global dir, which is
/// `OPENCODE_CONFIG_DIR` or `$XDG_CONFIG_HOME/opencode` (`~/.config/opencode`).
/// [`resolve_opencode_config_path`] then picks `opencode.json` or `.jsonc` in it.
fn resolve_opencode_path(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(file) = absolute_trimmed(env, "OPENCODE_CONFIG") {
        return file;
    }
    absolute_trimmed(env, "OPENCODE_CONFIG_DIR")
        .unwrap_or_else(|| node_xdg_config(home, env).join("opencode"))
        .join("opencode.json")
}

fn kilo_path() -> Option<PathBuf> {
    Some(resolve_kilo_path(&home()?, &client_path_env))
}

/// Kilo CLI: `KILO_CONFIG` (a file), else its config dir, `KILO_CONFIG_DIR` or
/// `$XDG_CONFIG_HOME/kilo` (`~/.config/kilo`). In the dir Kilo writes the first of
/// `kilo.jsonc`, `kilo.json`, `opencode.jsonc`, `opencode.json`, `config.json` that
/// exists, and seeds `kilo.jsonc` when none does.
fn resolve_kilo_path(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(file) = absolute_trimmed(env, "KILO_CONFIG") {
        return file;
    }
    let dir = absolute_trimmed(env, "KILO_CONFIG_DIR")
        .unwrap_or_else(|| node_xdg_config(home, env).join("kilo"));
    [
        "kilo.jsonc",
        "kilo.json",
        "opencode.jsonc",
        "opencode.json",
        "config.json",
    ]
    .into_iter()
    .map(|name| dir.join(name))
    .find(|path| path.is_file())
    .unwrap_or_else(|| dir.join("kilo.jsonc"))
}

/// CodeBuddy Code's user folder: a non-blank `CODEBUDDY_CONFIG_DIR`, else `~/.codebuddy`.
/// A relative value resolves against CodeBuddy's own working directory, which Toolport
/// cannot know, so it falls back to the default.
fn codebuddy_home(home: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    absolute_trimmed(env, "CODEBUDDY_CONFIG_DIR").unwrap_or_else(|| home.join(".codebuddy"))
}

/// The user-scope files CodeBuddy Code reads, in its order (`PathUtils.getMcpCandidatePaths`
/// in `@tencent-ai/codebuddy-code` 2.187.0): `.mcp.json` and `mcp.json` in its user folder,
/// then `.codebuddy.json` in `CODEBUDDY_CONFIG_DIR` or the home folder.
fn codebuddy_candidates(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> [PathBuf; 3] {
    let dir = codebuddy_home(home, env);
    let base = absolute_trimmed(env, "CODEBUDDY_CONFIG_DIR").unwrap_or_else(|| home.to_path_buf());
    [
        dir.join(".mcp.json"),
        dir.join("mcp.json"),
        base.join(".codebuddy.json"),
    ]
}

/// CodeBuddy Code reads and writes the first candidate that exists and creates the first
/// when none does, so Toolport edits that same file instead of starting a competing one.
fn resolve_codebuddy_path(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    let candidates = codebuddy_candidates(home, env);
    candidates
        .iter()
        .find(|path| path.is_file())
        .unwrap_or(&candidates[0])
        .clone()
}

fn codebuddy_path() -> Option<PathBuf> {
    Some(resolve_codebuddy_path(&home()?, &client_path_env))
}

/// ForgeCode's ConfigReader uses std::env::var, so non-Unicode means unset.
fn forgecode_override(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<std::ffi::OsString> {
    env("FORGE_CONFIG").filter(|raw| raw.to_str().is_some())
}

/// ForgeCode's ConfigReader chooses a directory before looking for .mcp.json.
/// A relative or blank FORGE_CONFIG depends on the CLI's working directory.
fn forgecode_path() -> Option<PathBuf> {
    if let Some(raw) = forgecode_override(&client_path_env) {
        return Some(absolute_env_dir(Some(raw))?.join(".mcp.json"));
    }
    let home = home()?;
    let legacy = home.join("forge");
    if legacy.exists() {
        return legacy.is_dir().then(|| legacy.join(".mcp.json"));
    }
    Some(home.join(".forge").join(".mcp.json"))
}

/// Validate that a folder name is a non-empty, single normal directory name without traversal or path separators.
fn is_valid_single_dir_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    let mut components = p.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(name)), None) => {
            let s = name.to_string_lossy();
            !s.contains('/') && !s.contains('\\') && s != "." && s != ".."
        }
        _ => false,
    }
}

fn aiderdesk_home_override(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env("AIDER_DESK_HOME_DIR")
        .and_then(|value| value.into_string().ok())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}
/// AiderDesk's config folder: an absolute `AIDER_DESK_HOME_DIR`, else `~/<AIDER_DESK_DIR>`
/// when `AIDER_DESK_DIR` is a valid single directory name under home, else `~/.aider-desk`.
pub(crate) fn aiderdesk_dir_from(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(home_dir) = aiderdesk_home_override(env) {
        return home_dir;
    }

    if let Some(dir_name) = env("AIDER_DESK_DIR").and_then(|v| v.into_string().ok()) {
        let trimmed = dir_name.trim();
        if is_valid_single_dir_name(trimmed) {
            return home.join(trimmed);
        }
    }

    home.join(".aider-desk")
}

fn resolve_aiderdesk_path(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    aiderdesk_dir_from(home, env).join("mcp-servers.json")
}

fn aiderdesk_path() -> Option<PathBuf> {
    resolve_aiderdesk_path_without_home(home().as_deref(), &client_path_env)
}

fn resolve_aiderdesk_path_without_home(
    home: Option<&Path>,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(home_dir) = aiderdesk_home_override(env) {
        return Some(home_dir.join("mcp-servers.json"));
    }

    Some(resolve_aiderdesk_path(home?, env))
}

/// Deep Agents Code accepts an absolute `DEEPAGENTS_HOME` or one beginning with
/// `~/`; invalid relative and `~user` values fall back to `~/.deepagents`.
fn resolve_deep_agents_code_path(
    home: Option<&Path>,
    raw: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let raw = raw.filter(|value| !value.is_empty());
    if let Some(path) = raw
        .as_ref()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(path.join(".mcp.json"));
    }
    let home = home?;
    let Some(raw) = raw else {
        return Some(home.join(".deepagents").join(".mcp.json"));
    };
    let Some(text) = raw.to_str() else {
        return Some(home.join(".deepagents").join(".mcp.json"));
    };
    let Some(rest) = text.strip_prefix("~/") else {
        return Some(home.join(".deepagents").join(".mcp.json"));
    };
    Some(home.join(rest.trim_start_matches('/')).join(".mcp.json"))
}

fn deep_agents_code_path() -> Option<PathBuf> {
    let home = home();
    resolve_deep_agents_code_path(home.as_deref(), client_path_env("DEEPAGENTS_HOME"))
}

/// Per the maintainer's guidance, ignore empty or relative `SNOWFLAKE_HOME`
/// values and fall back to `~/.snowflake/cortex/mcp.json`.
fn cortex_code_path() -> Option<PathBuf> {
    if let Some(root) = absolute_env_dir(client_path_env("SNOWFLAKE_HOME")) {
        return Some(root.join("cortex").join("mcp.json"));
    }
    client_config_path("cortex-code")
}

fn qoder_cli_path() -> Option<PathBuf> {
    if let Some(dir) = absolute_env_dir(client_path_env("QODER_CONFIG_DIR")) {
        return Some(dir.join("settings.json"));
    }
    client_config_path("qoder-cli")
}

// A Qoder override belongs to the launching shell. Never follow a saved path
// to edit another shell's settings, or let a new path replace the connection
// record needed to disconnect the old one. Receipts use the exact path spelling.
fn check_qoder_connection_path(path: &Path) -> Result<(), String> {
    let registry = crate::registry_controller::registry_for_disconnect()?;
    if registry
        .client_managed_entries
        .get("qoder-cli")
        .and_then(|entry| entry.config_path.as_deref())
        .is_some_and(|saved| saved != path.to_string_lossy())
    {
        return Err(crate::i18n::tr(
            "Qoder CLI is connected in another directory. Restore the original QODER_CONFIG_DIR and disconnect there before switching directories.",
        ));
    }
    Ok(())
}

fn lm_studio_path() -> Option<PathBuf> {
    Some(resolve_lm_studio_home(&home()?).join("mcp.json"))
}

/// LM Studio's home (`lmstudio-js` `findLMStudioHome`): the absolute path in
/// `~/.lmstudio-home-pointer`, else `~/.cache/lm-studio` when it exists, else
/// `~/.lmstudio`. `mcp.json` sits directly in it.
fn resolve_lm_studio_home(home: &Path) -> PathBuf {
    if let Some(pointed) = std::fs::read_to_string(home.join(".lmstudio-home-pointer"))
        .ok()
        .map(|text| PathBuf::from(text.trim()))
        .filter(|path| path.is_absolute())
    {
        return pointed;
    }
    let [default, cache] = lm_studio_default_homes(home);
    if cache.is_dir() {
        cache
    } else {
        default
    }
}

fn lm_studio_default_homes(home: &Path) -> [PathBuf; 2] {
    [
        home.join(".lmstudio"),
        home.join(".cache").join("lm-studio"),
    ]
}

/// The plain message a write gets when a client's data folder is gone. WorkBuddy and
/// WorkBuddy AI are desktop apps that create their own folder; Toolport never creates
/// it, even when it disappears after the Clients page found it.
pub(crate) fn folder_gone_message(client_id: &str) -> Option<&'static str> {
    match client_id {
        "workbuddy" => Some("WorkBuddy's folder is gone. Client config unchanged."),
        "workbuddy-ai" => Some("WorkBuddy AI's folder is gone. Client config unchanged."),
        _ => None,
    }
}

/// [`folder_gone_message`] for the client whose fixed config file is `path`.
pub(crate) fn folder_gone_message_for_path(path: &Path) -> Option<&'static str> {
    ["workbuddy", "workbuddy-ai"]
        .into_iter()
        .find(|id| client_config_path(id).is_some_and(|own| own == path))
        .and_then(folder_gone_message)
}

/// A client from [`folder_gone_message`] is installed only when its data folder is a
/// real folder; a stray file with that name is not an install.
fn data_folder_missing(client_id: &str, config_path: Option<&Path>) -> bool {
    folder_gone_message(client_id).is_some()
        && !config_path.and_then(Path::parent).is_some_and(Path::is_dir)
}

fn amazon_q_dir(home: &Path) -> PathBuf {
    home.join(".aws").join("amazonq")
}

fn amazon_q_path() -> Option<PathBuf> {
    Some(resolve_amazon_q_path(&home()?))
}

/// The Amazon Q IDE language server keeps servers in the agent file
/// `agents/default.json` (it creates it on first run) and also loads the legacy
/// `mcp.json` on top while that file's `useLegacyMcpJson` is true, the default
/// (mcpUtils.ts@lsp-codewhisperer/v0.0.134). Toolport keeps writing `mcp.json` then,
/// which every version reads, and writes the agent file once legacy reading is off.
fn resolve_amazon_q_path(home: &Path) -> PathBuf {
    let dir = amazon_q_dir(home);
    let agent = dir.join("agents").join("default.json");
    let legacy_off = std::fs::read_to_string(&agent)
        .ok()
        .and_then(|text| parse_json_value(&text).ok())
        .is_some_and(|root| root.get("useLegacyMcpJson") == Some(&serde_json::Value::Bool(false)));
    if legacy_off {
        agent
    } else {
        dir.join("mcp.json")
    }
}

/// Reasonix loads `config.toml` from its home, or, when that file is missing, the
/// first legacy `config.toml` that exists, which it then migrates into the home on its
/// next start (`internal/contract/config/paths.go`). Creating the home file first
/// would stop that migration and hide the user's legacy settings, so Toolport writes
/// the file Reasonix is loading. `REASONIX_HOME` turns legacy lookup off.
fn reasonix_legacy_configs(
    home: &Path,
    platform: Platform,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let primary_dir = match platform {
        Platform::Windows => roaming_config_dir(home, platform).join("reasonix"),
        Platform::MacOs | Platform::Linux => home.join(".reasonix"),
    };
    let user_config = match platform {
        Platform::Linux => xdg_config_home(home, env),
        Platform::Windows | Platform::MacOs => roaming_config_dir(home, platform),
    };
    let mut dirs = vec![user_config.join("reasonix")];
    if platform != Platform::Windows {
        dirs.push(xdg_config_home(home, env).join("reasonix"));
        dirs.push(home.join(".config").join("reasonix"));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let path = dir.join("config.toml");
        if dir != primary_dir && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn continue_path() -> Option<PathBuf> {
    client_config_path("continue")
}

fn cursor_plugins_dir() -> Option<PathBuf> {
    Some(home()?.join(".cursor").join("plugins").join("cache"))
}

fn plugin_cache_dir_from_settings_path(settings_path: &Path) -> Option<PathBuf> {
    Some(
        settings_path
            .parent()?
            .parent()?
            .join("plugins")
            .join("cache"),
    )
}

fn roo_code_plugins_dir() -> Option<PathBuf> {
    plugin_cache_dir_from_settings_path(&roo_code_path()?)
}

fn collect_mcp_files(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth == 0 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "node_modules" || name == ".git" {
                continue;
            }
            collect_mcp_files(&path, out, depth - 1);
        } else {
            let fname = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
            if fname == "mcp.json" || fname == ".mcp.json" {
                out.push(path);
            }
        }
    }
}

/// Read plugin MCP servers from `**/mcp.json` or `**/.mcp.json` files.
/// Two shapes appear: `{ "<name>": {...} }` and `{ "mcpServers": { ... } }`.
fn scan_plugin_mcp_servers(dir: &Path) -> Vec<McpServer> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_mcp_files(dir, &mut files, 8);

    let mut servers: Vec<McpServer> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for path in files {
        let content = match read_config_file(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let value: serde_json::Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let map = value
            .get("mcpServers")
            .and_then(|v| v.as_object())
            .or_else(|| value.as_object());
        if let Some(obj) = map {
            for (name, def) in obj {
                if def.is_object() && seen.insert(name.clone()) {
                    servers.push(json_server(name, def));
                }
            }
        }
    }
    servers.sort_by_key(|s| s.name.to_lowercase());
    servers
}

/// Read Cursor's plugin MCP servers from `~/.cursor/plugins/cache/**/mcp.json`.
fn scan_cursor_plugins() -> Vec<McpServer> {
    cursor_plugins_dir()
        .map(|dir| scan_plugin_mcp_servers(&dir))
        .unwrap_or_default()
}

/// Read Roo Code's plugin MCP servers from its global storage plugin cache.
fn scan_roo_code_plugins() -> Vec<McpServer> {
    roo_code_plugins_dir()
        .map(|dir| scan_plugin_mcp_servers(&dir))
        .unwrap_or_default()
}

/// Resolve display identity from configured names, never clientInfo.
/// Recorded friendly names remain authoritative for historical Activity rows.
/// The client ID Toolport's own Tools tab Runs use, and the name Activity shows
/// for them. The shells translate the name.
pub const TOOLS_TAB_CLIENT_ID: &str = "toolport-tools-tab";
pub const TOOLS_TAB_CLIENT_NAME: &str = "Toolport Tools tab";

pub fn known_adapter_name(id: &str) -> Option<String> {
    if let Some(location) = locations::lookup(id) {
        return Some(location.name);
    }
    if id == TOOLS_TAB_CLIENT_ID {
        return Some(TOOLS_TAB_CLIENT_NAME.into());
    }
    if id == "claude-code-secondary" {
        return Some("Claude Code (secondary)".into());
    }
    defs()
        .into_iter()
        .find(|def| def.id == id)
        .map(|def| def.name.to_string())
}

/// Resolve a whole Activity pass against one snapshot of caller names.
pub struct CallerNames(HashMap<String, String>);

impl CallerNames {
    pub fn for_entries(entries: &[serde_json::Value]) -> Self {
        Self::for_entries_with(entries, || crate::registry::load().ok())
    }

    fn for_entries_with(
        entries: &[serde_json::Value],
        load: impl FnOnce() -> Option<crate::registry::Registry>,
    ) -> Self {
        Self::for_entries_with_adapter(entries, load, known_adapter_name)
    }

    fn for_entries_with_adapter(
        entries: &[serde_json::Value],
        load: impl FnOnce() -> Option<crate::registry::Registry>,
        mut adapter_name: impl FnMut(&str) -> Option<String>,
    ) -> Self {
        let mut names: HashMap<String, String> = defs()
            .into_iter()
            .map(|def| (format!("adapter:{}", def.id), def.name.to_string()))
            .collect();
        let mut resolved = std::collections::HashSet::new();
        for id in entries.iter().filter_map(|entry| entry["client"].as_str()) {
            if let Some(adapter) = id.strip_prefix("adapter:").filter(|id| id.contains('@')) {
                // Remember misses too, so deleted locations do not reread the
                // location store and filesystem for every historical row.
                if resolved.insert(adapter) {
                    if let Some(name) = adapter_name(adapter) {
                        names.insert(id.into(), name);
                    }
                }
            }
        }
        names.insert(
            "adapter:claude-code-secondary".into(),
            "Claude Code (secondary)".into(),
        );
        names.insert(
            format!("adapter:{TOOLS_TAB_CLIENT_ID}"),
            TOOLS_TAB_CLIENT_NAME.into(),
        );
        if entries.iter().any(|entry| {
            entry["client"]
                .as_str()
                .is_some_and(|id| id.starts_with("client:"))
                && recorded_client_name(entry["client"].as_str(), entry["clientName"].as_str())
                    .is_none()
        }) {
            if let Some(registry) = load() {
                for client in registry.http_clients {
                    names.insert(format!("client:{}", client.id), client.label);
                }
            }
        }
        Self(names)
    }

    pub fn trusted_name(&self, client: Option<&str>, recorded_name: Option<&str>) -> String {
        trusted_client_name_with(client, recorded_name, |id| self.0.get(id).cloned())
    }
}

pub fn trusted_client_name(client: Option<&str>, recorded_name: Option<&str>) -> String {
    trusted_client_name_with(client, recorded_name, |client| {
        if let Some(id) = client.strip_prefix("adapter:") {
            known_adapter_name(id)
        } else {
            let id = client.strip_prefix("client:")?;
            crate::registry::load()
                .ok()?
                .http_clients
                .into_iter()
                .find(|client| client.id == id)
                .map(|client| client.label)
        }
    })
}

/// Write-time fallback uses only identity already in the request context.
/// Registered labels are resolved at session setup or when reading Activity.
pub(crate) fn unresolved_client_name(client: Option<&str>) -> String {
    if client
        .and_then(|id| id.strip_prefix("adapter:"))
        .is_some_and(|id| id.contains('@'))
    {
        return "Unknown client".into();
    }
    trusted_client_name_with(client, None, |_| None)
}

fn recorded_client_name<'a>(
    client: Option<&str>,
    recorded_name: Option<&'a str>,
) -> Option<&'a str> {
    recorded_name.filter(|name| {
        !name.is_empty()
            && !matches!(
                *name,
                "An AI client" | "Unknown client" | "Unrecorded client"
            )
            && !name.starts_with("adapter-pid-")
            && !client.is_some_and(|c| c.strip_prefix("adapter:") == Some(*name))
            // A process guess loses to the client ID the caller was configured with.
            && !(name.starts_with("Unknown app") && client.is_some_and(configured_adapter))
    })
}

/// "inbox 1" or "Claude Code 2.1" adds nothing to the name it follows.
pub fn label_only_adds_version(name: &str, label: &str) -> bool {
    let (name, label) = (name.to_lowercase(), label.to_lowercase());
    label == name
        || label
            .strip_prefix(&format!("{name} "))
            .is_some_and(|version| !version.contains(' '))
}

fn configured_adapter(client: &str) -> bool {
    client
        .strip_prefix("adapter:")
        .is_some_and(|id| !id.is_empty() && !id.starts_with("adapter-pid-"))
}

fn trusted_client_name_with(
    client: Option<&str>,
    recorded_name: Option<&str>,
    lookup: impl FnOnce(&str) -> Option<String>,
) -> String {
    if let Some(name) = recorded_client_name(client, recorded_name) {
        return crate::session_observability::display_label(name)
            .unwrap_or_else(|| "Unknown client".into());
    }
    if let Some(name) = client.and_then(lookup) {
        return crate::session_observability::display_label(&name)
            .unwrap_or_else(|| "Unknown client".into());
    }
    if let Some(id) = client.and_then(|client| client.strip_prefix("adapter:")) {
        if !id.starts_with("adapter-pid-") {
            if let Some(name) = crate::session_observability::display_label(id) {
                return name;
            }
        }
    }
    if client.is_some() {
        "Unknown client"
    } else {
        "Unrecorded client"
    }
    .to_string()
}

pub const UNRECORDED_CLIENT_TOOLTIP: &str =
    "Older Toolport versions did not record callers for these rows.";

pub fn display_caller_name(name: Option<&str>, label: Option<&str>) -> String {
    match name.filter(|n| {
        !n.is_empty() && !matches!(*n, "An AI client" | "Unknown client" | "Unrecorded client")
    }) {
        Some(name) => name.to_string(),
        None => label
            .filter(|l| !l.is_empty())
            .map(|l| format!("{l} (reported)"))
            .unwrap_or_else(|| {
                name.filter(|n| *n == "Unknown client")
                    .unwrap_or("Unrecorded client")
                    .to_string()
            }),
    }
}

/// Scope-selecting identity is independent from display-only attribution.
pub fn resolve_launch_profile(
    reg: &crate::registry::Registry,
    client_id: Option<&str>,
    env_profile: &Option<String>,
) -> Option<String> {
    let profile_ref = match client_id.and_then(|id| reg.client_scopes.get(id)) {
        Some(p) if p.trim().is_empty() => return Some(reg.default_access_id()),
        Some(p) => Some(p.as_str()),
        None => env_profile.as_deref(),
    };
    Some(
        profile_ref
            .map(|profile| reg.resolve_profile_id(profile))
            .unwrap_or_else(|| reg.default_access_id()),
    )
}

fn defs() -> Vec<ClientDef> {
    vec![
        ClientDef {
            location: None,
            id: "claude-desktop",
            discovery: discovery::capabilities("claude-desktop"),
            tool_names: None,
            name: "Claude Desktop",
            format: Format::JsonMcpServers,
            uses_connectors: true,
            path: claude_desktop_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "cursor",
            discovery: discovery::capabilities("cursor"),
            tool_names: Some(ToolNameRule {
                combined_budget: Some(CombinedToolNameBudget {
                    total: 60,
                    separator: 0,
                }),
                dashed: false,
            }),
            name: "Cursor",
            format: Format::JsonCursorMcpServers,
            uses_connectors: false,
            path: || client_config_path("cursor"),
            plugin_scan: Some(scan_cursor_plugins),
        },
        ClientDef {
            location: None,
            id: "droid",
            discovery: discovery::capabilities("droid"),
            tool_names: None,
            name: "Factory Droid",
            format: Format::JsonDroidMcpServers,
            uses_connectors: false,
            path: || client_config_path("droid"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "crush",
            discovery: discovery::capabilities("crush"),
            tool_names: None,
            name: "Crush",
            format: Format::JsonMcp,
            uses_connectors: false,
            path: crush_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "anythingllm",
            discovery: discovery::capabilities("anythingllm"),
            tool_names: None,
            name: "AnythingLLM",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: || client_config_path("anythingllm"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "vscode",
            discovery: discovery::capabilities("vscode"),
            tool_names: None,
            name: "VS Code",
            format: Format::JsonServers,
            uses_connectors: false,
            path: || client_config_path("vscode"),
            plugin_scan: None,
        },
        // VS Code Insiders: <config>/Code - Insiders/User/mcp.json (same `servers` JSONC shape as VS Code;
        // https://code.visualstudio.com/docs/agent-customization/mcp-servers).
        ClientDef {
            location: None,
            id: "vscode-insiders",
            discovery: discovery::capabilities("vscode-insiders"),
            tool_names: None,
            name: "VS Code Insiders",
            format: Format::JsonServers,
            uses_connectors: false,
            path: || client_config_path("vscode-insiders"),
            plugin_scan: None,
        },
        // Visual Studio 2022 (17.14+) and Visual Studio 2026 read user-level MCP servers
        // from `%USERPROFILE%\.mcp.json` (`servers` object, Windows only;
        // https://learn.microsoft.com/en-us/visualstudio/ide/mcp-servers?view=visualstudio).
        ClientDef {
            location: None,
            id: "visual-studio",
            discovery: discovery::capabilities("visual-studio"),
            tool_names: None,
            name: "Visual Studio",
            format: Format::JsonServers,
            uses_connectors: false,
            path: || client_config_path("visual-studio"),
            plugin_scan: None,
        },
        // GitHub Copilot for Xcode keeps a `servers` object in
        // `~/.config/github-copilot/xcode/mcp.json` (macOS only;
        // https://github.com/github/CopilotForXcode/blob/main/Core/Sources/HostApp/ToolsSettings/MCPConfigConstants.swift).
        ClientDef {
            location: None,
            id: "copilot-xcode",
            discovery: discovery::capabilities("copilot-xcode"),
            tool_names: None,
            name: "GitHub Copilot for Xcode",
            format: Format::JsonServers,
            uses_connectors: false,
            path: || client_config_path("copilot-xcode"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "amp",
            discovery: discovery::capabilities("amp"),
            tool_names: None,
            name: "Amp",
            format: Format::JsonAmpMcpServers,
            uses_connectors: false,
            path: amp_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "windsurf",
            discovery: discovery::capabilities("windsurf"),
            tool_names: None,
            name: "Devin Desktop (Cascade)",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: || client_config_path("windsurf"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "devin-cli",
            discovery: discovery::capabilities("devin-cli"),
            tool_names: None,
            name: "Devin Local / CLI",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: || client_config_path("devin-cli"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "opencode",
            discovery: discovery::capabilities("opencode"),
            tool_names: None,
            name: "OpenCode",
            format: Format::JsonOpenCodeMcp,
            uses_connectors: false,
            // OpenCode stores its global config at the literal
            // `~/.config/opencode/opencode.json` or `opencode.jsonc` on every supported OS.
            path: opencode_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "kilo-code",
            discovery: discovery::capabilities("kilo-code"),
            tool_names: None,
            name: "Kilo Code",
            format: Format::JsonOpenCodeMcp,
            uses_connectors: false,
            // Kilo Code stores its global JSONC config at the literal
            // `~/.config/kilo/kilo.jsonc` on every supported OS.
            path: kilo_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            // Grok Build (xAI's terminal coding agent): ~/.grok/config.toml,
            // [mcp_servers.<name>] - same TOML shape as Codex.
            id: "grok",
            discovery: discovery::capabilities("grok"),
            // Grok 1.0.67 drops a tool when `toolport__<tool>` splits ambiguously.
            tool_names: Some(ToolNameRule {
                combined_budget: None,
                dashed: true,
            }),
            name: "Grok Build",
            format: Format::TomlMcpServers,
            uses_connectors: false,
            path: grok_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            // The Codex CLI and the Codex desktop app share config.toml under
            // `CODEX_HOME` (default ~/.codex).
            id: "codex",
            discovery: discovery::capabilities("codex"),
            tool_names: None,
            name: "Codex",
            format: Format::TomlMcpServers,
            uses_connectors: false,
            path: codex_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "github-copilot-cli",
            discovery: discovery::capabilities("github-copilot-cli"),
            tool_names: None,
            name: "GitHub Copilot CLI",
            format: Format::JsonCopilotMcpServers,
            uses_connectors: false,
            path: github_copilot_cli_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "antigravity",
            discovery: discovery::capabilities("antigravity"),
            tool_names: None,
            name: "Antigravity",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: antigravity_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "claude-code",
            discovery: discovery::capabilities("claude-code"),
            tool_names: None,
            name: "Claude Code",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: || client_config_path("claude-code"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "dcode",
            discovery: discovery::capabilities("dcode"),
            tool_names: None,
            name: "Deep Agents Code",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // User-level strict JSON MCP config. DEEPAGENTS_HOME accepts only an
            // absolute path or a leading-tilde path; invalid values use the default.
            path: deep_agents_code_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "gemini-cli",
            discovery: discovery::capabilities("gemini-cli"),
            tool_names: None,
            name: "Gemini CLI",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: gemini_cli_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "qwen-code",
            discovery: discovery::capabilities("qwen-code"),
            tool_names: None,
            name: "Qwen Code",
            format: Format::JsonQwenMcpServers,
            uses_connectors: false,
            path: qwen_code_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "junie",
            discovery: discovery::capabilities("junie"),
            tool_names: None,
            name: "JetBrains Junie",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Junie stores user-scoped MCP servers at ~/.junie/mcp/mcp.json on every
            // supported platform. Project-scoped configs are intentionally left untouched.
            path: || client_config_path("junie"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "cline",
            discovery: discovery::capabilities("cline"),
            tool_names: None,
            name: "Cline",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: cline_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "roo-code",
            discovery: discovery::capabilities("roo-code"),
            tool_names: None,
            name: "Roo Code",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: roo_code_path,
            plugin_scan: Some(scan_roo_code_plugins),
        },
        ClientDef {
            location: None,
            id: "warp",
            discovery: discovery::capabilities("warp"),
            tool_names: None,
            name: "Warp",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Warp reads file-based MCP servers from `~/.warp/.mcp.json` (keyed under
            // `mcpServers`), alongside its in-app UI. The file is home-anchored on every OS.
            path: || client_config_path("warp"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "amazon-q",
            discovery: discovery::capabilities("amazon-q"),
            tool_names: None,
            name: "Amazon Q",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Amazon Q Developer CLI global MCP config: `~/.aws/amazonq/mcp.json`
            // (`mcpServers`). A per-workspace `.amazonq/mcp.json` also exists; we manage the
            // global one so the gateway is available everywhere.
            path: amazon_q_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "kiro",
            discovery: discovery::capabilities("kiro"),
            tool_names: None,
            name: "Kiro",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Kiro user-level MCP config: `~/.kiro/settings/mcp.json` (`mcpServers`). A
            // per-workspace `.kiro/settings/mcp.json` also exists and takes precedence.
            path: || client_config_path("kiro"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "auggie",
            discovery: discovery::capabilities("auggie"),
            tool_names: None,
            name: "Auggie CLI",
            format: Format::JsonAuggieMcpServers,
            uses_connectors: false,
            // Auggie's user settings: `~/.augment/settings.json` (JSONC, `mcpServers`).
            // The same file holds shell, theme, permissions and other settings, so it
            // is whole-app state. Project and managed settings files are not scanned.
            path: || client_config_path("auggie"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "qoder-cli",
            discovery: discovery::capabilities("qoder-cli"),
            tool_names: None,
            name: "Qoder CLI",
            format: Format::JsonAuggieMcpServers,
            uses_connectors: false,
            // User settings only. Project settings stay local to each workspace.
            // https://docs.qoder.com/cli/settings
            path: qoder_cli_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "kimi-code",
            discovery: discovery::capabilities("kimi-code"),
            tool_names: None,
            name: "Kimi Code",
            format: Format::JsonKimiMcpServers,
            uses_connectors: false,
            path: kimi_code_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "deepseek-harness",
            discovery: discovery::capabilities("deepseek-harness"),
            tool_names: None,
            name: "DeepSeek Harness",
            format: Format::YamlDshPatch,
            uses_connectors: false,
            // The home patch layer, `$DSH_HOME/cordis.patch.yml`, which dsh applies
            // over every profile. Per-profile layers are left to the user.
            path: dsh_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "reasonix",
            discovery: discovery::capabilities("reasonix"),
            tool_names: None,
            name: "Reasonix",
            format: Format::TomlReasonixPlugins,
            uses_connectors: false,
            // `<Reasonix home>/config.toml`, shared by the CLI and Reasonix Studio.
            // Project `reasonix.toml` and `.mcp.json` files are left alone.
            path: reasonix_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "mistral-vibe",
            discovery: discovery::capabilities("mistral-vibe"),
            tool_names: None,
            name: "Mistral Vibe",
            format: Format::TomlVibeMcpServers,
            uses_connectors: false,
            // The user `config.toml` in the Vibe home (mistral-vibe 3.2.9,
            // `vibe/core/config/layers/user.py`). Vibe never writes its read-only
            // `config.d/` fragments, and project `.vibe/config.toml` files are left alone.
            path: vibe_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "codewhale",
            discovery: discovery::capabilities("codewhale"),
            tool_names: None,
            name: "Codewhale",
            format: Format::JsonCodewhaleServers,
            uses_connectors: false,
            // The user `mcp.json` the TUI, `exec` and `serve` all read.
            path: codewhale_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "openclaw",
            discovery: discovery::capabilities("openclaw"),
            tool_names: None,
            name: "OpenClaw",
            format: Format::JsonOpenClawMcp,
            uses_connectors: false,
            // The gateway config every OpenClaw agent and the CLI read.
            path: openclaw_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "openhands",
            discovery: discovery::capabilities("openhands"),
            tool_names: None,
            name: "OpenHands",
            format: Format::JsonOpenHandsMcpServers,
            uses_connectors: false,
            // The OpenHands CLI's user MCP config. The web app keeps its servers
            // in its own settings store.
            path: openhands_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "rovo-dev",
            discovery: discovery::capabilities("rovo-dev"),
            tool_names: None,
            name: "Rovo Dev CLI",
            format: Format::JsonRovoMcpServers,
            uses_connectors: false,
            path: || rovo::path("rovo-dev").ok(),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "rovo",
            discovery: discovery::capabilities("rovo"),
            tool_names: None,
            name: "Rovo CLI",
            format: Format::JsonRovoMcpServers,
            uses_connectors: false,
            path: || rovo::path("rovo").ok(),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "nanobot",
            discovery: discovery::capabilities("nanobot"),
            tool_names: None,
            name: "nanobot",
            format: Format::JsonNanobotMcp,
            uses_connectors: false,
            // HKUDS nanobot's instance config. `--home` and `--config` pick
            // another one per run, which Toolport can't see.
            path: || Some(nanobot::home_dir(&home()?).join("config.json")),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "picoclaw",
            discovery: discovery::capabilities("picoclaw"),
            tool_names: None,
            name: "PicoClaw",
            format: Format::JsonPicoClawMcp,
            uses_connectors: false,
            // `$PICOCLAW_CONFIG`, else `$PICOCLAW_HOME/config.json`, else
            // `~/.picoclaw/config.json` on every platform. See GetConfigPath in
            // https://github.com/sipeed/picoclaw/blob/main/cmd/picoclaw/internal/helpers.go
            path: picoclaw::path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "zcode",
            discovery: discovery::capabilities("zcode"),
            tool_names: None,
            name: "ZCode",
            format: Format::JsonZCodeMcp,
            uses_connectors: false,
            path: || client_config_path("zcode"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "command-code",
            discovery: discovery::capabilities("command-code"),
            tool_names: None,
            name: "Command Code",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Command Code's user-scope MCP config: `~/.commandcode/mcp.json` (`mcpServers`).
            // It also merges a project `.mcp.json` and a per-project local file over it; we
            // manage the user one so the gateway is available everywhere. Bare `command` and
            // `url` entries read as stdio and http, and `type` is accepted for `transport`.
            path: || client_config_path("command-code"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "workbuddy",
            discovery: discovery::capabilities("workbuddy"),
            tool_names: None,
            name: "WorkBuddy",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // WorkBuddy, Tencent's desktop agent (China build, `com.tencent.workbuddy.mac`),
            // reads `mcp.json` (`mcpServers`) in its `product.json` data folder,
            // `~/.workbuddy` on every OS (`dataFolderName` in the 5.11.3 app bundle's
            // `cli/product.json`; MCP setup: the Connector guide, workbuddy.ai/docs). Per-project `.workbuddy/mcp.json` files are left
            // alone. Toolport never creates the folder (see `folder_gone_message`).
            path: || client_config_path("workbuddy"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "workbuddy-ai",
            discovery: discovery::capabilities("workbuddy-ai"),
            tool_names: None,
            name: "WorkBuddy AI",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // WorkBuddy AI, the international build (`com.workbuddy.workbuddy-ai`), is a
            // separate app with its own data folder, `~/.workbuddy-ai` (`dataFolderName`
            // in the 5.11.4 app bundle's `cli/product.json`), and the same `mcp.json`
            // shape. It never reads the China build's file.
            path: || client_config_path("workbuddy-ai"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "codebuddy-code",
            discovery: discovery::capabilities("codebuddy-code"),
            tool_names: None,
            name: "CodeBuddy Code",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Tencent's CodeBuddy Code CLI (`codebuddy`, npm `@tencent-ai/codebuddy-code`).
            // Its user scope is `~/.codebuddy/.mcp.json` (`mcpServers`, read as JSONC), or the
            // first existing of `mcp.json` there and `~/.codebuddy.json`; `CODEBUDDY_CONFIG_DIR`
            // moves all three. Project `.mcp.json` files are left alone.
            path: codebuddy_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "forgecode",
            discovery: discovery::capabilities("forgecode"),
            tool_names: None,
            name: "ForgeCode",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // tailcallhq/forgecode: Environment::mcp_user_config joins .mcp.json
            // to ConfigReader::base_path. Project files are a separate scope.
            path: forgecode_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "aiderdesk",
            discovery: discovery::capabilities("aiderdesk"),
            tool_names: None,
            name: "AiderDesk",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // AiderDesk's user-scope MCP config: `~/.aider-desk/mcp-servers.json` (`mcpServers`).
            // Relocated by an absolute `AIDER_DESK_HOME_DIR` or a single directory name in
            // `AIDER_DESK_DIR`.
            path: aiderdesk_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "cortex-code",
            discovery: discovery::capabilities("cortex-code"),
            tool_names: None,
            name: "Snowflake Cortex Code",
            format: Format::JsonDroidMcpServers,
            uses_connectors: false,
            // CLI and Desktop share ~/.snowflake/cortex/mcp.json (mcpServers).
            // https://docs.snowflake.com/en/user-guide/cortex-code/cortex-code-mcp#configuration-file
            path: cortex_code_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "nullclaw",
            discovery: discovery::capabilities("nullclaw"),
            tool_names: None,
            name: "NullClaw",
            format: Format::JsonNullClawMcpServers,
            uses_connectors: false,
            // ~/.nullclaw/config.json or $NULLCLAW_HOME/config.json.
            // https://github.com/nullclaw/nullclaw/blob/main/src/config_paths.zig
            path: nullclaw::path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "tabnine",
            discovery: discovery::capabilities("tabnine"),
            tool_names: None,
            name: "Tabnine Agent",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Tabnine's user-scope MCP config: `~/.tabnine/mcp_servers.json` (`mcpServers`).
            // A project `.tabnine/mcp_servers.json` can also exist; we manage only the home
            // file. Tabnine reads either file only while a workspace folder is open.
            path: || client_config_path("tabnine"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "tabnine-cli",
            discovery: discovery::capabilities("tabnine-cli"),
            tool_names: None,
            name: "Tabnine CLI",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // The Tabnine CLI's user settings, `~/.tabnine/agent/settings.json`, keep
            // `mcpServers` beside its other settings; a separate file from the IDE's.
            path: || client_config_path("tabnine-cli"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "zed",
            discovery: discovery::capabilities("zed"),
            tool_names: None,
            name: "Zed",
            format: Format::JsonContextServers,
            uses_connectors: false,
            // Zed keeps MCP ("context") servers in its main settings.json (JSONC). Windows
            // uses %APPDATA%\Zed; macOS and Linux use ~/.config/zed (not App Support). The
            // parent dir is created on install, so the default presence heuristic works.
            path: || client_config_path("zed"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "lm-studio",
            discovery: discovery::capabilities("lm-studio"),
            tool_names: None,
            name: "LM Studio",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // LM Studio reads MCP servers from `~/.lmstudio/mcp.json` (`mcpServers`, plain
            // JSON). The file is created by LM Studio, so the parent-dir presence check works.
            path: lm_studio_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "jan",
            discovery: discovery::capabilities("jan"),
            tool_names: None,
            name: "Jan",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Jan keeps MCP servers in mcp_config.json (standard `mcpServers` shape) inside
            // its data folder, `<data_dir>/Jan/data` on every OS (e.g. %APPDATA%\Jan\data on
            // Windows, ~/Library/Application Support/Jan/data on macOS). Jan creates the
            // folder and a default config on first launch, so the parent-dir check detects it.
            path: || client_config_path("jan"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "boltai",
            discovery: discovery::capabilities("boltai"),
            tool_names: None,
            name: "BoltAI",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            path: || client_config_path("boltai"),
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "pi",
            discovery: discovery::capabilities("pi"),
            tool_names: None,
            name: "Pi",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Pi coding agent reads its Pi-owned global MCP config from ~/.pi/agent/mcp.json
            // (standard `mcpServers` shape; pi's optional `lifecycle`/`idleTimeout` keys are
            // left unset so it uses its defaults). Home-anchored, identical on every OS.
            path: pi_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "omp",
            discovery: discovery::capabilities("omp"),
            tool_names: None,
            name: "Oh My Pi",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Oh My Pi (omp) is a fork of Pi with its own config directory (~/.omp).
            // Same `mcpServers` JSON format as Pi; home-anchored, identical on every OS.
            path: omp_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "goose",
            discovery: discovery::capabilities("goose"),
            tool_names: None,
            name: "Goose",
            format: Format::YamlExtensions,
            uses_connectors: false,
            path: goose_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "hermes",
            discovery: discovery::capabilities("hermes"),
            tool_names: None,
            name: "Hermes",
            format: Format::YamlMcpServers,
            uses_connectors: false,
            path: hermes_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "continue",
            discovery: discovery::capabilities("continue"),
            tool_names: None,
            name: "Continue",
            format: Format::YamlMcpServersList,
            uses_connectors: false,
            path: continue_path,
            plugin_scan: None,
        },
        ClientDef {
            location: None,
            id: "witsy",
            discovery: discovery::capabilities("witsy"),
            tool_names: None,
            name: "Witsy",
            format: Format::JsonMcpServers,
            uses_connectors: false,
            // Witsy keeps MCP servers in a top-level `mcpServers` object inside its main
            // settings.json (alongside all other app settings), in the Claude-compatible
            // `{command, args, env}` shape. Electron's userData dir is "Witsy" on every OS:
            // ~/Library/Application Support/Witsy on macOS, %APPDATA%\Witsy on Windows,
            // ~/.config/Witsy on Linux. Confirmed against the app's own source
            // (src/main/mcp.ts reads/writes config.mcpServers directly) and the project's
            // file-location wiki page.
            path: || client_config_path("witsy"),
            plugin_scan: None,
        },
    ]
}

/// Classify transport from the presence of `command` vs `url` and an optional
/// explicit `type`/transport hint.
fn classify(command: &Option<String>, url: &Option<String>, type_hint: Option<&str>) -> String {
    if command.is_some() {
        "stdio".to_string()
    } else if url.is_some() {
        match type_hint {
            Some("sse") => "sse".to_string(),
            Some("http") | Some("streamable-http") => "http".to_string(),
            _ => "http".to_string(),
        }
    } else {
        "unknown".to_string()
    }
}

fn json_server(name: &str, def: &serde_json::Value) -> McpServer {
    // Delegate to the with-values parser, then strip values for the security
    // boundary: detection reads other apps' files, so env values must not leak.
    let parsed = json_server_with_values(name, def);
    McpServer {
        name: parsed.name,
        transport: parsed.transport,
        command: parsed.command,
        args: parsed.args,
        env_keys: parsed.env.into_iter().map(|e| e.key).collect(),
        url: parsed.url,
    }
}

/// A server parsed from a user-pasted config snippet. Unlike `McpServer` (which
/// only carries env-var keys for security), this includes env-var VALUES because
/// the user explicitly pasted them — many are non-secret paths/flags
/// (OD_DATA_DIR, ELECTRON_RUN_AS_NODE), and discarding them would force
/// pointless re-entry.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedSnippetServer {
    pub name: String,
    /// "stdio" | "http" | "sse" | "unknown"
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    /// Full env entries (key + optional value), since the user pasted them.
    pub env: Vec<SnippetEnvVar>,
    /// The paste sets an HTTP header Toolport cannot send yet. Remote servers
    /// with one are refused rather than saved without it.
    #[serde(skip)]
    pub unsupported_headers: bool,
    /// A native setting that explicitly names the bearer token variable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_env: Option<String>,
    /// Remote environment rows omitted from the paste.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_env: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SnippetEnvVar {
    pub key: String,
    pub value: Option<String>,
}

impl Serialize for SnippetEnvVar {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::json!({"key":self.key,"value":self.value,"secret":crate::import_credentials::secret_env(&self.key,self.value.as_deref())}).serialize(serializer)
    }
}

/// Like `json_server`, but also captures env-var values from the JSON def.
/// Used for pasted snippets where the user is voluntarily providing values.
/// Non-string values (numbers, booleans) are stringified so e.g.
/// `{"PORT": 3000}` doesn't silently lose its value.
fn json_server_with_values(name: &str, def: &serde_json::Value) -> ParsedSnippetServer {
    let command = def
        .get("command")
        .and_then(|c| c.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let url = def
        .get("url")
        .or_else(|| def.get("serverUrl"))
        .and_then(|u| u.as_str())
        .map(String::from);
    let args = def
        .get("args")
        .and_then(|a| a.as_array())
        .map(|arr| arr.iter().filter_map(json_value_to_string).collect())
        .unwrap_or_default();
    // Merge `env` and `headers` keys (remote MCP stores credentials under headers;
    // ownership matching and import need both visible as env_keys). Tabnine nests
    // remote headers under `requestInit.headers`, the MCP SDK transport option.
    let mut env: Vec<SnippetEnvVar> = Vec::new();
    for field in ["env", "environment", "envs"] {
        push_new_env(&mut env, def.get(field));
    }
    let unsupported_headers = fold_headers(def, &mut env);
    // `type` is the common hint key (VS Code, Droid); Kimi Code marks legacy
    // SSE endpoints with `transport: "sse"` instead. Both mean the same thing
    // anywhere they appear, so either keys the hint.
    // Kimi Code's `bearerTokenEnvVar` names a shell env var holding the token
    // (the value never sits in the file). Surface the var NAME as a value-less
    // env key so import vaults the token and remote connects send it as
    // `Authorization: Bearer` (see `remote::first_vaulted_secret`).
    let bearer_env = crate::import_credentials::bearer_env(def).map(String::from);
    if let Some(var) = &bearer_env {
        if !env.iter().any(|e| &e.key == var) {
            env.push(SnippetEnvVar {
                key: var.to_string(),
                value: None,
            });
        }
    }
    let type_hint = def
        .get("type")
        .or_else(|| def.get("transport"))
        .and_then(|t| t.as_str());
    let transport = classify(&command, &url, type_hint);
    ParsedSnippetServer {
        name: name.to_string(),
        transport,
        command,
        args,
        url,
        env,
        unsupported_headers,
        bearer_env,
        skipped_env: Vec::new(),
    }
}

/// Append `settings`' entries to `env`, keeping the first of a repeated key.
fn push_new_env(env: &mut Vec<SnippetEnvVar>, settings: Option<&serde_json::Value>) {
    for (k, v) in settings.and_then(|e| e.as_object()).into_iter().flatten() {
        if !env.iter().any(|e| e.key == *k) {
            env.push(SnippetEnvVar {
                key: k.clone(),
                value: json_value_to_string(v),
            });
        }
    }
}

/// Whether Toolport can send this header for a server added from a paste.
/// Only `Authorization: Bearer` is carried (as the server's bearer token).
/// Other headers would be saved as plain credentials and never sent, or worse,
/// a secret-looking one would go out as the bearer token.
fn header_supported(name: &str, value: Option<&str>) -> bool {
    // No value yet (a shell variable or an empty placeholder) is asked for.
    name.eq_ignore_ascii_case("authorization")
        && value.map(str::trim_start).is_none_or(|value| {
            value.is_empty()
                || value
                    .get(..7)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer "))
        })
}

/// The fields a pasted definition can carry HTTP headers in.
const HEADER_FIELDS: [&str; 4] = ["headers", "requestInit", "http_headers", "env_http_headers"];

/// [`fold_headers`] for a YAML definition. One JSON cannot represent (a null
/// key, say) refuses its headers instead of dropping them.
fn yaml_fold_headers(def: &serde_yaml::Mapping, env: &mut Vec<SnippetEnvVar>) -> bool {
    match serde_json::to_value(def) {
        Ok(def) => fold_headers(&def, env),
        Err(_) => HEADER_FIELDS.iter().any(|field| def.get(*field).is_some()),
    }
}

/// Fold a definition's headers into `env`, as import expects, and report
/// whether any of them is one Toolport cannot send.
fn fold_headers(def: &serde_json::Value, env: &mut Vec<SnippetEnvVar>) -> bool {
    let mut unsupported = def
        .get("env_http_headers")
        .and_then(|h| h.as_object())
        .is_some_and(|h| !h.is_empty());
    for field in ["/headers", "/requestInit/headers", "/http_headers"] {
        let headers = def.pointer(field);
        for (k, v) in headers.and_then(|h| h.as_object()).into_iter().flatten() {
            unsupported |= !header_supported(k, json_value_to_string(v).as_deref());
        }
        push_new_env(env, headers);
    }
    unsupported
}

/// Coerce a JSON value to its env-var string representation. Strings pass
/// through; numbers/booleans are stringified; null/objects/arrays yield None
/// (they're not valid env values).
fn json_value_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Parse JSON or JSON5, returning a syntax error with line/column when possible.
fn parse_json_value(content: &str) -> Result<serde_json::Value, String> {
    if content.trim().is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    if let Ok(v) = serde_json::from_str(content) {
        return Ok(v);
    }
    if let Ok(v) = json5::from_str(content) {
        return Ok(v);
    }
    let err = serde_json::from_str::<serde_json::Value>(content).unwrap_err();
    Err(diagnostics::json(&err))
}

/// Extract a server definition from a `claude mcp add-json` CLI invocation.
/// Pattern: `claude mcp add-json [--scope <scope>] <name> '<json>'`
/// Returns (name, json_string) if the input matches, else None.
fn extract_claude_cli(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    if !trimmed.starts_with("claude mcp add-json") {
        return None;
    }
    // Find the JSON payload: first `{` to its matching `}`, skipping braces
    // that appear inside JSON string literals (e.g. `"desc": "use { for blocks"`).
    let start = trimmed.find('{')?;
    let bytes = trimmed.as_bytes();
    let mut depth = 0i32;
    let mut end = start;
    let mut in_string = false;
    let mut escape = false;
    let mut i = start;
    while i < trimmed.len() {
        let ch = bytes[i];
        if in_string {
            if escape {
                escape = false;
            } else if ch == b'\\' {
                escape = true;
            } else if ch == b'"' {
                in_string = false;
            }
        } else if ch == b'"' {
            in_string = true;
        } else if ch == b'{' {
            depth += 1;
        } else if ch == b'}' {
            depth -= 1;
            if depth == 0 {
                end = i;
                break;
            }
        }
        i += 1;
    }
    if depth != 0 {
        return None;
    }
    let json_str = &trimmed[start..=end];

    // Extract the server name: the last non-flag token before the JSON.
    // Tokens are trimmed of shell quotes first, then filtered.
    let before = trimmed[..start].trim();
    let name = before
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c| c == '\'' || c == '"'))
        .rfind(|tok| {
            !tok.eq_ignore_ascii_case("claude")
                && !tok.eq_ignore_ascii_case("mcp")
                && !tok.eq_ignore_ascii_case("add-json")
                && !tok.starts_with("--")
                && !tok.is_empty()
        })
        .map(String::from);

    Some((name.unwrap_or_default(), json_str.to_string()))
}

/// Why the paste box could not read a snippet. It holds no pasted text, so a
/// shell can keep it to re-render the message after a language change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnippetError(SnippetErrorKind);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnippetErrorKind {
    Command(claude_add::PasteError),
    Unreadable,
}

/// The refusal for a pasted header Toolport cannot send.
#[cfg(test)]
pub(crate) fn unsupported_header_message() -> String {
    claude_add::PasteError::CustomHeader.message()
}

/// The refusals a JSON, TOML or YAML paste shows as is: fixed text that names
/// nothing pasted.
fn refused_header(servers: &[ParsedSnippetServer]) -> Option<claude_add::PasteError> {
    let remote = || servers.iter().filter(|server| server.transport != "stdio");
    if remote().any(|server| server.unsupported_headers) {
        Some(claude_add::PasteError::CustomHeader)
    } else {
        None
    }
}

impl SnippetError {
    /// The message in the user's language.
    pub fn message(self) -> String {
        match self.0 {
            SnippetErrorKind::Command(error) => error.message(),
            SnippetErrorKind::Unreadable => {
                crate::i18n::tr("Could not read the pasted config. Check its syntax and retry.")
            }
        }
    }
}

/// [`parse_snippet`] for the paste box in both shells. A refused `claude mcp add`
/// command says what to change: those messages never hold pasted text. Every
/// other format keeps one opaque message, because JSON, TOML and YAML parser
/// errors can quote the pasted line, and with it a secret.
pub fn parse_snippet_for_user(content: &str) -> Result<Vec<ParsedSnippetServer>, SnippetError> {
    if let Err(error) = claude_add::parse(content.trim()) {
        return Err(SnippetError(SnippetErrorKind::Command(error)));
    }
    let mut servers =
        parse_snippet_formats(content).map_err(|_| SnippetError(SnippetErrorKind::Unreadable))?;
    if let Some(error) = refused_header(&servers) {
        return Err(SnippetError(SnippetErrorKind::Command(error)));
    }
    for server in &mut servers {
        filter_remote_snippet(server);
    }
    if let [server] = servers.as_mut_slice() {
        // A single paste goes through the editor's typed-row save.
        if !server.skipped_env.is_empty() {
            return Err(SnippetError(SnippetErrorKind::Command(
                claude_add::PasteError::EnvOnRemote,
            )));
        }
        if let Some(bearer) = &server.bearer_env {
            let has_header = server
                .env
                .iter()
                .any(|row| row.key.eq_ignore_ascii_case("authorization"));
            if has_header {
                server.env.retain(|row| {
                    &row.key != bearer || row.key.eq_ignore_ascii_case("authorization")
                });
            } else if let Some(row) = server.env.iter_mut().find(|row| &row.key == bearer) {
                row.key = "Authorization".into();
            }
        }
    }
    Ok(servers)
}

fn filter_remote_snippet(server: &mut ParsedSnippetServer) {
    if server.transport == "stdio" {
        return;
    }
    server.env.retain(|row| {
        let keep = crate::import_credentials::remote_row_allowed(
            &row.key,
            false,
            None,
            server.bearer_env.as_deref(),
        );
        if !keep {
            server.skipped_env.push(row.key.clone());
        }
        keep
    });
}

/// Parse a pasted config snippet, auto-detecting the format.
///
/// Tries each format in order: Claude Code CLI (`mcp add` or `mcp add-json`) → TOML → JSON (mcpServers,
/// servers, context_servers, or bare server object) → YAML. Returns all servers
/// found (the first is pre-filled in the UI; extras get a toast).
///
/// Unlike `detect_clients`, this includes env-var values because the user
/// explicitly pasted them.
pub fn parse_snippet(content: &str) -> Result<Vec<ParsedSnippetServer>, String> {
    let mut servers = parse_snippet_formats(content)?;
    if let Some(error) = refused_header(&servers) {
        return Err(error.message());
    }
    for server in &mut servers {
        filter_remote_snippet(server);
    }
    if let [server] = servers.as_slice() {
        if !server.skipped_env.is_empty() {
            return Err(claude_add::PasteError::EnvOnRemote.message());
        }
    }
    Ok(servers)
}

/// [`parse_snippet`] before the header check.
fn parse_snippet_formats(content: &str) -> Result<Vec<ParsedSnippetServer>, String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err("Empty input".to_string());
    }

    // 1. Claude Code CLI: `claude mcp add [options] <name> <commandOrUrl> [args...]`
    if let Some(server) = claude_add::parse(trimmed).map_err(|e| e.message())? {
        return Ok(vec![server]);
    }
    //    and `claude mcp add-json ... <name> '{...}'`
    if let Some((name, json_str)) = extract_claude_cli(trimmed) {
        let value: serde_json::Value =
            serde_json::from_str(&json_str).map_err(|e| diagnostics::json(&e))?;
        // Bare server object (the common case from the CLI).
        if value.is_object() && (value.get("command").is_some() || value.get("url").is_some()) {
            return Ok(vec![json_server_with_values(&name, &value)]);
        }
        // Wrapped in a key (unusual for CLI, but handle it).
        return parse_json_snippet(&json_str, &name);
    }

    // 2. TOML: `[mcp_servers.<name>]` tables. Check before JSON because TOML
    //    table headers start with `[`, which would otherwise match the JSON
    //    array heuristic below.
    if trimmed.contains("[mcp_servers.") || trimmed.contains("[mcp_servers]") {
        return parse_toml_snippet(trimmed);
    }

    // 3. JSON (including JSON5 for Zed-style comments).
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return parse_json_snippet(trimmed, "");
    }

    // 4. YAML fallback (Hermes `mcp_servers:` or Goose `extensions:`).
    if let Ok(servers) = parse_yaml_snippet(trimmed) {
        if !servers.is_empty() {
            return Ok(servers);
        }
    }

    Err(
        "Could not detect format. Expected JSON, TOML, YAML, or a 'claude mcp add' or 'claude mcp add-json' command."
            .to_string(),
    )
}

/// The base program name of a command: the file name, lowercased, without a
/// `.exe`/`.cmd`/`.ps1` extension (so `C:\...\npx.cmd` -> `npx`).
fn launcher_base(command: &str) -> String {
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = file.to_ascii_lowercase();
    // `.bat` belongs here too: a Node install can put `npx.bat` on PATH, and omitting it
    // made launcher_package_arg return None, so two servers running different packages
    // under one display name collapsed to a single import (and a bare paste got named
    // "npx"). `launcher::command_base` already strips all four for the same role.
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stripped) = lower.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    lower
}

/// If the command is a package runner (npx, uvx, bunx, pnpm/yarn dlx, npm exec/x,
/// pipx run), return the package it runs - the meaningful identity - rather than
/// the runner. Mirrors `isDownloadLauncher` in the frontend. `None` when the
/// command is a normal program (then the command name itself is the identity).
fn launcher_package_arg(command: &str, args: &[String]) -> Option<String> {
    // Tolerate a packed `"npx -y @scope/pkg"` command with empty args.
    let (base, argv): (String, Vec<String>) = if args.is_empty() {
        let mut parts = command.split_whitespace();
        let first = parts.next().unwrap_or("");
        (launcher_base(first), parts.map(str::to_string).collect())
    } else {
        (launcher_base(command), args.to_vec())
    };
    let sub = argv.first().map(String::as_str);
    let pkg_start = match base.as_str() {
        "npx" | "uvx" | "bunx" => 0,
        "pnpm" | "yarn" if sub == Some("dlx") => 1,
        "npm" if matches!(sub, Some("exec") | Some("x")) => 1,
        "pipx" if sub == Some("run") => 1,
        _ => return None,
    };
    // Find the package among the runner's args. An explicit `--package=<pkg>` /
    // `--package <pkg>` / `-p <pkg>` wins; otherwise it's the first positional
    // (non-flag) token. Stop at `--`: everything after it is the command to run
    // inside the package, not the package itself.
    let mut it = argv.iter().skip(pkg_start);
    while let Some(tok) = it.next() {
        if tok == "--" {
            break;
        }
        if let Some(pkg) = tok.strip_prefix("--package=") {
            return Some(pkg.to_string());
        }
        if tok == "--package" || tok == "-p" {
            return it.next().cloned();
        }
        if !tok.starts_with('-') {
            return Some(tok.clone());
        }
    }
    None
}

/// Turn a package spec into a friendly server name: drop the `@scope/`, drop a
/// `@version` suffix, and strip the ubiquitous MCP name affixes, so
/// `@verygoodplugins/mcp-automem` -> `automem` and
/// `@modelcontextprotocol/server-github` -> `github`.
fn package_friendly_name(pkg: &str) -> String {
    let no_scope = pkg
        .strip_prefix('@')
        .and_then(|s| s.split_once('/'))
        .map(|(_, n)| n)
        .unwrap_or(pkg);
    let no_version = no_scope.split('@').next().unwrap_or(no_scope);
    let mut core = no_version;
    for p in ["mcp-server-", "mcp-", "server-"] {
        if let Some(rest) = core.strip_prefix(p) {
            core = rest;
            break;
        }
    }
    for s in ["-mcp-server", "-server-mcp", "-mcp", "-server"] {
        if let Some(rest) = core.strip_suffix(s) {
            core = rest;
            break;
        }
    }
    if core.is_empty() { no_version } else { core }.to_string()
}

/// The file stem of a command path, splitting on both `/` and `\` so a
/// Windows-style path resolves on a Unix host too (std's `Path` only treats `/`
/// as a separator there, so `C:\...\foo.exe` would otherwise stay intact). Keeps
/// original case; drops a single trailing extension, preserving dotfiles.
fn command_stem(command: &str) -> String {
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    match file.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => file.to_string(),
    }
}

/// Derive a display name for a bare (unnamed) pasted server from its invocation:
/// the package a runner launches (so every `npx ...` server doesn't collapse to
/// the name "npx"), else the command's own file stem.
fn name_from_invocation(command: &str, args: &[String]) -> String {
    if let Some(pkg) = launcher_package_arg(command, args) {
        return package_friendly_name(&pkg);
    }
    command_stem(command)
}

/// Connection identity for import. Display names and credentials do not identify
/// an endpoint. Keep transports distinct and compare commands/argv or URLs exactly.
pub fn connection_key(
    transport: &str,
    command: Option<&str>,
    args: &[String],
    url: Option<&str>,
) -> String {
    if transport == "stdio" {
        serde_json::to_string(&(transport, command, args)).expect("serializable identity")
    } else {
        serde_json::to_string(&(transport, url)).expect("serializable identity")
    }
}

/// Lowercased names of the client's servers already in Toolport under the one identity
/// rule (`registry_controller::existing_connection`). A server whose identity cannot be
/// confirmed is neither managed nor importable.
pub fn managed_server_names(
    client: &DetectedClient,
    registry: &crate::registry::Registry,
) -> Vec<String> {
    client
        .servers
        .iter()
        .chain(&client.plugin_servers)
        .filter(|s| {
            matches!(
                crate::registry_controller::existing_connection(
                    registry,
                    client,
                    s,
                    crate::registry_controller::Confirm::VaultFree
                ),
                crate::registry_controller::ConnectionState::Existing(_)
            )
        })
        .map(|s| s.name.to_lowercase())
        .collect()
}

/// The client's servers Import would add, deduped by connection (and by name when
/// they carry env or header keys) and named as they
/// would be saved (`github (2)` beside an unrelated `github`). Each is paired with its
/// index in `servers` followed by `plugin_servers`. Only servers that are certainly new
/// count: an unconfirmed identity is not claimed as importable. The last field is the
/// opaque connection id the import review carries for the same server.
pub fn importable_server_slots(
    client: &DetectedClient,
    registry: &crate::registry::Registry,
) -> Vec<(usize, McpServer, String)> {
    server_slots(client, registry, false)
}

/// The client's servers that only the keychain could match to one in Toolport, under
/// their own names, with the same index and connection id fields as
/// [`importable_server_slots`]. Detection does not read the keychain; review does.
pub fn unconfirmed_server_slots(
    client: &DetectedClient,
    registry: &crate::registry::Registry,
) -> Vec<(usize, McpServer, String)> {
    server_slots(client, registry, true)
}

fn server_slots(
    client: &DetectedClient,
    registry: &crate::registry::Registry,
    unconfirmed: bool,
) -> Vec<(usize, McpServer, String)> {
    use crate::registry_controller::{import_connection_key, server_from_detected};
    // Detection never reads the vault: a server only it could confirm is unconfirmed.
    let names = crate::registry_controller::import_candidates(
        std::slice::from_ref(client),
        registry,
        crate::registry_controller::Confirm::VaultFree,
    )
    .into_iter()
    .filter(|c| c.unknown.is_some() == unconfirmed)
    .map(|c| (import_connection_key(&c.entry), c.name))
    .collect::<std::collections::HashMap<_, _>>();
    let mut seen = std::collections::HashSet::new();
    client
        .servers
        .iter()
        .chain(&client.plugin_servers)
        .enumerate()
        .filter_map(|(index, server)| {
            let key = import_connection_key(&server_from_detected(server, &client.id));
            if !seen.insert(key.clone()) {
                return None;
            }
            let mut server = server.clone();
            server.name = names.get(&key)?.clone();
            Some((index, server, key))
        })
        .collect()
}

/// [`importable_server_slots`] without the indices.
pub fn importable_servers(
    client: &DetectedClient,
    registry: &crate::registry::Registry,
) -> Vec<McpServer> {
    importable_server_slots(client, registry)
        .into_iter()
        .map(|(_, server, _)| server)
        .collect()
}

/// `name`, or `name (2)`, `name (3)` and so on, whichever no name in `names` already
/// uses (ignoring ASCII case).
pub fn distinct_import_name(name: &str, names: &[String]) -> String {
    let mut candidate = name.to_owned();
    let mut suffix = 2;
    while names.iter().any(|n| n.eq_ignore_ascii_case(&candidate)) {
        candidate = format!("{name} ({suffix})");
        suffix += 1;
    }
    candidate
}

/// Parse a JSON snippet, trying each known wrapper key, then a bare server object.
fn parse_json_snippet(
    content: &str,
    forced_name: &str,
) -> Result<Vec<ParsedSnippetServer>, String> {
    let value = parse_json_value(content)?;
    let mut unusable_mcp = Vec::new();

    // ZCode wraps the map one level deeper than Crush and OpenCode. Recognize
    // it before their entry heuristics so unsupported settings cannot disappear.
    // A Crush/OpenCode server can itself be named `servers`; its definition
    // has direct transport fields rather than a map of server definitions.
    if value
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .is_some_and(|servers| {
            !servers
                .get("command")
                .is_some_and(|command| command.is_string() || command.is_array())
                && !servers.get("url").is_some_and(serde_json::Value::is_string)
                && !servers
                    .get("type")
                    .is_some_and(serde_json::Value::is_string)
                && !servers
                    .get("enabled")
                    .is_some_and(serde_json::Value::is_boolean)
        })
    {
        return zcode::parse_snippet(content);
    }

    if let Some(mcp) = value.get("mcp") {
        let obj = mcp
            .as_object()
            .ok_or_else(|| "'mcp' must be an object".to_string())?;
        let mut malformed = Vec::new();
        let mut servers = Vec::new();
        for (name, definition) in obj {
            let command = definition.get("command");
            let type_hint = definition.get("type").and_then(|t| t.as_str());
            // Both clients use a top-level `mcp` key, so the entry shape decides which
            // one wrote it. OpenCode types entries `local`/`remote`; Crush uses
            // `http`/`sse`. Those vocabularies do not overlap, which is what makes the
            // branches below decidable.
            let is_explicit_opencode_type = matches!(type_hint, Some("local") | Some("remote"));

            if command.map(|c| c.is_string()).unwrap_or(false) {
                if is_explicit_opencode_type {
                    // Typed as OpenCode, but `command` is a string where OpenCode
                    // requires an array. A malformed OpenCode entry, not a Crush one,
                    // so say so rather than silently importing it as Crush.
                    malformed.push(format!("{name} ('command' must be an array of strings)"));
                    continue;
                }
                // Crush stdio: `command` is a string, args live separately.
                servers.push(json_server_with_values(name, definition));
                continue;
            }

            let is_array = command.map(|c| c.is_array()).unwrap_or(false);
            let is_absent = command.is_none();

            if is_absent && matches!(type_hint, Some("http") | Some("sse")) {
                // Crush remote: no `command`, transport comes from `type`, and env
                // lives under `env`. Checked before the OpenCode branch below, which
                // would otherwise claim it and hardcode http while reading
                // `environment`. (Crush requires `type` on every entry, so a typeless
                // remote is not a valid Crush config.)
                servers.push(json_server_with_values(name, definition));
                continue;
            }

            if is_array || is_absent {
                // OpenCode: `command` is an argv array, or absent for remote and
                // override-only entries, which carry env under `environment`.
                match opencode_server_with_values(name, definition) {
                    Ok(Some(server)) => servers.push(server),
                    Ok(None) => {}
                    Err(error) => malformed.push(format!("{name} ({error})")),
                }
                continue;
            }

            // `command` is null, a number, or an object: not a shape either client
            // writes. Skipped rather than reported, so the wrapper-key fallthrough
            // below still runs. If no supported wrapper parses either, report the
            // skipped entry instead of falling through to the generic error.
            unusable_mcp.push(format!(
                "{name} ('command' must be a string or array of strings)"
            ));
        }
        if !malformed.is_empty() {
            malformed.sort();
            return Err(format!("malformed 'mcp' entry: {}", malformed.join(", ")));
        }
        if !servers.is_empty() {
            return Ok(servers);
        }
    }

    // Try each wrapper key.
    for key in ["mcpServers", "servers", "context_servers"] {
        if let Some(obj) = value.get(key).and_then(|v| v.as_object()) {
            let servers: Vec<ParsedSnippetServer> = obj
                .iter()
                .filter(|(_, def)| def.is_object())
                .map(|(name, def)| json_server_with_values(name, def))
                .collect();
            if !servers.is_empty() {
                return Ok(servers);
            }
        }
    }

    // Bare server object: has `command` or `url` at the top level.
    if value.get("command").is_some() || value.get("url").is_some() {
        let name = if forced_name.is_empty() {
            // Derive a name from the invocation. A package runner (npx, uvx, ...)
            // is named after the package it runs, not the runner - otherwise every
            // `npx -y <pkg>` server collapses to the name (and id, and tool prefix)
            // "npx" and they all collide. See issue #251.
            let command = value
                .get("command")
                .and_then(|c| c.as_str())
                .unwrap_or_default();
            let args: Vec<String> = value
                .get("args")
                .and_then(|a| a.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            name_from_invocation(command, &args)
        } else {
            forced_name.to_string()
        };
        return Ok(vec![json_server_with_values(&name, &value)]);
    }

    if !unusable_mcp.is_empty() {
        unusable_mcp.sort();
        return Err(format!("unusable 'mcp' entry: {}", unusable_mcp.join(", ")));
    }

    Err("JSON parsed but no server definition found (expected mcp, mcpServers, servers, context_servers, or a bare server object)".to_string())
}

/// Parse a TOML snippet with `[mcp_servers.<name>]` tables.
fn parse_toml_snippet(content: &str) -> Result<Vec<ParsedSnippetServer>, String> {
    let value: toml::Value = toml::from_str(content)
        .map_err(|e: toml::de::Error| diagnostics::offset("TOML", content, e.span()))?;
    let table = value
        .get("mcp_servers")
        .and_then(|v| v.as_table())
        .ok_or("No [mcp_servers] table found in TOML")?;

    let servers: Vec<ParsedSnippetServer> = table
        .iter()
        .filter(|(_, def)| def.is_table())
        .map(|(name, def)| {
            let command = def
                .get("command")
                .and_then(|c| c.as_str())
                .map(String::from);
            let url = def.get("url").and_then(|u| u.as_str()).map(String::from);
            let args = def
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(toml_value_to_string).collect())
                .unwrap_or_default();
            let mut env: Vec<SnippetEnvVar> = def
                .get("env")
                .and_then(|e| e.as_table())
                .map(|t| {
                    t.iter()
                        .map(|(k, v)| SnippetEnvVar {
                            key: k.clone(),
                            value: toml_value_to_string(v),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let type_hint = def.get("type").and_then(|t| t.as_str());
            let unsupported_headers =
                fold_headers(&serde_json::to_value(def).unwrap_or_default(), &mut env);
            let transport = classify(&command, &url, type_hint);
            ParsedSnippetServer {
                name: name.clone(),
                transport,
                command,
                args,
                url,
                env,
                unsupported_headers,
                bearer_env: None,
                skipped_env: Vec::new(),
            }
        })
        .collect();

    if servers.is_empty() {
        Err("No servers found in TOML mcp_servers table".to_string())
    } else {
        Ok(servers)
    }
}

/// Coerce a TOML value to its env-var string representation.
fn toml_value_to_string(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Coerce a YAML value to its env-var string representation.
fn yaml_value_to_string(v: &serde_yaml::Value) -> Option<String> {
    match v {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Parse a YAML snippet (Hermes `mcp_servers:`, Goose `extensions:`, or Continue `mcpServers:`).
fn parse_yaml_snippet(content: &str) -> Result<Vec<ParsedSnippetServer>, String> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(content).map_err(|e| diagnostics::yaml(&e))?;

    // Try Hermes format: `mcp_servers:` map.
    if let Some(servers_map) = value.get("mcp_servers").and_then(|v| v.as_mapping()) {
        let servers: Vec<ParsedSnippetServer> = servers_map
            .iter()
            .filter_map(|(k, def)| {
                let name = k.as_str()?.to_string();
                let def = def.as_mapping()?;
                let str_of = |key: &str| def.get(key).and_then(|v| v.as_str()).map(String::from);
                let command = str_of("command").filter(|s| !s.is_empty());
                let url = str_of("url").filter(|s| !s.is_empty());
                if command.is_none() && url.is_none() {
                    return None;
                }
                let args = def
                    .get("args")
                    .and_then(|v| v.as_sequence())
                    .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
                    .unwrap_or_default();
                let mut env: Vec<SnippetEnvVar> = def
                    .get("env")
                    .and_then(|v| v.as_mapping())
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| SnippetEnvVar {
                                key: k.as_str().unwrap_or("").to_string(),
                                value: yaml_value_to_string(v),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let unsupported_headers = yaml_fold_headers(def, &mut env);
                let transport = classify(&command, &url, str_of("type").as_deref());
                Some(ParsedSnippetServer {
                    name,
                    transport,
                    command,
                    args,
                    url,
                    env,
                    unsupported_headers,
                    bearer_env: None,
                    skipped_env: Vec::new(),
                })
            })
            .collect();
        if !servers.is_empty() {
            return Ok(servers);
        }
    }

    // Try Goose format: `extensions:` map.
    if let Some(exts) = value.get("extensions").and_then(|v| v.as_mapping()) {
        let servers: Vec<ParsedSnippetServer> = exts
            .iter()
            .filter_map(|(k, def)| {
                let name = k.as_str()?.to_string();
                let def = def.as_mapping()?;
                let str_of = |key: &str| def.get(key).and_then(|v| v.as_str()).map(String::from);
                let command = str_of("cmd").filter(|s| !s.is_empty());
                let url = str_of("url").filter(|s| !s.is_empty());
                if command.is_none() && url.is_none() {
                    return None;
                }
                let args = def
                    .get("args")
                    .and_then(|v| v.as_sequence())
                    .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
                    .unwrap_or_default();
                let mut env: Vec<SnippetEnvVar> = def
                    .get("envs")
                    .and_then(|v| v.as_mapping())
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| SnippetEnvVar {
                                key: k.as_str().unwrap_or("").to_string(),
                                value: yaml_value_to_string(v),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let unsupported_headers = yaml_fold_headers(def, &mut env);
                let transport = classify(&command, &url, str_of("type").as_deref());
                Some(ParsedSnippetServer {
                    name,
                    transport,
                    command,
                    args,
                    url,
                    env,
                    unsupported_headers,
                    bearer_env: None,
                    skipped_env: Vec::new(),
                })
            })
            .collect();
        if !servers.is_empty() {
            return Ok(servers);
        }
    }

    // Try Continue format: `mcpServers:` sequence.
    if let Some(entries) = value.get("mcpServers").and_then(|v| v.as_sequence()) {
        let servers: Vec<ParsedSnippetServer> = entries
            .iter()
            .filter_map(|server| {
                let def = server.as_mapping()?;

                let str_of = |key: &str| def.get(key).and_then(|v| v.as_str()).map(String::from);

                let name = str_of("name")?;
                let command = str_of("command").filter(|s| !s.is_empty());
                let url = str_of("url").filter(|s| !s.is_empty());

                if command.is_none() && url.is_none() {
                    return None;
                }

                let args = def
                    .get("args")
                    .and_then(|v| v.as_sequence())
                    .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
                    .unwrap_or_default();

                let mut env: Vec<SnippetEnvVar> = def
                    .get("env")
                    .and_then(|v| v.as_mapping())
                    .map(|mapping| {
                        mapping
                            .iter()
                            .filter_map(|(key, value)| {
                                Some(SnippetEnvVar {
                                    key: key.as_str()?.to_string(),
                                    value: yaml_value_to_string(value),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let unsupported_headers = yaml_fold_headers(def, &mut env);
                let transport = classify(&command, &url, str_of("type").as_deref());

                Some(ParsedSnippetServer {
                    name,
                    transport,
                    command,
                    args,
                    url,
                    env,
                    unsupported_headers,
                    bearer_env: None,
                    skipped_env: Vec::new(),
                })
            })
            .collect();

        if !servers.is_empty() {
            return Ok(servers);
        }
    }
    Ok(Vec::new())
}

/// Parse YAML, preserving serde_yaml's line/column in the error text.
fn parse_yaml_value(content: &str) -> Result<serde_yaml::Value, String> {
    serde_yaml::from_str(content).map_err(|e| diagnostics::yaml(&e))
}

/// Read an existing JSON config we're about to modify. Tolerant of JSONC/JSON5. A
/// NON-empty file that won't parse is ALWAYS an error, never silently replaced with an
/// empty object, so writing our gateway entry back can't drop the user's other servers.
/// This protection used to apply only to whole-app-state configs; single-purpose
/// `mcpServers` files (Cursor/VS Code/Windsurf/LM Studio/Jan/Warp/etc.) fell back to an
/// empty object on a parse failure, which silently wiped every other server the file held
/// while still reporting success. An empty/whitespace file still starts fresh, since
/// `parse_json_value` returns `{}` for it. `_lenient` is retained so callers can keep
/// threading their whole-app-state flag, but it no longer changes this path.
fn read_existing_json(content: &str, _lenient: bool) -> Result<serde_json::Value, String> {
    match parse_json_value(content) {
        Ok(v) => Ok(v),
        Err(e) => Err(format!(
            "Could not parse the existing config ({e}); leaving it untouched."
        )),
    }
}

/// Read an existing TOML config we're about to modify. Codex's `config.toml` holds
/// the user's ENTIRE Codex configuration (model, provider, approval policy, profiles),
/// so an unparseable file is an ERROR, never silently replaced with an empty table —
/// otherwise writing our one `[mcp_servers.Toolport]` entry back would wipe every
/// other setting. An empty/whitespace file starts fresh, matching read_existing_json.
fn read_existing_toml(content: &str) -> Result<toml::Value, String> {
    if content.trim().is_empty() {
        return Ok(toml::Value::Table(toml::map::Map::new()));
    }
    toml::from_str::<toml::Value>(content)
        .map_err(|e: toml::de::Error| diagnostics::offset("TOML", content, e.span()))
}

fn parse_json(content: &str, key: &str) -> Result<Vec<McpServer>, String> {
    let value = parse_json_value(content)?;
    let obj = match value.get(key) {
        None => return Ok(Vec::new()),
        Some(v) if v.is_object() => v.as_object().unwrap(),
        Some(_) => {
            return Err(format!(
                "'{key}' must be an object mapping server names to definitions"
            ));
        }
    };

    let mut malformed = Vec::new();
    let mut servers: Vec<McpServer> = Vec::new();
    for (name, def) in obj {
        if def.is_object() {
            servers.push(json_server(name, def));
        } else {
            malformed.push(name.clone());
        }
    }
    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!(
            "malformed '{key}' entry (expected an object): {}",
            malformed.join(", ")
        ));
    }
    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

/// The servers under `key` in a project's own MCP file (`.mcp.json`, `.vscode/mcp.json`),
/// each with its raw definition, parsed the way detection parses an agent's file.
pub(crate) fn project_servers(
    content: &str,
    key: &str,
) -> Result<Vec<(McpServer, serde_json::Value)>, String> {
    let doc = parse_json_value(content)?;
    Ok(parse_json(content, key)?
        .into_iter()
        .map(|server| {
            let def = doc
                .get(key)
                .and_then(|servers| servers.get(&server.name))
                .cloned()
                .unwrap_or_default();
            (server, def)
        })
        .collect())
}

fn parse_qwen_json(content: &str) -> Result<Vec<McpServer>, String> {
    let value = parse_json_value(content)?;
    let definitions = match value.get("mcpServers") {
        None => return Ok(Vec::new()),
        Some(value) if value.is_object() => value.as_object().unwrap(),
        Some(_) => {
            return Err(
                "'mcpServers' must be an object mapping server names to definitions".into(),
            );
        }
    };

    let mut servers = parse_json(content, "mcpServers")?;
    for server in &mut servers {
        // `parse_json` names each server after its map key, so a lookup here always
        // hits. Indexing would still be a panic in a Tauri command if that ever
        // stopped holding, and this is parsing a user-supplied file, so fail soft.
        let Some(definition) = definitions.get(&server.name) else {
            continue;
        };
        let http_url = definition
            .get("httpUrl")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let sse_url = definition
            .get("url")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let (transport, url) = if let Some(url) = http_url {
            ("http", Some(url))
        } else if let Some(url) = sse_url {
            ("sse", Some(url))
        } else {
            continue;
        };

        server.transport = transport.into();
        server.url = url.map(String::from);
        server.command = None;
        server.args.clear();
        server.env_keys = definition
            .get("headers")
            .and_then(|value| value.as_object())
            .map(|headers| headers.keys().cloned().collect())
            .unwrap_or_default();
        server.env_keys.sort();
    }
    Ok(servers)
}

/// Parse one OpenCode-compatible `mcp` entry while retaining env/header values.
/// These clients store local commands as one argv array and use `environment`
/// instead of `env`; remote entries use `url` plus optional `headers`.
fn opencode_server_with_values(
    name: &str,
    def: &serde_json::Value,
) -> Result<Option<ParsedSnippetServer>, String> {
    let obj = def
        .as_object()
        .ok_or_else(|| "expected an object".to_string())?;

    let type_hint = obj.get("type").and_then(|value| value.as_str());
    let (command, args) = match obj.get("command") {
        None => (None, Vec::new()),
        Some(value) => {
            let argv = value
                .as_array()
                .ok_or_else(|| "'command' must be an array of strings".to_string())?;
            let mut parts = Vec::with_capacity(argv.len());
            for part in argv {
                let Some(part) = part.as_str() else {
                    return Err("'command' must contain only strings".to_string());
                };
                parts.push(part.to_string());
            }
            let command = parts.first().filter(|part| !part.is_empty()).cloned();
            let args = parts.into_iter().skip(1).collect();
            (command, args)
        }
    };

    let url = obj
        .get("url")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(String::from);

    if type_hint == Some("local") && command.is_none() {
        return Err("a local server requires a non-empty 'command' array".into());
    }
    if type_hint == Some("remote") && url.is_none() {
        return Err("a remote server requires a non-empty 'url'".into());
    }
    // OpenCode also allows a config entry that only overrides `enabled` for a
    // server inherited from elsewhere. It is not a complete server definition,
    // so leave it in the config but omit it from Toolport's import inventory.
    if command.is_none() && url.is_none() {
        return Ok(None);
    }

    let mut env = Vec::new();
    for key in ["environment", "headers"] {
        let Some(value) = obj.get(key) else {
            continue;
        };
        let values = value
            .as_object()
            .ok_or_else(|| format!("'{key}' must be an object"))?;
        env.extend(values.iter().map(|(key, value)| SnippetEnvVar {
            key: key.clone(),
            value: json_value_to_string(value),
        }));
    }
    env.sort_by(|left, right| left.key.cmp(&right.key));
    env.dedup_by(|left, right| left.key == right.key);
    let unsupported_headers = obj
        .get("headers")
        .and_then(|headers| headers.as_object())
        .is_some_and(|headers| {
            headers
                .iter()
                .any(|(k, v)| !header_supported(k, json_value_to_string(v).as_deref()))
        });

    Ok(Some(ParsedSnippetServer {
        name: name.to_string(),
        transport: if command.is_some() {
            "stdio".into()
        } else {
            "http".into()
        },
        command,
        args,
        url,
        env,
        unsupported_headers,
        bearer_env: None,
        skipped_env: Vec::new(),
    }))
}

fn parse_opencode_json(content: &str) -> Result<Vec<McpServer>, String> {
    let value = parse_json_value(content)?;
    let obj = match value.get("mcp") {
        None => return Ok(Vec::new()),
        Some(value) if value.is_object() => value.as_object().unwrap(),
        Some(_) => {
            return Err("'mcp' must be an object mapping server names to definitions".into())
        }
    };

    let mut malformed = Vec::new();
    let mut servers = Vec::new();
    for (name, definition) in opencode_server_definitions(obj) {
        match opencode_server_with_values(name, definition) {
            Ok(Some(server)) => servers.push(McpServer {
                name: server.name,
                transport: server.transport,
                command: server.command,
                args: server.args,
                env_keys: server.env.into_iter().map(|entry| entry.key).collect(),
                url: server.url,
            }),
            Ok(None) => {}
            Err(error) => malformed.push(format!("{name} ({error})")),
        }
    }
    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!("malformed 'mcp' entry: {}", malformed.join(", ")));
    }
    servers.sort_by_key(|server| server.name.to_lowercase());
    Ok(servers)
}

fn parse_toml(content: &str) -> Result<Vec<McpServer>, String> {
    let value: toml::Value = toml::from_str(content)
        .map_err(|e: toml::de::Error| diagnostics::offset("TOML", content, e.span()))?;
    let table = match value.get("mcp_servers") {
        None => return Ok(Vec::new()),
        Some(v) if v.is_table() => v.as_table().unwrap(),
        Some(_) => {
            return Err("'mcp_servers' must be a table mapping server names to definitions".into());
        }
    };

    let mut malformed = Vec::new();
    let mut servers: Vec<McpServer> = Vec::new();
    for (name, def) in table {
        let Some(def) = def.as_table() else {
            malformed.push(name.clone());
            continue;
        };
        servers.push(McpServer {
            name: name.clone(),
            transport: classify(
                &def.get("command")
                    .and_then(|c| c.as_str())
                    .map(String::from),
                &def.get("url").and_then(|u| u.as_str()).map(String::from),
                None,
            ),
            command: def
                .get("command")
                .and_then(|c| c.as_str())
                .map(String::from),
            args: def
                .get("args")
                .and_then(|a| a.as_array())
                .map(|arr| arr.iter().filter_map(toml_value_to_string).collect())
                .unwrap_or_default(),
            env_keys: def
                .get("env")
                .and_then(|e| e.as_table())
                .map(|t| t.keys().cloned().collect())
                .unwrap_or_default(),
            url: def.get("url").and_then(|u| u.as_str()).map(String::from),
        });
    }

    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!(
            "malformed mcp_servers entry (expected a table): {}",
            malformed.join(", ")
        ));
    }

    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

/// Whether the client app appears installed, given its config path and whether
/// the config file exists. The config's parent is the app's own data dir, so its
/// presence means the app has run here even if it has no MCP config yet. An empty
/// path means we couldn't resolve a location, so the app isn't detectable.
fn app_present_for(config_path: &str, config_exists: bool) -> bool {
    config_exists
        || (!config_path.is_empty()
            && std::path::Path::new(config_path)
                .parent()
                .map(|p| p.exists())
                .unwrap_or(false))
}

/// Clients whose config filename sits directly in the home directory with a generic
/// name shared by other tools (e.g. `~/.mcp.json` is also Claude Code's project file),
/// so config existence alone must never count as the app being installed.
pub(crate) fn requires_install_marker(id: &str) -> bool {
    id == "visual-studio"
}

fn app_present_with_override(
    id: &str,
    config_path: &str,
    config_exists: bool,
    install_marker: Option<&Path>,
) -> bool {
    if requires_install_marker(id) {
        return install_marker.is_some_and(Path::exists);
    }
    match install_marker {
        Some(marker) => config_exists || marker.exists(),
        None => app_present_for(config_path, config_exists),
    }
}

/// Visual Studio 2022 (17.x) and Visual Studio 2026 (18.x) create versioned instance
/// folders under `%LOCALAPPDATA%\Microsoft\VisualStudio\17.*` and `18.*`. Earlier
/// releases (`15.*`, `16.*`) do not support MCP and are ignored. Note that 17.13 and
/// 17.14 share the `17.` prefix and cannot be distinguished by folder name alone.
fn visual_studio_install_marker_in(local_app_data: &Path) -> Option<PathBuf> {
    let root = local_app_data.join("Microsoft").join("VisualStudio");
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("17.") || name.starts_with("18.") {
            return Some(entry.path());
        }
    }
    None
}

fn visual_studio_install_marker() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let local_app_data = client_local_data_dir()?;
    visual_studio_install_marker_in(&local_app_data)
}

/// Warp keeps its state under the OS data dir, not next to its MCP config: it reads
/// file-based servers from `~/.warp/.mcp.json` but only creates `~/.warp` on first
/// file-based use, while the app itself lives under the data dir. So the
/// config-parent heuristic misses it. This finds Warp's install dir instead.
/// Per-user location, so the all-users-vs-just-me install choice doesn't matter.
fn warp_data_dir() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(d) = client_local_data_dir() {
        roots.push(d); // Windows %LOCALAPPDATA%, macOS App Support, Linux ~/.local/share
    }
    if let Some(d) = client_data_dir() {
        roots.push(d);
    }
    if let Some(h) = home() {
        roots.push(h.join(".local").join("state")); // Linux state dir
    }
    for root in roots {
        for name in ["warp", "Warp", "dev.warp.Warp-Stable", "warp-terminal"] {
            let p = root.join(name);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

/// An explicit install/data dir for clients where the default "config file's
/// parent = app data dir" heuristic gives a wrong answer (too broad, like a config
/// that sits directly in the home dir, or too narrow, like a config dir that only
/// appears after first use). Returning `Some` here OVERRIDES the parent heuristic
/// for that client, so detection reflects whether the app is actually installed,
/// not merely whether an MCP config file happens to exist.
fn install_override(id: &str) -> Option<PathBuf> {
    match id {
        // ~/.warp only appears on first file-based MCP use; the app itself lives
        // under the OS data dir.
        "warp" => warp_data_dir(),
        // Config is ~/.claude.json, whose parent is the home dir (always present),
        // which would mark Claude Code installed everywhere. Its real data dir is
        // ~/.claude.
        "claude-code" => Some(home()?.join(".claude")),
        // ~/.kiro/settings may not exist until something is configured; ~/.kiro is
        // created on install.
        "kiro" => Some(home()?.join(".kiro")),
        // ~/.junie/mcp may not exist until MCP is configured; ~/.junie is the
        // stable user-scope data root created by Junie.
        "junie" => Some(home()?.join(".junie")),
        "zcode" => Some(home()?.join(".zcode")),
        // The legacy `~/.codebuddy.json` sits in the home folder, so its parent says
        // nothing; CodeBuddy Code creates its user folder on first run.
        "codebuddy-code" => Some(codebuddy_home(&home()?, &client_path_env)),
        // The state dir OpenClaw creates on its first run.
        "openclaw" => Some(openclaw_dirs()?.state),
        // The persistence dir the OpenHands CLI creates on its first run.
        "openhands" => openhands_dir(),
        // The instance root nanobot creates on its first run.
        "nanobot" => Some(nanobot::home_dir(&home()?)),
        // Devin Desktop still keeps its own data under `~/.codeium/windsurf`, which
        // marks an install before it has written the shared Devin config.
        "windsurf" => Some(home()?.join(".codeium").join("windsurf")).filter(|dir| dir.exists()),
        // The CLI's own folder; `~/.tabnine` alone is the IDE plugin's.
        "tabnine-cli" => Some(home()?.join(".tabnine").join("agent")),
        // Cline 4.1 creates `~/.cline`; before that, its VS Code storage folder.
        "cline" => {
            let home = home()?;
            let dir = absolute_trimmed(&client_path_env, "CLINE_DIR")
                .unwrap_or_else(|| home.join(".cline"));
            if dir.exists() {
                return Some(dir);
            }
            let legacy = cline_legacy_settings_path(&home, Platform::current(), &client_path_env);
            Some(legacy.parent()?.parent()?.to_path_buf())
        }
        // Visual Studio's `~/.mcp.json` sits directly in `%USERPROFILE%`; only treat it
        // as installed when a Visual Studio 17.* (2022) or 18.* (2026) folder exists.
        "visual-studio" => visual_studio_install_marker(),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum ClientScan {
    Inventory,
    GatewayReferences,
}

fn read_client(def: &ClientDef) -> DetectedClient {
    read_client_for(def, ClientScan::Inventory)
}

fn read_client_for(def: &ClientDef, scan: ClientScan) -> DetectedClient {
    let plugin_servers = if def.location.is_none() {
        def.plugin_scan.map(|scan| scan()).unwrap_or_default()
    } else {
        Vec::new()
    };

    // The native path for the folder check; `config_path` below is only for display.
    let native_path = resolved_definition_path(def).ok();
    let build = |config_path: String,
                 config_exists: bool,
                 servers: Vec<McpServer>,
                 error: Option<String>| {
        let gateway_installed = gateway_entry_for_client(def.client_id(), &servers).is_some();
        // Ownership is filled in later via [`apply_entry_states`] once the registry
        // record is available. Until then: identity match → Managed (legacy), none → Absent.
        let entry_state = if gateway_installed {
            GatewayEntryState::Managed
        } else {
            GatewayEntryState::Absent
        };
        // The config file's parent is the client's own data dir (e.g. `.../Code/User`,
        // `.../Claude`, `~/.codex`); its presence means the app has run here. If the
        // config itself exists the app is obviously present. An empty path means we
        // couldn't even resolve a location, so the app is not detectable.
        // Clients with an explicit install dir use it (and ignore the config-parent
        // heuristic, which for them is wrong); everyone else uses the parent of
        // their resolved config path (which is their data dir, e.g. ~/.codex).
        let install_marker = if def.location.is_none() {
            install_override(def.id)
        } else {
            None
        };
        // A T3 Code home whose folder became a link, or is gone, is never looked at.
        let app_present = !def.location.as_ref().is_some_and(|row| {
            locations::is_t3_home(row) && !t3code::path_is_safe(&row.config_path)
        }) && app_present_with_override(
            def.client_id(),
            &config_path,
            config_exists,
            install_marker.as_deref(),
        ) && !data_folder_missing(def.id, native_path.as_deref());
        DetectedClient {
            id: def
                .location
                .as_ref()
                .map(|location| location.id.clone())
                .unwrap_or_else(|| def.id.to_string()),
            name: def
                .location
                .as_ref()
                .map(|location| location.name.clone())
                .unwrap_or_else(|| def.name.to_string()),
            uses_connectors: def.uses_connectors,
            location_removable: def.location.as_ref().is_some_and(locations::forgettable),
            location_kept_by_t3_code: def
                .location
                .as_ref()
                .is_some_and(locations::kept_by_t3_code),
            discovery: def.discovery,
            config_path,
            config_exists,
            app_present,
            servers,
            plugin_servers: plugin_servers.clone(),
            gateway_installed,
            entry_state,
            error,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
        }
    };

    let path = match resolved_definition_path(def) {
        Ok(path) => path,
        Err(_)
            if def
                .location
                .as_ref()
                .is_some_and(locations::t3_home_folder_is_gone) =>
        {
            let path = def.location.as_ref().map(|row| &row.config_path);
            let config_path = path
                .map(|path| locations::display_path(path).display().to_string())
                .unwrap_or_default();
            return build(config_path, false, Vec::new(), None);
        }
        Err(error) => {
            let fallback = def
                .location
                .as_ref()
                .map(|row| row.config_path.clone())
                .or_else(|| match def.format {
                    Format::JsonRovoMcpServers => {
                        client_config_path(def.id).map(|path| path.with_file_name("config.yml"))
                    }
                    _ => (def.path)(),
                });
            let config_path = fallback
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let config_exists = def.location.is_none()
                && fallback.as_ref().is_some_and(|path| mutation::exists(path));
            return build(config_path, config_exists, Vec::new(), Some(error));
        }
    };
    let config_path = locations::display_path(&path).display().to_string();

    // A client whose config sits at a generic home path (such as Visual Studio's
    // `%USERPROFILE%\.mcp.json`) must not claim or parse that file unless its
    // install marker is present.
    if def.location.is_none()
        && requires_install_marker(def.id)
        && install_override(def.id).is_none_or(|marker| !marker.exists())
    {
        return build(config_path, false, Vec::new(), None);
    }

    if matches!(def.format, Format::JsonZCodeMcp) {
        return match zcode::detect(&path) {
            Ok((servers, exists)) => build(config_path, exists, servers, None),
            Err(error) => build(
                config_path,
                mutation::exists(&path),
                Vec::new(),
                Some(error),
            ),
        };
    }

    // A client from `folder_gone_message` is there only when its data folder is a real
    // folder: a missing folder, or a stray file with its name, is no install and no config.
    if folder_gone_message(def.id).is_some() && mutation::read(&path).is_none() {
        match path.parent().map(std::fs::metadata) {
            Some(Ok(meta)) if !meta.is_dir() => return build(config_path, false, Vec::new(), None),
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return build(config_path, false, Vec::new(), None)
            }
            _ => {}
        }
    }

    if mutation::read(&path).is_none() {
        match std::fs::metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return build(config_path, false, Vec::new(), None)
            }
            Err(error) => {
                return build(
                    config_path,
                    true,
                    Vec::new(),
                    Some(format!("Could not inspect config: {error}")),
                )
            }
            Ok(_) => {}
        }
    } else if !mutation::exists(&path) {
        return build(config_path, false, Vec::new(), None);
    }

    let content = match read_config_file(&path) {
        Ok(c) => c,
        Err(e) => {
            return build(
                config_path,
                true,
                Vec::new(),
                Some(format!("Could not read config: {e}")),
            )
        }
    };

    if content.trim().is_empty() {
        return build(config_path, true, Vec::new(), None);
    }

    let parsed = parse_client_content(def.format, &content).and_then(|servers| match def.format {
        // A disabled gateway still needs its binary when re-enabled. A manual
        // JSON location has no associated CLI settings to filter it by.
        Format::JsonRovoMcpServers
            if def.location.is_none() && matches!(scan, ClientScan::Inventory) =>
        {
            rovo::active(def.id, servers)
        }
        _ => Ok(servers),
    });

    match parsed {
        Ok(servers) => build(config_path, true, servers, None),
        Err(e) => build(
            config_path,
            true,
            Vec::new(),
            Some(format!("Could not parse config: {e}")),
        ),
    }
}

/// Probe every supported client and return what each currently has configured.
pub fn detect_clients() -> Vec<DetectedClient> {
    detect_clients_for(ClientScan::Inventory)
}

fn detect_clients_for(scan: ClientScan) -> Vec<DetectedClient> {
    // Background upkeep handles saved locations. Newly discovered config files
    // are read only when the user opens Clients.
    let mut clients: Vec<_> = machine_defs(false)
        .iter()
        .map(|def| read_client_for(def, scan))
        .collect();
    append_client_scan_errors(&mut clients);
    clients
}

/// One client by id, as [`detect_clients`] reads it, including a location the Clients page
/// lists without saving it yet: a launcher home or a T3 Code home. Connect saves those.
/// The same definitions as the page's scan, so a duplicate or invalid location is never
/// a second way to manage a file the page shows under another row.
pub fn detect_client(client_id: &str) -> Option<DetectedClient> {
    if let Some(def) = defs()
        .into_iter()
        .find(|def| def.id == client_id && supported_on_current_os(def.id))
    {
        return Some(read_client(&def));
    }
    machine_defs(true)
        .into_iter()
        .find(|def| def.client_id() == client_id)
        .map(|def| read_client(&def))
}

/// Skills needs every detected profile even before Clients has been opened. Keep
/// this scan read-only: the display path can adopt gateways and remember locations.
pub(crate) fn detect_clients_for_skills() -> Vec<DetectedClient> {
    let mut clients: Vec<_> = machine_defs(true).iter().map(read_client).collect();
    append_client_scan_errors(&mut clients);
    claude_profiles::annotate(&mut clients);
    t3code::annotate(&mut clients);
    clients
}

fn config_error_row(id: &str, name: &str, path: String, error: String) -> DetectedClient {
    DetectedClient {
        id: id.into(),
        name: name.into(),
        uses_connectors: false,
        location_removable: false,
        location_kept_by_t3_code: false,
        discovery: discovery::capabilities("claude-code"),
        config_path: path,
        config_exists: true,
        app_present: true,
        servers: Vec::new(),
        plugin_servers: Vec::new(),
        gateway_installed: false,
        entry_state: GatewayEntryState::Absent,
        error: Some(error),
        claude_profile: None,
        t3_code: Vec::new(),
        shared: None,
    }
}

fn append_client_scan_errors(clients: &mut Vec<DetectedClient>) {
    if let Some(error) = locations::store_error() {
        clients.push(config_error_row(
            "client-locations",
            "Saved client locations",
            locations::store_display_path(),
            error,
        ));
    }
    let paths = match try_claude_code_config_paths() {
        Ok(paths) => paths,
        Err(error) => {
            clients.push(config_error_row(
                "claude-code-profiles",
                "Claude Code profiles",
                home()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                error,
            ));
            return;
        }
    };
    for path in paths {
        // New unsaved locations are inspected only on Clients. Legacy profiles
        // were already maintained by v1 and must expose unreadable configs too.
        if !path
            .parent()
            .and_then(|folder| folder.file_name())
            .and_then(|name| name.to_str())
            .is_some_and(legacy_claude_profile_name)
            || clients
                .iter()
                .any(|client| locations::same_path(Path::new(&client.config_path), &path))
        {
            continue;
        }
        if let Err(error) = read_config_file(&path)
            .and_then(|text| parse_client_content(Format::JsonMcpServers, &text))
        {
            let key = crate::registry::sha256_hex(&path.to_string_lossy());
            clients.push(config_error_row(
                &format!("claude-code@legacy-{}", &key[..16]),
                "Claude Code profile",
                path.display().to_string(),
                error,
            ));
        }
    }
}

pub fn detect_clients_with_inspection(
    inspect_configs: bool,
) -> Result<Vec<DetectedClient>, String> {
    if inspect_configs {
        detect_clients_for_display()
    } else {
        let mut clients = detect_clients();
        claude_profiles::annotate(&mut clients);
        t3code::annotate(&mut clients);
        Ok(clients)
    }
}

pub fn detect_clients_for_display() -> Result<Vec<DetectedClient>, String> {
    detect_clients_for_display_with_gateway(resolve_gateway_path)
}

fn detect_clients_for_display_with_gateway(
    resolve: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Vec<DetectedClient>, String> {
    let definitions = machine_defs(true);
    let current = crate::registry::load()?;
    let gateway = resolve().unwrap_or_else(|error| {
        let message = format!("toolport: skipping client gateway adoption: {error}");
        eprintln!("{message}");
        crate::gatewaylog::append(&message);
        None
    });
    let mut clients = detect_clients_for_display_in(definitions, current, gateway)?;
    append_client_scan_errors(&mut clients);
    claude_profiles::annotate(&mut clients);
    t3code::annotate(&mut clients);
    Ok(clients)
}

fn detect_clients_for_display_in(
    definitions: Vec<ClientDef>,
    current: crate::registry::Registry,
    gateway: Option<PathBuf>,
) -> Result<Vec<DetectedClient>, String> {
    let detected: Vec<_> = definitions.iter().map(read_client).collect();
    let targets: Vec<_> = detected
        .iter()
        .filter(|client| client.id.contains('@'))
        .cloned()
        .collect();
    let mut failures = HashMap::new();
    let mut changed = false;
    if let Some(path) = gateway.filter(|path| path.is_file()) {
        // The Clients page draws from this scan: never ask to unlock here.
        let repoint = backup_vault::noninteractive(|| {
            repoint_stale_gateways_in(
                &path.to_string_lossy(),
                targets,
                &current.client_managed_entries,
            )
        });
        if !repoint.repointed.is_empty() {
            changed = true;
            if let Err(error) = crate::registry::update(|registry| {
                for (id, entry) in &repoint.repointed {
                    registry.set_client_managed_entry(id, entry.clone());
                }
                Ok(())
            }) {
                for (id, _) in &repoint.repointed {
                    failures.insert(id.clone(), error.clone());
                }
            }
        }
        failures.extend(repoint.failed);
    }
    for def in &definitions {
        // A launcher home is found again on each refresh while its launcher exists, and
        // saved only once Toolport changes its config.
        if let Some(location) = def.location.as_ref().filter(|location| {
            !locations::is_launcher_home(location) && !locations::is_t3_home(location)
        }) {
            if let Err(error) = locations::remember(location) {
                failures.insert(def.client_id().to_string(), error);
            }
        }
    }
    let mut detected: Vec<_> = if changed {
        definitions.iter().map(read_client).collect()
    } else {
        detected
    };
    for client in &mut detected {
        if let Some(error) = failures.remove(&client.id) {
            client.error = Some(error);
        }
    }
    Ok(detected)
}

fn location_launch_id(format: Format, name: &str, text: &str) -> Result<Option<String>, String> {
    entry_env_value_with_legacy(
        format,
        name,
        text,
        crate::brand::CLIENT_ID,
        crate::brand::CLIENT_ID_LEGACY,
    )
}

fn entry_env_value_with_legacy(
    format: Format,
    name: &str,
    text: &str,
    key: &str,
    legacy: &str,
) -> Result<Option<String>, String> {
    let value = mutation::value(format, Some(text))?;
    let container = moved::server_container(format, &value);
    let entry = if matches!(format, Format::YamlMcpServersList) {
        container
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["name"] == name))
    } else {
        container.get(name)
    };
    let env_key = match format {
        Format::JsonOpenCodeMcp => "environment",
        Format::YamlExtensions => "envs",
        _ => "env",
    };
    Ok(entry
        .and_then(|entry| {
            entry[env_key]
                .get(key)
                .or_else(|| entry[env_key].get(legacy))
        })
        .and_then(|value| value.as_str())
        .map(str::to_string))
}

fn inherit_location_access(id: &str, format: Format, name: &str, text: &str) -> Result<(), String> {
    if !id.contains('@') {
        return Ok(());
    }
    let Some(prior) = location_launch_id(format, name, text)? else {
        return Ok(());
    };
    let current = crate::registry::load()?;
    if prior == id
        || current.client_scopes.contains_key(id)
        || !current.client_scopes.contains_key(&prior)
    {
        return Ok(());
    }
    crate::registry::update(|registry| {
        if let Some(scope) = registry.client_scopes.get(&prior).cloned() {
            registry.client_scopes.entry(id.into()).or_insert(scope);
        }
        Ok(())
    })
    .map(|_| ())
}

/// A lightweight initial inventory: metadata only, no config or plugin reads.
pub fn client_metadata() -> Vec<DetectedClient> {
    machine_defs(true)
        .iter()
        .map(|def| {
            let path = resolved_definition_path(def).ok();
            let config_path = path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let raw_config_exists = path.as_ref().is_some_and(|path| path.is_file());
            let install_marker = if def.location.is_none() {
                install_override(def.id)
            } else {
                None
            };
            let app_present = app_present_with_override(
                def.client_id(),
                &config_path,
                raw_config_exists,
                install_marker.as_deref(),
            ) && !data_folder_missing(def.id, path.as_deref());
            let config_exists = raw_config_exists
                && (def.location.is_some() || !requires_install_marker(def.id) || app_present);
            DetectedClient {
                id: def.client_id().into(),
                name: def
                    .location
                    .as_ref()
                    .map(|row| row.name.clone())
                    .unwrap_or_else(|| def.name.into()),
                uses_connectors: def.uses_connectors,
                location_removable: def.location.as_ref().is_some_and(|row| row.manual),
                location_kept_by_t3_code: false,
                discovery: def.discovery,
                app_present,
                config_path,
                config_exists,
                servers: Vec::new(),
                plugin_servers: Vec::new(),
                gateway_installed: false,
                entry_state: GatewayEntryState::Absent,
                error: None,
                claude_profile: None,
                t3_code: Vec::new(),
                shared: None,
            }
        })
        .collect()
}

/// Read private native settings for import, applying each client's transport semantics.
/// The public inventory remains redacted.
pub(crate) fn import_definition(
    client: &DetectedClient,
    name: &str,
) -> Result<Option<serde_json::Value>, String> {
    let def = find_def(&client.id).ok_or("Unknown client")?;
    let definition = moved::definition(def.format, Path::new(&client.config_path), name)
        .map_err(|_| "Could not read imported credentials. Client config unchanged.".to_string())?;
    if matches!(def.format, Format::JsonNullClawMcpServers) {
        return definition
            .map(|definition| nullclaw::normalized_server(name, &definition))
            .transpose();
    }
    if matches!(def.format, Format::JsonNanobotMcp) {
        return definition
            .map(|definition| nanobot::normalized_server(name, &definition))
            .transpose();
    }
    if matches!(def.format, Format::JsonPicoClawMcp) {
        return definition
            .map(|definition| picoclaw::normalized_server(name, &definition))
            .transpose();
    }
    if matches!(def.format, Format::TomlVibeMcpServers) {
        return definition.map(vibe::import_definition).transpose();
    }
    Ok(definition.map(lift_request_init_headers))
}

/// [`import_definition`] for a server about to move or be copied into Toolport. It
/// also refuses one whose settings Toolport can't keep. `toolport scan` reads
/// [`import_definition`] instead, so it still finds credentials in such a server.
pub(crate) fn movable_definition(
    client: &DetectedClient,
    name: &str,
) -> Result<Option<serde_json::Value>, String> {
    let definition = import_definition(client, name)?;
    let format = find_def(&client.id).map(|def| def.format);
    if let (Some(Format::TomlVibeMcpServers), Some(definition)) = (format, &definition) {
        vibe::keep_native(name, definition)?;
    }
    Ok(definition)
}

/// Copy `requestInit.headers` (Tabnine, Copilot for Xcode) into `headers`, where
/// import looks for credential values.
fn lift_request_init_headers(mut definition: serde_json::Value) -> serde_json::Value {
    if let Some(nested) = definition.pointer("/requestInit/headers").cloned() {
        if let (Some(definition), Some(nested)) = (definition.as_object_mut(), nested.as_object()) {
            let headers = definition
                .entry("headers")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(headers) = headers.as_object_mut() {
                for (key, value) in nested {
                    headers.entry(key).or_insert_with(|| value.clone());
                }
            }
        }
    }
    definition
}

pub(crate) fn validate_client_import(
    client: &DetectedClient,
    names: &[String],
    migration: bool,
) -> Result<(), String> {
    match client.id.split('@').next() {
        Some("forgecode") if migration && !names.is_empty() => {
            validate_forgecode_migration(Path::new(&client.config_path), names)?
        }
        Some("dcode") => validate_deep_agents_code_import(Path::new(&client.config_path), names)?,
        Some("codewhale") => {
            codewhale::validate_import(Path::new(&client.config_path), names, migration)?
        }
        Some("zcode") => zcode::validate_import(Path::new(&client.config_path), names, migration)?,
        Some("openclaw") => {
            openclaw::validate_import(Path::new(&client.config_path), names, migration)?
        }
        Some("openhands") => {
            openhands::validate_import(Path::new(&client.config_path), names, migration)?
        }
        Some("nanobot") => nanobot::validate_import(Path::new(&client.config_path), names)?,
        Some("picoclaw") => {
            picoclaw::validate_import(Path::new(&client.config_path), names, migration)?
        }
        _ => {}
    }
    Ok(())
}

fn validate_forgecode_migration(path: &Path, names: &[String]) -> Result<(), String> {
    let root = parse_json_value(&read_config_file(path)?)?;
    for name in names {
        let changed = || {
            crate::i18n::trf(
                "ForgeCode server '{name}' changed since detection. Refresh the client list and retry.",
                &[("name", name)],
            )
        };
        let server = root["mcpServers"][name].as_object().ok_or_else(changed)?;
        match server.get("disable") {
            None | Some(serde_json::Value::Bool(false)) => {}
            Some(serde_json::Value::Bool(true)) => {
                return Err(crate::i18n::trf(
                    "Cannot move disabled ForgeCode server '{name}'. Keep it in ForgeCode or turn it on first.",
                    &[("name", name)],
                ));
            }
            _ => return Err(changed()),
        }
    }
    Ok(())
}

fn validate_deep_agents_code_import(path: &Path, names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|_| "Could not read the Deep Agents Code MCP config; client config unchanged.")?;
    let root = parse_json_value(&text)?;
    let servers = root
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
        .ok_or("Deep Agents Code 'mcpServers' must be an object")?;
    for name in names {
        let definition = servers.get(name).ok_or_else(|| {
            format!("Deep Agents Code server '{name}' changed since detection; refresh the client list and retry.")
        })?;
        let definition = definition.as_object().ok_or_else(|| {
            format!("Malformed Deep Agents Code server '{name}': expected an object.")
        })?;
        if let Some(field) = ["allowedTools", "disabledTools"]
            .into_iter()
            .find(|field| definition.contains_key(*field))
        {
            return Err(format!(
                "Cannot import Deep Agents Code server '{name}': Toolport can't preserve its '{field}' setting. Keep this server in Deep Agents Code or remove the filter before importing."
            ));
        }
    }
    Ok(())
}

/// Whether a detected gateway slot matches the ownership record we last wrote.
/// Auth headers / bearer args are stripped before compare so shared-HTTP entries
/// still match without storing tokens on the registry (SOU-406/407).
fn parse_client_content(format: Format, content: &str) -> Result<Vec<McpServer>, String> {
    match format {
        Format::JsonMcpServers | Format::JsonCursorMcpServers => parse_json(content, "mcpServers"),
        Format::JsonCopilotMcpServers => parse_json(content, "mcpServers"),
        Format::JsonDroidMcpServers => parse_json(content, "mcpServers"),
        Format::JsonAmpMcpServers => parse_json(content, "amp.mcpServers"),
        Format::JsonNullClawMcpServers => nullclaw::parse(content),
        Format::JsonQwenMcpServers => parse_qwen_json(content),
        Format::JsonKimiMcpServers | Format::JsonRovoMcpServers => {
            parse_json(content, "mcpServers")
        }
        Format::JsonAuggieMcpServers => parse_json(content, "mcpServers"),
        Format::JsonZCodeMcp => zcode::parse(content),
        Format::JsonOpenClawMcp => openclaw::parse(content),
        Format::JsonOpenHandsMcpServers => openhands::parse(content),
        Format::JsonNanobotMcp => nanobot::parse(content),
        Format::JsonPicoClawMcp => picoclaw::parse(content),
        Format::JsonServers => parse_json(content, "servers"),
        Format::JsonMcp => parse_json(content, "mcp"),
        Format::JsonOpenCodeMcp => parse_opencode_json(content),
        Format::JsonContextServers => parse_json(content, "context_servers"),
        Format::TomlMcpServers => parse_toml(content),
        Format::YamlExtensions => parse_yaml_extensions(content),
        Format::YamlMcpServers => parse_hermes_yaml_servers(content),
        Format::YamlMcpServersList => parse_continue_yaml_servers(content),
        Format::YamlDshPatch
        | Format::TomlReasonixPlugins
        | Format::TomlVibeMcpServers
        | Format::JsonCodewhaleServers => synced::Synced::of(format)
            .expect("synced format")
            .servers(content),
    }
}

fn managed_matches_detected(server: &McpServer, rec: &ManagedEntry) -> bool {
    let cmd = server.command.as_deref().unwrap_or("");
    // A command that differs only by *which of our gateway binaries* it names is
    // path drift, not a user taking the entry over.
    //
    // Requiring byte equality here made the ownership record a trap: anything that
    // rewrote the path out from under it - a republish under a content-addressed
    // filename, a data-dir move, a support fix applied by hand - silently
    // reclassified the entry as Customized, and `repoint_stale_gateways` skips
    // Customized entries. The client was then abandoned on whatever binary it
    // happened to hold, permanently, and the only evidence was an eprintln the
    // desktop app writes to a stderr nobody reads.
    //
    // Issue #487 is preserved exactly: an entry repointed at npx / docker / a
    // wrapper script fails `command_is_gateway_binary` and is still Customized.
    // Only the "still ours, different path" case is forgiven, and args/env/url
    // below stay byte-strict so a genuine customization anywhere else still counts.
    if cmd != rec.command
        && !(command_is_gateway_binary(cmd) && command_is_gateway_binary(&rec.command))
    {
        return false;
    }
    let server_args = crate::registry::strip_auth_header_args(&server.args);
    if server_args != rec.args {
        return false;
    }
    // Env keys: ignore Authorization (secret, not in the record).
    let mut keys: Vec<String> = server
        .env_keys
        .iter()
        .filter(|k| !k.eq_ignore_ascii_case("authorization"))
        .cloned()
        .collect();
    keys.sort();
    let rec_keys: Vec<String> = rec.env.keys().cloned().collect();
    if keys != rec_keys {
        return false;
    }
    // Shared-HTTP: URL must agree when both sides have one.
    if let Some(rec_url) = rec.url.as_deref() {
        let live_url = server.url.as_deref().or_else(|| {
            server
                .args
                .iter()
                .find(|a| a.starts_with("http://") || a.starts_with("https://"))
                .map(String::as_str)
        });
        if live_url != Some(rec_url) {
            return false;
        }
    }
    true
}

/// Resolve Managed / Customized / Absent for one client (SOU-406).
pub fn resolve_entry_state(
    servers: &[McpServer],
    record: Option<&ManagedEntry>,
) -> GatewayEntryState {
    entry_state_for(owned_gateway_entry(servers), record)
}

fn entry_state_for(entry: Option<&McpServer>, record: Option<&ManagedEntry>) -> GatewayEntryState {
    let Some(entry) = entry else {
        return GatewayEntryState::Absent;
    };
    match record {
        Some(rec) if managed_matches_detected(entry, rec) => GatewayEntryState::Managed,
        Some(_) => GatewayEntryState::Customized,
        // No ownership record (install predates SOU-406): fall back to the
        // SOU-405 command-basename heuristic so genuine installs stay Managed
        // and hand-edited npx/docker/etc. entries surface as Customized.
        None if command_is_gateway_binary(entry.command.as_deref().unwrap_or("")) => {
            GatewayEntryState::Managed
        }
        None => GatewayEntryState::Customized,
    }
}

/// Fill [`DetectedClient::entry_state`] from the registry ownership map.
pub fn apply_entry_states(clients: &mut [DetectedClient], managed: &HashMap<String, ManagedEntry>) {
    for client in clients.iter_mut() {
        client.entry_state = entry_state_for(
            gateway_entry_for_client(&client.id, &client.servers),
            managed.get(&client.id),
        );
        // Keep gateway_installed aligned with identity presence (not ownership).
        client.gateway_installed = client.entry_state != GatewayEntryState::Absent;
    }
    shared::classify(clients, managed);
}

// ---------------------------------------------------------------------------
// Write path
//
// Writing a server set back into a client's own format. Every write is preceded
// by a timestamped backup of the existing file (stored centrally under Toolport's
// config dir, not next to the client's config), so any change is reversible.
// Only env values that are present (non-secret) are written inline; secret
// values are vaulted separately and injected by the gateway at runtime.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteOutcome {
    pub path: String,
    pub backup: Option<String>,
    /// Snapshot of the gateway entry just installed (for the ownership record).
    /// Absent on uninstall or when the write did not install a gateway entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<ManagedEntry>,
    /// Servers Disconnect put back from the "Move into gateway" record (UX-03).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Disconnect used this client's move record. The caller drops it with
    /// [`finish_uninstall`] once the whole Disconnect has succeeded.
    #[serde(skip)]
    pub used_move_record: bool,
    #[serde(skip)]
    pub revision: Option<String>,
    #[serde(skip)]
    pub recovery_path: Option<PathBuf>,
    /// The client config existed before this operation. Without a backup,
    /// rollback may only remove a file this operation created.
    #[serde(skip)]
    pub existed_before: bool,
}

impl WriteOutcome {
    /// An outcome for `path` that wrote nothing.
    pub(crate) fn unchanged(path: &Path) -> Self {
        Self {
            existed_before: true,
            path: path.display().to_string(),
            backup: None,
            managed: None,
            restored: Vec::new(),
            used_move_record: false,
            revision: None,
            warnings: Vec::new(),
            recovery_path: None,
        }
    }
}

fn revision_outcome(
    client_id: &str,
    path: &Path,
    write: impl FnOnce() -> Result<WriteOutcome, String>,
) -> Result<WriteOutcome, String> {
    let existed_before = mutation::exists(path);
    let mut outcome = write()?;
    outcome.existed_before = existed_before;
    if let Some(managed) = outcome.managed.as_mut() {
        managed.config_path = Some(path.to_string_lossy().into_owned());
    }
    let path = Path::new(&outcome.path);
    outcome.recovery_path = Some(restore::record_path(client_id, path)?);
    outcome.revision = if mutation::exists(path) {
        Some(crate::registry::sha256_hex(&read_config_file(path)?))
    } else {
        None
    };
    Ok(outcome)
}

fn disconnect_warnings(format: Format, path: &Path) -> Result<Vec<String>, String> {
    if !mutation::exists(path) {
        return Ok(Vec::new());
    }
    let kept = parse_client_content(format, &read_config_file(path)?)?
        .iter()
        .any(|server| {
            server.name.eq_ignore_ascii_case(GATEWAY_ENTRY_NAME) || detected_is_gateway(server)
        });
    Ok(if kept {
        vec![crate::i18n::tr(
            "Toolport kept the toolport entry you edited. Remove it by hand if you uninstall Toolport.",
        )]
    } else {
        Vec::new()
    })
}

/// Result of launch-time re-point (SOU-405/406).
#[derive(Debug, Default)]
pub struct RepointOutcome {
    /// Client ids whose gateway entry was rewritten to the current binary, with
    /// the ownership snapshot that was written.
    pub repointed: Vec<(String, ManagedEntry)>,
    /// Client ids left alone because their entry is user-customized.
    pub customized: Vec<String>,
    /// Clients that needed a re-point and could not be written, with the reason.
    ///
    /// Previously an `install_gateway` error here was dropped on the floor by an
    /// `if let Ok(..)`, which made a client that failed to migrate look exactly
    /// like one that never needed to - no log line, no retry, no surface in the
    /// UI. Six clients on this developer's machine sat on a superseded gateway
    /// for days with nothing anywhere recording why.
    pub failed: Vec<(String, String)>,
    /// Clients whose refresh needs the keyring, which is locked. Nothing was
    /// written and nobody was asked to unlock it; the next start or the next
    /// unlock the user asks for (a recovery Retry) refreshes them.
    pub deferred: Vec<String>,
    /// Legacy secondary-repair reporting fields, retained for callers. Locations
    /// now report their own IDs in `repointed` and `failed`.
    pub extra_claude_repointed: Vec<PathBuf>,
    /// Sibling Claude configs that needed a repair and could not be written.
    pub extra_claude_failed: Vec<(PathBuf, String)>,
}

/// The name a client is shown with, or its id when it is unknown.
pub(crate) fn client_display_name(client_id: &str) -> String {
    find_def(client_id).map_or_else(
        || client_id.to_string(),
        |def| {
            def.location
                .map_or_else(|| def.name.to_string(), |location| location.name)
        },
    )
}

fn find_def(client_id: &str) -> Option<ClientDef> {
    if let Some(def) = defs().into_iter().find(|d| d.id == client_id) {
        return Some(def);
    }
    let location = locations::lookup(client_id)?;
    let mut def = defs().into_iter().find(|d| d.id == location.client_type)?;
    def.location = Some(location);
    Some(def)
}

/// Snapshot the exact writer basenames before purge can remove the location store.
pub(crate) fn purge_backup_inventory() -> HashMap<String, PurgeBackupClient> {
    let mut clients = HashMap::new();
    for def in defs() {
        clients.insert(def.id.to_owned(), PurgeBackupClient::from_def(&def));
    }
    for location in locations::all() {
        let Some(mut def) = defs()
            .into_iter()
            .find(|def| def.id == location.client_type)
        else {
            continue;
        };
        let id = location.id.clone();
        def.location = Some(location);
        let client = PurgeBackupClient::from_def(&def);
        if id.len() <= 255 {
            clients.insert(id.clone(), client.clone());
        }
        if id.len() > 200 {
            clients.insert(bounded_backup_component(&id), client);
        }
    }
    // Forgetting a location leaves its recovery copies behind. A valid snapshot
    // can recover a long Claude ID without reading the original profile or store.
    if let Some(root) = crate::registry::conduit_dir().map(|dir| dir.join("backups")) {
        let entries = std::fs::symlink_metadata(&root)
            .ok()
            .filter(|metadata| metadata.is_dir() && !crate::purge::is_link(metadata))
            .and_then(|_| std::fs::read_dir(root).ok());
        for entry in entries.into_iter().flatten().filter_map(Result::ok) {
            let component = entry.file_name().to_string_lossy().into_owned();
            if clients.contains_key(&component) || !bounded_backup_name(&component) {
                continue;
            }
            let path = entry.path();
            if !std::fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_dir() && !crate::purge::is_link(&metadata))
            {
                continue;
            }
            for config in restore::purge_backup_config_paths(&path) {
                let Some(id) = locations::claude_id_for_backup_path(&config) else {
                    continue;
                };
                let expected = if id.len() <= 200 {
                    id.clone()
                } else {
                    bounded_backup_component(&id)
                };
                if expected != component {
                    continue;
                }
                let def = defs()
                    .into_iter()
                    .find(|def| def.id == "claude-code")
                    .unwrap();
                clients.insert(component.clone(), PurgeBackupClient::from_def(&def));
                break;
            }
        }
    }
    clients
}

#[derive(Clone)]
pub(crate) struct PurgeBackupClient {
    basenames: std::collections::HashSet<String>,
    named_prefixes: &'static [&'static str],
}

impl PurgeBackupClient {
    fn from_def(def: &ClientDef) -> Self {
        let mut basenames = std::collections::HashSet::new();
        let mut add = |path: PathBuf| {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                basenames.insert(name.to_owned());
            }
        };
        if let Ok(path) = resolved_definition_path(def) {
            add(path);
        }
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            if let Some(path) = resolve_client_config_path(def.id, Path::new("/"), platform) {
                add(path);
            }
        }
        // Older and alternative files a client reads, which Toolport backs up under
        // their own names when it edits them.
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            for path in
                relocate::resolve_legacy_config_paths(def.id, Path::new("/"), platform, &|_| None)
            {
                add(path);
            }
        }
        let alternates: &[&str] = match def.id {
            "opencode" => &["opencode.jsonc"],
            "kilo-code" => &[
                "kilo.json",
                "opencode.jsonc",
                "opencode.json",
                "config.json",
            ],
            "amp" => &["settings.jsonc"],
            "codebuddy-code" => &["mcp.json", ".codebuddy.json"],
            "amazon-q" => &["default.json"],
            // The hook settings files `toolport hook` backs up before editing.
            "claude-code" => &["settings.json"],
            "codex" => &["hooks.json"],
            _ => &[],
        };
        basenames.extend(alternates.iter().map(|name| name.to_string()));
        Self {
            basenames,
            named_prefixes: match def.id {
                "claude-code" => &["claude-", "claude-settings-"],
                "cursor" => &["claude-settings-"],
                _ => &[],
            },
        }
    }

    pub(crate) fn owns_basename(&self, basename: &str) -> bool {
        self.basenames.contains(basename)
            || self.named_prefixes.iter().any(|prefix| {
                basename
                    .strip_prefix(prefix)
                    .and_then(|name| name.strip_suffix(".json"))
                    .is_some_and(|hash| {
                        hash.len() == 16
                            && hash
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
            })
    }
}

/// Removed short and legacy locations still have generated IDs. Bounded names
/// need the full saved ID so a similar prefix with a different digest stays alone.
pub(crate) fn purge_backup_short_location(component: &str) -> Option<PurgeBackupClient> {
    if let Some(def) = defs().into_iter().find(|def| def.id == component) {
        return Some(PurgeBackupClient::from_def(&def));
    }
    if component.len() > 255 {
        return None;
    }
    let kind = locations::generated_id_type(component)?;
    // A bounded component also resembles a legal short Claude profile ID. Only
    // the snapshot may select that ambiguous spelling, using its full-ID digest.
    if bounded_backup_name(component) {
        return None;
    }
    let def = defs()
        .into_iter()
        .find(|def| def.id == kind && !def.uses_connectors)?;
    Some(PurgeBackupClient::from_def(&def))
}

fn bounded_backup_name(component: &str) -> bool {
    component.len() == 185
        && component.starts_with("claude-code@")
        && component.is_ascii()
        && component.as_bytes()[120] == b'-'
        && component[121..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn bounded_backup_component(client_id: &str) -> String {
    let digest = crate::registry::sha256_hex(client_id);
    let prefix: String = client_id.chars().take(120).collect();
    format!("{prefix}-{digest}")
}

pub(crate) fn backup_dir(client_id: &str) -> Option<PathBuf> {
    // Keep the public location ID stable without making a long encoded profile
    // name a filesystem component. Existing legal legacy directories stay in use
    // so move records and original snapshots remain findable.
    let root = crate::registry::conduit_dir()?.join("backups");
    if client_id.len() <= 200 {
        return Some(root.join(client_id));
    }
    let bounded = root.join(bounded_backup_component(client_id));
    let legacy = root.join(client_id);
    if !bounded.exists() && client_id.len() <= 255 && legacy.is_dir() {
        Some(legacy)
    } else {
        Some(bounded)
    }
}

fn epoch_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Largest client config we'll read into memory or back up. Most MCP client configs
/// are a few KB, but whole-app-state files legitimately grow large - notably Claude
/// Code's `~/.claude.json`, which stores project/session history and routinely reaches
/// tens of MB for active users. An 8 MB cap hard-blocked those users from ever
/// connecting Claude Code through the gateway (install errored on the read), so the
/// bound is 64 MB: generous enough for real whole-app-state files while still capping
/// memory. The device/FIFO/directory case is handled separately by the `is_file`
/// check, so this only guards against an abnormally huge regular file.
pub(crate) const MAX_CONFIG_BYTES: u64 = 64 * 1024 * 1024;

/// The larger bound a Disconnect reads under. A whole-app-state file such as
/// `~/.claude.json` can outgrow [`MAX_CONFIG_BYTES`], and refusing it would leave
/// Toolport's entry in that client with no way to take it out. Reading, parsing,
/// re-serializing, and backing up a file at this bound can spike peak memory to a
/// few gigabytes, so it stays bounded and scoped strictly to Disconnect.
pub(crate) const MAX_DISCONNECT_CONFIG_BYTES: u64 = 512 * 1024 * 1024;

thread_local! {
    static DISCONNECT_READS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The size limit for client config reads on this thread: the larger
/// Disconnect bound inside [`with_disconnect_read_limit`], else
/// [`MAX_CONFIG_BYTES`].
pub(crate) fn config_read_limit() -> u64 {
    if DISCONNECT_READS.with(std::cell::Cell::get) {
        MAX_DISCONNECT_CONFIG_BYTES
    } else {
        MAX_CONFIG_BYTES
    }
}

/// Run a Disconnect with the larger read bound, on this thread only.
pub(crate) fn with_disconnect_read_limit<T>(run: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            DISCONNECT_READS.with(|slot| slot.set(self.0));
        }
    }
    let _reset = Reset(DISCONNECT_READS.with(|slot| slot.replace(true)));
    run()
}

/// Read authenticated, byte-exact rollback data bound to this client config.
pub(crate) fn read_client_backup(path: &Path, source: &Path) -> Result<String, String> {
    backup_storage::read_exact(path, source)
}

/// Read a client config to a string, refusing anything that isn't a regular file
/// (after following symlinks, so a benign symlinked dotfile still works but a
/// link to a device/FIFO/directory does not) and capping the size. Returns the
/// same `Result<String, String>` shape as a plain read, so callers are otherwise
/// unchanged. A missing file is an error here; callers that tolerate that already
/// guard with `mutation::exists(&path)` or treat the `Err` arm as "no config".
fn read_config_file(path: &Path) -> Result<String, String> {
    if let Some(text) = mutation::read(path) {
        return text.ok_or_else(|| format!("{} does not exist", path.display()));
    }
    read_config_file_disk(path)
}

/// A copy in `<data dir>/backups/<client>/`, never a user config that merely
/// sits under some other folder named `backups`.
fn is_toolport_backup(path: &Path) -> bool {
    let Some(parent) = path.parent().and_then(Path::parent) else {
        return false;
    };
    if parent.file_name().is_none_or(|name| name != "backups") {
        return false;
    }
    let Some(root) = crate::registry::conduit_dir().map(|dir| dir.join("backups")) else {
        return false;
    };
    let canonical = |dir: &Path| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.into());
    canonical(parent) == canonical(&root)
}

/// An operating system error ("Permission denied (os error 13)") names no file, so say
/// which config it was about. Toolport's own messages are left as they are.
pub(crate) fn name_file_in_error(path: &Path, error: String) -> String {
    if !error.contains("(os error") {
        return error;
    }
    let shown = home()
        .and_then(|home| {
            path.strip_prefix(&home)
                .ok()
                .map(|rest| format!("~/{}", rest.display()))
        })
        .unwrap_or_else(|| path.display().to_string());
    if !error.contains(&shown) && !error.contains(&*path.to_string_lossy()) {
        format!("{shown}: {error}")
    } else {
        error
    }
}

fn read_config_file_disk(path: &Path) -> Result<String, String> {
    read_config_file_unnamed(path).map_err(|error| name_file_in_error(path, error))
}

fn read_config_file_unnamed(path: &Path) -> Result<String, String> {
    // `metadata` follows symlinks, so this reflects the real target's type/size.
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!(
            "{} is not a regular file (refusing to read a device, FIFO, or directory)",
            path.display()
        ));
    }
    let limit = config_read_limit();
    if meta.len() > limit {
        return Err(format!(
            "{} is {} bytes, larger than the {limit}-byte config limit",
            path.display(),
            meta.len(),
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if is_toolport_backup(path) {
        backup_storage::decode(&text)
    } else {
        Ok(text)
    }
}

/// Copy a client's config to a timestamped backup. No-op (Ok(None)) if it doesn't
/// exist yet, or if it isn't a regular file / is over the size cap (we won't copy
/// a device or a huge file into the backup dir).
/// Back up a client file before another module edits it (skills inventory switches).
pub(crate) fn backup_config(client_id: &str, path: &Path) -> Result<Option<PathBuf>, String> {
    backup_file(client_id, path)
}

/// Rewrite one top-level key of a JSON/JSONC client file, keeping comments and formatting.
pub(crate) fn rewrite_json_key(
    original: &str,
    key: &str,
    new_value: &serde_json::Value,
) -> Result<String, String> {
    rewrite_json_key_preserving(original, key, new_value)
}

fn backup_file(client_id: &str, path: &Path) -> Result<Option<PathBuf>, String> {
    let name = path
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("config");
    backup_file_named(client_id, path, name)
}

fn secure_backup_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    backup_permissions::secure(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn backup_file_named(
    client_id: &str,
    path: &Path,
    backup_name: &str,
) -> Result<Option<PathBuf>, String> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() <= config_read_limit() => {}
        // Genuinely missing: nothing to back up yet, and the caller may create
        // the file from scratch. Special file or oversized: deliberately nothing
        // safe to back up (kept from the original behaviour).
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // A stat that failed for any other reason (permission, network share,
        // transient I/O) must NOT read as "no file here": the caller would then
        // treat the config as absent, start from an empty document, and overwrite
        // the user's real file with no backup to recover it.
        Err(e) => {
            return Err(format!(
                "could not stat {} before backing it up: {e}",
                path.display()
            ))
        }
    }
    let dir = backup_dir(client_id).ok_or("Could not resolve backup dir")?;
    secure_backup_dir(&dir)?;
    let mut stamp = epoch_millis();
    let dest = loop {
        let candidate = dir.join(format!("{stamp}-{backup_name}"));
        if !candidate.exists() {
            break candidate;
        }
        stamp += 1;
    };
    let encoded = backup_storage::encode_backup(
        &dest,
        &read_config_file(path)?,
        mutation::is_disconnecting(),
        path,
    )?;
    if let Err(error) = crate::registry::atomic_write(&dest, &encoded) {
        // The vault entries it sealed belong to no file: release them.
        if let Err(release) = backup_storage::release_encoded(&dest, &encoded) {
            eprintln!("toolport: unwritten client backup entries left for cleanup: {release}");
        }
        return Err(error);
    }
    if !attempt::created(&dest, &dir, backup_name) {
        prune_backups(&dir, backup_name);
    }
    Ok(Some(dest))
}

/// A Disconnect try that may be refused for a locked keyring and then asked
/// again after one unlock. While a try runs, the backups it writes are
/// recorded and older generations are not pruned yet, so a refused try can be
/// undone exactly: remove what it created, and nothing old was lost.
pub(crate) mod attempt {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    pub(crate) struct Attempt {
        created: Vec<PathBuf>,
        prunes: Vec<(PathBuf, String)>,
    }

    thread_local! {
        static CURRENT: RefCell<Option<Attempt>> = const { RefCell::new(None) };
    }

    /// Run `f` as a recorded try.
    pub(crate) fn recorded<T>(f: impl FnOnce() -> T) -> (T, Attempt) {
        struct Take;
        impl Drop for Take {
            fn drop(&mut self) {
                CURRENT.with(|slot| slot.borrow_mut().take());
            }
        }
        CURRENT.with(|slot| *slot.borrow_mut() = Some(Attempt::default()));
        let take = Take;
        let value = f();
        let attempt = CURRENT
            .with(|slot| slot.borrow_mut().take())
            .unwrap_or_default();
        drop(take);
        (value, attempt)
    }

    /// Inside a recorded try, note a backup it wrote; true when its pruning
    /// waits for the try to finish.
    pub(super) fn created(path: &Path, dir: &Path, name: &str) -> bool {
        CURRENT.with(|slot| {
            slot.borrow_mut().as_mut().is_some_and(|attempt| {
                attempt.created.push(path.to_path_buf());
                attempt.prunes.push((dir.to_path_buf(), name.to_string()));
                true
            })
        })
    }

    impl Attempt {
        /// The try went through: prune as it would have.
        pub(crate) fn keep(self) {
            for (dir, name) in self.prunes {
                super::prune_backups(&dir, &name);
            }
        }

        /// The try was refused before it changed the client config or the
        /// registry: remove exactly the backups it wrote, under the client
        /// config lock.
        pub(crate) fn undo(self) -> Result<(), String> {
            if self.created.is_empty() {
                return Ok(());
            }
            let data = crate::registry::conduit_dir().ok_or("Could not resolve data dir")?;
            let _lock = crate::registry::lock_at(&data.join("client-config-mutation"))?;
            for path in self.created {
                // The file goes first, then the vault entries its text named:
                // a file that cannot be removed keeps everything it refers to.
                // One that cannot be read stays too, so a later cleanup can
                // still release what it names.
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => Some(text),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(format!("Could not read {}: {error}", path.display()))
                    }
                };
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("Could not remove {}: {error}", path.display()))
                    }
                }
                if let Some(text) = text {
                    if let Err(error) = super::backup_storage::release_encoded(&path, &text) {
                        eprintln!(
                            "toolport: entries of undone backup {} left for cleanup: {error}",
                            path.display()
                        );
                    }
                }
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A backup that cannot be read is kept, with its vault entries, and
        /// the error is reported; one already gone is fine.
        #[test]
        fn undo_keeps_a_backup_it_cannot_read() {
            let _data = crate::registry::DataDirTestEnv::new("attempt-undo-unreadable");
            let dir = crate::registry::conduit_dir()
                .unwrap()
                .join("backups/cursor");
            // Unreadable as text for any user, root included: a folder.
            let path = dir.join("1-mcp.json");
            std::fs::create_dir_all(&path).unwrap();
            let attempt = Attempt {
                created: vec![path.clone(), dir.join("2-gone.json")],
                prunes: Vec::new(),
            };
            let refused = attempt.undo();
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.contains("Could not read")),
                "{refused:?}"
            );
            assert!(path.exists(), "an unreadable backup is kept");
            std::fs::remove_dir(&path).unwrap();
            std::fs::write(&path, "{}").unwrap();
            let attempt = Attempt {
                created: vec![dir.join("2-gone.json"), path.clone()],
                prunes: Vec::new(),
            };
            attempt.undo().unwrap();
            assert!(!path.exists());
        }
    }
}

/// Secondary Claude configs all share the `.claude.json` basename and client id.
/// Give each full path a stable backup identity so profiles cannot overwrite or prune
/// one another's recovery copies.
fn backup_secondary_claude_file(path: &Path) -> Result<Option<PathBuf>, String> {
    backup_file_named("claude-code", path, &secondary_claude_backup_name(path))
}

fn secondary_claude_backup_name(path: &Path) -> String {
    let digest = crate::registry::sha256_hex(&path.to_string_lossy());
    format!("claude-{}.json", &digest[..16])
}

/// How many backup generations to keep per client config file. Matches the
/// registry's `BACKUP_GENERATIONS` so both stores bound recovery depth the same way.
const CONFIG_BACKUP_GENERATIONS: usize = 5;

/// Drop all but the newest [`CONFIG_BACKUP_GENERATIONS`] backups of one config file
/// (SOU-433).
///
/// These copies are not inert: a Shared HTTP client's config carries a live
/// `Authorization: Bearer <token>`, and since #503 that bearer is the one the client
/// actually sends. Repoint runs on every launch, so an unpruned directory accumulated
/// working credentials indefinitely, and the Shared HTTP bearer revocation on Disconnect
/// (which exists precisely so "a leftover backup" cannot keep authenticating) only covers Disconnect.
/// Bounding the count bounds how long a rotated-away token survives on disk.
///
/// Best-effort: a failure here must never fail the write the backup was protecting.
/// Names are `<millis>-<file name>`. Age order comes from parsing that prefix as a
/// number, not from sorting the names: lexical order only equals age order while every
/// stamp is the same width, so a short prefix (a clock that read near the epoch, or any
/// future change to the stamp format) would sort as "oldest" and get deleted first
/// regardless of when it was written.
fn prune_backups(dir: &Path, name: &str) {
    let suffix = format!("-{name}");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut mine: Vec<(u128, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter_map(|p| {
            let stamp = p
                .file_name()
                .and_then(|f| f.to_str())
                .and_then(|f| f.strip_suffix(&suffix))
                // Timestamp prefix only, so backups of `config.yaml` never prune
                // backups of some other `<x>-config.yaml` in the same directory.
                .filter(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()))
                // An unparseable stamp means a name we do not own the format of; skip
                // it rather than guess its age.
                .and_then(|stamp| stamp.parse::<u128>().ok())?;
            Some((stamp, p))
        })
        .collect();
    if mine.len() <= CONFIG_BACKUP_GENERATIONS {
        return;
    }
    mine.sort_by_key(|(stamp, _)| *stamp);
    let excess = mine.len() - CONFIG_BACKUP_GENERATIONS;
    for (_, stale) in mine.into_iter().take(excess) {
        if backup_storage::release(&stale).is_ok() {
            let _ = std::fs::remove_file(stale);
        }
    }
}

fn entry_to_json(entry: &ServerEntry) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(cmd) = &entry.command {
        map.insert("command".into(), serde_json::Value::String(cmd.clone()));
        // A stdio server always carries `args`, even empty: some clients (e.g. Jan)
        // reject an entry whose `args` key is missing ("failed to extract command args").
        map.insert(
            "args".into(),
            serde_json::Value::Array(
                entry
                    .args
                    .iter()
                    .map(|a| serde_json::Value::String(a.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(url) = &entry.url {
        map.insert("url".into(), serde_json::Value::String(url.clone()));
        // Native remote (VS Code `servers`, etc.): clients send HTTP headers, not
        // process env. Writing Authorization under `env` leaves the token on disk
        // but never on the wire (WS3-3). Prefer `headers` + a type hint.
        if entry.command.is_none() {
            let type_hint = if entry.transport.eq_ignore_ascii_case("sse") {
                "sse"
            } else {
                "http"
            };
            map.insert("type".into(), serde_json::Value::String(type_hint.into()));
        }
    }
    let kv: serde_json::Map<String, serde_json::Value> = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value
                .as_ref()
                .map(|v| (e.key.clone(), serde_json::Value::String(v.clone())))
        })
        .collect();
    if !kv.is_empty() {
        // Remote → headers (sent). Stdio → env (subprocess). Qwen remaps headers
        // further (httpUrl) in entry_to_qwen_json.
        let key = if entry.command.is_none() && entry.url.is_some() {
            "headers"
        } else {
            "env"
        };
        map.insert(key.into(), serde_json::Value::Object(kv));
    }
    serde_json::Value::Object(map)
}

/// [`entry_to_json`] with `"type": "stdio"` on a local command. VS Code requires
/// `type` on every `servers` entry and Cursor documents it as required; remote
/// entries already carry `http`/`sse`.
fn entry_to_typed_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    if entry.command.is_some() {
        if let Some(fields) = value.as_object_mut() {
            fields.insert("type".into(), serde_json::Value::String("stdio".into()));
        }
    }
    value
}

/// [`entry_to_json`] with `"type": "local"` on a local command. Every GitHub
/// Copilot CLI example carries it and newer releases expect it.
fn entry_to_copilot_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    if entry.command.is_some() {
        if let Some(fields) = value.as_object_mut() {
            fields.insert("type".into(), serde_json::Value::String("local".into()));
        }
    }
    value
}

/// Fields a format requires that an older Toolport entry may lack, as
/// `(field, value)` to add: `type` on a local command for VS Code and Cursor
/// (`stdio`) and GitHub Copilot CLI (`local`). A field the entry already has,
/// whatever its value, is never touched.
fn missing_required_fields(
    format: Format,
    entry: &serde_json::Value,
) -> Vec<(&'static str, serde_json::Value)> {
    let local_without_type = entry
        .get("command")
        .is_some_and(serde_json::Value::is_string)
        && entry.get("type").is_none()
        && entry.get("url").is_none();
    match format {
        Format::JsonServers | Format::JsonCursorMcpServers if local_without_type => {
            vec![("type", serde_json::Value::String("stdio".into()))]
        }
        Format::JsonCopilotMcpServers if local_without_type => {
            vec![("type", serde_json::Value::String("local".into()))]
        }
        _ => Vec::new(),
    }
}

/// Add [`missing_required_fields`] to Toolport's own entry in place, keeping every
/// other byte the user may have edited. Returns whether the file changed.
fn backfill_required_fields(format: Format, path: &Path, name: &str) -> Result<bool, String> {
    let key = match format {
        Format::JsonServers => "servers",
        Format::JsonCursorMcpServers | Format::JsonCopilotMcpServers => "mcpServers",
        _ => return Ok(false),
    };
    let original = read_config_file(path)?;
    let mut root = read_existing_json(&original, true)?;
    let Some(entry) = root.get_mut(key).and_then(|servers| servers.get_mut(name)) else {
        return Ok(false);
    };
    let missing = missing_required_fields(format, entry);
    if missing.is_empty() {
        return Ok(false);
    }
    let fields = entry.as_object_mut().ok_or("Invalid gateway entry")?;
    for (field, value) in missing {
        fields.insert(field.into(), value);
    }
    atomic_write_json_config(path, Some(&original), &root, key)?;
    Ok(true)
}

/// Crush uses the standard command/args/env fields but requires an explicit
/// transport type on every entry.
fn entry_to_crush_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    value.as_object_mut().unwrap().insert(
        "type".into(),
        serde_json::Value::String(entry.transport.clone()),
    );
    value
}

fn entry_to_droid_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    value.as_object_mut().unwrap().insert(
        "type".into(),
        serde_json::Value::String(entry.transport.clone()),
    );
    value
}

fn entry_to_qwen_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    if entry.command.is_none() {
        let object = value.as_object_mut().unwrap();
        if entry.transport != "sse" {
            if let Some(url) = object.remove("url") {
                object.insert("httpUrl".into(), url);
            }
        }
        // entry_to_json already emits `headers` for remote; keep a remap of legacy
        // `env` so older call sites that stuffed auth into env still work.
        if let Some(env) = object.remove("env") {
            object.insert("headers".into(), env);
        }
        // Qwen does not use a `type` field on remote entries.
        object.remove("type");
    }
    value
}

/// Kimi Code treats a bare `url` entry as streamable HTTP and needs an explicit
/// `transport: "sse"` on legacy SSE endpoints; it ignores the `type` hint
/// `entry_to_json` emits, which would silently downgrade an SSE server to HTTP.
fn entry_to_kimi_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_json(entry);
    if entry.command.is_none() {
        let object = value.as_object_mut().unwrap();
        object.remove("type");
        if entry.transport.eq_ignore_ascii_case("sse") {
            object.insert("transport".into(), serde_json::Value::String("sse".into()));
        }
    }
    value
}

fn entry_to_opencode_json(entry: &ServerEntry) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("enabled".into(), serde_json::Value::Bool(true));

    if let Some(command) = &entry.command {
        map.insert("type".into(), serde_json::Value::String("local".into()));
        map.insert(
            "command".into(),
            serde_json::Value::Array(
                std::iter::once(command)
                    .chain(entry.args.iter())
                    .map(|part| serde_json::Value::String(part.clone()))
                    .collect(),
            ),
        );
    } else if let Some(url) = &entry.url {
        map.insert("type".into(), serde_json::Value::String("remote".into()));
        map.insert("url".into(), serde_json::Value::String(url.clone()));
    }

    let values: serde_json::Map<String, serde_json::Value> = entry
        .env
        .iter()
        .filter_map(|env| {
            env.value
                .as_ref()
                .map(|value| (env.key.clone(), serde_json::Value::String(value.clone())))
        })
        .collect();
    if !values.is_empty() {
        let key = if entry.command.is_some() {
            "environment"
        } else {
            "headers"
        };
        map.insert(key.into(), serde_json::Value::Object(values));
    }

    serde_json::Value::Object(map)
}

fn entry_to_toml(entry: &ServerEntry) -> toml::Value {
    let mut t = toml::map::Map::new();
    if let Some(cmd) = &entry.command {
        t.insert("command".into(), toml::Value::String(cmd.clone()));
    }
    if !entry.args.is_empty() {
        t.insert(
            "args".into(),
            toml::Value::Array(
                entry
                    .args
                    .iter()
                    .map(|a| toml::Value::String(a.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(url) = &entry.url {
        t.insert("url".into(), toml::Value::String(url.clone()));
    }
    let env: toml::map::Map<String, toml::Value> = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value
                .as_ref()
                .map(|v| (e.key.clone(), toml::Value::String(v.clone())))
        })
        .collect();
    if !env.is_empty() {
        t.insert("env".into(), toml::Value::Table(env));
    }
    toml::Value::Table(t)
}

/// Write a client's config atomically (temp file + rename) so a crash or full
/// disk mid-write can't leave it truncated or empty. Delegates to the shared
/// [`registry::atomic_write`], which uses a unique temp name so two writers to
/// the same config can't clobber each other.
fn atomic_write(path: &Path, contents: &str) -> Result<(), String> {
    let protected = if is_toolport_backup(path) {
        backup_storage::encode(path, contents)?
    } else {
        contents.to_string()
    };
    mutation::write(path, &protected)
}

/// Convert a `serde_json::Value` into a `jsonc-parser` CST input so we can splice
/// a rewritten value into an existing JSONC document without losing comments.
fn serde_to_cst_input(value: &serde_json::Value) -> jsonc_parser::cst::CstInputValue {
    use jsonc_parser::cst::CstInputValue;
    match value {
        serde_json::Value::Null => CstInputValue::Null,
        serde_json::Value::Bool(b) => CstInputValue::Bool(*b),
        serde_json::Value::Number(n) => CstInputValue::Number(n.to_string()),
        serde_json::Value::String(s) => CstInputValue::String(s.clone()),
        serde_json::Value::Array(items) => {
            CstInputValue::Array(items.iter().map(serde_to_cst_input).collect())
        }
        serde_json::Value::Object(map) => CstInputValue::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), serde_to_cst_input(v)))
                .collect(),
        ),
    }
}

/// Count how many times `key` appears as a top-level property name in a JSONC object.
fn count_top_level_key(obj: &jsonc_parser::cst::CstObject, key: &str) -> usize {
    obj.properties()
        .into_iter()
        .filter(|prop| {
            prop.name()
                .and_then(|n| n.decoded_value().ok())
                .map(|name| name == key)
                .unwrap_or(false)
        })
        .count()
}

/// Reject duplicate top-level occurrences of `key` in JSONC text.
///
/// Duplicate keys are ambiguous: `obj.get(key)` only rewrites the first, so a later
/// effective entry can stay stale. Callers must not fall back to pretty JSON when this
/// fails — the file must remain unchanged (#555 review).
fn reject_duplicate_top_level_key(original: &str, key: &str) -> Result<(), String> {
    use jsonc_parser::cst::CstRootNode;
    use jsonc_parser::ParseOptions;

    let root = CstRootNode::parse(original, &ParseOptions::default())
        .map_err(|e| diagnostics::jsonc(&e))?;
    let Some(obj) = root.object_value() else {
        return Ok(());
    };
    let n = count_top_level_key(&obj, key);
    if n > 1 {
        return Err(format!(
            "malformed config: top-level key '{key}' appears {n} times; refusing to write"
        ));
    }
    Ok(())
}

/// Rewrite a single top-level object property in `original` JSON/JSONC text,
/// preserving comments, trailing commas, and formatting of everything else.
/// Used so gateway install/write no longer strips user annotations (#555).
///
/// Fails if `key` appears more than once at the top level (ambiguous rewrite).
fn rewrite_json_key_preserving(
    original: &str,
    key: &str,
    new_value: &serde_json::Value,
) -> Result<String, String> {
    use jsonc_parser::cst::CstRootNode;
    use jsonc_parser::ParseOptions;

    let root = CstRootNode::parse(original, &ParseOptions::default())
        .map_err(|e| diagnostics::jsonc(&e))?;
    // Client configs we edit are always root objects. Non-objects fall through
    // to the pretty-print path via the caller.
    let Some(obj) = root.object_value() else {
        return Err("JSONC root is not an object".into());
    };
    let n = count_top_level_key(&obj, key);
    if n > 1 {
        return Err(format!(
            "malformed config: top-level key '{key}' appears {n} times; refusing to write"
        ));
    }
    let before = parse_json_value(original)?;
    if let Some(prop) = obj.get(key) {
        if let (Some(child), Some(before), Some(after)) = (
            prop.object_value(),
            before.get(key).and_then(serde_json::Value::as_object),
            new_value.as_object(),
        ) {
            patch_json_object(&child, before, after)?;
        } else {
            prop.set_value(serde_to_cst_input(new_value));
        }
    } else {
        obj.append(key, serde_to_cst_input(new_value));
    }
    Ok(root.to_string())
}

fn patch_json_object(
    object: &jsonc_parser::cst::CstObject,
    before: &serde_json::Map<String, serde_json::Value>,
    after: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let keys: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for key in keys {
        if before.get(key) == after.get(key) {
            continue;
        }
        if count_top_level_key(object, key) > 1 {
            return Err("Duplicate client config key; leaving it untouched".into());
        }
        match (object.get(key), after.get(key)) {
            (Some(property), None) => {
                property.remove();
            }
            (None, Some(value)) => {
                object.append(key, serde_to_cst_input(value));
            }
            (Some(property), Some(value)) => {
                if let (Some(child), Some(before), Some(after)) = (
                    property.object_value(),
                    before.get(key).and_then(serde_json::Value::as_object),
                    value.as_object(),
                ) {
                    patch_json_object(&child, before, after)?;
                } else {
                    property.set_value(serde_to_cst_input(value));
                }
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// Delete a single top-level property from `original` JSON/JSONC text, preserving
/// comments, trailing commas, and the formatting of everything else.
///
/// The counterpart to [`rewrite_json_key_preserving`], and needed for the same reason:
/// that function can only set or append, so a caller removing a managed key would
/// otherwise fall through to a pretty-print that silently strips the user's comments
/// from the whole file. Uninstalling a feature must not cost someone their annotations.
///
/// Removing a key that is not there is success, not an error: the outcome is what the
/// caller asked for.
fn remove_json_key_preserving(original: &str, key: &str) -> Result<String, String> {
    use jsonc_parser::cst::CstRootNode;
    use jsonc_parser::ParseOptions;

    let root = CstRootNode::parse(original, &ParseOptions::default())
        .map_err(|e| diagnostics::jsonc(&e))?;
    let Some(obj) = root.object_value() else {
        return Err("JSONC root is not an object".into());
    };
    let n = count_top_level_key(&obj, key);
    if n > 1 {
        return Err(format!(
            "malformed config: top-level key '{key}' appears {n} times; refusing to write"
        ));
    }
    if let Some(prop) = obj.get(key) {
        prop.remove();
    }
    Ok(root.to_string())
}

/// Serialize `root` for disk. When `original` is present, surgically rewrite
/// only `changed_key` via a JSONC CST so comments outside that key survive.
/// Falls back to `serde_json::to_string_pretty` for new/empty files or when the
/// CST rewrite cannot apply (keeps prior behavior for pure JSON / edge cases).
///
/// Duplicate top-level keys for `changed_key` are a hard error (no pretty fallback)
/// so the existing file is left untouched.
fn atomic_write_json_config(
    path: &Path,
    original: Option<&str>,
    root: &serde_json::Value,
    changed_key: &str,
) -> Result<(), String> {
    if mutation::strict_json(path) {
        if let Some(text) = original.filter(|text| !text.trim().is_empty()) {
            serde_json::from_str::<serde_json::Value>(
                text.strip_prefix('\u{feff}').unwrap_or(text),
            )
            .map_err(|_| {
                "Strict JSON config contains comments or trailing commas; leaving it untouched."
                    .to_string()
            })?;
        }
    }
    let output = render_json_config(original, root, changed_key)?;
    if mutation::strict_json(path) {
        serde_json::from_str::<serde_json::Value>(
            output.strip_prefix('\u{feff}').unwrap_or(&output),
        )
        .map_err(|_| {
            "Client writer produced non-strict JSON; leaving config untouched".to_string()
        })?;
    }
    atomic_write(path, &output)
}

/// The rendering half of [`atomic_write_json_config`], so a dry run can show the exact
/// bytes without writing them.
fn render_json_config(
    original: Option<&str>,
    root: &serde_json::Value,
    changed_key: &str,
) -> Result<String, String> {
    let bom = original.is_some_and(|text| text.starts_with('\u{feff}'));
    let original = original.map(|text| text.strip_prefix('\u{feff}').unwrap_or(text));
    let pretty = || serde_json::to_string_pretty(root).map_err(|e| e.to_string());

    let out = match (original, root.get(changed_key)) {
        (Some(src), Some(val)) if !src.trim().is_empty() => {
            // Hard-fail on duplicate target keys before any rewrite/fallback so the
            // file is never replaced with pretty JSON that drops one of the entries.
            // Pre-check (not error-string matching) so jsonc-parser message rewords
            // cannot silently re-enable the pretty fallback (#592 review).
            reject_duplicate_top_level_key(src, changed_key)?;
            rewrite_json_key_preserving(src, changed_key, val)?
        }
        _ => pretty()?,
    };
    Ok(if bom { format!("\u{feff}{out}") } else { out })
}

/// Convert a `toml::Value` into a `toml_edit::Item` so we can splice a rewritten
/// `mcp_servers` table into an existing DocumentMut without losing comments on
/// every other key (SBS-884).
fn toml_value_to_item(value: &toml::Value) -> toml_edit::Item {
    use toml_edit::{Item, Table};
    match value {
        toml::Value::Table(map) => {
            let mut table = Table::new();
            for (k, v) in map {
                table.insert(k, toml_value_to_item(v));
            }
            Item::Table(table)
        }
        other => Item::Value(toml_value_to_edit_value(other)),
    }
}

/// Value-level counterpart of [`toml_value_to_item`]. A nested table inside an
/// array has to become an inline table: a standard `Item::Table` is not an
/// `Item::Value`, so an array-of-tables would otherwise be dropped silently.
fn toml_value_to_edit_value(value: &toml::Value) -> toml_edit::Value {
    use toml_edit::{Array, InlineTable, Value};
    match value {
        toml::Value::String(s) => Value::from(s.as_str()),
        toml::Value::Integer(i) => Value::from(*i),
        toml::Value::Float(f) => Value::from(*f),
        toml::Value::Boolean(b) => Value::from(*b),
        toml::Value::Datetime(dt) => match dt.to_string().parse::<toml_edit::Datetime>() {
            Ok(parsed) => Value::from(parsed),
            Err(_) => Value::from(dt.to_string()),
        },
        toml::Value::Array(items) => {
            let mut array = Array::new();
            for item in items {
                array.push(toml_value_to_edit_value(item));
            }
            Value::Array(array)
        }
        toml::Value::Table(map) => {
            let mut inline = InlineTable::new();
            for (k, v) in map {
                inline.insert(k, toml_value_to_edit_value(v));
            }
            Value::InlineTable(inline)
        }
    }
}

/// Load a TOML config as a comment-preserving DocumentMut. An unparseable
/// non-empty file is an error (same fail-closed contract as `read_existing_toml`)
/// so we never replace Codex/Grok `config.toml` with a pretty-printed stub.
fn load_toml_document(path: &Path) -> Result<toml_edit::DocumentMut, String> {
    if !mutation::exists(path) {
        return Ok(toml_edit::DocumentMut::new());
    }
    let content = read_config_file(path)?;
    // Keep the toml 0.8 parse as the public error gate so existing tests and
    // callers still see "Could not parse the existing config".
    read_existing_toml(&content)?;
    if content.trim().is_empty() {
        return Ok(toml_edit::DocumentMut::new());
    }
    content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e: toml_edit::TomlError| {
            diagnostics::at(path, diagnostics::offset("TOML", &content, e.span()))
        })
}

/// Guarantee `item` is a standard table. Inline tables and non-table values
/// (a corrupt-but-parseable `mcp_servers = "..."`) become an empty table, matching
/// the previous `toml::Value` path that replaced a non-table with `Table::new()`.
fn ensure_toml_table(item: &mut toml_edit::Item) -> &mut toml_edit::Table {
    use toml_edit::{Item, Table};
    if item.as_table().is_some() {
        return item.as_table_mut().unwrap();
    }
    let converted = item.as_inline_table().map(|inline| {
        let mut table = Table::new();
        for (k, val) in inline.iter() {
            table.insert(k, Item::Value(val.clone()));
        }
        table
    });
    *item = Item::Table(converted.unwrap_or_default());
    item.as_table_mut().unwrap()
}

fn toml_mcp_servers_mut(doc: &mut toml_edit::DocumentMut) -> &mut toml_edit::Table {
    toml_preservation::expand_container(doc);
    ensure_toml_table(&mut doc["mcp_servers"])
}

/// Does the document already carry an explicit `[mcp_servers]` header with a
/// `#` comment on it? An implicit table emits no header line, so making the
/// table implicit would throw that comment away, the exact loss this path exists
/// to prevent (SBS-884). Files with a bare header keep the old collapsed
/// `[mcp_servers.name]` shape.
fn toml_keeps_servers_header(doc: &toml_edit::DocumentMut) -> bool {
    if doc
        .get("mcp_servers")
        .is_some_and(|item| item.is_inline_table())
    {
        return doc
            .as_table()
            .key("mcp_servers")
            .and_then(|key| key.leaf_decor().prefix())
            .and_then(|raw| raw.as_str())
            .is_some_and(|prefix| prefix.contains('#'));
    }
    let Some(table) = doc.get("mcp_servers").and_then(|item| item.as_table()) else {
        return false;
    };
    if table.is_implicit() {
        return false;
    }
    let decor = table.decor();
    [decor.prefix(), decor.suffix()]
        .into_iter()
        .flatten()
        .filter_map(|raw| raw.as_str())
        .any(|text| text.contains('#'))
}

/// Line-scan state for locating top-level YAML mapping keys without expanding
/// anchors or dropping comments outside the rewritten node (SBS-884).
#[derive(Default)]
struct YamlLineState {
    in_double: bool,
    in_single: bool,
    escape: bool,
    flow_depth: i32,
    /// Indent of the key that opened a `|` / `>` block scalar. Lines indented
    /// further belong to the scalar, so a nested `extensions:` must not look
    /// like a top-level key.
    block_scalar_indent: Option<usize>,
}

/// Byte length of a line's YAML indentation.
///
/// Bytes, not characters, because callers use the result as a slice index.
/// `char::is_whitespace` also matches multi-byte whitespace such as U+00A0 and
/// U+3000, so a character count is smaller than the byte offset of the first
/// content byte and the slice lands mid-character (panic). Only space and tab
/// count: YAML indents with spaces, and everything else is content.
fn yaml_leading_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count()
}

fn yaml_is_doc_marker(line: &str) -> bool {
    let t = line.trim_end();
    t == "---"
        || t == "..."
        || t.starts_with("--- ")
        || t.starts_with("---\t")
        || t.starts_with("---#")
        || t.starts_with("... ")
        || t.starts_with("...\t")
        || t.starts_with("...#")
}

fn yaml_is_seq_item(line: &str) -> bool {
    let t = line.trim_start();
    t == "-"
        || t.starts_with("- ")
        || t.starts_with("-\t")
        || t.starts_with("-[")
        || t.starts_with("-{")
}

fn yaml_is_block_scalar_header(s: &str) -> bool {
    let b = s.as_bytes();
    if !matches!(b.first(), Some(b'|' | b'>')) {
        return false;
    }
    let mut i = 1;
    while i < b.len() && matches!(b[i], b'+' | b'-' | b'0'..=b'9') {
        i += 1;
    }
    i == b.len() || b[i].is_ascii_whitespace() || b[i] == b'#'
}

/// Skip YAML `&anchor`, `*alias`, and `!tag` prefixes that can sit between `:`
/// and the real value (`key: &foo |`, `key: !!str bar`).
fn yaml_skip_value_prefixes(s: &str) -> &str {
    let mut rest = s.trim_start();
    loop {
        if rest.starts_with('&') || rest.starts_with('*') || rest.starts_with('!') {
            let token_end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || c == '#'
                        || c == ','
                        || c == '{'
                        || c == '['
                        || c == '}'
                        || c == ']'
                })
                .unwrap_or(rest.len());
            if token_end == 0 {
                return rest;
            }
            rest = rest[token_end..].trim_start();
            continue;
        }
        return rest;
    }
}

/// The `&anchor` token defined on a value, if any (`key: &exts`, `key: !!map &exts`).
/// Returned with its `&` so a rewrite can re-emit it verbatim.
fn yaml_value_anchor(s: &str) -> Option<&str> {
    let mut rest = s.trim_start();
    loop {
        if !rest.starts_with('&') && !rest.starts_with('!') {
            return None;
        }
        let token_end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || c == '#'
                    || c == ','
                    || c == '{'
                    || c == '['
                    || c == '}'
                    || c == ']'
            })
            .unwrap_or(rest.len());
        if token_end <= 1 {
            return None;
        }
        let token = &rest[..token_end];
        if token.starts_with('&') {
            return Some(token);
        }
        rest = rest[token_end..].trim_start();
    }
}

fn yaml_scan_chars(state: &mut YamlLineState, text: &str) {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if state.in_double {
            if state.escape {
                state.escape = false;
            } else if c == '\\' {
                state.escape = true;
            } else if c == '"' {
                state.in_double = false;
            }
            i += 1;
            continue;
        }
        if state.in_single {
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                state.in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '#' {
            break;
        }
        if c == '"' {
            state.in_double = true;
            i += 1;
            continue;
        }
        if c == '\'' {
            state.in_single = true;
            i += 1;
            continue;
        }
        if c == '{' || c == '[' {
            state.flow_depth += 1;
            i += 1;
            continue;
        }
        if (c == '}' || c == ']') && state.flow_depth > 0 {
            state.flow_depth -= 1;
            i += 1;
            continue;
        }
        i += 1;
    }
}

fn yaml_scan_after_colon(state: &mut YamlLineState, rest: &str, key_indent: usize) {
    let rest = yaml_skip_value_prefixes(rest);
    if yaml_is_block_scalar_header(rest) {
        state.block_scalar_indent = Some(key_indent);
        return;
    }
    yaml_scan_chars(state, rest);
}

fn yaml_unquote_double(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Split a YAML mapping line into (unquoted key, text after `:`). Returns
/// `None` for comments, document markers, and sequence items.
fn split_yaml_mapping_key(line: &str) -> Option<(String, &str)> {
    let line = line.trim_end_matches(['\n', '\r']);
    if line.is_empty()
        || line.starts_with('#')
        || yaml_is_doc_marker(line)
        || yaml_is_seq_item(line)
    {
        return None;
    }
    let bytes = line.as_bytes();
    if bytes.first() == Some(&b'"') {
        let mut i = 1;
        let mut escape = false;
        while i < bytes.len() {
            if escape {
                escape = false;
                i += 1;
                continue;
            }
            if bytes[i] == b'\\' {
                escape = true;
                i += 1;
                continue;
            }
            if bytes[i] == b'"' {
                let key = yaml_unquote_double(&line[1..i]);
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    return Some((key, &line[j + 1..]));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    if bytes.first() == Some(&b'\'') {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                let key = line[1..i].replace("''", "'");
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    return Some((key, &line[j + 1..]));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let after = i + 1;
            if after == bytes.len() || bytes[after].is_ascii_whitespace() || bytes[after] == b'#' {
                let key = line[..i].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key.to_string(), &line[after..]));
            }
        }
        i += 1;
    }
    None
}

/// Locate each top-level block-mapping key and the byte span of its value.
/// Column-0 comments, `---` markers, and keys inside `|`/`>` scalars are not keys.
fn top_level_yaml_key_spans(src: &str) -> Vec<(String, usize, usize)> {
    let (bom_len, src) = match src.strip_prefix('\u{feff}') {
        Some(rest) => ('\u{feff}'.len_utf8(), rest),
        None => (0, src),
    };
    let mut spans = Vec::new();
    let mut state = YamlLineState::default();
    let mut current: Option<(String, usize)> = None;
    let mut last_value_end = 0usize;
    let mut offset = 0usize;
    for line in src.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let line_end = offset;
        let stripped = line.trim_end_matches(['\n', '\r']);
        let indent = yaml_leading_indent(stripped);
        let content = &stripped[indent.min(stripped.len())..];
        let at_col0 = indent == 0 && !content.is_empty();

        if let Some(parent_indent) = state.block_scalar_indent {
            if !content.is_empty() && indent <= parent_indent {
                state.block_scalar_indent = None;
            } else {
                last_value_end = line_end;
                continue;
            }
        }

        if state.in_double || state.in_single || state.flow_depth > 0 {
            yaml_scan_chars(&mut state, stripped);
            last_value_end = line_end;
            continue;
        }

        if content.is_empty() {
            continue;
        }

        if at_col0 && content.starts_with('#') {
            if let Some((k, start)) = current.take() {
                spans.push((k, start, last_value_end.max(start)));
            }
            continue;
        }
        if at_col0 && yaml_is_doc_marker(content) {
            if let Some((k, start)) = current.take() {
                spans.push((k, start, last_value_end.max(start)));
            }
            continue;
        }
        if at_col0 {
            if let Some((key, rest)) = split_yaml_mapping_key(content) {
                if let Some((k, start)) = current.take() {
                    spans.push((k, start, last_value_end.max(start)));
                }
                current = Some((key, line_start));
                last_value_end = line_end;
                yaml_scan_after_colon(&mut state, rest, 0);
                continue;
            }
            if yaml_is_seq_item(content) {
                last_value_end = line_end;
                yaml_scan_chars(&mut state, stripped);
                continue;
            }
        }

        last_value_end = line_end;
        if let Some((_, rest)) = split_yaml_mapping_key(content) {
            yaml_scan_after_colon(&mut state, rest, indent);
        } else {
            yaml_scan_chars(&mut state, stripped);
        }
    }
    if let Some((k, start)) = current {
        spans.push((k, start, last_value_end.max(start)));
    }
    spans
        .into_iter()
        .map(|(k, start, end)| (k, start + bom_len, end + bom_len))
        .collect()
}

fn count_top_level_yaml_key(src: &str, key: &str) -> usize {
    top_level_yaml_key_spans(src)
        .into_iter()
        .filter(|(k, _, _)| k == key)
        .count()
}

/// Reject duplicate top-level occurrences of `key` in YAML text.
///
/// Duplicate keys are ambiguous: a span rewrite only replaces the first, so a
/// later effective entry can stay stale. Callers must not fall back to
/// `serde_yaml::to_string` when this fails — the file must remain unchanged
/// (SBS-884, matching #555).
fn reject_duplicate_top_level_yaml_key(original: &str, key: &str) -> Result<(), String> {
    let n = count_top_level_yaml_key(original, key);
    if n > 1 {
        return Err(format!(
            "malformed config: top-level key '{key}' appears {n} times; refusing to write"
        ));
    }
    Ok(())
}

/// Indentation the replacement block should give the key's children, taken from
/// the node already in the file so a 4-space config does not get one node
/// reformatted to serde_yaml's 2 spaces (SBS-884 review). `span` is the existing
/// text of the key, first line included. Levels below the first keep
/// serde_yaml's own step: re-indenting emitted text per level would break
/// sequence-item alignment and block-scalar content.
fn yaml_child_indent(span: &str) -> String {
    const DEFAULT: &str = "  ";
    for line in span.split_inclusive('\n').skip(1) {
        let stripped = line.trim_end_matches(['\n', '\r']);
        let indent = yaml_leading_indent(stripped);
        let content = &stripped[indent..];
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let ws = &stripped[..indent];
        // A tab never indents valid YAML, and a 0-indent child is a sequence
        // written at the parent's column, which a mapping cannot reuse.
        if (1..=8).contains(&ws.len()) && ws.bytes().all(|b| b == b' ') {
            return ws.to_string();
        }
        break;
    }
    DEFAULT.to_string()
}

/// Render `key: <value>` as a YAML block (mapping/sequence nested under the key).
/// `anchor` is re-emitted on the key line when the key being replaced defined one.
fn format_yaml_key_block(
    key: &str,
    value: &serde_yaml::Value,
    anchor: Option<&str>,
    indent: &str,
) -> Result<String, String> {
    let head = match anchor {
        Some(anchor) => format!("{key}: {anchor}"),
        None => format!("{key}:"),
    };
    match value {
        serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_) => {
            let body = serde_yaml::to_string(value).map_err(|e| e.to_string())?;
            let body = body.trim_end_matches('\n');
            if body.is_empty() || body == "{}" || body == "[]" {
                return Ok(format!("{head} {body}\n"));
            }
            let mut out = format!("{head}\n");
            for line in body.lines() {
                if line.is_empty() {
                    out.push('\n');
                } else {
                    out.push_str(indent);
                    out.push_str(line);
                    out.push('\n');
                }
            }
            Ok(out)
        }
        serde_yaml::Value::Null => Ok(format!("{head} null\n")),
        other => {
            let body = serde_yaml::to_string(other).map_err(|e| e.to_string())?;
            Ok(format!("{head} {}\n", body.trim()))
        }
    }
}

// Keep unchanged server nodes verbatim, including comments inside their maps.
fn patch_yaml_map(
    span: &str,
    before: &serde_yaml::Mapping,
    after: &serde_yaml::Mapping,
) -> Result<Option<String>, String> {
    if after.is_empty() {
        return Ok(None);
    }
    let Some((header, body)) = span.split_once('\n') else {
        return Ok(None);
    };
    let Some((_, rest)) = split_yaml_mapping_key(header.trim_end_matches('\r')) else {
        return Ok(None);
    };
    if !rest.trim().is_empty() && !rest.trim().starts_with('#') && !rest.trim().starts_with('&') {
        return Ok(None);
    }
    let indent = yaml_child_indent(span);
    let mut body = body
        .split_inclusive('\n')
        .map(|line| line.strip_prefix(&indent).unwrap_or(line))
        .collect::<String>();
    let spans = top_level_yaml_key_spans(&body);
    if spans.len() != before.len() {
        return Ok(None);
    }
    for (name, start, end) in spans.into_iter().rev() {
        let key = serde_yaml::Value::String(name);
        if before.get(&key) == after.get(&key) {
            continue;
        }
        let replacement = match after.get(&key) {
            Some(value) => serde_yaml::to_string(&serde_yaml::Value::Mapping(
                [(key, value.clone())].into_iter().collect(),
            ))
            .map_err(|e| e.to_string())?,
            None => String::new(),
        };
        body.replace_range(start..end, &replacement);
    }
    for (key, value) in after {
        if before.contains_key(key) {
            continue;
        }
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(
            &serde_yaml::to_string(&serde_yaml::Value::Mapping(
                [(key.clone(), value.clone())].into_iter().collect(),
            ))
            .map_err(|e| e.to_string())?,
        );
    }
    let mut output = format!("{header}\n");
    if after.is_empty() {
        output = format!("{} {{}}\n", header.trim_end_matches('\r'));
    } else {
        for line in body.split_inclusive('\n') {
            if !line.trim().is_empty() {
                output.push_str(&indent);
            }
            output.push_str(line);
        }
    }
    Ok(Some(output))
}

// Keep unchanged Continue list items verbatim, including native annotations.
fn yaml_list_indent(span: &str) -> Option<String> {
    for line in span.split_inclusive('\n').skip(1) {
        let content = line.trim_start();
        if content.trim().is_empty() || content.starts_with('#') {
            continue;
        }
        if content.starts_with("- ") || content.trim_end() == "-" {
            return Some(line[..line.len() - content.len()].to_string());
        }
        break;
    }
    None
}

fn yaml_list_nodes(span: &str, values: &[serde_yaml::Value]) -> Option<(String, Vec<String>)> {
    let (_, body) = span.split_once('\n')?;
    let indent = yaml_list_indent(span)?;
    let body = body
        .split_inclusive('\n')
        .map(|line| line.strip_prefix(&indent).unwrap_or(line))
        .collect::<String>();
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if line.starts_with("- ") || line.trim_end() == "-" {
            starts.push(offset);
        }
        offset += line.len();
    }
    if starts.len() != values.len() {
        return None;
    }
    let prefix = body[..starts.first().copied().unwrap_or(body.len())].to_string();
    let mut nodes = Vec::new();
    for (index, start) in starts.iter().enumerate() {
        nodes.push(body[*start..starts.get(index + 1).copied().unwrap_or(body.len())].to_string());
    }
    Some((prefix, nodes))
}

fn patch_yaml_list(
    span: &str,
    before: &[serde_yaml::Value],
    after: &[serde_yaml::Value],
    seed: Option<(&str, &[serde_yaml::Value])>,
) -> Result<Option<String>, String> {
    if after.is_empty() {
        return Ok(None);
    }
    let Some((prefix, nodes)) = yaml_list_nodes(span, before) else {
        return Ok(None);
    };
    let seed = seed
        .and_then(|(span, values)| yaml_list_nodes(span, values).map(|(_, nodes)| (values, nodes)));
    let header = span.split_once('\n').unwrap().0;
    let mut body = prefix;
    let mut used = std::collections::BTreeSet::new();
    for value in after {
        let raw = before
            .iter()
            .enumerate()
            .find(|(index, item)| !used.contains(index) && *item == value)
            .map(|(index, _)| {
                used.insert(index);
                nodes[index].clone()
            })
            .or_else(|| {
                seed.as_ref().and_then(|(values, nodes)| {
                    values
                        .iter()
                        .position(|item| item == value)
                        .map(|index| nodes[index].clone())
                })
            });
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&match raw {
            Some(raw) => raw,
            None => serde_yaml::to_string(&vec![value]).map_err(|e| e.to_string())?,
        });
    }
    let indent = yaml_list_indent(span).unwrap_or_default();
    let mut output = format!("{header}\n");
    for line in body.split_inclusive('\n') {
        if !line.trim().is_empty() {
            output.push_str(&indent);
        }
        output.push_str(line);
    }
    Ok(Some(output))
}

fn remove_yaml_key_preserving(original: &str, key: &str) -> Result<String, String> {
    reject_duplicate_top_level_yaml_key(original, key)?;
    let mut output = original.to_string();
    if let Some((_, start, end)) = top_level_yaml_key_spans(original)
        .into_iter()
        .find(|(name, _, _)| name == key)
    {
        output.replace_range(start..end, "");
    }
    Ok(output)
}

/// Rewrite a single top-level mapping key in `original` YAML text, preserving
/// comments, anchors, aliases, and formatting of everything else. Used so
/// Goose/Hermes/Continue Connect no longer strips user annotations (SBS-884).
///
/// Fails if `key` appears more than once at the top level (ambiguous rewrite).
fn rewrite_yaml_key_preserving(
    original: &str,
    key: &str,
    new_value: &serde_yaml::Value,
) -> Result<String, String> {
    rewrite_yaml_key_preserving_seed(original, key, new_value, None)
}

fn rewrite_yaml_key_preserving_seed(
    original: &str,
    key: &str,
    new_value: &serde_yaml::Value,
    seed: Option<&str>,
) -> Result<String, String> {
    let spans = top_level_yaml_key_spans(original);
    let hits: Vec<&(String, usize, usize)> = spans.iter().filter(|(k, _, _)| k == key).collect();
    if hits.len() > 1 {
        return Err(format!(
            "malformed config: top-level key '{key}' appears {} times; refusing to write",
            hits.len()
        ));
    }
    if let Some((_, start, end)) = hits.first() {
        let span = &original[*start..*end];
        // An anchor defined on this key is referenced by `*alias` elsewhere in the
        // file. Replacing the key line without it leaves every alias undefined and
        // the config no longer parses, so carry it onto the replacement (SBS-884).
        // A tag on the key line is dropped on purpose: it described the value we
        // are replacing, not the new one.
        let anchor = split_yaml_mapping_key(span.lines().next().unwrap_or_default())
            .and_then(|(_, rest)| yaml_value_anchor(rest));
        let before = parse_existing_yaml_content(original)?;
        let patched = match (before.get(key), new_value) {
            (Some(serde_yaml::Value::Mapping(before)), serde_yaml::Value::Mapping(after)) => {
                patch_yaml_map(span, before, after)?
            }
            (Some(serde_yaml::Value::Sequence(before)), serde_yaml::Value::Sequence(after)) => {
                let seed_root = seed.map(parse_existing_yaml_content).transpose()?;
                let seed_span = seed.and_then(|seed| {
                    top_level_yaml_key_spans(seed)
                        .into_iter()
                        .find(|(name, _, _)| name == key)
                        .map(|(_, start, end)| &seed[start..end])
                });
                let seed = seed_span.zip(
                    seed_root
                        .as_ref()
                        .and_then(|root| root.get(key)?.as_sequence())
                        .map(Vec::as_slice),
                );
                patch_yaml_list(span, before, after, seed)?
            }
            _ => None,
        };
        let block = match patched {
            Some(block) => block,
            None => format_yaml_key_block(key, new_value, anchor, &yaml_child_indent(span))?,
        };
        let mut out = String::with_capacity(original.len() + block.len());
        out.push_str(&original[..*start]);
        out.push_str(&block);
        out.push_str(&original[*end..]);
        Ok(out)
    } else {
        let block = format_yaml_key_block(key, new_value, None, "  ")?;
        let mut out = original.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block);
        Ok(out)
    }
}

/// Serialize `root` for disk. When `original` is present, surgically rewrite
/// only `changed_key` so comments and YAML anchors outside that key survive.
/// Pretty-print is used only for new/empty files — an existing parseable file
/// is never replaced with a full `serde_yaml::to_string` dump (that is SBS-884).
///
/// Duplicate top-level keys for `changed_key` are a hard error (no pretty fallback)
/// so the existing file is left untouched.
fn atomic_write_yaml_config(
    path: &Path,
    original: Option<&str>,
    root: &serde_yaml::Value,
    changed_key: &str,
) -> Result<(), String> {
    let pretty = || serde_yaml::to_string(root).map_err(|e| e.to_string());

    let out = match (original, root.get(changed_key)) {
        (Some(src), Some(val)) if !src.trim().is_empty() => {
            reject_duplicate_top_level_yaml_key(src, changed_key)?;
            rewrite_yaml_key_preserving(src, changed_key, val)?
        }
        (Some(src), None) if !src.trim().is_empty() => {
            remove_yaml_key_preserving(src, changed_key)?
        }
        _ => pretty()?,
    };
    parse_existing_yaml_content(&out)?;
    atomic_write(path, &out)
}

fn parse_existing_yaml_content(content: &str) -> Result<serde_yaml::Value, String> {
    if content.trim().is_empty() {
        return Ok(serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    }
    serde_yaml::from_str(content).map_err(|e| diagnostics::yaml(&e))
}

/// Read an existing YAML config and keep the original text so the write can
/// surgically replace one key instead of pretty-printing the whole file.
fn read_existing_yaml_with_source(
    path: &Path,
) -> Result<(Option<String>, serde_yaml::Value), String> {
    if !mutation::exists(path) {
        return Ok((None, serde_yaml::Value::Mapping(serde_yaml::Mapping::new())));
    }
    let content = read_config_file(path)?;
    let value = parse_existing_yaml_content(&content)?;
    Ok((Some(content), value))
}

fn validate_amp_settings_shape(root: &serde_json::Value) -> Result<(), String> {
    let object = root
        .as_object()
        .ok_or("Amp settings root must be an object; leaving it untouched.")?;
    if object
        .get("amp.mcpServers")
        .is_some_and(|servers| !servers.is_object())
    {
        return Err("'amp.mcpServers' must be an object; leaving Amp settings untouched.".into());
    }
    Ok(())
}

fn validate_crush_settings_shape(root: &serde_json::Value) -> Result<(), String> {
    let object = root
        .as_object()
        .ok_or("Crush config root must be an object; leaving it untouched.")?;
    if object
        .get("mcp")
        .is_some_and(|servers| !servers.is_object())
    {
        return Err("'mcp' must be an object; leaving the Crush config untouched.".into());
    }
    Ok(())
}

fn validate_auggie_settings_shape(root: &serde_json::Value) -> Result<(), String> {
    let object = root
        .as_object()
        .ok_or("Settings root must be an object; leaving it untouched.")?;
    if object
        .get("mcpServers")
        .is_some_and(|servers| !servers.is_object())
    {
        return Err("'mcpServers' must be an object; leaving settings untouched.".into());
    }
    Ok(())
}

fn write_json(
    path: &Path,
    key: &str,
    servers: &[ServerEntry],
    lenient: bool,
) -> Result<(), String> {
    write_json_with(path, key, servers, lenient, entry_to_json, false, false)
}

fn write_crush_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    write_json_with(path, "mcp", servers, true, entry_to_crush_json, true, false)
}

fn write_copilot_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    write_json_with(
        path,
        "mcpServers",
        servers,
        false,
        entry_to_copilot_json,
        false,
        true,
    )
}

fn write_droid_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    write_json_with(
        path,
        "mcpServers",
        servers,
        false,
        entry_to_droid_json,
        false,
        false,
    )
}

/// Kimi Code's `mcp.json` is MCP-only (app settings live in config.toml).
/// `read_existing_json` ignores the lenient flag and always errors on a parse
/// failure; pass `true` anyway to match Qwen, the closest analogue.
fn write_kimi_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    write_json_with(
        path,
        "mcpServers",
        servers,
        true,
        entry_to_kimi_json,
        false,
        false,
    )
}

fn write_auggie_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let (mut root, original) = if mutation::exists(path) {
        let content = read_config_file(path)?;
        let root = read_existing_json(&content, true)?;
        (root, Some(content))
    } else {
        (serde_json::Value::Object(serde_json::Map::new()), None)
    };
    validate_auggie_settings_shape(&root)?;
    write_json_with_body(
        path,
        original.as_deref(),
        "mcpServers",
        &mut root,
        servers,
        entry_to_json,
        false,
    )
}

fn write_json_with(
    path: &Path,
    key: &str,
    servers: &[ServerEntry],
    lenient: bool,
    entry_to_value: fn(&ServerEntry) -> serde_json::Value,
    validate_crush_shape: bool,
    include_tools: bool,
) -> Result<(), String> {
    let (mut root, original) = if mutation::exists(path) {
        let content = read_config_file(path)?;
        let root = read_existing_json(&content, lenient)?;
        (root, Some(content))
    } else {
        (serde_json::Value::Object(serde_json::Map::new()), None)
    };
    if validate_crush_shape {
        validate_crush_settings_shape(&root)?;
    } else if key == "amp.mcpServers" {
        validate_amp_settings_shape(&root)?;
    } else if !root.is_object() {
        // Non-object roots are replaced wholesale; skip comment-preserving rewrite.
        root = serde_json::Value::Object(serde_json::Map::new());
        return write_json_with_body(
            path,
            None,
            key,
            &mut root,
            servers,
            entry_to_value,
            include_tools,
        );
    }
    write_json_with_body(
        path,
        original.as_deref(),
        key,
        &mut root,
        servers,
        entry_to_value,
        include_tools,
    )
}

fn write_json_with_body(
    path: &Path,
    original: Option<&str>,
    key: &str,
    root: &mut serde_json::Value,
    servers: &[ServerEntry],
    entry_to_value: fn(&ServerEntry) -> serde_json::Value,
    include_tools: bool,
) -> Result<(), String> {
    let obj = root.as_object_mut().unwrap();
    let servers_map: serde_json::Map<String, serde_json::Value> = servers
        .iter()
        .map(|server| {
            let mut value = entry_to_value(server);
            if include_tools {
                value
                    .as_object_mut()
                    .unwrap()
                    .insert("tools".into(), serde_json::json!(["*"]));
            }
            (server.name.clone(), value)
        })
        .collect();
    obj.insert(key.to_string(), serde_json::Value::Object(servers_map));
    atomic_write_json_config(path, original, root, key)
}

fn write_qwen_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let (mut root, original) = if mutation::exists(path) {
        let content = read_config_file(path)?;
        let root = read_existing_json(&content, true)?;
        (root, Some(content))
    } else {
        (serde_json::Value::Object(serde_json::Map::new()), None)
    };
    if !root.is_object() {
        return Err("Qwen Code config root must be an object; leaving it untouched.".into());
    }

    let object = root.as_object_mut().unwrap();
    let servers_map = servers
        .iter()
        .map(|server| (server.name.clone(), entry_to_qwen_json(server)))
        .collect();
    object.insert("mcpServers".into(), serde_json::Value::Object(servers_map));

    atomic_write_json_config(path, original.as_deref(), &root, "mcpServers")
}

fn opencode_mcp_mut(
    root: &mut serde_json::Value,
) -> Result<&mut serde_json::Map<String, serde_json::Value>, String> {
    if !root.is_object() {
        return Err("Client config root must be an object; leaving it untouched.".into());
    }
    let object = root.as_object_mut().unwrap();
    if object
        .get("mcp")
        .map(|value| !value.is_object())
        .unwrap_or(false)
    {
        return Err("'mcp' must be an object; leaving the client config untouched.".into());
    }
    if !object.contains_key("mcp") {
        object.insert(
            "mcp".into(),
            serde_json::Value::Object(serde_json::Map::new()),
        );
    }
    Ok(object.get_mut("mcp").unwrap().as_object_mut().unwrap())
}

/// OpenCode 2.x keeps servers under `mcp.servers` beside an `mcp.timeout` block; 1.x
/// put each server straight under `mcp`, and 2.x still converts that shape at load.
/// A `servers` or `timeout` key is the 2.x container unless it is itself typed as a
/// server (`local`/`remote`), which is how OpenCode tells them apart.
fn opencode_container_key(mcp: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    matches!(key, "servers" | "timeout")
        && mcp.get(key).is_some_and(|value| {
            !matches!(
                value.get("type").and_then(serde_json::Value::as_str),
                Some("local" | "remote")
            )
        })
}

/// The file already uses OpenCode 2.x's `mcp.servers` map.
fn opencode_uses_server_map(mcp: &serde_json::Map<String, serde_json::Value>) -> bool {
    opencode_container_key(mcp, "servers") && mcp.get("servers").is_some_and(|v| v.is_object())
}

/// Every server definition in an OpenCode `mcp` block, 2.x map first, then any 1.x
/// entries beside it. Neither `servers` nor `timeout` is ever read as a server name.
fn opencode_server_definitions(
    mcp: &serde_json::Map<String, serde_json::Value>,
) -> Vec<(&String, &serde_json::Value)> {
    let native = mcp
        .get("servers")
        .filter(|_| opencode_uses_server_map(mcp))
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten();
    let legacy = mcp
        .iter()
        .filter(|(name, _)| !opencode_container_key(mcp, name));
    native.chain(legacy).collect()
}

/// The OpenCode 2.x local entry: no `enabled` (2.x uses `disabled`, absent meaning
/// enabled, and drops an `enabled`-only record).
fn entry_to_opencode_v2_json(entry: &ServerEntry) -> serde_json::Value {
    let mut value = entry_to_opencode_json(entry);
    if let Some(fields) = value.as_object_mut() {
        fields.remove("enabled");
    }
    value
}

fn opencode_entry_is_override_only(definition: &serde_json::Value) -> bool {
    let Some(object) = definition.as_object() else {
        return false;
    };
    object.get("type").is_none()
        && object.get("command").is_none()
        && object.get("url").is_none()
        && object
            .get("enabled")
            .is_some_and(|value| value.is_boolean())
}

fn write_opencode_json(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let original = if mutation::exists(path) {
        Some(read_config_file(path)?)
    } else {
        None
    };
    let mut root = match &original {
        Some(content) => read_existing_json(content, true)?,
        None => serde_json::Value::Object(serde_json::Map::new()),
    };
    let mcp = opencode_mcp_mut(&mut root)?;
    let native = opencode_uses_server_map(mcp);
    // Complete server definitions are replaced by Toolport's inventory, but an
    // `enabled`-only entry may override a server inherited from another OpenCode
    // config layer and has no inventory representation of its own. The 2.x
    // `servers`/`timeout` blocks are containers, not servers.
    let containers: Vec<String> = mcp
        .keys()
        .filter(|key| opencode_container_key(mcp, key))
        .cloned()
        .collect();
    mcp.retain(|name, definition| {
        containers.contains(name) || opencode_entry_is_override_only(definition)
    });
    if native {
        let map = mcp
            .get_mut("servers")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("'mcp.servers' must be an object; leaving the client config untouched.")?;
        map.retain(|_, definition| opencode_entry_is_override_only(definition));
        map.extend(
            servers
                .iter()
                .map(|server| (server.name.clone(), entry_to_opencode_v2_json(server))),
        );
    } else {
        mcp.extend(
            servers
                .iter()
                .map(|server| (server.name.clone(), entry_to_opencode_json(server))),
        );
    }
    atomic_write_json_config(path, original.as_deref(), &root, "mcp")
}

fn write_toml(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let mut doc = load_toml_document(path)?;
    let keep_header = toml_keeps_servers_header(&doc);
    let removed: Vec<_> = toml_mcp_servers_mut(&mut doc)
        .iter()
        .filter(|(name, _)| !servers.iter().any(|server| server.name == *name))
        .map(|(name, _)| name.to_string())
        .collect();
    let before = doc.clone();
    let transfers = toml_preservation::remove(&mut doc, &removed);
    moved::observe_toml_removal(path, &before, &doc, &transfers)?;
    for server in servers {
        let unchanged = doc
            .get("mcp_servers")
            .and_then(|table| table.get(&server.name))
            .is_some_and(|item| toml_server_matches(item, server));
        if !unchanged {
            let before = doc.clone();
            let was_missing = toml_preservation::raw_entry(&before, &server.name).is_none();
            toml_preservation::update_entry(&mut doc, &server.name, server);
            if was_missing {
                if let Some((_, item)) = toml_preservation::raw_entry(&doc, &server.name) {
                    if item.is_table() {
                        moved::observe_toml_relocation(
                            path,
                            &before,
                            &doc,
                            &toml_preservation::PrefixDestination::Eof,
                            &toml_preservation::source_destination(&server.name, &item),
                        )?;
                    }
                }
            }
        }
    }
    toml_mcp_servers_mut(&mut doc).set_implicit(!servers.is_empty() && !keep_header);
    atomic_write(path, &doc.to_string())
}

// Compare only values represented by this registration format, leaving unknown
// settings and the original formatting outside the update's scope.
fn toml_server_matches(item: &toml_edit::Item, server: &ServerEntry) -> bool {
    let expected = entry_to_toml(server);
    let string_matches = |key: &str, expected: Option<&str>| match item.get(key) {
        None => expected.is_none(),
        Some(value) => value.as_str().is_some_and(|value| Some(value) == expected),
    };
    let args = match item.get("args") {
        None => Some(Vec::new()),
        Some(value) => value.as_array().and_then(|array| {
            array
                .iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect()
        }),
    };
    let env: Option<std::collections::BTreeMap<_, _>> = match item.get("env") {
        None => Some(Default::default()),
        Some(value) => value.as_table_like().and_then(|table| {
            table
                .iter()
                .map(|(key, value)| Some((key.to_string(), value.as_str()?.to_string())))
                .collect()
        }),
    };
    let expected_env: std::collections::BTreeMap<_, _> = expected
        .get("env")
        .and_then(|value| value.as_table())
        .map(|table| {
            table
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    string_matches("command", server.command.as_deref())
        && string_matches("url", server.url.as_deref())
        && args.as_ref() == Some(&server.args)
        && env.as_ref() == Some(&expected_env)
}

// --- Goose: YAML config.yaml with a top-level `extensions` map ---

/// Parse Goose's `extensions` map into servers. Each entry carries a `type` tag
/// plus `cmd`/`args`/`envs` (stdio) or `url` (http/sse), not the mcpServers shape.
fn parse_yaml_extensions(content: &str) -> Result<Vec<McpServer>, String> {
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value = parse_yaml_value(content)?;
    let exts = match value.get("extensions") {
        None => return Ok(Vec::new()),
        Some(v) if v.is_mapping() => v.as_mapping().unwrap(),
        Some(_) => {
            return Err("'extensions' must be a mapping of extension names to definitions".into());
        }
    };
    let mut malformed = Vec::new();
    let mut servers: Vec<McpServer> = Vec::new();
    for (k, def) in exts {
        let Some(name) = k.as_str().map(str::to_string) else {
            continue;
        };
        let Some(def) = def.as_mapping() else {
            malformed.push(name);
            continue;
        };
        let str_of = |key: &str| def.get(key).and_then(|v| v.as_str()).map(String::from);
        let command = str_of("cmd").filter(|s| !s.is_empty());
        let url = str_of("url").filter(|s| !s.is_empty());
        // Goose's `builtin`/`platform` extensions are internal to Goose, not
        // proxiable external MCP servers, so skip them (they have no cmd/url).
        if command.is_none() && url.is_none() {
            continue;
        }
        let args = def
            .get("args")
            .and_then(|v| v.as_sequence())
            .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
            .unwrap_or_default();
        let env_keys = def
            .get("envs")
            .and_then(|v| v.as_mapping())
            .map(|m| {
                m.keys()
                    .filter_map(|k| k.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        servers.push(McpServer {
            name,
            transport: str_of("type").unwrap_or_else(|| "unknown".into()),
            command,
            args,
            env_keys,
            url,
        });
    }
    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!(
            "malformed 'extensions' entry (expected a mapping): {}",
            malformed.join(", ")
        ));
    }
    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

/// Build a Goose stdio extension record for a server entry.
fn entry_to_goose_yaml(entry: &ServerEntry) -> serde_yaml::Value {
    let envs: serde_json::Map<String, serde_json::Value> = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value
                .as_ref()
                .map(|v| (e.key.clone(), serde_json::Value::String(v.clone())))
        })
        .collect();
    let v = serde_json::json!({
        "enabled": true,
        "type": "stdio",
        "name": entry.name,
        "cmd": entry.command.clone().unwrap_or_default(),
        "args": entry.args,
        "envs": envs,
        "timeout": 300,
    });
    serde_yaml::to_value(&v).unwrap_or(serde_yaml::Value::Null)
}

fn yaml_extensions_mut(root: &mut serde_yaml::Value) -> &mut serde_yaml::Mapping {
    if !root.is_mapping() {
        *root = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    let map = root.as_mapping_mut().unwrap();
    let key = serde_yaml::Value::String("extensions".into());
    if !map.get(&key).map(|v| v.is_mapping()).unwrap_or(false) {
        map.insert(
            key.clone(),
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        );
    }
    map.get_mut(&key).unwrap().as_mapping_mut().unwrap()
}

fn write_yaml_extensions(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    let exts = yaml_extensions_mut(&mut root);
    // Replace only definitions Toolport can actually import as MCP servers.
    // Goose builtins/platform extensions and unknown shapes share this map but
    // have no inventory representation, so clearing the map silently deletes
    // functionality during migration.
    exts.retain(|_, definition| {
        let Some(mapping) = definition.as_mapping() else {
            return true;
        };
        let extension_type = mapping.get("type").and_then(|value| value.as_str());
        if matches!(extension_type, Some("builtin" | "platform")) {
            return true;
        }
        let has_command = mapping
            .get("cmd")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.is_empty());
        let has_url = mapping
            .get("url")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.is_empty());
        !has_command && !has_url
    });
    for s in servers {
        exts.insert(
            serde_yaml::Value::String(s.name.clone()),
            entry_to_goose_yaml(s),
        );
    }
    atomic_write_yaml_config(path, original.as_deref(), &root, "extensions")
}

fn edit_yaml_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    let exts = yaml_extensions_mut(&mut root);
    let key = serde_yaml::Value::String(GATEWAY_ENTRY_NAME.into());
    exts.retain(|name, value| {
        !name.as_str().is_some_and(|name| {
            gateway_edit_matches(name, value.get("cmd").and_then(|value| value.as_str()))
        })
    });
    if let Some(entry) = entry {
        exts.insert(key, entry_to_goose_yaml(entry));
    }
    atomic_write_yaml_config(path, original.as_deref(), &root, "extensions")
}

/// Parse Continue's `mcpServers` list into servers. Entries may be local stdio
/// servers (`command`/`args`/`env`) or remote servers (`type`/`url`).
fn parse_continue_yaml_servers(content: &str) -> Result<Vec<McpServer>, String> {
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }

    let value: serde_yaml::Value =
        serde_yaml::from_str(content).map_err(|e| diagnostics::yaml(&e))?;

    let entries = match value.get("mcpServers") {
        None => return Ok(Vec::new()),
        Some(v) if v.is_sequence() => v.as_sequence().unwrap(),
        Some(_) => {
            return Err("'mcpServers' must be a sequence of server definitions".into());
        }
    };

    let mut malformed = Vec::new();
    let mut servers = Vec::new();

    for (idx, server) in entries.iter().enumerate() {
        let Some(def) = server.as_mapping() else {
            malformed.push(format!("mcpServers[{idx}]"));
            continue;
        };

        let str_of = |key: &str| {
            def.get(serde_yaml::Value::String(key.into()))
                .and_then(|v| v.as_str())
                .map(String::from)
        };

        // Try to identify the entry by name.
        let name = match str_of("name") {
            Some(name) => name,
            None => {
                malformed.push(format!("mcpServers[{idx}]"));
                continue;
            }
        };

        let command = str_of("command").filter(|s| !s.is_empty());
        let url = str_of("url").filter(|s| !s.is_empty());
        if command.is_none() && url.is_none() {
            continue;
        }
        let transport = classify(&command, &url, str_of("type").as_deref());

        let args = def
            .get(serde_yaml::Value::String("args".into()))
            .and_then(|v| v.as_sequence())
            .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
            .unwrap_or_default();

        // Stdio: Continue reads `env`. Remote: Continue sends
        // `requestOptions.headers` (not process env) — collect both so ownership
        // re-detect and Shared HTTP stay in sync (WS3-1).
        let env_keys = continue_yaml_env_keys(def);

        servers.push(McpServer {
            name,
            transport,
            command,
            args,
            env_keys,
            url,
        });
    }

    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!(
            "malformed 'mcpServers' entry (expected a mapping): {}",
            malformed.join(", ")
        ));
    }

    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

/// Keys Continue may use for credentials / client identity on one mcpServers entry.
fn continue_yaml_env_keys(def: &serde_yaml::Mapping) -> Vec<String> {
    let mut env_keys = Vec::new();
    let str_key = |k: &str| serde_yaml::Value::String(k.into());
    if let Some(m) = def.get(str_key("env")).and_then(|v| v.as_mapping()) {
        env_keys.extend(m.keys().filter_map(|k| k.as_str().map(String::from)));
    }
    if let Some(m) = def
        .get(str_key("requestOptions"))
        .and_then(|v| v.as_mapping())
        .and_then(|ro| ro.get(str_key("headers")))
        .and_then(|v| v.as_mapping())
    {
        env_keys.extend(m.keys().filter_map(|k| k.as_str().map(String::from)));
    }
    env_keys.sort_unstable();
    env_keys.dedup();
    env_keys
}

/// Build a Continue MCP server record for a server entry.
fn entry_to_continue_yaml(entry: &ServerEntry) -> serde_yaml::Value {
    let env: serde_json::Map<String, serde_json::Value> = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value
                .as_ref()
                .map(|v| (e.key.clone(), serde_json::Value::String(v.clone())))
        })
        .collect();

    let v = if let Some(command) = &entry.command {
        serde_json::json!({
            "name": entry.name,
            "command": command,
            "args": entry.args,
            "env": env,
        })
    } else if let Some(url) = &entry.url {
        let transport = if entry.transport.eq_ignore_ascii_case("sse") {
            "sse"
        } else {
            "streamable-http"
        };
        // Remote: Continue only forwards `requestOptions.headers` on the wire.
        // Writing Authorization under `env` leaves a plaintext bearer on disk
        // that never authenticates (WS3-1) — same trap entry_to_json documents.
        let mut remote = serde_json::json!({
            "name": entry.name,
            "type": transport,
            "url": url,
        });
        if !env.is_empty() {
            remote.as_object_mut().unwrap().insert(
                "requestOptions".into(),
                serde_json::json!({ "headers": env }),
            );
        }
        remote
    } else {
        // Preserve invalid entries visibly instead of silently dropping them.
        serde_json::json!({
            "name": entry.name,
            "command": "",
            "args": entry.args,
            "env": env,
        })
    };

    serde_yaml::to_value(&v).unwrap_or(serde_yaml::Value::Null)
}

fn continue_servers_mut(root: &mut serde_yaml::Value) -> &mut Vec<serde_yaml::Value> {
    if !root.is_mapping() {
        *root = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }

    let map = root.as_mapping_mut().unwrap();

    let key = serde_yaml::Value::String("mcpServers".into());

    if !map.get(&key).map(|v| v.is_sequence()).unwrap_or(false) {
        map.insert(key.clone(), serde_yaml::Value::Sequence(Vec::new()));
    }

    map.get_mut(&key).unwrap().as_sequence_mut().unwrap()
}

/// Continue's `config.yaml` schema requires top-level `name`, `version` and `schema`;
/// a file without them fails validation and its servers never load. Only a file
/// Toolport creates gets them; an existing file is the user's and is left as it is.
fn seed_new_continue_config(original: Option<&str>, root: &mut serde_yaml::Value) {
    if original.is_some_and(|text| !text.trim().is_empty()) {
        return;
    }
    let mut seeded = serde_yaml::Mapping::new();
    for (key, value) in [
        ("name", "Local Config"),
        ("version", "1.0.0"),
        ("schema", "v1"),
    ] {
        seeded.insert(key.into(), value.into());
    }
    if let Some(existing) = root.as_mapping() {
        for (key, value) in existing {
            seeded.insert(key.clone(), value.clone());
        }
    }
    *root = serde_yaml::Value::Mapping(seeded);
}

fn write_continue_yaml_servers(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    if !servers.is_empty() {
        seed_new_continue_config(original.as_deref(), &mut root);
    }

    let list = continue_servers_mut(&mut root);

    list.clear();

    for server in servers {
        list.push(entry_to_continue_yaml(server));
    }

    atomic_write_yaml_config(path, original.as_deref(), &root, "mcpServers")
}

/// Make a synced format's servers exactly `servers` (DeepSeek Harness, Reasonix).
fn write_synced_servers(
    format: Format,
    path: &Path,
    servers: &[ServerEntry],
) -> Result<(), String> {
    let kind = synced::Synced::of(format).ok_or("Not a synced client format")?;
    let original = mutation::exists(path)
        .then(|| read_config_file(path))
        .transpose()?;
    let mut desired = serde_json::Map::new();
    for server in servers {
        desired.insert(server.name.clone(), kind.config_of(server)?);
    }
    let out = kind.sync(original.as_deref(), &desired, &Default::default())?;
    if original.as_deref() != Some(out.as_str()) {
        atomic_write(path, &out)?;
    }
    Ok(())
}

/// Add, replace or remove the gateway entry in a synced format.
fn edit_synced_gateway(
    format: Format,
    path: &Path,
    entry: Option<&ServerEntry>,
) -> Result<(), String> {
    let kind = synced::Synced::of(format).ok_or("Not a synced client format")?;
    let original = mutation::exists(path)
        .then(|| read_config_file(path))
        .transpose()?;
    let mut desired = kind.servers_map(original.as_deref().unwrap_or(""))?;
    desired.retain(|name, config| !gateway_edit_matches(name, kind.command(config).as_deref()));
    if let Some(entry) = entry {
        desired.insert(GATEWAY_ENTRY_NAME.into(), kind.config_of(entry)?);
    }
    let out = kind.sync(original.as_deref(), &desired, &Default::default())?;
    if original.as_deref() != Some(out.as_str()) {
        atomic_write(path, &out)?;
    }
    Ok(())
}

fn edit_continue_yaml_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    if entry.is_some() {
        seed_new_continue_config(original.as_deref(), &mut root);
    }

    let servers = continue_servers_mut(&mut root);

    servers.retain(|server| {
        !server
            .get("name")
            .and_then(|name| name.as_str())
            .is_some_and(|name| {
                gateway_edit_matches(name, server.get("command").and_then(|value| value.as_str()))
            })
    });

    if let Some(entry) = entry {
        servers.push(entry_to_continue_yaml(entry));
    }

    atomic_write_yaml_config(path, original.as_deref(), &root, "mcpServers")
}

// ---------------------------------------------------------------------------
// Hermes (YAML `mcp_servers:` map).
//
// Hermes stores MCP servers in ~/.hermes/config.yaml under a top-level
// `mcp_servers:` key — the same conceptual location as Claude Desktop's JSON
// `mcpServers`, but in YAML. Each entry uses `command`/`args` (stdio) or `url`
// (http/sse), with optional `headers`, `env`, `timeout`, `connect_timeout`, etc.
// The file also holds the user's model and platform toolsets config, so it is
// read leniently and never wiped on a parse failure.
// ---------------------------------------------------------------------------

/// Parse a Hermes `config.yaml` with a top-level `mcp_servers:` map. Each entry has
/// `command`/`args` (stdio) or `url` (http/sse), with optional `headers`,
/// `timeout`, `connect_timeout`, etc.
fn parse_hermes_yaml_servers(content: &str) -> Result<Vec<McpServer>, String> {
    if content.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value = parse_yaml_value(content)?;
    let servers_map = match value.get("mcp_servers") {
        None => return Ok(Vec::new()),
        Some(v) if v.is_mapping() => v.as_mapping().unwrap(),
        Some(_) => {
            return Err("'mcp_servers' must be a mapping of server names to definitions".into());
        }
    };
    let mut malformed = Vec::new();
    let mut servers: Vec<McpServer> = Vec::new();
    for (k, def) in servers_map {
        let Some(name) = k.as_str().map(str::to_string) else {
            continue;
        };
        let Some(def) = def.as_mapping() else {
            malformed.push(name);
            continue;
        };
        let str_of = |key: &str| def.get(key).and_then(|v| v.as_str()).map(String::from);
        let command = str_of("command").filter(|s| !s.is_empty());
        let url = str_of("url").filter(|s| !s.is_empty());
        if command.is_none() && url.is_none() {
            continue;
        }
        let args = def
            .get("args")
            .and_then(|v| v.as_sequence())
            .map(|seq| seq.iter().filter_map(yaml_value_to_string).collect())
            .unwrap_or_default();
        // Extract env/header keys from `headers` and `env` sub-maps.
        let mut env_keys: Vec<String> = Vec::new();
        for key in &["headers", "env"] {
            if let Some(m) = def.get(*key).and_then(|v| v.as_mapping()) {
                env_keys.extend(m.keys().filter_map(|k| k.as_str().map(String::from)));
            }
        }
        env_keys.sort_unstable();
        env_keys.dedup();
        servers.push(McpServer {
            name,
            transport: if url.is_some() { "http" } else { "stdio" }.into(),
            command,
            args,
            env_keys,
            url,
        });
    }
    if !malformed.is_empty() {
        malformed.sort();
        return Err(format!(
            "malformed 'mcp_servers' entry (expected a mapping): {}",
            malformed.join(", ")
        ));
    }
    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

/// Build a Hermes stdio/HTTP server entry for a server entry.
fn entry_to_hermes_yaml(entry: &ServerEntry) -> serde_yaml::Value {
    let mut cfg: serde_yaml::Mapping = serde_yaml::Mapping::new();
    if let Some(cmd) = &entry.command {
        cfg.insert(
            serde_yaml::Value::String("command".into()),
            serde_yaml::Value::String(cmd.clone()),
        );
    }
    if !entry.args.is_empty() {
        cfg.insert(
            serde_yaml::Value::String("args".into()),
            serde_yaml::Value::Sequence(
                entry
                    .args
                    .iter()
                    .map(|a| serde_yaml::Value::String(a.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(url) = &entry.url {
        cfg.insert(
            serde_yaml::Value::String("url".into()),
            serde_yaml::Value::String(url.clone()),
        );
    }
    // Stdio: env vars go under `env`. Remote: credentials must be under `headers`
    // or Hermes never sends them (WS3-3). Same split as OpenCode / VS Code.
    let kv: serde_yaml::Mapping = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value.as_ref().map(|v| {
                (
                    serde_yaml::Value::String(e.key.clone()),
                    serde_yaml::Value::String(v.clone()),
                )
            })
        })
        .collect();
    if !kv.is_empty() {
        let key = if entry.command.is_none() && entry.url.is_some() {
            "headers"
        } else {
            "env"
        };
        cfg.insert(
            serde_yaml::Value::String(key.into()),
            serde_yaml::Value::Mapping(kv),
        );
    }
    serde_yaml::Value::Mapping(cfg)
}

fn hermes_mcp_servers_mut(root: &mut serde_yaml::Value) -> &mut serde_yaml::Mapping {
    if !root.is_mapping() {
        *root = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    let map = root.as_mapping_mut().unwrap();
    let key = serde_yaml::Value::String("mcp_servers".into());
    if !map.get(&key).map(|v| v.is_mapping()).unwrap_or(false) {
        map.insert(
            key.clone(),
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        );
    }
    map.get_mut(&key).unwrap().as_mapping_mut().unwrap()
}

fn write_hermes_yaml_servers(path: &Path, servers: &[ServerEntry]) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    let mcp_servers = hermes_mcp_servers_mut(&mut root);
    mcp_servers.clear();
    for entry in servers {
        let name_val = serde_yaml::Value::String(entry.name.clone());
        mcp_servers.insert(name_val, entry_to_hermes_yaml(entry));
    }
    atomic_write_yaml_config(path, original.as_deref(), &root, "mcp_servers")
}

fn edit_hermes_yaml_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let (original, mut root) = read_existing_yaml_with_source(path)?;
    let mcp_servers = hermes_mcp_servers_mut(&mut root);
    let key = serde_yaml::Value::String(GATEWAY_ENTRY_NAME.into());
    mcp_servers.retain(|name, value| {
        !name.as_str().is_some_and(|name| {
            gateway_edit_matches(name, value.get("command").and_then(|value| value.as_str()))
        })
    });
    if let Some(entry) = entry {
        mcp_servers.insert(key, entry_to_hermes_yaml(entry));
    }
    atomic_write_yaml_config(path, original.as_deref(), &root, "mcp_servers")
}

/// Write a server set into a client's config, backing up the existing file first
/// and preserving any unrelated top-level keys.
pub fn write_servers(client_id: &str, servers: &[ServerEntry]) -> Result<WriteOutcome, String> {
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    if let Some(location) = &def.location {
        locations::remember(location)?;
    }
    mutation::run(client_id, &path, def.format, || {
        revision_outcome(client_id, &path, || write_servers_inner(client_id, servers))
    })
}

fn write_servers_inner(client_id: &str, servers: &[ServerEntry]) -> Result<WriteOutcome, String> {
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    let backup = backup_file(client_id, &path)?;
    let lenient = config_is_whole_app_state(client_id);
    write_format(def.format, &path, servers, lenient)?;
    // migrate_to_gateway writes a single gateway entry; capture ownership when so.
    let managed = servers
        .iter()
        .find(|s| is_gateway_server(s))
        .filter(|_| servers.len() == 1)
        .map(ManagedEntry::from_gateway_entry);

    Ok(WriteOutcome {
        existed_before: true,
        path: path.display().to_string(),
        backup: backup.map(|b| b.display().to_string()),
        managed,
        restored: Vec::new(),
        used_move_record: false,
        revision: None,
        warnings: Vec::new(),
        recovery_path: None,
    })
}

fn write_format(
    format: Format,
    path: &Path,
    servers: &[ServerEntry],
    lenient: bool,
) -> Result<(), String> {
    match format {
        Format::JsonMcpServers => write_json(path, "mcpServers", servers, lenient)?,
        Format::JsonCursorMcpServers => write_json_with(
            path,
            "mcpServers",
            servers,
            lenient,
            entry_to_typed_json,
            false,
            false,
        )?,
        Format::JsonCopilotMcpServers => write_copilot_json(path, servers)?,
        Format::JsonDroidMcpServers => write_droid_json(path, servers)?,
        Format::JsonAmpMcpServers => write_json(path, "amp.mcpServers", servers, true)?,
        Format::JsonNullClawMcpServers => nullclaw::write_servers(path, servers)?,
        Format::JsonQwenMcpServers => write_qwen_json(path, servers)?,
        Format::JsonKimiMcpServers => write_kimi_json(path, servers)?,
        Format::JsonRovoMcpServers => write_json_with(
            path,
            "mcpServers",
            servers,
            false,
            rovo::entry,
            false,
            false,
        )?,
        Format::JsonAuggieMcpServers => write_auggie_json(path, servers)?,
        Format::JsonZCodeMcp => zcode::write_servers(path, servers)?,
        Format::JsonOpenClawMcp => openclaw::write_servers(path, servers)?,
        Format::JsonOpenHandsMcpServers => openhands::write_servers(path, servers)?,
        Format::JsonNanobotMcp => nanobot::write_servers(path, servers)?,
        Format::JsonPicoClawMcp => picoclaw::write_servers(path, servers)?,
        Format::JsonServers => write_json_with(
            path,
            "servers",
            servers,
            lenient,
            entry_to_typed_json,
            false,
            false,
        )?,
        Format::JsonMcp => write_crush_json(path, servers)?,
        Format::JsonOpenCodeMcp => write_opencode_json(path, servers)?,
        Format::JsonContextServers => write_json(path, "context_servers", servers, true)?,
        Format::TomlMcpServers => write_toml(path, servers)?,
        Format::YamlExtensions => write_yaml_extensions(path, servers)?,
        Format::YamlMcpServers => write_hermes_yaml_servers(path, servers)?,
        Format::YamlMcpServersList => write_continue_yaml_servers(path, servers)?,
        Format::YamlDshPatch
        | Format::TomlReasonixPlugins
        | Format::TomlVibeMcpServers
        | Format::JsonCodewhaleServers => write_synced_servers(format, path, servers)?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Gateway install
//
// "Installing Toolport into a client" means adding a single entry to that
// client's config that runs the toolport-gateway binary. The client then talks
// only to Toolport, which routes to everything behind it. This is a surgical
// edit: existing servers (and their secret env values) are left untouched.
// ---------------------------------------------------------------------------

pub(crate) fn resolve_gateway_path() -> Result<Option<PathBuf>, String> {
    if let Some(path) = crate::gateway_publish::client_gateway_path()? {
        return Ok(Some(path));
    }
    Ok(resolve_gateway_sidecar())
}

pub(crate) fn resolve_gateway_path_for_launch() -> Result<Option<PathBuf>, String> {
    gateway_path_after_publish(
        crate::gateway_publish::client_gateway_path(),
        std::env::var_os("APPIMAGE").is_some(),
        resolve_gateway_sidecar,
    )
}

fn gateway_path_after_publish(
    published: Result<Option<PathBuf>, String>,
    appimage: bool,
    sidecar: impl FnOnce() -> Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    match published {
        Ok(Some(path)) => Ok(Some(path)),
        Ok(None) if !appimage => Ok(sidecar()),
        Err(_) if !appimage => {
            crate::gatewaylog::append(
                "gateway publication failed; using the install-directory gateway",
            );
            Ok(sidecar())
        }
        result => Err(format!(
            "Could not publish a stable AppImage gateway; the temporary mount cannot be used: {}",
            result.err().unwrap_or_else(|| "gateway unavailable".into())
        )),
    }
}

/// [`resolve_gateway_path`] with every side effect removed: no publish of the bundled
/// gateway, no AppImage stable copy, and no optimistic "here is where it would be"
/// fallback. Returns a path only when that exact file exists right now.
///
/// For callers that must not write, which is narrower than it sounds: publishing copies
/// a versioned binary into the data dir and writes a manifest, and the AppImage path
/// copies a binary, so a read-only view or a dry run that used the normal resolver
/// would create files as a side effect of rendering (SBS-822 review).
pub(crate) fn resolve_gateway_path_readonly() -> Option<PathBuf> {
    if let Some(p) = crate::gateway_publish::published_gateway_path() {
        return Some(p);
    }
    // A missing/corrupt manifest does not mean the matching published image is gone.
    // Select it by the same source digest as publication before falling back to a
    // sidecar, so preview and apply agree without writing a manifest during preview.
    if let Some(p) = crate::gateway_publish::existing_publish_destination() {
        return Some(p);
    }
    // An AppImage's in-mount binary is the wrong answer: it dies with the mount. Only
    // an existing stable copy counts, and making one is a write.
    if std::env::var_os("APPIMAGE").is_some() {
        let dest_dir = crate::registry::conduit_dir()?.join("bin");
        let ext = std::env::consts::EXE_SUFFIX;
        return ["toolport-gateway", "conduit-gateway"]
            .into_iter()
            .map(|name| dest_dir.join(format!("{name}{ext}")))
            .find(|p| p.is_file());
    }
    resolve_gateway_sidecar().filter(|p| p.is_file())
}

/// The gateway that ships beside the app binary, for when nothing has been published.
fn resolve_gateway_sidecar() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let ext = std::env::consts::EXE_SUFFIX;
    // Dev / `cargo run`, and most packaged builds: the gateway sits next to the app
    // binary as `toolport-gateway` (Tauri strips the sidecar's target-triple suffix
    // when installing). True for Windows (install dir), macOS (.app/Contents/MacOS),
    // and the Linux .deb (/usr/bin). `conduit-gateway` is the pre-rename name, kept
    // as a fallback so an install updated in place still resolves.
    let plain = dir.join(format!("toolport-gateway{ext}"));
    let plain_legacy = dir.join(format!("conduit-gateway{ext}"));

    // macOS signed bundle: the keychain-access-group wrapper (scripts/macos-sign-local.sh)
    // re-homes the gateway into a nested helper bundle so it can carry its own
    // embedded provisioning profile:
    //     Toolport.app/Contents/Helpers/ToolportGateway.app/Contents/MacOS/toolport-gateway
    // The app binary runs from Toolport.app/Contents/MacOS, so `dir` is that
    // directory. Prefer the nested binary when it exists. Both bare paths
    // (Contents/MacOS/{toolport,conduit}-gateway) are kept as SYMLINKs to this same
    // binary by the signing script, so spawning either reaches the same signed,
    // profile-bearing gateway and older client configs still work. The pre-rename
    // helper (ConduitGateway.app) is checked as a fallback for an in-place update.
    #[cfg(target_os = "macos")]
    {
        for (app, exe) in [
            ("ToolportGateway.app", "toolport-gateway"),
            ("ConduitGateway.app", "conduit-gateway"),
        ] {
            let nested = dir
                .join("..")
                .join("Helpers")
                .join(app)
                .join("Contents")
                .join("MacOS")
                .join(exe);
            if nested.exists() {
                // Client configs show this path to the user and compare it on every
                // launch, so hand out `Toolport.app/Contents/Helpers/...` rather
                // than `Contents/MacOS/../Helpers/...`.
                return Some(tidy_existing_path(nested));
            }
        }
    }

    // AppImage is the exception: it runs from an ephemeral mount (e.g.
    // /tmp/.mount_XXXX) that disappears when the app exits, so a gateway path inside
    // it would be dead by the time a client tries to spawn it. Copy the gateway to a
    // stable per-user location and hand clients that path. ($APPIMAGE is only set
    // when running inside an AppImage.)
    if std::env::var_os("APPIMAGE").is_some() {
        for src in [&plain, &plain_legacy] {
            if src.exists() {
                if let Some(stable) = stable_gateway_copy(src) {
                    return Some(stable);
                }
            }
        }
    }

    if plain.exists() {
        return Some(plain);
    }
    if plain_legacy.exists() {
        return Some(plain_legacy);
    }
    // Packaged fallback: a sidecar that kept its `-<target-triple>` suffix.
    if let Some(triple) = option_env!("CONDUIT_TARGET_TRIPLE").filter(|t| !t.is_empty()) {
        for name in ["toolport-gateway", "conduit-gateway"] {
            let suffixed = dir.join(format!("{name}-{triple}{ext}"));
            if suffixed.exists() {
                return Some(suffixed);
            }
        }
    }
    // Fall back to the plain path so callers surface a clear "not found" error
    // rather than silently resolving to nothing.
    Some(plain)
}

/// Collapse `.` and `name/..` components without touching the filesystem.
///
/// Only a `..` that follows a normal component is collapsed; a leading `..` (or one
/// right after the root) is kept, so a relative path never silently changes meaning.
fn lexically_normalized(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(part),
            },
            other => out.push(other),
        }
    }
    out.iter().map(|part| part.as_os_str()).collect()
}

/// [`lexically_normalized`] for a path that exists, kept only when it still names the
/// same file. `a/b/..` and `a` differ when `b` is a symlink to another directory, and
/// the kernel follows the link before applying `..`; in that case the original
/// spelling is the one that works, so it is returned unchanged. Symlinks along the
/// path are never resolved into the result: the macOS bundle keeps
/// `Contents/MacOS/toolport-gateway` as a link on purpose, and older configs use it.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn tidy_existing_path(path: PathBuf) -> PathBuf {
    let tidy = lexically_normalized(&path);
    if tidy == path {
        return path;
    }
    match (std::fs::canonicalize(&path), std::fs::canonicalize(&tidy)) {
        (Ok(real), Ok(tidy_real)) if real == tidy_real => tidy,
        _ => path,
    }
}

/// Whether two stored gateway commands name the same path once `.`/`..` are
/// collapsed. Entries written before the gateway path was tidied still carry
/// `Contents/MacOS/../Helpers/...`; they are the current binary, not stale ones.
fn same_gateway_spelling(stored: &str, current: &str) -> bool {
    stored == current
        || lexically_normalized(Path::new(stored)) == lexically_normalized(Path::new(current))
}

/// Copy the gateway binary to a stable per-user location, so a client config can
/// point at a path that outlives an ephemeral AppImage mount. Re-copies when the
/// source size or content differs (e.g. after an app update that rebuilt the
/// gateway at the same byte length). Returns the stable path.
fn stable_gateway_copy(src: &std::path::Path) -> Option<PathBuf> {
    let dest_dir = crate::registry::conduit_dir()?.join("bin");
    std::fs::create_dir_all(&dest_dir).ok()?;
    // Keep the source's filename so the stable copy matches whichever binary name
    // (toolport-gateway, or the legacy conduit-gateway) was found next to the app.
    let dest = dest_dir.join(src.file_name()?);
    stable_gateway_copy_with(src, dest, replace_gateway_copy)
}

/// Refresh logic for [`stable_gateway_copy`], with the write step injected so
/// tests can exercise the failure path without needing a genuinely busy binary.
fn stable_gateway_copy_with(
    src: &std::path::Path,
    dest: PathBuf,
    replace: impl Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Option<PathBuf> {
    if !gateway_copy_is_stale(src, &dest) {
        return Some(dest);
    }
    if replace(src, &dest).is_ok() {
        return Some(dest);
    }
    // The refresh failed, but an earlier stable copy is still sitting there.
    // Hand that back: a slightly stale gateway on a path that survives is far
    // better than the caller falling through to the AppImage-internal
    // /tmp/.mount_XXXX path, which is written into a client config and then
    // dies with the mount when Toolport exits. Only give up when there is no
    // stable copy at all.
    match std::fs::metadata(&dest) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Some(dest),
        _ => None,
    }
}

/// Replace `dest` with the bytes of `src`.
///
/// Deliberately not a plain `std::fs::copy`: that opens the destination
/// `O_WRONLY|O_TRUNC`, which on Linux fails with `ETXTBSY` whenever the
/// destination is a binary that is currently executing. Any connected client
/// keeps a gateway alive out of `~/.toolport/bin`, so that is the normal case,
/// not a rare one. Writing a sibling temp file and `rename(2)`-ing it over the
/// destination succeeds against a busy target (the running process keeps the
/// old inode) and swaps atomically, so a reader never sees a half-written
/// binary. The exec bit is set on the temp file *before* the rename for the
/// same reason: the path is never briefly non-executable.
fn replace_gateway_copy(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    let dir = dest.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "gateway copy destination has no parent directory",
        )
    })?;
    let stem = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "toolport-gateway".to_string());
    let tmp = dir.join(format!(
        ".{stem}.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let written = (|| -> std::io::Result<()> {
        std::fs::copy(src, &tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, dest)
    })();
    if written.is_err() {
        // Never leave the half-written temp file behind in ~/.toolport/bin.
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// True when dest is missing, unreadable, a different length, or the same length
/// with different bytes. Size alone is not enough: AppImage rebuilds commonly
/// keep the previous length.
fn gateway_copy_is_stale(src: &std::path::Path, dest: &std::path::Path) -> bool {
    match (std::fs::metadata(dest), std::fs::metadata(src)) {
        (Ok(d), Ok(s)) if d.is_file() && d.len() == s.len() => !files_have_same_bytes(src, dest),
        _ => true,
    }
}

/// Byte-compare two files without slurping either into memory. The gateway is a
/// multi-MB binary and this runs on every Connect plus twice at startup, so a
/// streaming compare that short-circuits on the first differing chunk beats two
/// full `std::fs::read`s. Returns false if either file cannot be read, which
/// makes the caller treat the copy as stale.
fn files_have_same_bytes(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::io::BufRead;
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    const CHUNK: usize = 64 * 1024;
    let mut ra = std::io::BufReader::with_capacity(CHUNK, fa);
    let mut rb = std::io::BufReader::with_capacity(CHUNK, fb);
    loop {
        let consumed = {
            let (Ok(buf_a), Ok(buf_b)) = (ra.fill_buf(), rb.fill_buf()) else {
                return false;
            };
            if buf_a.is_empty() || buf_b.is_empty() {
                // Equal only if both hit EOF at the same offset.
                return buf_a.is_empty() && buf_b.is_empty();
            }
            let n = buf_a.len().min(buf_b.len());
            if buf_a[..n] != buf_b[..n] {
                return false;
            }
            n
        };
        ra.consume(consumed);
        rb.consume(consumed);
    }
}

/// The variable that names the gateway's data folder outright.
const DATA_DIR_ENV: &str = "TOOLPORT_DATA_DIR";

/// The data folder a gateway entry names for `client_id`, or `None` when the entry
/// leaves it to the gateway.
///
/// On Linux and the BSDs the gateway finds its data folder through `XDG_CONFIG_HOME`.
/// A location row (any row that is not a client's main config, such as a T3 Code
/// home or a folder added by hand) is a client run with its own home, and some of
/// those homes set their own `XDG_CONFIG_HOME` (T3 Code's OpenCode instances, which
/// pass it on to MCP servers). The gateway would then open an empty registry, so
/// these entries name this Toolport's folder. Main rows run in the user's own
/// environment and stay as they are, so no existing entry changes. macOS and Windows
/// never read `XDG_CONFIG_HOME` for it, and on Windows an explicit folder would skip
/// the redirect check a gateway inside a packaged app needs, so nothing is pinned there.
pub(crate) fn pinned_data_dir(client_id: &str) -> Option<String> {
    if !cfg!(all(unix, not(target_os = "macos"))) || !client_id.contains('@') {
        return None;
    }
    // A relative folder would be read against the client's working directory.
    crate::registry::conduit_dir()
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| dir.to_str().map(str::to_string))
}

/// The environment Toolport's gateway entry for `client_id` carries, for tests that
/// start the gateway the way a client would.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn gateway_entry_env(client_id: &str) -> Vec<(String, String)> {
    gateway_entry_env_vars(None, client_id)
        .into_iter()
        .filter_map(|var| Some((var.key, var.value?)))
        .collect()
}

/// Whether a location row's entry names a data folder other than this Toolport's,
/// as after the `Conduit` folder was renamed. Only a pin this Toolport wrote (its
/// ownership record holds the same value) counts: a pin from another Toolport on its
/// own data folder, or one the user set by hand, is theirs and stays. An entry
/// without a pin is left alone.
fn data_dir_pin_is_stale(
    client_id: &str,
    format: impl FnOnce() -> Option<Format>,
    entry_name: &str,
    stored_command: &str,
    config_text: Option<&str>,
    record: Option<&ManagedEntry>,
) -> bool {
    let Some(written) = record
        .and_then(|record| record.env.get(DATA_DIR_ENV))
        .filter(|written| !written.is_empty())
    else {
        return false;
    };
    // Only location rows carry a pin; read the entry before resolving the data folder.
    if !client_id.contains('@') || !command_is_gateway_binary(stored_command) {
        return false;
    }
    // Entries without the key anywhere in the file need no parse or location lookup.
    let Some(pinned) = config_text
        .filter(|text| text.contains(DATA_DIR_ENV))
        .and_then(|text| {
            format().and_then(|format| entry_env_value(format, text, entry_name, DATA_DIR_ENV))
        })
    else {
        return false;
    };
    pinned == *written && pinned_data_dir(client_id).is_some_and(|current| pinned != current)
}

/// Keep a pin in `entry` that the file had and this Toolport did not write, when a
/// scan or start-up pass rewrites the entry for another reason. Returns whether it did.
fn keep_foreign_data_dir_pin(
    entry: &mut ServerEntry,
    format: Format,
    text: &str,
    entry_name: &str,
    record: Option<&ManagedEntry>,
) -> bool {
    let Some(prior) = entry_env_value(format, text, entry_name, DATA_DIR_ENV) else {
        if record
            .and_then(|record| record.env.get(DATA_DIR_ENV))
            .is_some_and(|written| !written.is_empty())
        {
            entry.env.retain(|var| var.key != DATA_DIR_ENV);
        }
        return false;
    };
    if !prior.is_empty() && record.and_then(|record| record.env.get(DATA_DIR_ENV)) == Some(&prior) {
        return false;
    }
    entry.env.retain(|var| var.key != DATA_DIR_ENV);
    entry.env.push(crate::registry::EnvVar {
        key: DATA_DIR_ENV.into(),
        value: Some(prior),
        secret: false,
        unknown_fields: Default::default(),
    });
    true
}

/// The string value of `key` in the environment of the entry named `name`, read from
/// the parsed config (not by searching the text, which may quote the name elsewhere).
fn entry_env_value(format: Format, text: &str, name: &str, key: &str) -> Option<String> {
    let value = mutation::value(format, Some(text)).ok()?;
    let container = moved::server_container(format, &value);
    let entry = if matches!(format, Format::YamlMcpServersList) {
        container
            .as_array()?
            .iter()
            .find(|entry| entry["name"] == name)?
    } else {
        container.get(name)?
    };
    let env_key = match format {
        Format::JsonOpenCodeMcp => "environment",
        Format::YamlExtensions => "envs",
        _ => "env",
    };
    entry[env_key].get(key)?.as_str().map(str::to_string)
}

fn gateway_entry(profile: Option<&str>, client_id: &str) -> Result<ServerEntry, String> {
    let path =
        resolve_gateway_path_for_launch()?.ok_or("Could not locate the toolport-gateway binary")?;
    let env = gateway_entry_env_vars(profile, client_id);
    let unknown_fields = gateway_entry_client_fields(client_id);
    Ok(ServerEntry {
        enabled: false,
        inherit_env: false,
        id: GATEWAY_ENTRY_NAME.to_string(),
        name: GATEWAY_ENTRY_NAME.to_string(),
        transport: "stdio".to_string(),
        command: Some(path.to_string_lossy().into_owned()),
        args: Vec::new(),
        env,
        url: None,
        source: Some("toolport".to_string()),
        disabled_tools: Vec::new(),
        hide_prompts: false,
        prefer_modern: false,
        cwd: None,
        client_credentials: None,
        request_timeout_ms: None,
        initialize_timeout_ms: None,
        launch: None,
        unknown_fields,
    })
}

/// The environment of Toolport's gateway entry for `client_id`.
fn gateway_entry_env_vars(profile: Option<&str>, client_id: &str) -> Vec<crate::registry::EnvVar> {
    let env_var = |k: &str, v: &str| crate::registry::EnvVar {
        key: k.to_string(),
        value: Some(v.to_string()),
        secret: false,
        unknown_fields: Default::default(),
    };
    // Discovery mode (lazy vs full) is NOT written here: the gateway reads it
    // from the registry, so the app's global setting governs every client
    // uniformly - including clients that don't forward env vars to the spawned
    // gateway (e.g. Antigravity), where a config env would never take effect.
    // Only per-client profile scoping needs an env var.
    let mut env: Vec<crate::registry::EnvVar> = Vec::new();
    // Always identify the client. The gateway re-resolves this client's live
    // profile from registry.client_scopes[TOOLPORT_CLIENT_ID] on every reload, so
    // every re-scope applies without restarting the client - scoped->scoped,
    // scoped->unscoped, AND unscoped->scoped (an unscoped install still carries
    // its id, and its empty-string scope marker just resolves to "follow the
    // active profile" until it's given a named one). A client installed before
    // this env var existed simply has no client-id env until its next
    // reinstall and falls back to TOOLPORT_PROFILE / CONDUIT_PROFILE meanwhile.
    // See docs/drafts/profile-switch-live-reload-plan.md.
    env.push(env_var(crate::brand::CLIENT_ID, client_id));
    // PROFILE is only the *initial* value for a scoped install; once the
    // registry loads, the live client_scopes entry wins. Unscoped installs omit
    // it (and record an empty-string scope marker via set_client_unscoped).
    if let Some(p) = profile.map(str::trim).filter(|p| !p.is_empty()) {
        env.push(env_var(crate::brand::PROFILE, p));
    }
    if let Some(dir) = pinned_data_dir(client_id) {
        env.push(env_var(DATA_DIR_ENV, &dir));
    }
    env
}

fn main_location_identity_changed(id: &str, prior: Option<&str>) -> bool {
    !id.contains('@') && prior.is_some_and(|prior| prior.starts_with(&format!("{id}@")))
}

/// Preserve the launch's scope identity when replacing a stale command.
fn repair_gateway_entry(
    format: Format,
    path: &Path,
    name: &str,
    id: &str,
) -> Result<ServerEntry, String> {
    let text = read_config_file(path)?;
    let value = mutation::value(format, Some(&text))?;
    let container = moved::server_container(format, &value);
    let prior = if matches!(format, Format::YamlMcpServersList) {
        container
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["name"] == name))
    } else {
        container.get(name)
    }
    .ok_or("Missing owned gateway")?;
    let env_key = match format {
        Format::JsonOpenCodeMcp => "environment",
        Format::YamlExtensions => "envs",
        _ => "env",
    };
    let reclaim_main =
        main_location_identity_changed(id, location_launch_id(format, name, &text)?.as_deref());
    let mut entry = gateway_entry(None, id)?;
    // During relocation the destination may have no gateway yet. Preserve
    // only the client-owned settings from the entry we read at the source.
    if matches!(format, Format::JsonMcpServers) {
        copy_client_settings(&mut entry, prior, client_entry_settings(id));
    }
    if !reclaim_main && !id.contains('@') {
        entry.env.retain(|env| env.key != crate::brand::CLIENT_ID);
    }
    for (key, legacy) in [
        (crate::brand::CLIENT_ID, crate::brand::CLIENT_ID_LEGACY),
        (crate::brand::PROFILE, crate::brand::PROFILE_LEGACY),
    ] {
        if (id.contains('@') || reclaim_main) && key == crate::brand::CLIENT_ID {
            continue;
        }
        for candidate in [key, legacy] {
            if prior[env_key]
                .get(candidate)
                .is_some_and(|value| !value.is_string())
            {
                return Err("Invalid gateway scope environment".into());
            }
            if let Some(value) = prior[env_key]
                .get(candidate)
                .and_then(|value| value.as_str())
            {
                // Empty values mask inherited scope variables. Keep both aliases
                // as written so inherited modern keys keep their precedence.
                entry.env.push(crate::registry::EnvVar {
                    key: candidate.into(),
                    value: Some(value.into()),
                    secret: false,
                    unknown_fields: Default::default(),
                });
            }
        }
    }
    entry.env.push(crate::registry::EnvVar {
        key: crate::brand::ATTRIBUTION_ID.into(),
        value: Some(id.into()),
        secret: false,
        unknown_fields: Default::default(),
    });
    Ok(entry)
}

fn edit_json_gateway(
    path: &Path,
    key: &str,
    entry: Option<&ServerEntry>,
    lenient: bool,
) -> Result<(), String> {
    edit_json_gateway_with(path, key, entry, lenient, None, false, false)
}

fn edit_crush_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    edit_json_gateway_with(
        path,
        "mcp",
        entry,
        true,
        Some(entry_to_crush_json),
        true,
        false,
    )
}

fn edit_copilot_json_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    edit_json_gateway_with(
        path,
        "mcpServers",
        entry,
        false,
        Some(entry_to_copilot_json),
        false,
        true,
    )
}

fn edit_droid_json_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    edit_json_gateway_with(
        path,
        "mcpServers",
        entry,
        false,
        Some(entry_to_droid_json),
        false,
        false,
    )
}

fn edit_qwen_json_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    edit_json_gateway_with(
        path,
        "mcpServers",
        entry,
        true,
        Some(entry_to_qwen_json),
        false,
        false,
    )
}

/// Kimi requires `url` (and `transport: "sse"` on legacy SSE). The generic
/// editor used to remap remotes through `entry_to_qwen_json` (`url` → `httpUrl`)
/// whenever the map key was not VS Code `"servers"`, which Kimi rejects (SBS-921).
fn edit_kimi_json_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    edit_json_gateway_with(
        path,
        "mcpServers",
        entry,
        true,
        Some(entry_to_kimi_json),
        false,
        false,
    )
}

fn edit_auggie_json_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let (mut root, original) = if mutation::exists(path) {
        let content = read_config_file(path)?;
        let root = read_existing_json(&content, true)?;
        (root, Some(content))
    } else {
        (serde_json::Value::Object(serde_json::Map::new()), None)
    };
    validate_auggie_settings_shape(&root)?;
    // The shared editor removes legacy aliases by name. Qoder can already
    // have an unrelated server in that slot, even alongside a real gateway.
    if entry.is_some()
        && mutation::client_id(path).as_deref() == Some("qoder-cli")
        && root["mcpServers"].as_object().is_some_and(|servers| {
            servers.iter().any(|(name, server)| {
                name.eq_ignore_ascii_case(LEGACY_GATEWAY_ENTRY_NAME)
                    && !server["command"]
                        .as_str()
                        .is_some_and(command_is_gateway_binary)
            })
        })
    {
        return Err(crate::i18n::tr(
            "Qoder CLI has a server named conduit that is not a Toolport gateway. Rename that server before connecting. Settings unchanged.",
        ));
    }
    edit_json_gateway_body(
        path,
        original.as_deref(),
        "mcpServers",
        &mut root,
        entry,
        None,
        false,
    )
}

fn edit_json_gateway_with(
    path: &Path,
    key: &str,
    entry: Option<&ServerEntry>,
    lenient: bool,
    entry_formatter: Option<fn(&ServerEntry) -> serde_json::Value>,
    validate_crush_shape: bool,
    include_tools: bool,
) -> Result<(), String> {
    let (mut root, original) = if mutation::exists(path) {
        let content = read_config_file(path)?;
        let root = read_existing_json(&content, lenient)?;
        (root, Some(content))
    } else {
        (serde_json::Value::Object(serde_json::Map::new()), None)
    };
    if validate_crush_shape {
        validate_crush_settings_shape(&root)?;
    } else if key == "amp.mcpServers" {
        validate_amp_settings_shape(&root)?;
    } else if !root.is_object() {
        // Non-object roots are replaced wholesale; skip comment-preserving rewrite.
        root = serde_json::Value::Object(serde_json::Map::new());
        return edit_json_gateway_body(
            path,
            None,
            key,
            &mut root,
            entry,
            entry_formatter,
            include_tools,
        );
    }
    edit_json_gateway_body(
        path,
        original.as_deref(),
        key,
        &mut root,
        entry,
        entry_formatter,
        include_tools,
    )
}

fn edit_json_gateway_body(
    path: &Path,
    original: Option<&str>,
    key: &str,
    root: &mut serde_json::Value,
    entry: Option<&ServerEntry>,
    entry_formatter: Option<fn(&ServerEntry) -> serde_json::Value>,
    include_tools: bool,
) -> Result<(), String> {
    let obj = root.as_object_mut().unwrap();
    if !obj.get(key).map(|v| v.is_object()).unwrap_or(false) {
        obj.insert(
            key.to_string(),
            serde_json::Value::Object(serde_json::Map::new()),
        );
    }
    let servers = obj.get_mut(key).unwrap().as_object_mut().unwrap();
    servers.retain(|name, value| !gateway_edit_matches(name, value["command"].as_str()));
    if let Some(entry) = entry {
        // Default is the standard `url`/`command` shape. Qwen's `httpUrl` remap
        // used to fire for every remote whose map key was not VS Code `"servers"`,
        // so Kimi Shared HTTP Connect wrote a field Kimi rejects (SBS-921).
        // Clients with a distinct remote schema pass their own formatter.
        let mut value = if let Some(formatter) = entry_formatter {
            formatter(entry)
        } else {
            entry_to_json(entry)
        };
        if include_tools {
            value
                .as_object_mut()
                .unwrap()
                .insert("tools".into(), serde_json::json!(["*"]));
        }
        // Settings the client keeps in Toolport's entry (Pi's), never over its shape.
        if let Some(fields) = value.as_object_mut() {
            for (key, setting) in &entry.unknown_fields {
                fields.entry(key.clone()).or_insert_with(|| setting.clone());
            }
        }
        servers.insert(GATEWAY_ENTRY_NAME.to_string(), value);
    }

    atomic_write_json_config(path, original, root, key)
}

fn edit_opencode_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let original = if mutation::exists(path) {
        Some(read_config_file(path)?)
    } else {
        None
    };
    let mut root = match &original {
        Some(content) => read_existing_json(content, true)?,
        None => serde_json::Value::Object(serde_json::Map::new()),
    };
    let mcp = opencode_mcp_mut(&mut root)?;
    let ours = |name: &String, value: &serde_json::Value| {
        gateway_edit_matches(
            name,
            value["command"]
                .as_array()
                .and_then(|argv| argv.first())
                .and_then(|value| value.as_str()),
        )
    };
    let containers: Vec<String> = mcp
        .keys()
        .filter(|key| opencode_container_key(mcp, key))
        .cloned()
        .collect();
    let native = opencode_uses_server_map(mcp);
    mcp.retain(|name, value| containers.contains(name) || !ours(name, value));
    if native {
        // A file OpenCode 2.x already wrote gets the 2.x shape; any 1.x entry of
        // ours beside it was removed above, so only one Toolport entry remains.
        let map = mcp
            .get_mut("servers")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("'mcp.servers' must be an object; leaving the client config untouched.")?;
        map.retain(|name, value| !ours(name, value));
        if let Some(entry) = entry {
            map.insert(GATEWAY_ENTRY_NAME.into(), entry_to_opencode_v2_json(entry));
        }
    } else if let Some(entry) = entry {
        mcp.insert(GATEWAY_ENTRY_NAME.into(), entry_to_opencode_json(entry));
    }
    atomic_write_json_config(path, original.as_deref(), &root, "mcp")
}

fn edit_toml_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let mut doc = load_toml_document(path)?;
    let keep_header = toml_keeps_servers_header(&doc);
    let servers = toml_mcp_servers_mut(&mut doc);
    let mut remove: Vec<_> = servers
        .iter()
        .filter(|(name, value)| {
            gateway_edit_matches(name, value.get("command").and_then(|value| value.as_str()))
        })
        .filter(|(name, _)| entry.is_none() || *name != GATEWAY_ENTRY_NAME)
        .map(|(name, _)| name.to_string())
        .collect();
    if entry.is_some() && !servers.contains_key(GATEWAY_ENTRY_NAME) && !remove.is_empty() {
        let alias = remove.remove(0);
        let before = doc.clone();
        let old_destination = toml_preservation::raw_entry(&before, &alias)
            .map(|(_, item)| toml_preservation::source_destination(&alias, &item));
        let old_item = toml_preservation::raw_entry(&before, &alias).unwrap().1;
        toml_preservation::rename(&mut doc, &alias, GATEWAY_ENTRY_NAME, old_item);
        if let (Some(old), Some((_, item))) = (
            old_destination,
            toml_preservation::raw_entry(&doc, GATEWAY_ENTRY_NAME),
        ) {
            moved::observe_toml_relocation(
                path,
                &before,
                &doc,
                &old,
                &toml_preservation::source_destination(GATEWAY_ENTRY_NAME, &item),
            )?;
        }
    }
    let before = doc.clone();
    let transfers = toml_preservation::remove(&mut doc, &remove);
    moved::observe_toml_removal(path, &before, &doc, &transfers)?;
    if let Some(entry) = entry {
        let before = doc.clone();
        let was_missing = toml_preservation::raw_entry(&before, GATEWAY_ENTRY_NAME).is_none();
        toml_preservation::update_entry(&mut doc, GATEWAY_ENTRY_NAME, entry);
        for (key, aliases, value) in codex_settings_for(entry) {
            toml_preservation::insert_if_absent(&mut doc, GATEWAY_ENTRY_NAME, key, aliases, value);
        }
        if was_missing {
            if let Some((_, item)) = toml_preservation::raw_entry(&doc, GATEWAY_ENTRY_NAME) {
                if item.is_table() {
                    moved::observe_toml_relocation(
                        path,
                        &before,
                        &doc,
                        &toml_preservation::PrefixDestination::Eof,
                        &toml_preservation::source_destination(GATEWAY_ENTRY_NAME, &item),
                    )?;
                }
            }
        }
    }
    let servers = toml_mcp_servers_mut(&mut doc);
    if servers.is_empty() || keep_header {
        // Keep an explicit empty table so uninstall still leaves `mcp_servers`
        // present, matching the previous toml::Value insert-if-missing path.
        // An existing commented header stays explicit too, otherwise the comment
        // has no header line left to hang on.
        servers.set_implicit(false);
    } else {
        servers.set_implicit(true);
    }

    atomic_write(path, &doc.to_string())
}

/// Clients whose JSON config file holds their ENTIRE application state (project
/// history, signed-in account, all servers), not just an MCP-servers block. For
/// these an unparseable file must ERROR rather than be silently replaced with a
/// fresh object, so a transient parse failure can't wipe the user's whole config
/// down to just our gateway entry. `~/.claude.json` (Claude Code),
/// `~/.gemini/settings.json` (Gemini CLI), `~/.qwen/settings.json` (Qwen Code),
/// `~/.config/kilo/kilo.jsonc` (Kilo Code), and Amp's shared `settings.json`
/// contain server maps alongside unrelated app state. Single-purpose files
/// (Claude Desktop, VS Code's dedicated `mcp.json`, LM Studio, ...) keep the
/// harmless start-fresh behavior. (Zed's whole-editor `settings.json` is already
/// lenient via its JsonContextServers format.)
fn config_is_whole_app_state(client_id: &str) -> bool {
    let client_id = client_id.split('@').next().unwrap_or(client_id);
    matches!(
        client_id,
        "claude-code"
            | "crush"
            | "gemini-cli"
            | "qwen-code"
            | "opencode"
            | "kilo-code"
            | "amp"
            | "auggie"
            | "qoder-cli"
            | "deepseek-harness"
            | "reasonix"
            | "mistral-vibe"
            | "openclaw"
            | "nanobot"
            | "picoclaw"
            | "nullclaw"
            | "tabnine-cli"
            | "codebuddy-code"
    )
}

fn install_or_remove(client_id: &str, entry: Option<&ServerEntry>) -> Result<WriteOutcome, String> {
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    if let Some(location) = &def.location {
        locations::remember(location)?;
    }
    mutation::run(client_id, &path, def.format, || {
        revision_outcome(client_id, &path, || {
            install_or_remove_inner(client_id, entry)
        })
    })
}

fn install_or_remove_inner(
    client_id: &str,
    entry: Option<&ServerEntry>,
) -> Result<WriteOutcome, String> {
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    if client_id == "qoder-cli" && entry.is_some() {
        check_qoder_connection_path(&path)?;
    }
    let backup = backup_file(client_id, &path)?;
    let lenient = config_is_whole_app_state(client_id);
    // Build the snapshot before writing so the ownership record matches the bytes
    // we put on disk (SOU-406). Strip secrets for the registry record.
    let mut managed = entry.map(ManagedEntry::from_gateway_entry);
    // Every Codex setting is now written or was already set (or handled before), so
    // a later startup repair leaves the entry's settings as the user keeps them.
    if let Some(record) = managed.as_mut().filter(|_| is_codex_client(client_id)) {
        record.codex_settings = codex_setting_keys(false);
    }
    let entry = entry.map(|entry| with_client_settings(client_id, def.format, &path, entry));
    edit_format(def.format, &path, entry.as_ref(), lenient)?;
    Ok(WriteOutcome {
        existed_before: true,
        path: path.display().to_string(),
        backup: backup.map(|b| b.display().to_string()),
        managed,
        restored: Vec::new(),
        used_move_record: false,
        revision: None,
        warnings: Vec::new(),
        recovery_path: None,
    })
}

fn edit_format(
    format: Format,
    path: &Path,
    entry: Option<&ServerEntry>,
    lenient: bool,
) -> Result<(), String> {
    match format {
        Format::JsonMcpServers => edit_json_gateway(path, "mcpServers", entry, lenient)?,
        Format::JsonCursorMcpServers => edit_json_gateway_with(
            path,
            "mcpServers",
            entry,
            lenient,
            Some(entry_to_typed_json),
            false,
            false,
        )?,
        Format::JsonCopilotMcpServers => edit_copilot_json_gateway(path, entry)?,
        Format::JsonDroidMcpServers => edit_droid_json_gateway(path, entry)?,
        Format::JsonAmpMcpServers => edit_json_gateway(path, "amp.mcpServers", entry, true)?,
        Format::JsonNullClawMcpServers => nullclaw::edit_gateway(path, entry)?,
        Format::JsonQwenMcpServers => edit_qwen_json_gateway(path, entry)?,
        Format::JsonKimiMcpServers => edit_kimi_json_gateway(path, entry)?,
        Format::JsonRovoMcpServers => edit_json_gateway_with(
            path,
            "mcpServers",
            entry,
            false,
            Some(rovo::entry),
            false,
            false,
        )?,
        Format::JsonAuggieMcpServers => edit_auggie_json_gateway(path, entry)?,
        Format::JsonZCodeMcp => zcode::edit_gateway(path, entry)?,
        Format::JsonOpenClawMcp => openclaw::edit_gateway(path, entry)?,
        Format::JsonOpenHandsMcpServers => openhands::edit_gateway(path, entry)?,
        Format::JsonNanobotMcp => nanobot::edit_gateway(path, entry)?,
        Format::JsonPicoClawMcp => picoclaw::edit_gateway(path, entry)?,
        Format::JsonServers => edit_json_gateway_with(
            path,
            "servers",
            entry,
            lenient,
            Some(entry_to_typed_json),
            false,
            false,
        )?,
        Format::JsonMcp => edit_crush_gateway(path, entry)?,
        Format::JsonOpenCodeMcp => edit_opencode_gateway(path, entry)?,
        Format::JsonContextServers => edit_json_gateway(path, "context_servers", entry, true)?,
        Format::TomlMcpServers => edit_toml_gateway(path, entry)?,
        Format::YamlExtensions => edit_yaml_gateway(path, entry)?,
        Format::YamlMcpServers => edit_hermes_yaml_gateway(path, entry)?,
        Format::YamlMcpServersList => edit_continue_yaml_gateway(path, entry)?,
        Format::YamlDshPatch
        | Format::TomlReasonixPlugins
        | Format::TomlVibeMcpServers
        | Format::JsonCodewhaleServers => edit_synced_gateway(format, path, entry)?,
    }
    Ok(())
}

fn backfill_gateway_identity(
    def: &ClientDef,
    path: &Path,
    entry_name: &str,
    id: &str,
    writer: &str,
) -> Result<(), String> {
    backup_file(writer, path)?;
    moved::backfill_identity(def.format, path, entry_name, id)
}

/// Add Toolport's stdio gateway entry to a client's config (preserves existing servers).
/// `profile` scopes the client to one profile via `TOOLPORT_PROFILE` (None = all).
pub fn install_gateway(client_id: &str, profile: Option<&str>) -> Result<WriteOutcome, String> {
    let entry = relocate::connect_entry(profile, client_id)?;
    let mut outcome = install_or_remove(client_id, Some(&entry))?;
    // Older files the client may still read get the same entry; ones it no longer
    // reads lose the entry an older Toolport left there.
    outcome
        .warnings
        .extend(relocate::after_connect(client_id, &entry));
    Ok(outcome)
}

/// Retire the inactive ForgeCode home only after the registry write succeeds.
/// A failed Connect can then roll back without losing the prior connection.
pub(crate) fn finish_stdio_connect(
    client_id: &str,
    outcome: &mut WriteOutcome,
    previous: Option<&ManagedEntry>,
) {
    if client_id == "forgecode" {
        outcome
            .warnings
            .extend(relocate::clean(client_id, previous));
    }
}

/// [`install_gateway`] for a rewrite that is not an explicit Connect or Reset (an
/// access change): `keep` is the ownership record's handled Codex settings.
pub fn install_gateway_for(
    client_id: &str,
    profile: Option<&str>,
    keep: Option<&[String]>,
) -> Result<WriteOutcome, String> {
    let mut entry = relocate::connect_entry(profile, client_id)?;
    let mut kept_pin = false;
    if let Some(handled) = keep {
        let def = find_def(client_id).ok_or("Unknown client")?;
        let path = resolved_definition_path(&def)?;
        let entry_name = gateway_entry_for_client(client_id, &read_client(&def).servers)
            .map_or_else(
                || GATEWAY_ENTRY_NAME.to_string(),
                |server| server.name.clone(),
            );
        let text = read_config_file(&path).ok();
        keep_only_missing_codex_settings(
            client_id,
            &entry_name,
            text.as_deref(),
            handled,
            &mut entry,
        );
        let record = crate::registry::load()
            .ok()
            .and_then(|mut reg| reg.client_managed_entries.remove(client_id));
        kept_pin = text.as_deref().is_some_and(|text| {
            keep_foreign_data_dir_pin(&mut entry, def.format, text, &entry_name, record.as_ref())
        });
    }
    let mut write = install_or_remove(client_id, Some(&entry))?;
    if kept_pin {
        if let Some(record) = write.managed.as_mut() {
            record.env.insert(DATA_DIR_ENV.into(), String::new());
        }
    }
    Ok(write)
}

/// Limit the Codex defaults in a rebuilt gateway `entry` to the ones a rewrite that is
/// not an explicit Connect may add: every default for an entry that does not exist yet,
/// otherwise only [`codex_entry_missing_settings`] (never a key Toolport handled, and
/// nothing when an entry without a record keeps some settings). Other fields are kept.
fn keep_only_missing_codex_settings(
    client_id: &str,
    entry_name: &str,
    config_text: Option<&str>,
    handled: &[String],
    entry: &mut ServerEntry,
) {
    if !is_codex_client(client_id) {
        return;
    }
    let exists = config_text
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|doc| {
            doc.get("mcp_servers")
                .and_then(|servers| servers.get(entry_name))
                .is_some()
        });
    if !exists {
        return;
    }
    let missing: Vec<&str> =
        codex_entry_missing_settings(client_id, entry_name, config_text, handled, false)
            .iter()
            .map(|setting| setting.key)
            .collect();
    entry.unknown_fields.retain(|key, _| {
        !CODEX_GATEWAY_SETTINGS
            .iter()
            .any(|setting| setting.key == key)
            || missing.contains(&key.as_str())
    });
}

/// Remove Toolport's gateway entry from a client's config, first putting back
/// any servers "Move into gateway" took out of it (UX-03). Restoring first means
/// a failure in between leaves the client with both, never with neither.
pub fn uninstall_gateway(client_id: &str) -> Result<WriteOutcome, String> {
    with_disconnect_read_limit(|| uninstall_gateway_bounded(client_id))
}

fn uninstall_gateway_bounded(client_id: &str) -> Result<WriteOutcome, String> {
    backup_storage::reset_missing();
    recovery_values::reset_progress();
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    if let Some(location) = &def.location {
        locations::remember(location)?;
    }
    let previous = relocate::forgecode_previous(client_id)?;
    let mut outcome = mutation::run(client_id, &path, def.format, || {
        let mut outcome =
            revision_outcome(client_id, &path, || uninstall_gateway_inner(client_id))?;
        outcome
            .warnings
            .extend(disconnect_warnings(def.format, &path)?);
        Ok(outcome)
    })?;
    // Disconnect leaves no Toolport entry behind in a file the client used to read.
    outcome
        .warnings
        .extend(relocate::clean(client_id, previous.as_ref()));
    if client_id == "forgecode" && forgecode_override(&client_path_env).is_some() {
        outcome.warnings.push(crate::i18n::tr(
            "Disconnect applies only to the current FORGE_CONFIG directory. To disconnect another directory, select it with FORGE_CONFIG and disconnect again.",
        ));
    }
    Ok(outcome)
}

fn uninstall_gateway_inner(client_id: &str) -> Result<WriteOutcome, String> {
    mutation::disconnecting();
    let def = find_def(client_id).ok_or_else(|| format!("Unknown client '{client_id}'"))?;
    let path = resolved_definition_path(&def)?;
    if client_id == "qoder-cli" {
        check_qoder_connection_path(&path)?;
    }
    restore::prepare_disconnect(client_id, &path)?;
    // A retry with values still owed takes a backup too: rollback without
    // one could only delete a config that existed before this operation.
    let backup = backup_file(client_id, &path)?;
    let mut restored_names = moved::missing_names(client_id, def.format, &path)?;
    let (handled, adopted) = restore::apply_adopting(client_id, def.format, &path)?;
    if handled {
        // v1's Move into gateway took servers out beside its Shared HTTP entry.
        if adopted || restore::needs_moved(client_id, &path)? {
            moved::restore(client_id, def.format, &path)?;
        }
        let restored = read_client(&def).servers;
        restored_names.retain(|name| {
            restored
                .iter()
                .any(|server| server.name.eq_ignore_ascii_case(name))
        });
        return Ok(WriteOutcome {
            existed_before: true,
            path: path.display().to_string(),
            backup: backup.map(|p| p.display().to_string()),
            managed: None,
            restored: restored_names,
            used_move_record: moved::matches_path(client_id, &path)?,
            revision: None,
            warnings: Vec::new(),
            recovery_path: None,
        });
    }
    let current = crate::registry_controller::registry_for_disconnect()?;
    restore::check_legacy_gateway(
        def.format,
        &path,
        current.client_managed_entries.get(client_id),
    )?;
    let restored = moved::restore(client_id, def.format, &path)?;
    if restored.is_none() && (!mutation::exists(&path) || !read_client(&def).gateway_installed) {
        return Ok(WriteOutcome {
            existed_before: true,
            path: path.display().to_string(),
            backup: backup.map(|p| p.display().to_string()),
            managed: None,
            restored: Vec::new(),
            used_move_record: false,
            revision: None,
            warnings: Vec::new(),
            recovery_path: None,
        });
    }
    let mut outcome = install_or_remove(client_id, None)?;
    if shared::discarded(client_id, &path) {
        outcome.warnings.push(crate::i18n::tr("Toolport removed its entry. The file from before Toolport is no longer saved, because its recovery file was discarded."));
    }
    if let Some(restored) = restored {
        // A rollback must undo the restore too, so point at the copy taken before it.
        if let Some(backup) = restored.backup {
            outcome.backup = Some(backup.display().to_string());
        }
        outcome.restored = restored.names;
        outcome.used_move_record = true;
    }
    Ok(outcome)
}

/// Drop the move record a Disconnect used. Call it only after the registry
/// update succeeded: a failed update rolls the config back to before the restore,
/// and the record is then the only copy of the moved entries.
pub fn finish_uninstall(client_id: &str, outcome: &WriteOutcome) -> Result<(), String> {
    let dir = crate::registry::conduit_dir().ok_or("Could not resolve data dir")?;
    let _lock = crate::registry::lock_at(&dir.join("client-config-mutation"))?;
    restore::check_finished(
        client_id,
        Path::new(&outcome.path),
        outcome.revision.as_deref(),
    )?;
    if outcome.used_move_record {
        moved::forget(client_id)?;
    }
    restore::finish(
        client_id,
        Path::new(&outcome.path),
        outcome.revision.as_deref(),
    )?;
    Ok(())
}

pub fn finish_uninstall_with_warnings(
    client_id: &str,
    outcome: &WriteOutcome,
) -> Result<Vec<String>, String> {
    finish_uninstall(client_id, outcome)?;
    Ok(recovery::warnings(client_id, Path::new(&outcome.path)))
}

/// Snapshot token binds review to the server container, including credential changes.
/// Only its hash crosses the UI boundary.
pub fn setup_revision(client_id: &str) -> Result<String, String> {
    let def = find_def(client_id).ok_or("Unknown client")?;
    let path = resolved_definition_path(&def)?;
    let content = if mutation::exists(&path) {
        read_config_file(&path)?
    } else {
        String::new()
    };
    let root = mutation::value(def.format, Some(&content))?;
    let content = moved::server_container(def.format, &root);
    Ok(crate::registry::sha256_hex(&format!(
        "{}:{}:{content}",
        path.display(),
        mutation::exists(&path)
    )))
}

/// Stage registry changes against the reviewed server container, then release
/// the config lock before any vault read, unlock prompt or transport verification.
pub(crate) fn stage_reviewed<T>(
    client_id: &str,
    revision: &str,
    stage: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let dir = crate::registry::conduit_dir().ok_or("Could not resolve data dir")?;
    let _lock = crate::registry::lock_at(&dir.join("client-config-mutation"))?;
    if setup_revision(client_id)? != revision {
        return Err(
            "Client config changed. Review it again before connecting. Config unchanged.".into(),
        );
    }
    stage()
}

/// Hold the existing config transaction while the reviewed servers are imported
/// and verified. No native definition is removed until verification succeeds.
pub(crate) fn migrate_reviewed(
    client_id: &str,
    profile: Option<&str>,
    names: &[String],
    revision: &str,
    mut prepare: impl FnMut() -> Result<(), String>,
) -> Result<WriteOutcome, String> {
    let def = find_def(client_id).ok_or("Unknown client")?;
    let path = resolved_definition_path(&def)?;
    if let Some(location) = &def.location {
        locations::remember(location)?;
    }
    mutation::run(client_id, &path, def.format, || {
        if setup_revision(client_id)? != revision {
            return Err(
                "Client config changed. Review it again before connecting. Config unchanged."
                    .into(),
            );
        }
        prepare()?;
        revision_outcome(client_id, &path, || {
            let backup = backup_file(client_id, &path)?;
            moved::record_selected(client_id, def.format, &path, names)?;
            moved::remove_selected(def.format, &path, names)?;
            // Settings the client saved in the entry it replaces stay, as on Connect.
            let entry = with_client_settings(
                client_id,
                def.format,
                &path,
                &relocate::connect_entry(profile, client_id)?,
            );
            edit_format(
                def.format,
                &path,
                Some(&entry),
                config_is_whole_app_state(client_id),
            )?;
            Ok(WriteOutcome {
                existed_before: true,
                path: path.display().to_string(),
                backup: backup.map(|p| p.display().to_string()),
                managed: Some(ManagedEntry::from_gateway_entry(&entry)),
                restored: Vec::new(),
                used_move_record: false,
                revision: None,
                warnings: Vec::new(),
                recovery_path: None,
            })
        })
    })
}

/// Whether a stored client-config command is recognizably one of *our* gateway
/// binaries. This is the provenance test that separates an entry Toolport wrote
/// from one the user has taken over.
///
/// [`gateway_identity_matches`] deliberately matches on the entry NAME alone, so a
/// hand-edited entry still called `toolport` is found (we must not leave a duplicate
/// behind, and the UI must still show it as our slot). But "we recognize this slot"
/// is not "we own this command". A user who repoints the entry at an HTTP bridge
/// (`npx -y mcp-remote http://localhost:8765/mcp ...`), a container, or their own
/// wrapper script has taken it over, and rewriting it destroys a deliberate
/// customization on every launch (issue #487).
///
/// Matched on the command's BASENAME rather than a substring of the whole path, so a
/// wrapper that merely *lives* in a directory containing `toolport-gateway` is not
/// mistaken for the binary itself. Version suffixes (`toolport-gateway-1.9.5.exe`)
/// and the pre-rename name (`conduit-gateway`) both count as ours.
fn command_is_gateway_binary(stored: &str) -> bool {
    let basename = stored
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = basename.strip_suffix(".exe").unwrap_or(&basename);
    stem.starts_with("toolport-gateway") || stem.starts_with("conduit-gateway")
}

/// Whether a client's stored gateway command should be re-pointed.
///
/// Presumes the command is already known to be ours; the caller
/// ([`gateway_entry_needs_rewrite`]) establishes that with
/// [`command_is_gateway_binary`] first. On Unix an old install may leave its
/// unversioned `toolport-gateway` binary in place, so existence alone does not
/// make that command path current.
fn gateway_command_is_stale(stored: &str, current: &str) -> bool {
    if stored.is_empty() || same_gateway_spelling(stored, current) {
        return false;
    }
    #[cfg(not(windows))]
    if Path::new(stored)
        .file_name()
        .is_some_and(|name| name == "toolport-gateway")
    {
        return true;
    }
    if crate::gateway_publish::is_unversioned_install_gateway_path(stored) {
        return true;
    }
    if stored.to_lowercase().contains("conduit-gateway") || !Path::new(stored).exists() {
        return true;
    }
    // Published bin dir: repoint when the app version bumped the gateway path,
    // or when the data-dir leaf moved Conduit → Toolport.
    let current_norm = current.replace('/', "\\").to_ascii_lowercase();
    let stored_norm = stored.replace('/', "\\").to_ascii_lowercase();
    if current_norm.contains("\\toolport\\bin\\toolport-gateway-")
        || current_norm.contains("\\conduit\\bin\\toolport-gateway-")
    {
        return true;
    }
    // Legacy data-dir path still in the client config after leaf migration.
    if stored_norm.contains("\\conduit\\bin\\") && current_norm.contains("\\toolport\\bin\\") {
        return true;
    }
    false
}

/// Whether [`repoint_stale_gateways`] should rewrite a client's existing gateway
/// entry: either its command is stale (see [`gateway_command_is_stale`]), it still
/// carries the pre-rename `conduit` name, or its env block still uses only the
/// pre-rename `CONDUIT_*` keys (no `TOOLPORT_*` yet).
fn gateway_entry_needs_rewrite(
    entry_name: &str,
    stored_command: &str,
    current: &str,
    config_text: Option<&str>,
) -> bool {
    // Provenance gate (issue #487), deliberately FIRST. Every rewrite below is a
    // migration of an entry we wrote - a moved binary, the pre-rename entry name, the
    // pre-rename env keys. None of them apply to an entry whose command isn't one of
    // our gateway binaries: that entry belongs to the user, and rewriting it silently
    // reverts a deliberate customization on every app launch.
    //
    // The heuristics below cannot make this call on their own. A bare `npx` fails
    // `gateway_command_is_stale`'s `Path::exists` test, and on a normal install its
    // published-bin branch treats anything not byte-identical to the current path as
    // stale - so without this gate every custom command is "stale" by construction.
    //
    // An entry with no command at all (a user-written http/sse entry under our name)
    // is likewise not ours, and falls out here on the empty basename.
    if !command_is_gateway_binary(stored_command) {
        return false;
    }
    if gateway_command_is_stale(stored_command, current)
        || entry_name.eq_ignore_ascii_case(LEGACY_GATEWAY_ENTRY_NAME)
    {
        return true;
    }
    // Legacy-only entries need display identity once. Preserve their scope keys
    // because normalizing aliases can override an inherited modern scope value.
    if let Some(text) = config_text {
        let has_legacy = text.contains(crate::brand::CLIENT_ID_LEGACY)
            || text.contains(crate::brand::PROFILE_LEGACY);
        let has_new = text.contains(crate::brand::CLIENT_ID)
            || text.contains(crate::brand::PROFILE)
            || text.contains(crate::brand::ATTRIBUTION_ID);
        if has_legacy && !has_new {
            return true;
        }
    }
    false
}

/// Best-effort read of the gateway entry's profile env from raw client-config
/// text, format-tolerantly (JSON `"TOOLPORT_PROFILE": "x"`, TOML `= "x"`, YAML
/// `: x`). Prefers `TOOLPORT_PROFILE`, then legacy `CONDUIT_PROFILE`.
/// The parsed `McpServer` drops env VALUES (they can be secret), so a re-point reads
/// the profile here to preserve per-client scoping. None if absent/unparseable, in
/// which case the re-point falls back to the unscoped default, which widens access
/// rather than breaking it.
fn profile_from_config_text(content: &str) -> Option<String> {
    profile_key_from_config_text(content, crate::brand::PROFILE)
        .or_else(|| profile_key_from_config_text(content, crate::brand::PROFILE_LEGACY))
}

fn profile_key_from_config_text(content: &str, key: &str) -> Option<String> {
    let idx = content.find(key)?;
    let mut rest = content[idx + key.len()..].trim_start();
    rest = rest.strip_prefix('"').unwrap_or(rest).trim_start(); // JSON key's closing quote
    rest = rest.trim_start_matches([':', '=']).trim_start(); // the key/value separator
    if let Some(after) = rest.strip_prefix('"') {
        let val = after.split('"').next().unwrap_or("").trim();
        return (!val.is_empty()).then(|| val.to_string());
    }
    // Unquoted YAML bareword: up to whitespace / structural punctuation.
    let val: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | '}' | ']'))
        .collect();
    let val = val.trim();
    (!val.is_empty()).then(|| val.to_string())
}

/// Re-point / migrate client gateway entries to the current install on launch.
/// Rewrites an entry when either:
///   - its command still names the pre-rename binary (or a path that no longer
///     exists), closing the `conduit-gateway` -> `toolport-gateway` gap on
///     platforms without the macOS compat symlink (Windows/Linux); or
///   - it still carries the pre-rename `conduit` entry name (SOU-318), migrating
///     it to [`GATEWAY_ENTRY_NAME`] so a brand-new install no longer shows up as
///     "conduit" inside clients. `install_gateway` retains-out every
///     identity-matching entry (legacy name included) before writing the current
///     one, so this renames in place rather than leaving a duplicate.
///
/// The stored entry is located by identity, not by the current name, so a legacy
/// `conduit` entry is found rather than skipped. Idempotent (an entry already on
/// the current name and path is left untouched, so it's a no-op after the first
/// launch), surgical (only the gateway entry is rewritten, and the config is backed
/// up first), and profile-preserving (the profile is read from raw config text,
/// independent of the entry name). Guarded so it never writes a path that doesn't
/// exist. Returns the ids of clients it rewrote.
///
/// Only entries we still own are ever rewritten. Ownership is the registry record
/// when present, else the SOU-405 command-basename heuristic (issue #487 / SOU-406).
/// A Customized entry is left byte-identical and reported in [`RepointOutcome::customized`].
/// Every gateway binary path a detected client would spawn.
///
/// Used to decide which published gateway binaries are safe to delete (SOU-484).
/// Deleting one a client still names turns "runs old code" into "cannot start the
/// gateway at all", so this is the authoritative do-not-delete set.
///
/// Returns `None` when any client's config could not be read. That client's
/// reference set is then unknown, and an unknown reference must not be treated as
/// an absent one: pruning is never urgent, so the caller skips the pass entirely
/// and retries on the next launch.
///
/// Unlike [`repoint_stale_gateways`], customized entries are **included**. Repoint
/// leaves them alone, but they still name a binary the user's client will spawn,
/// which is exactly what must survive.
///
/// `plugin_servers` are included for the same reason, and more strongly: they live
/// outside the main config, are managed by the client rather than by us, and so can
/// never be re-pointed onto a current binary. Deleting one out from under a plugin
/// entry leaves a reference nothing will ever repair.
pub fn referenced_gateway_paths() -> Option<Vec<PathBuf>> {
    locations::saved().ok()?;
    referenced_gateway_paths_for(
        &detect_clients_for(ClientScan::GatewayReferences),
        &try_claude_code_config_paths().ok()?,
    )
}

fn referenced_gateway_paths_for(
    clients: &[DetectedClient],
    claude_paths: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    let mut paths = referenced_gateway_paths_in(clients)?;
    for path in claude_paths {
        let text = read_config_file(path).ok()?;
        let servers = parse_client_content(Format::JsonMcpServers, &text).ok()?;
        for server in servers {
            if detected_is_gateway(&server) {
                if let Some(command) = server.command.filter(|command| !command.trim().is_empty()) {
                    let path = PathBuf::from(command);
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
            }
        }
    }
    Some(paths)
}

/// The pure half of [`referenced_gateway_paths`], over an already-probed client list so
/// the fail-closed and plugin-reference rules are testable without touching real configs.
fn referenced_gateway_paths_in(clients: &[DetectedClient]) -> Option<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = Vec::new();
    for client in clients {
        if client.error.is_some() {
            return None;
        }
        if !client.config_exists {
            continue;
        }
        for server in client.servers.iter().chain(client.plugin_servers.iter()) {
            if !gateway_identity_matches(&server.name, &server.name, server.command.as_deref()) {
                continue;
            }
            let Some(command) = server.command.as_deref() else {
                continue;
            };
            let command = command.trim();
            if command.is_empty() {
                continue;
            }
            let path = PathBuf::from(command);
            if !out
                .iter()
                .any(|p| crate::gateway_publish::paths_equal(p, &path))
            {
                out.push(path);
            }
        }
    }
    Some(out)
}

/// Refresh stale client configs (start-up maintenance) without ever asking to
/// unlock the keyring: a refresh that needs a locked keyring is deferred.
pub fn repoint_stale_gateways(managed: &HashMap<String, ManagedEntry>) -> RepointOutcome {
    backup_vault::noninteractive(|| repoint_stale_gateways_quietly(managed))
}

/// The start-up refresh again, after the user unlocked the keyring for a
/// recovery Retry: clients deferred while it was locked are written now.
pub fn refresh_stale_client_configs() -> RepointOutcome {
    // Without the ownership records an entry's edits cannot be told apart from
    // Toolport's own, so nothing is rewritten: the clients keep waiting.
    let managed = match crate::registry::load() {
        Ok(registry) => registry.client_managed_entries,
        Err(error) => {
            crate::gatewaylog::append(&format!(
                "toolport: client config refresh after keyring unlock skipped; the registry could not be read: {error}"
            ));
            return RepointOutcome {
                deferred: vec!["client configs (registry unreadable)".into()],
                ..RepointOutcome::default()
            };
        }
    };
    let outcome = repoint_stale_gateways(&managed);
    if !outcome.repointed.is_empty() {
        if let Err(error) = crate::gateway_publish::persist_repointed_ownership(&outcome.repointed)
        {
            eprintln!("toolport: {error}");
        }
    }
    // Always say the pass ran: a Clients rescan may already have refreshed
    // these clients, and then the pass itself has nothing else to log.
    crate::gatewaylog::append(&format!(
        "toolport: client config refresh after keyring unlock: {} updated, {} failed, {} still waiting for the keyring",
        outcome.repointed.len(),
        outcome.failed.len(),
        outcome.deferred.len(),
    ));
    outcome
}

/// Backup-upgrade waiters this test process started.
#[cfg(test)]
pub(crate) static UPGRADE_WAITERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn repoint_stale_gateways_quietly(managed: &HashMap<String, ManagedEntry>) -> RepointOutcome {
    let mut outcome = RepointOutcome::default();
    // Before anything else, so a keyring holding raw multi-line backups is
    // saved in a form that still loads at the next login. Items still locked
    // are left for the next pass (a later start or a recovery Retry).
    crate::secrets::repair_line_unsafe_items();
    match backup_storage::upgrade_legacy_at_start() {
        Some(Ok(_)) => {}
        // Refused as locked inside the start-up pass: retried on the next start
        // or after a user's unlock (a recovery Retry runs this pass again).
        Some(Err(error)) if backup_vault::is_locked_error(&error) => {
            outcome.deferred.push("client recovery backups".into());
        }
        Some(Err(error)) => outcome
            .failed
            .push(("client recovery backups".into(), error)),
        None => {
            outcome.deferred.push("client recovery backups".into());
            // One waiter per process, however often this pass runs again.
            static UPGRADE_WAITER: std::sync::Once = std::sync::Once::new();
            UPGRADE_WAITER.call_once(|| {
                #[cfg(test)]
                UPGRADE_WAITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = std::thread::Builder::new()
                    .name("toolport-backup-upgrade".into())
                    .spawn(|| {
                        if let Err(error) = backup_storage::upgrade_legacy_once_open(
                            crate::http_bridge::KEYRING_POLL,
                        ) {
                            eprintln!(
                                "toolport: could not secure client recovery backups: {error}"
                            );
                        }
                    });
            });
        }
    }
    let current = match resolve_gateway_path() {
        Ok(path) => path,
        Err(error) => {
            outcome.failed.push(("gateway publication".into(), error));
            return outcome;
        }
    };
    let Some(current) = current.map(|p| p.to_string_lossy().into_owned()) else {
        return outcome;
    };
    // Never re-point onto a binary that isn't there (resolve_gateway_path returns a
    // best-guess path even when nothing is found, for clearer error messages).
    if !Path::new(&current).exists() {
        return outcome;
    }
    // Preserve paths cached by clients before their on-disk configs are repointed.
    #[cfg(target_os = "linux")]
    let before = referenced_gateway_paths();
    // Move connections out of files a client no longer reads first, so the pass
    // below sees (and keeps maintaining) the entry where the client reads it.
    let relocated = relocate::relocate_all(&current, managed);
    let mut managed = managed.clone();
    for (id, entry) in &relocated.repointed {
        managed.insert(id.clone(), entry.clone());
    }
    let mut repoint = repoint_stale_gateways_in(&current, detect_clients(), &managed);
    // Keep the earlier legacy-backup upgrade failure in the result.
    repoint.failed.extend(outcome.failed);
    repoint.deferred.splice(0..0, outcome.deferred);
    let mut outcome = repoint;
    // A client the pass below rewrote again keeps that later ownership snapshot.
    let mut moved = relocated.repointed;
    moved.retain(|(id, _)| !outcome.repointed.iter().any(|(later, _)| later == id));
    outcome.repointed.splice(0..0, moved);
    outcome.failed.extend(relocated.failed);
    outcome.deferred.extend(relocated.deferred);
    repoint_other_claude_configs(&current, &mut outcome);
    log_repoint_outcome(&current, &outcome);
    #[cfg(target_os = "linux")]
    if let Some(dir) = crate::registry::conduit_dir().map(|d| d.join("bin")) {
        let references = before
            .zip(referenced_gateway_paths())
            .map(|(mut before, after)| {
                before.extend(after);
                before.extend(
                    crate::gateway_publish::list_gateway_processes()
                        .into_iter()
                        .filter_map(|p| p.path),
                );
                before
            });
        cleanup_legacy_gateway_copies(Path::new(&current), &dir, references.as_deref());
    }
    outcome
}

/// 1.x Linux AppImages used stable_gateway_copy in this private bin directory.
/// macOS uses bundled helpers; Windows publishing remains owned by its pruner. A matching name alone is not ownership: preserve
/// symlinks, scripts and foreign executables, including user-written wrappers.
#[cfg(any(target_os = "linux", test))]
fn is_legacy_gateway_copy(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let stem = name.trim_end_matches(".exe");
    if !matches!(stem, "toolport-gateway" | "conduit-gateway")
        && !(stem.starts_with("toolport-gateway-1.") || stem.starts_with("conduit-gateway-1."))
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > 128 * 1024 * 1024 {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let native = bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbe]);
    is_legacy_gateway_shim(path)
        || native
            && [
                b"toolport-gateway".as_slice(),
                b"TOOLPORT_CLIENT_ID",
                b"tools/call",
            ]
            .iter()
            .all(|marker| bytes.windows(marker.len()).any(|w| w == *marker))
}

#[cfg(any(target_os = "linux", test))]
fn is_legacy_gateway_shim(path: &Path) -> bool {
    use std::io::Read;
    const HEADER: &[u8] = b"#!/bin/sh\n# Toolport gateway compatibility shim\n";
    let mut header = [0u8; HEADER.len()];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && header.as_slice() == HEADER
}

#[cfg(any(target_os = "linux", test))]
fn refresh_legacy_gateway(current: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let command = current
            .to_str()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "gateway path is not UTF-8",
                )
            })?
            .replace('\'', "'\"'\"'");
        let text =
            format!("#!/bin/sh\n# Toolport gateway compatibility shim\nexec '{command}' \"$@\"\n");
        if std::fs::read(dest).is_ok_and(|bytes| bytes == text.as_bytes()) {
            return Ok(());
        }
        let tmp = dest.with_extension(format!("{}.tmp", crate::approval::new_correlation_id()));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
            file.sync_all()?;
            std::fs::rename(&tmp, dest)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }
    #[cfg(not(unix))]
    {
        replace_gateway_copy(current, dest)
    }
}

#[cfg(any(target_os = "linux", test))]
fn cleanup_legacy_gateway_copies(current: &Path, dir: &Path, references: Option<&[PathBuf]>) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let Some(references) = references else {
        eprintln!("toolport: skipping legacy gateway cleanup: client references are unknown");
        return;
    };
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    // AppImage installs still use their stable copy. Never unlink the resolved gateway.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if crate::gateway_publish::paths_equal(&path, current) || !is_legacy_gateway_copy(&path) {
            continue;
        }
        let name = entry.file_name();
        let referenced = references.iter().any(|r| {
            crate::gateway_publish::paths_equal(r, &path)
                || (!r.is_absolute() && r.file_name() == path.file_name())
        });
        let plain = matches!(name.to_str(), Some("toolport-gateway" | "conduit-gateway"));
        let keep = referenced || plain || is_legacy_gateway_shim(&path);
        let result = if keep {
            // Scripts, service units and unsupported clients may use the plain path.
            // Keep it and known references usable without leaving 1.x code behind.
            refresh_legacy_gateway(current, &path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => eprintln!(
                "toolport: {} legacy gateway {}",
                if keep {
                    "refreshed compatibility"
                } else {
                    "removed unused"
                },
                name.to_string_lossy()
            ),
            Err(error) => eprintln!(
                "toolport: could not clean legacy gateway {}: {error}",
                name.to_string_lossy()
            ),
        }
    }
}

/// The launch repair pass without its binary checks: relocation (with the old
/// file read or not), then the re-point.
#[cfg(test)]
pub(crate) fn repoint_for_test(
    current: &str,
    managed: &HashMap<String, ManagedEntry>,
    unread: bool,
) -> RepointOutcome {
    relocate::STATUS_OVERRIDE.with(|status| {
        status.set(unread.then_some(relocate::OldFile::Unread("test")));
    });
    let relocated = relocate::relocate_all(current, managed);
    relocate::STATUS_OVERRIDE.with(|status| status.set(None));
    let mut managed = managed.clone();
    managed.extend(relocated.repointed.iter().cloned());
    let mut outcome = repoint_stale_gateways_in(current, detect_clients(), &managed);
    outcome.repointed.splice(0..0, relocated.repointed);
    outcome.failed.extend(relocated.failed);
    outcome
}

fn repoint_stale_gateways_in(
    current: &str,
    clients: Vec<DetectedClient>,
    managed: &HashMap<String, ManagedEntry>,
) -> RepointOutcome {
    let mut outcome = RepointOutcome::default();
    for client in clients {
        // Existing remote entries are retained until an explicit reconnect; only
        // Codex's absent settings are added to them, in place.
        if let Some(record) = managed
            .get(&client.id)
            .filter(|entry| entry.transport == "sharedHttp")
        {
            match repair_codex_http_settings(&client, record) {
                Ok(Some(updated)) => outcome.repointed.push((client.id.clone(), updated)),
                Ok(None) => {}
                Err(error) if backup_vault::is_locked_error(&error) => {
                    outcome.deferred.push(client.id.clone());
                }
                Err(error) => {
                    let msg = format!(
                        "toolport: could not add Codex settings to {}'s shared HTTP entry: {error}",
                        client.id
                    );
                    eprintln!("{msg}");
                    crate::gatewaylog::append(&msg);
                    outcome.failed.push((client.id.clone(), error));
                }
            }
            continue;
        }
        if !client.config_exists || client.error.is_some() {
            continue;
        }
        // A shared entry is written once, by its carrier against the owner's
        // receipt (section 6.8). A joined member never writes.
        let path_lock = if shared::shares_entry_with(&client.id).is_empty() {
            Ok(None)
        } else {
            shared::lock_client(&client.id)
        };
        let _path_lock = match path_lock {
            Ok(lock) => lock,
            Err(error) => {
                outcome.failed.push((client.id.clone(), error));
                continue;
            }
        };
        let group = shared::derive(&client.id, managed).ok().flatten();
        let carrier = group.as_ref().and_then(|group| group.carrier.clone());
        if carrier
            .as_ref()
            .is_some_and(|carrier| *carrier != client.id)
        {
            continue;
        }
        let writer = group
            .and_then(|group| group.owner)
            .filter(|_| carrier.is_some())
            .unwrap_or_else(|| client.id.clone());
        // Find our entry by identity (recognizes the legacy `conduit` name too), so
        // a pre-rename entry is migrated rather than missed.
        let entry = gateway_entry_for_client(&client.id, &client.servers);
        let Some(entry) = entry else {
            continue;
        };
        let stored = entry.command.as_deref().unwrap_or("");
        let entry_name = entry.name.as_str();
        let state = entry_state_for(
            gateway_entry_for_client(&client.id, &client.servers),
            managed.get(&client.id),
        );
        if state == GatewayEntryState::Customized {
            eprintln!(
                "toolport: leaving {}'s '{}' entry alone - custom configuration (not managed \
                 by Toolport); command={}",
                client.id,
                entry_name,
                if stored.is_empty() { "none" } else { stored },
            );
            outcome.customized.push(client.id.clone());
            continue;
        }
        // Entries written before a client's format required a field (VS Code's
        // `type`) get just that field added; the rest stays as the user left it.
        if let Err(error) = backfill_client_fields(&client.id, entry_name) {
            if backup_vault::is_locked_error(&error) {
                outcome.deferred.push(client.id.clone());
                continue;
            }
            let msg = format!(
                "toolport: could not add required fields to {}'s gateway entry: {error}",
                client.id
            );
            eprintln!("{msg}");
            crate::gatewaylog::append(&msg);
            outcome.failed.push((client.id.clone(), error));
            continue;
        }
        // Raw config text for profile preservation + legacy CONDUIT_* env detection.
        let config_text = find_def(&client.id)
            .and_then(|def| resolved_definition_path(&def).ok())
            .and_then(|path| read_config_file(&path).ok());
        let prior_id = find_def(&client.id).and_then(|def| {
            config_text.as_deref().and_then(|text| {
                location_launch_id(def.format, entry_name, text)
                    .ok()
                    .flatten()
            })
        });
        let reclaim_main = main_location_identity_changed(&client.id, prior_id.as_deref());
        let location_identity_changed = (client.id.contains('@')
            && prior_id.as_deref() != Some(client.id.as_str()))
            || reclaim_main;
        let legacy_ownership = locations::legacy_gateway_ownership(&client.id);
        let duplicate_gateways = client
            .servers
            .iter()
            .filter(|server| {
                if legacy_ownership {
                    detected_is_gateway(server)
                } else {
                    gateway_identity_matches(&server.name, &server.name, None)
                }
            })
            .count()
            > 1;
        let handled = managed
            .get(&client.id)
            .map_or(&[][..], |record| record.codex_settings.as_slice());
        if !duplicate_gateways
            && !location_identity_changed
            && !client_gateway_entry_needs_rewrite(
                &client.id,
                entry_name,
                stored,
                current,
                config_text.as_deref(),
                handled,
                managed.get(&client.id),
            )
            && entry
                .env_keys
                .iter()
                .any(|key| key == crate::brand::CLIENT_ID || key == crate::brand::ATTRIBUTION_ID)
        {
            // Nothing to write. Codex settings the user already set still count as
            // handled, so deleting one later does not bring it back.
            if let Some(marked) = managed
                .get(&client.id)
                .and_then(|record| codex_settings_marked(&client.id, record))
            {
                outcome.repointed.push((client.id.clone(), marked));
            }
            continue;
        }
        let rewrite = find_def(&client.id)
            .ok_or("Unknown client".to_string())
            .and_then(|def| {
                let path = resolved_definition_path(&def)?;
                mutation::run(&writer, &path, def.format, || {
                    let fresh = read_client(&def);
                    if entry_state_for(
                        gateway_entry_for_client(&client.id, &fresh.servers),
                        managed.get(&client.id),
                    ) != GatewayEntryState::Managed
                    {
                        return Err(
                            "Client gateway changed during repoint; leaving it untouched".into(),
                        );
                    }
                    // Copy access under the config lock, before changing its
                    // identity. A failed registry write must stop adoption.
                    if def.location.is_some() {
                        inherit_location_access(
                            &client.id,
                            def.format,
                            entry_name,
                            &read_config_file(&path)?,
                        )?;
                    }
                    if !duplicate_gateways
                        && !client_gateway_entry_needs_rewrite(
                            &client.id,
                            entry_name,
                            stored,
                            current,
                            config_text.as_deref(),
                            handled,
                            managed.get(&client.id),
                        )
                    {
                        backfill_gateway_identity(&def, &path, entry_name, &client.id, &writer)?;
                        let mut updated =
                            repair_gateway_entry(def.format, &path, entry_name, &client.id)?;
                        updated.command = Some(current.to_string());
                        let detected = read_client(&def);
                        let server = detected
                            .servers
                            .iter()
                            .find(|s| s.name == entry_name)
                            .ok_or("Gateway disappeared during identity repair")?;
                        let had_record = managed.contains_key(&client.id);
                        let mut managed = managed
                            .get(&client.id)
                            .cloned()
                            .unwrap_or_else(|| ManagedEntry::from_gateway_entry(&updated));
                        managed.command = current.to_string();
                        managed.args = server.args.clone();
                        for key in &server.env_keys {
                            managed.env.entry(key.clone()).or_default();
                        }
                        // Only the identity was added to the file, not a data folder.
                        if !server.env_keys.iter().any(|key| key == DATA_DIR_ENV) {
                            managed.env.remove(DATA_DIR_ENV);
                        } else if !had_record {
                            managed.env.insert(DATA_DIR_ENV.into(), String::new());
                        }
                        managed
                            .env
                            .insert(crate::brand::ATTRIBUTION_ID.into(), client.id.clone());
                        if client.id.contains('@') || reclaim_main {
                            managed
                                .env
                                .insert(crate::brand::CLIENT_ID.into(), client.id.clone());
                        }
                        if let Some(marked) = codex_settings_marked(&client.id, &managed) {
                            managed = marked;
                        }

                        Ok(WriteOutcome {
                            existed_before: true,
                            path: path.display().to_string(),
                            backup: None,
                            managed: Some(managed),
                            restored: Vec::new(),
                            used_move_record: false,
                            revision: None,
                            warnings: Vec::new(),
                            recovery_path: None,
                        })
                    } else {
                        let mut entry =
                            repair_gateway_entry(def.format, &path, entry_name, &client.id)?;
                        entry.command = Some(current.to_string());
                        let text = read_config_file(&path).ok();
                        // A repair is not a Connect: it adds only the Codex settings a
                        // launch would add, so a handled key stays as the user left it
                        // and an entry without a record keeps its removals.
                        keep_only_missing_codex_settings(
                            &client.id,
                            entry_name,
                            text.as_deref(),
                            handled,
                            &mut entry,
                        );
                        // Nor does it move a data folder pin this Toolport did not write.
                        let kept_pin = text.as_deref().is_some_and(|text| {
                            keep_foreign_data_dir_pin(
                                &mut entry,
                                def.format,
                                text,
                                entry_name,
                                managed.get(&client.id),
                            )
                        });
                        let mut write = if writer == client.id {
                            install_or_remove(&client.id, Some(&entry))?
                        } else {
                            shared::write_entry(
                                Some(&writer),
                                &client.id,
                                &path,
                                def.format,
                                &entry,
                            )?
                        };
                        // Owned, but not a value this Toolport wrote, so never stale.
                        if kept_pin {
                            if let Some(record) = write.managed.as_mut() {
                                record.env.insert(DATA_DIR_ENV.into(), String::new());
                            }
                        }
                        Ok(write)
                    }
                })
            });
        match rewrite {
            Ok(write) => match write.managed {
                Some(m) => outcome.repointed.push((client.id.clone(), m)),
                // Written, but no ownership snapshot came back, so the registry
                // would keep the superseded command and read this entry as
                // Customized on the next pass - i.e. we would stop maintaining a
                // client we just rewrote. Worth recording rather than assuming.
                None => outcome.failed.push((
                    client.id.clone(),
                    "config was written but returned no ownership record".to_string(),
                )),
            },
            // Nothing was written: the backup that must come first needs the
            // keyring. Not a failure, and not a reason to ask for an unlock.
            Err(error) if backup_vault::is_locked_error(&error) => {
                crate::gatewaylog::append(&format!(
                    "toolport: {}'s gateway entry will be refreshed once the keyring is unlocked",
                    client.id
                ));
                outcome.deferred.push(client.id.clone());
            }
            Err(error) => {
                let msg = repoint_failure_message(&client.id, stored, current, &error);
                eprintln!("{msg}");
                crate::gatewaylog::append(&msg);
                outcome.failed.push((client.id.clone(), error.to_string()));
            }
        }
    }
    outcome
}

/// Says what the pass was doing: a new gateway path is a re-point, the same
/// path is a refresh of the entry's settings.
fn repoint_failure_message(client_id: &str, stored: &str, current: &str, error: &str) -> String {
    if stored == current {
        format!("toolport: could not refresh {client_id}'s gateway entry ({current}): {error}")
    } else {
        format!(
            "toolport: could not re-point {client_id}'s gateway entry from {} to {current}: {error}",
            if stored.is_empty() { "none" } else { stored },
        )
    }
}

/// [`backfill_required_fields`] for one client's owned entry, under the config lock
/// and with a backup first. A no-op for formats without required fields and for an
/// entry that already has them, so the file is only touched when it needs it.
fn backfill_client_fields(client_id: &str, entry_name: &str) -> Result<(), String> {
    let Some(def) = find_def(client_id) else {
        return Ok(());
    };
    if !matches!(
        def.format,
        Format::JsonServers | Format::JsonCursorMcpServers | Format::JsonCopilotMcpServers
    ) {
        return Ok(());
    }
    let path = resolved_definition_path(&def)?;
    let needed = |text: &str| -> Result<bool, String> {
        let root = read_existing_json(text, true)?;
        let key = if matches!(def.format, Format::JsonServers) {
            "servers"
        } else {
            "mcpServers"
        };
        Ok(root
            .get(key)
            .and_then(|servers| servers.get(entry_name))
            .is_some_and(|entry| !missing_required_fields(def.format, entry).is_empty()))
    };
    if !needed(&read_config_file(&path)?)? {
        return Ok(());
    }
    mutation::run(client_id, &path, def.format, || {
        if needed(&read_config_file(&path)?)? {
            backup_file(client_id, &path)?;
            backfill_required_fields(def.format, &path, entry_name)?;
        }
        Ok(())
    })
}

/// Repair Toolport's entry in every Claude Code config EXCEPT the one
/// [`client_config_path`] resolves, which the pass above already handled.
///
/// Strictly a repair, never an install. A file is touched only when it already holds
/// an entry of ours whose command is one of our gateway binaries
/// ([`gateway_entry_needs_rewrite`] gates on [`command_is_gateway_binary`]). A Claude
/// profile that deliberately has no Toolport keeps not having one, and a hand-written
/// entry under our name stays the user's. That distinction is why this is separate
/// from the connect path rather than folded into it: connecting is a decision the user
/// makes per profile, but a config we already wrote going stale is our bug to fix.
///
/// The registry ownership record is deliberately not written here. It is keyed by
/// client id, and all of these files are `claude-code`, so recording a sibling would
/// overwrite the resolved config's snapshot and make the next pass read that one as
/// Customized - i.e. we would stop maintaining the config we actually manage.
fn repoint_other_claude_configs(current: &str, outcome: &mut RepointOutcome) {
    let Ok(saved) = locations::saved() else {
        return;
    };
    let mut maintained: Vec<_> = machine_defs(false)
        .iter()
        .filter_map(|def| resolved_definition_path(def).ok())
        .collect();
    maintained.extend(saved.into_iter().map(|row| row.config_path));
    let others: Vec<PathBuf> = claude_code_config_paths()
        .into_iter()
        .filter(|path| {
            !maintained
                .iter()
                .any(|known| locations::same_path(known, path))
        })
        .collect();
    repoint_other_claude_configs_in(current, &others, outcome);
}

fn repoint_other_claude_configs_in(
    current: &str,
    others: &[PathBuf],
    outcome: &mut RepointOutcome,
) {
    for repair in claude_configs_needing_repair(others, current) {
        let ClaudeRepair { path, stored, .. } = repair;
        let write = repair_secondary_claude_config(&path, current);
        match write {
            Ok(()) => {
                let msg = format!(
                    "toolport: re-pointed a secondary Claude Code config at {} from {stored} to {current}",
                    path.display(),
                );
                eprintln!("{msg}");
                crate::gatewaylog::append(&msg);
                outcome.extra_claude_repointed.push(path);
            }
            // The backup the write needs waits for the keyring: retried with
            // the other clients waiting for it, not reported as failed.
            Err(error) if backup_vault::is_locked_error(&error) => {
                outcome.deferred.push(format!(
                    "secondary Claude Code config at {}",
                    path.display()
                ));
            }
            Err(error) => {
                let msg = format!(
                    "toolport: could not re-point the secondary Claude Code config at {}: {error}",
                    path.display(),
                );
                eprintln!("{msg}");
                crate::gatewaylog::append(&msg);
                outcome.extra_claude_failed.push((path, error));
            }
        }
    }
}

fn repair_secondary_claude_config(path: &Path, current: &str) -> Result<(), String> {
    mutation::run("claude-code", path, Format::JsonMcpServers, || {
        // Selection happened before the mutation lock. Respect a subsequent edit.
        let fresh = claude_configs_needing_repair(&[path.to_path_buf()], current)
            .pop()
            .ok_or("Secondary gateway changed before repair; leaving it untouched")?;
        let (entry_name, _) = claude_gateway_entry_in(&read_config_file(path)?)
            .ok_or("Secondary gateway disappeared before repair")?;
        backup_secondary_claude_file(path)?;
        if !gateway_entry_needs_rewrite(&entry_name, &fresh.stored, current, None) {
            return moved::backfill_identity(
                Format::JsonMcpServers,
                path,
                &entry_name,
                "claude-code-secondary",
            );
        }
        let mut entry = repair_gateway_entry(
            Format::JsonMcpServers,
            path,
            &entry_name,
            "claude-code-secondary",
        )?;
        entry.command = Some(current.to_string());
        edit_json_gateway(path, "mcpServers", Some(&entry), true)
    })
}

/// One secondary Claude config that needs its gateway entry repaired.
#[derive(Debug, PartialEq, Eq)]
struct ClaudeRepair {
    path: PathBuf,
    /// This file's own `TOOLPORT_PROFILE`. These configs are scoped independently, so
    /// the resolved config's profile is not necessarily this one's, and a repair that
    /// dropped it would silently unscope a client.
    profile: Option<String>,
    /// What the entry pointed at before, for the log.
    stored: String,
}

/// Decide which of `paths` need repair, reading but never writing.
///
/// Legacy secondary repair selection, retained for regression tests against
/// real files without a home directory, a `CLAUDE_CONFIG_DIR`, or an installed gateway
/// binary to resolve. The caller does the writing.
fn claude_configs_needing_repair(paths: &[PathBuf], current: &str) -> Vec<ClaudeRepair> {
    let mut out = Vec::new();
    for path in paths {
        let Ok(text) = read_config_file(path) else {
            continue;
        };
        let Some((entry_name, stored)) = claude_gateway_entry_in(&text) else {
            continue;
        };
        if !command_is_gateway_binary(&stored) {
            continue;
        }
        if !gateway_entry_needs_rewrite(&entry_name, &stored, current, Some(&text))
            && serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| {
                    v["mcpServers"][&entry_name]["env"][crate::brand::CLIENT_ID]
                        .as_str()
                        .or_else(|| {
                            v["mcpServers"][&entry_name]["env"][crate::brand::ATTRIBUTION_ID]
                                .as_str()
                        })
                        .map(str::to_string)
                })
                .is_some()
        {
            continue;
        }
        out.push(ClaudeRepair {
            path: path.clone(),
            profile: profile_from_config_text(&text),
            stored,
        });
    }
    out
}

/// Our gateway entry's `(name, command)` in a `.claude.json`, by identity rather than
/// by exact name, so a pre-rename `conduit` entry is found too.
///
/// Returns None on unparseable text rather than treating it as "no entry": these files
/// hold Claude Code's entire application state, and a transient parse failure must not
/// be read as an invitation to write.
fn claude_gateway_entry_in(text: &str) -> Option<(String, String)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let servers = value.get("mcpServers")?.as_object()?;
    let name = owned_gateway_name(servers.keys().map(String::as_str)).or_else(|| {
        servers
            .iter()
            .find(|(_, value)| {
                value["command"]
                    .as_str()
                    .is_some_and(command_is_gateway_binary)
            })
            .map(|(name, _)| name.as_str())
    })?;
    Some((
        name.to_string(),
        servers[name]
            .get("command")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string(),
    ))
}

/// Record a re-point pass in the gateway log.
///
/// This runs in the desktop app, whose stderr no one ever sees, so until now a
/// re-point left no durable trace at all: a pass that migrated every client and a
/// pass that silently skipped six of them produced identical evidence. The log is
/// what `gather_diagnostics` bundles, so a stale-gateway report can be answered
/// from it instead of reconstructed from file mtimes.
fn log_repoint_outcome(current: &str, outcome: &RepointOutcome) {
    if outcome.repointed.is_empty()
        && outcome.customized.is_empty()
        && outcome.failed.is_empty()
        && outcome.deferred.is_empty()
        && outcome.extra_claude_repointed.is_empty()
        && outcome.extra_claude_failed.is_empty()
    {
        return;
    }
    let ids = |pairs: &[(String, ManagedEntry)]| {
        pairs
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let paths = |items: &[PathBuf]| {
        items
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    crate::gatewaylog::append(&format!(
        "toolport: client config refresh against {current}: {} updated [{}], {} customized [{}], {} failed [{}], {} waiting for the keyring [{}], {} secondary Claude configs re-pointed [{}], {} secondary failed [{}]",
        outcome.repointed.len(),
        ids(&outcome.repointed),
        outcome.customized.len(),
        outcome.customized.join(", "),
        outcome.failed.len(),
        outcome
            .failed
            .iter()
            .map(|(id, why)| format!("{id}: {why}"))
            .collect::<Vec<_>>()
            .join("; "),
        outcome.deferred.len(),
        outcome.deferred.join(", "),
        outcome.extra_claude_repointed.len(),
        paths(&outcome.extra_claude_repointed),
        outcome.extra_claude_failed.len(),
        outcome
            .extra_claude_failed
            .iter()
            .map(|(p, why)| format!("{}: {why}", p.display()))
            .collect::<Vec<_>>()
            .join("; "),
    ));
}

/// Serializes tests that read or mutate the process-global env vars these resolvers depend on
/// (`XDG_*`, `GOOSE_PATH_ROOT`, `CLAUDE_CONFIG_DIR`). The env is process-global and Rust runs
/// tests in parallel, so a test in ANY module that sets one of those keys must hold this lock,
/// not a lock of its own. Poison is recovered: a panic elsewhere shouldn't wedge these.
#[cfg(test)]
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Client path overrides stay thread-local so parallel child launchers retain the
/// runner's OS paths. Other keys still use the process environment and require
/// [`env_test_lock`]. Lives beside the lock so other modules' tests use both.
#[cfg(test)]
pub(crate) struct EnvRestore {
    key: &'static str,
    previous: Option<Option<std::ffi::OsString>>,
    client_previous: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl EnvRestore {
    pub(crate) fn set(key: &'static str, value: &Path) -> Self {
        let previous = if test_paths::is_client_path_key(key) {
            None
        } else {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Some(previous)
        };
        let client_previous = test_paths::set(key, Some(value.as_os_str().to_owned()));
        Self {
            key,
            previous,
            client_previous,
        }
    }

    /// Leave `key` unset, for clients that tell an unset variable from a blank one.
    pub(crate) fn unset(key: &'static str) -> Self {
        let previous = if test_paths::is_client_path_key(key) {
            None
        } else {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Some(previous)
        };
        let client_previous = test_paths::set(key, None);
        Self {
            key,
            previous,
            client_previous,
        }
    }
}

/// Isolate every ambient client override and OS directory input. Hold env_test_lock.
#[cfg(test)]
fn isolated_client_env(root: &Path) -> Vec<EnvRestore> {
    let mut env: Vec<_> = [
        "CLAUDE_CONFIG_DIR",
        "GOOSE_PATH_ROOT",
        "CODEX_HOME",
        "GEMINI_CLI_HOME",
        "CRUSH_GLOBAL_CONFIG",
        "AMP_SETTINGS_FILE",
        "COPILOT_HOME",
        "GROK_HOME",
        "QWEN_HOME",
        "KIMI_CODE_HOME",
        "DSH_HOME",
        "REASONIX_HOME",
        "REASONIX_STATE_HOME",
        "VIBE_HOME",
        "CODEWHALE_HOME",
        "CODEWHALE_CONFIG_PATH",
        "DEEPSEEK_CONFIG_PATH",
        "OPENCLAW_HOME",
        "OPENCLAW_STATE_DIR",
        "OPENCLAW_CONFIG_PATH",
        "OPENCLAW_WORKSPACE_DIR",
        "CODEBUDDY_CONFIG_DIR",
        "QODER_CONFIG_DIR",
        "AIDER_DESK_HOME_DIR",
        "AIDER_DESK_DIR",
        "SNOWFLAKE_HOME",
        "DEEPAGENTS_HOME",
        "NULLCLAW_HOME",
        "PICOCLAW_CONFIG",
        "PICOCLAW_HOME",
    ]
    .into_iter()
    .map(|key| EnvRestore::set(key, Path::new("")))
    .collect();
    env.extend(
        [
            "CODEWHALE_MCP_CONFIG",
            "DEEPSEEK_MCP_CONFIG",
            "FORGE_CONFIG",
            "OPENHANDS_PERSISTENCE_DIR",
        ]
        .into_iter()
        .map(EnvRestore::unset),
    );
    for (key, suffix) in [
        ("HOME", "home"),
        ("USERPROFILE", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("APPDATA", "roaming"),
        ("LOCALAPPDATA", "local"),
    ] {
        env.push(EnvRestore::set(key, &root.join(suffix)));
    }
    env
}

#[cfg(test)]
impl Drop for EnvRestore {
    fn drop(&mut self) {
        test_paths::set(self.key, self.client_previous.take());
        match &self.previous {
            Some(Some(value)) => std::env::set_var(self.key, value),
            Some(None) => std::env::remove_var(self.key),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn publication_failure_uses_install_gateway_except_in_appimage() {
        let _lock = crate::registry::data_dir_test_lock();
        let dir =
            std::env::temp_dir().join(format!("toolport-client-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _data = crate::registry::DataDirOverride::set(&dir);

        let expected = PathBuf::from("install/toolport-gateway");
        let resolved = gateway_path_after_publish(Err("manifest failed".into()), false, || {
            Some(expected.clone())
        })
        .unwrap();
        assert_eq!(resolved, Some(expected));
        let error = gateway_path_after_publish(Err("manifest failed".into()), true, || {
            panic!("must not use an AppImage mount")
        })
        .unwrap_err();
        assert!(error.contains("stable AppImage gateway"));
        assert!(error.contains("temporary mount"));
        assert!(
            gateway_path_after_publish(Ok(None), true, || panic!("temporary fallback")).is_err()
        );
        assert_eq!(
            gateway_path_after_publish(Ok(Some(PathBuf::from("published"))), true, || panic!(
                "already published"
            ))
            .unwrap(),
            Some(PathBuf::from("published"))
        );
        assert!(crate::telemetry::flush_for_test(
            std::time::Duration::from_secs(5)
        ));
        assert!(std::fs::read_to_string(dir.join("gateway.log"))
            .unwrap()
            .contains("publication failed"));
        drop(_data);
        assert!(crate::telemetry::retire_dir_for_test(
            &dir,
            std::time::Duration::from_secs(5)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::*;

    /// Only Toolport's own backups folder holds wrapped copies. A user config
    /// that happens to live under some other folder named `backups` is native.
    #[test]
    fn configs_under_a_foreign_backups_folder_stay_native() {
        crate::secrets::tests::with_isolated_vault(|| {
            let root = std::env::temp_dir().join(format!(
                "toolport-foreign-backups-{}-{}",
                std::process::id(),
                epoch_millis()
            ));
            let path = root.join("backups/.codex/config.toml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let secret = "sk-foreign-backups-folder-fixture";
            let text = format!("[mcp_servers.native.env]\nAPI_KEY = \"{secret}\"\n");
            backup_storage::register("native", "API_KEY", secret);
            let written = atomic_write(&path, &text);
            backup_storage::clear();
            written.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(read_config_file_disk(&path).unwrap(), text);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn operating_system_errors_name_the_config_file() {
        let path = home().unwrap().join(".cursor").join("mcp.json");
        let shown = format!("~/{}", Path::new(".cursor").join("mcp.json").display());
        let denied = "Permission denied (os error 13)".to_string();
        assert_eq!(
            name_file_in_error(&path, denied.clone()),
            format!("{shown}: {denied}")
        );
        // Named once, whichever form the error already uses.
        for named in [
            format!("{shown}: {denied}"),
            format!("could not open {}: {denied}", path.display()),
        ] {
            assert_eq!(name_file_in_error(&path, named.clone()), named);
        }
        // Toolport's own messages are left as they are.
        let own = "Client config changed. Review it again.".to_string();
        assert_eq!(name_file_in_error(&path, own.clone()), own);
        let outside = std::env::temp_dir().join("toolport-outside-home.json");
        assert_eq!(
            name_file_in_error(&outside, denied.clone()),
            format!("{}: {denied}", outside.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_or_unreadable_configs_name_the_file() {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores the permission bits these failures come from.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "toolport-unwritable-config-{}-{}",
            std::process::id(),
            epoch_millis()
        ));
        let folder = root.join("client");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("mcp.json");
        std::fs::write(&path, "{}").unwrap();
        let mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let revision = crate::registry::client_file::read(&path).unwrap();
        mode(&path, 0o444);
        mode(&folder, 0o555);
        let write = crate::registry::client_file::commit(&path, &revision, Some("{\"a\":1}"));
        let remove = crate::registry::client_file::commit(&path, &revision, None);
        mode(&folder, 0o755);
        mode(&path, 0o000);
        let read = crate::registry::client_file::read(&path).map(|_| ());
        let disk = read_config_file_disk(&path).map(|_| ());
        mode(&path, 0o644);
        std::fs::remove_dir_all(&root).unwrap();
        // As the error shows it: `~/...` when HOME holds the temp folder.
        let shown = name_file_in_error(&path, "(os error 0)".into())
            .trim_end_matches(": (os error 0)")
            .to_string();
        for (what, result) in [
            ("write", write),
            ("remove", remove),
            ("read", read),
            ("disk read", disk),
        ] {
            let error = result.expect_err(what);
            assert!(
                error.contains("(os error") && error.contains(&shown),
                "{what}: {error}"
            );
        }
    }

    #[test]
    fn client_parse_diagnostics_never_expose_credential_source() {
        let _data = crate::registry::DataDirTestEnv::new("client-safe-parse-errors");
        let log = crate::registry::conduit_dir()
            .unwrap()
            .join("safe-error.log");
        let credential = "sk-d2-private-fixture-never-display";
        let toml = format!("[mcp_servers.native.env]\nAPI_KEY = \"{credential}\" invalid\n");
        let json = format!("{{\"mcpServers\":{{}},\"{credential}\":invalid}}");
        for (format, text) in [
            (Format::TomlMcpServers, toml),
            (Format::JsonMcpServers, json),
        ] {
            let error = parse_client_content(format, &text).unwrap_err();
            assert!(
                !error.contains(credential),
                "diagnostic leaked a config value: {error}"
            );
            crate::gatewaylog::append_to(&log, &error);
            assert!(!std::fs::read_to_string(&log).unwrap().contains(credential));
            let event = serde_json::to_value(disconnect::ClientResult {
                client_id: "codex".into(),
                path: "config.toml".into(),
                dry_run: false,
                error: Some(error.clone()),
                warnings: Vec::new(),
            })
            .unwrap();
            assert!(!event.to_string().contains(credential));
            assert!(error.contains("line") && error.contains("column"));
        }
    }

    use crate::registry::EnvVar;

    #[test]
    fn location_display_adoption_preserves_foreign_gateway_and_inherits_owned_access() {
        let data = crate::registry::DataDirTestEnv::new("location-adoption-foreign-r2");
        for (mode, stale, recorded) in [
            ("identity", false, false),
            ("stale", true, false),
            ("recorded", true, true),
        ] {
            let folder = data.dir.join(mode);
            std::fs::create_dir(&folder).unwrap();
            let gateway = data.dir.join("toolport-gateway");
            std::fs::write(&gateway, "fixture").unwrap();
            let stored = if stale {
                "/missing/toolport-gateway"
            } else {
                gateway.to_str().unwrap()
            };
            let original = serde_json::json!({"mcpServers": {
                "foreign": {"command": stored, "args": ["--http", "9999"], "env": {"TOOLPORT_CLIENT_ID": "foreign-client", "KEEP": "foreign"}},
                "toolport": {"command": stored, "env": {"TOOLPORT_CLIENT_ID": "claude-code"}},
                "notes": {"command": "notes"}
            }});
            std::fs::write(folder.join(".claude.json"), original.to_string()).unwrap();
            let id = add_client_location("claude-code", folder.to_str().unwrap()).unwrap();
            let mut registry = crate::registry::Registry::default();
            for scope in ["work", "foreign-access"] {
                registry.profiles.push(
                    serde_json::from_value(serde_json::json!({"id":scope,"name":scope})).unwrap(),
                );
            }
            registry
                .client_scopes
                .insert("claude-code".into(), "work".into());
            registry
                .client_scopes
                .insert("foreign-client".into(), "foreign-access".into());
            if recorded {
                let entry: ServerEntry = serde_json::from_value(serde_json::json!({"id":"toolport", "name":"toolport", "transport":"stdio", "command":stored,
                    "env":[{"key":"TOOLPORT_CLIENT_ID", "value":"claude-code", "secret":false}]})).unwrap();
                registry.set_client_managed_entry(&id, ManagedEntry::from_gateway_entry(&entry));
            }
            crate::registry::save(&registry).unwrap();
            let rows = detect_clients_for_display_in(
                vec![find_def(&id).unwrap()],
                registry,
                Some(gateway.clone()),
            )
            .unwrap();
            assert!(rows[0].error.is_none(), "{mode}: {:?}", rows[0].error);
            let after = mutation::value(
                Format::JsonMcpServers,
                Some(&std::fs::read_to_string(&rows[0].config_path).unwrap()),
            )
            .unwrap();
            assert_eq!(
                after["mcpServers"]["foreign"], original["mcpServers"]["foreign"],
                "{mode}"
            );
            assert_eq!(
                after["mcpServers"]["notes"],
                original["mcpServers"]["notes"]
            );
            assert_eq!(
                after["mcpServers"]["toolport"]["env"]["TOOLPORT_CLIENT_ID"], id,
                "{mode}"
            );
            // A rewrite names the data folder; adding only the identity does not.
            assert_eq!(
                after["mcpServers"]["toolport"]["env"]
                    .get(DATA_DIR_ENV)
                    .is_some(),
                stale && cfg!(all(unix, not(target_os = "macos"))),
                "{mode}"
            );
            assert_eq!(
                after["mcpServers"]["toolport"]["command"],
                gateway.to_str().unwrap()
            );
            let registry = crate::registry::load().unwrap();
            assert_eq!(
                registry.client_scopes.get(&id).map(String::as_str),
                Some("work"),
                "{mode}"
            );
            assert_eq!(
                resolve_entry_state(&rows[0].servers, registry.client_managed_entries.get(&id)),
                GatewayEntryState::Managed
            );
        }
    }

    #[test]
    fn location_display_does_not_adopt_a_foreign_only_gateway() {
        let data = crate::registry::DataDirTestEnv::new("location-foreign-only-r2");
        let folder = data.dir.join("foreign-only");
        std::fs::create_dir(&folder).unwrap();
        let original = r#"{"mcpServers":{"foreign":{"command":"/old/toolport-gateway","env":{"TOOLPORT_CLIENT_ID":"claude-code"}}}}"#;
        std::fs::write(folder.join(".claude.json"), original).unwrap();
        let id = add_client_location("claude-code", folder.to_str().unwrap()).unwrap();
        let gateway = data.dir.join("toolport-gateway");
        std::fs::write(&gateway, "fixture").unwrap();
        let rows = detect_clients_for_display_in(
            vec![find_def(&id).unwrap()],
            crate::registry::Registry::default(),
            Some(gateway),
        )
        .unwrap();
        assert!(rows[0].error.is_none());
        assert_eq!(
            std::fs::read_to_string(&rows[0].config_path).unwrap(),
            original
        );
        assert_eq!(
            resolve_entry_state(&rows[0].servers, None),
            GatewayEntryState::Absent
        );
    }

    #[test]
    fn unsaved_secondary_claude_configs_are_repaired_and_keep_gateway_references() {
        let data = crate::registry::DataDirTestEnv::new("location-startup-upkeep");
        let home = data.dir.join("home");
        std::fs::create_dir(&home).unwrap();
        let old = data.dir.join("toolport-gateway-1.19.0");
        let current = data
            .dir
            .join("Toolport/bin/toolport-gateway-2.0.0-preview.9");
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::write(&old, "old fixture").unwrap();
        std::fs::write(&current, "current fixture").unwrap();
        let original = serde_json::json!({"mcpServers":{"toolport":{"command":old.to_str().unwrap(),"env":{"TOOLPORT_CLIENT_ID":"claude-code", "TOOLPORT_PROFILE":"work"}}}}).to_string();
        for folder in [
            ".claude2",
            ".claude-backup-2026",
            ".claude.bak",
            ".claudesync",
        ] {
            std::fs::create_dir(home.join(folder)).unwrap();
            std::fs::write(home.join(folder).join(".claude.json"), &original).unwrap();
        }
        let dirs = legacy_claude_profile_dirs(&home).unwrap();
        let paths: Vec<_> = claude_code_config_paths_from(&home, None, &dirs)
            .into_iter()
            .filter(|path| path.is_file())
            .collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(referenced_gateway_paths_for(&[], &paths), Some(vec![old]));
        let mut outcome = RepointOutcome::default();
        repoint_other_claude_configs_in(current.to_str().unwrap(), &paths, &mut outcome);
        assert_eq!(outcome.extra_claude_repointed, paths);
        assert!(outcome.extra_claude_failed.is_empty());
        assert_eq!(
            referenced_gateway_paths_for(&[], &paths),
            Some(vec![current.clone()])
        );
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths[0]).unwrap()).unwrap();
        assert_eq!(
            after["mcpServers"]["toolport"]["command"],
            current.to_str().unwrap()
        );
        assert_eq!(
            after["mcpServers"]["toolport"]["env"]["TOOLPORT_PROFILE"],
            "work"
        );
        for folder in [".claude.bak", ".claudesync"] {
            assert_eq!(
                std::fs::read_to_string(home.join(folder).join(".claude.json")).unwrap(),
                original
            );
        }
        assert!(locations::saved().unwrap().is_empty());
    }

    #[test]
    fn one_location_repoint_error_does_not_hide_or_block_a_healthy_location() {
        let data = crate::registry::DataDirTestEnv::new("location-repoint-row-error");
        let mut definitions = Vec::new();
        for name in ["bad", "good"] {
            let folder = data.dir.join(name);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join(".claude.json"), r#"{"mcpServers":{"toolport":{"command":"/old/toolport-gateway","env":{"TOOLPORT_CLIENT_ID":"claude-code"}}}}"#).unwrap();
            let id = add_client_location("claude-code", folder.to_str().unwrap()).unwrap();
            let def = find_def(&id).unwrap();
            if name == "bad" {
                let config_path = resolved_definition_path(&def).unwrap();
                let record = restore::record_path(&id, &config_path).unwrap();
                std::fs::create_dir_all(record.parent().unwrap()).unwrap();
                std::fs::write(record, "broken snapshot").unwrap();
            }
            definitions.push(def);
        }
        let gateway = data.dir.join("toolport-gateway");
        std::fs::write(&gateway, "fixture").unwrap();
        let rows = detect_clients_for_display_in(
            definitions,
            crate::registry::Registry::default(),
            Some(gateway),
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].error.is_some());
        assert!(rows[1].error.is_none());
        assert!(rows[1].gateway_installed);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&rows[1].config_path).unwrap()).unwrap();
        assert_eq!(
            config["mcpServers"]["toolport"]["env"]["TOOLPORT_CLIENT_ID"],
            rows[1].id
        );
    }

    #[test]
    fn display_scan_keeps_healthy_rows_when_another_location_cannot_be_saved() {
        let data = crate::registry::DataDirTestEnv::new("location-row-error");
        // A directory in place of the location store makes remembering fail.
        std::fs::create_dir(data.dir.join("client-locations.json")).unwrap();
        let config = data.dir.join(".claude.json");
        std::fs::write(&config, r#"{"mcpServers":{"notes":{"command":"notes"}}}"#).unwrap();
        let mut bad = defs()
            .into_iter()
            .find(|def| def.id == "claude-code")
            .unwrap();
        bad.location = Some(locations::ClientLocation {
            id: "claude-code@fixture".into(),
            manual: true,
            client_type: "claude-code".into(),
            name: "Claude Code (fixture)".into(),
            config_path: config,
        });
        let good = defs().into_iter().find(|def| def.id == "codex").unwrap();
        let rows = detect_clients_for_display_in(
            vec![bad, good],
            crate::registry::Registry::default(),
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].error.is_some());
        assert!(rows[1].error.is_none());
        assert_eq!(rows[0].servers[0].name, "notes");
    }

    #[test]
    fn configured_claude_path_keeps_the_main_identity_and_registry_settings() {
        let data = crate::registry::DataDirTestEnv::new("location-main-identity");
        let _env_lock = env_test_lock();
        let _home = TestHome::set(&data.dir);
        let default = data.dir.join(".claude.json");
        std::fs::write(&default, "{}").unwrap();
        let folder = data.dir.join(".claude-work");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(".claude.json"), r#"{"mcpServers":{"toolport":{"command":"/usr/bin/toolport-gateway", "env":{"TOOLPORT_CLIENT_ID":"claude-code"}},"notes":{"command":"notes"}}}"#).unwrap();
        let _override = EnvRestore::set("CLAUDE_CONFIG_DIR", &folder);
        let paths = claude_code_config_paths();
        assert!(paths.contains(&default));
        assert!(paths.contains(&folder.join(".claude.json")));
        let mut registry = crate::registry::Registry::default();
        registry
            .client_discovery
            .insert("claude-code".into(), "full".into());
        crate::registry::save(&registry).unwrap();
        locations::remember(&locations::ClientLocation {
            id: "claude-code@claude-work".into(),
            manual: false,
            client_type: "claude-code".into(),
            name: "Claude Code (claude-work)".into(),
            config_path: folder.join(".claude.json"),
        })
        .unwrap();
        assert_eq!(
            machine_defs(true)
                .iter()
                .filter(|def| resolved_definition_path(def).ok().as_deref()
                    == Some(folder.join(".claude.json").as_path()))
                .count(),
            1
        );
        assert_eq!(
            add_client_location("claude-code", folder.to_str().unwrap()).unwrap(),
            "claude-code"
        );
        let rows = detect_clients_with_inspection(false).unwrap();
        let main = rows
            .iter()
            .find(|client| client.id == "claude-code")
            .unwrap();
        assert!(main.gateway_installed);
        assert!(main.servers.iter().any(|server| server.name == "notes"));
        assert_eq!(
            crate::registry::load().unwrap().client_discovery["claude-code"],
            "full"
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn legacy_bearer_detection_accepts_whitespace_and_requires_a_token_boundary() {
        let mut server = gateway_server("toolport", "npx");
        for separator in [" ", "\t", "\n", "\r\n", "\u{2003}"] {
            server.args = vec![
                "mcp-remote".into(),
                format!("Authorization: Bearer{separator}fixture-canary"),
            ];
            assert!(has_legacy_bearer_argv(&server), "{separator:?}");
        }
        for value in ["BearerToken", "Bearer\t${TOKEN}", "Bearer\t "] {
            server.args[1] = format!("Authorization: {value}");
            assert!(!has_legacy_bearer_argv(&server), "{value}");
        }
    }

    #[test]
    fn legacy_bearer_detection_is_read_only() {
        let mut server = gateway_server("toolport", "npx");
        server.args = ["mcp-remote", "Authorization: Bearer fixture-canary"]
            .map(str::to_string)
            .to_vec();
        assert!(has_legacy_bearer_argv(&server));
        server.args[1] = "Authorization: Bearer ${TOKEN}".into();
        assert!(!has_legacy_bearer_argv(&server));
        server.name = "custom remote".into();
        server.args[1] = "Authorization: Bearer fixture-canary".into();
        assert!(!has_legacy_bearer_argv(&server));
    }

    #[test]
    fn generated_gateway_invocation_never_carries_http_credentials() {
        // SEC-09: generated connections use our stdio adapter, never an
        // mcp-remote bridge carrying the Shared HTTP bearer in argv or env.
        for profile in [None, Some("Billing")] {
            let entry = gateway_entry(profile, "cursor").unwrap();
            assert_eq!(entry.transport, "stdio");
            assert!(entry.args.is_empty());
            assert!(entry.url.is_none());
            assert!(!entry.inherit_env);
            assert!(entry
                .env
                .iter()
                .all(|e| { e.key == crate::brand::CLIENT_ID || e.key == crate::brand::PROFILE }));
            let config = entry_to_json(&entry);
            assert!(config.get("headers").is_none());
            assert!(config.get("url").is_none());
            assert!(!config.to_string().contains("mcp-remote"));
        }
    }

    #[test]
    fn claude_code_config_follows_a_relocated_config_dir() {
        // Claude Code moves `.claude.json` when CLAUDE_CONFIG_DIR is set. Resolving
        // only `~/.claude.json` leaves the relocated copy pinned to whichever
        // versioned gateway binary was current when it was last written, and the
        // client then respawns that obsolete gateway indefinitely.
        let relocated = if cfg!(windows) {
            PathBuf::from(r"C:\Users\someone\.claude-work")
        } else {
            PathBuf::from("/home/someone/.claude-work")
        };
        assert_eq!(
            claude_config_dir_from(Some(relocated.clone().into_os_string())),
            Some(relocated.clone())
        );
        assert_eq!(
            claude_code_config_path(&relocated),
            relocated.join(".claude.json")
        );
    }

    #[test]
    fn every_claude_profile_on_the_machine_is_discovered() {
        // The resolved config is one of several. A personal `.claude` beside a work
        // `.claude-work` is the ordinary shape, and the one Toolport did not resolve
        // is exactly the one that rots.
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone"
        } else {
            "/home/someone"
        });
        let dirs = [
            ".claude-work".to_string(),
            ".claude".to_string(),
            // Backup-like folders must not become repair targets.
            ".claude.bak".to_string(),
            ".claudesync".to_string(),
            "Documents".to_string(),
        ];
        let paths = claude_code_config_paths_from(&home, Some(&home.join(".claude-work")), &dirs);
        assert_eq!(
            paths,
            vec![
                // The resolved config leads, so callers can take the head.
                home.join(".claude-work").join(".claude.json"),
                // The documented default is a file at the home root.
                home.join(".claude.json"),
                home.join(".claude").join(".claude.json"),
            ],
            "expected the override first, then the default, then sorted siblings"
        );
        for impostor in [".claude.bak", ".claudesync"] {
            assert!(!paths
                .iter()
                .any(|path| path.starts_with(home.join(impostor))));
        }
    }

    #[test]
    fn every_claude_profile_gets_a_settings_path_for_the_hook_sensor() {
        // Same discovery as the config list, and the same reason: a sensor installed
        // into only the resolved profile is blind to every session run under another
        // one, and under-reports silently (SBS-822).
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone"
        } else {
            "/home/someone"
        });
        let dirs = [
            ".claude-work".to_string(),
            ".claude".to_string(),
            ".claude.bak".to_string(),
            ".claudesync".to_string(),
        ];
        let paths = claude_settings_paths_from(&home, Some(&home.join(".claude-work")), &dirs);
        assert_eq!(
            paths,
            vec![
                home.join(".claude-work").join("settings.json"),
                // Unlike `.claude.json`, the default settings file lives INSIDE the
                // profile directory, not at the home root.
                home.join(".claude").join("settings.json"),
            ],
            "expected the override first, then the default, de-duplicated"
        );
        for impostor in [".claude.bak", ".claudesync"] {
            assert!(
                !paths.iter().any(|p| p.starts_with(home.join(impostor))),
                "{impostor} is not a Claude Code profile and must not be written"
            );
        }
    }

    #[test]
    fn a_settings_path_is_never_listed_twice() {
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone"
        } else {
            "/home/someone"
        });
        // The override commonly IS the default profile; writing it twice would take
        // two backups of one file and rewrite it needlessly.
        let paths = claude_settings_paths_from(
            &home,
            Some(&home.join(".claude")),
            &[".claude".to_string()],
        );
        assert_eq!(paths, vec![home.join(".claude").join("settings.json")]);
    }

    #[test]
    fn each_claude_profile_backs_its_settings_up_under_its_own_name() {
        // A work profile's backups must never overwrite or prune a personal profile's,
        // which is why the FULL path is the backup identity.
        let home = PathBuf::from("/home/someone");
        let personal = claude_settings_backup_name(&home.join(".claude").join("settings.json"));
        let work = claude_settings_backup_name(&home.join(".claude-work").join("settings.json"));
        assert_ne!(personal, work);

        // The case a leaf-name identity got wrong: two profiles whose directories share
        // a leaf. `prune_backups` keys on this name, so a collision here deletes one
        // profile's recovery copies (SBS-822 review).
        let other_volume =
            claude_settings_backup_name(Path::new("/mnt/work/.claude/settings.json"));
        assert_ne!(
            personal, other_volume,
            "two profiles both ending in `.claude` must not share a backup series"
        );
        assert!(personal.ends_with(".json"));
    }

    #[test]
    fn the_resolved_claude_config_is_never_listed_twice() {
        // The override commonly IS one of the siblings. Listing it twice would make
        // the repair pass rewrite the same file, and the resolved config is handled
        // by the main loop, so a duplicate is a double write, not a harmless extra.
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone"
        } else {
            "/home/someone"
        });
        let dirs = [".claude".to_string()];
        let paths = claude_code_config_paths_from(&home, Some(&home.join(".claude")), &dirs);
        assert_eq!(
            paths,
            vec![
                home.join(".claude").join(".claude.json"),
                home.join(".claude.json"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_claude_profiles_remain_in_hook_and_guard_upkeep() {
        use std::os::unix::fs::symlink;

        let root = temp_path("claude-symlink-profile");
        let home = root.join("home");
        let target = root.join("work-profile");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join(".claude.json"), "{}").unwrap();
        symlink(&target, home.join(".claude-work")).unwrap();

        let dirs = claude_profile_dirs_with_links(&home, true).unwrap();
        assert!(dirs.iter().any(|name| name == ".claude-work"));
        assert!(claude_settings_paths_from(&home, None, &dirs)
            .contains(&home.join(".claude-work/settings.json")));
        assert!(claude_profile_dirs(&home).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_profile_scan_surfaces_read_errors() {
        let missing = temp_path("missing-claude-profile-home");
        let _ = std::fs::remove_dir_all(&missing);
        assert!(claude_profile_dirs(&missing).is_err());
    }

    #[test]
    fn secondary_claude_backups_have_per_path_identities() {
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone"
        } else {
            "/home/someone"
        });
        let personal = secondary_claude_backup_name(&home.join(".claude.json"));
        let work = secondary_claude_backup_name(&home.join(".claude-work").join(".claude.json"));
        assert_ne!(personal, work);
        assert_eq!(
            secondary_claude_backup_name(&home.join(".claude-work").join(".claude.json")),
            work,
            "the identity must stay stable across launches"
        );
    }

    #[test]
    fn a_secondary_claude_config_yields_its_gateway_entry() {
        // Found by identity, so the pre-rename `conduit` entry is repaired too.
        let text = r#"{
            "mcpServers": {
                "conduit": {
                    "type": "stdio",
                    "command": "/opt/Toolport/bin/conduit-gateway-1.11.0",
                    "env": { "CONDUIT_PROFILE": "work" }
                }
            },
            "projects": {}
        }"#;
        assert_eq!(
            claude_gateway_entry_in(text),
            Some((
                "conduit".to_string(),
                "/opt/Toolport/bin/conduit-gateway-1.11.0".to_string()
            ))
        );
        // Per-file profile: a sibling is scoped independently of the resolved config.
        assert_eq!(profile_from_config_text(text).as_deref(), Some("work"));
    }

    #[test]
    fn an_unreadable_secondary_config_is_not_read_as_having_no_entry() {
        // `.claude.json` holds Claude Code's entire application state. Treating a
        // parse failure as "no gateway entry here" is how a transient failure turns
        // into a write that flattens the user's whole config.
        assert_eq!(claude_gateway_entry_in("{ not json"), None);
        assert_eq!(claude_gateway_entry_in("{}"), None);
        assert_eq!(claude_gateway_entry_in(r#"{"mcpServers":{}}"#), None);
        // A server that isn't ours is not ours, whatever it is called.
        assert_eq!(
            claude_gateway_entry_in(r#"{"mcpServers":{"sentry":{"command":"npx"}}}"#),
            None
        );
    }

    #[test]
    fn a_secondary_config_is_repaired_only_when_the_entry_is_one_of_ours() {
        // The repair pass gates on gateway_entry_needs_rewrite, whose provenance
        // check is what keeps this a repair rather than a takeover: a hand-written
        // entry under our name belongs to the user even in a config we also write.
        let current = if cfg!(windows) {
            r"C:\Users\someone\AppData\Roaming\Toolport\bin\toolport-gateway-1.13.0.exe"
        } else {
            "/home/someone/.config/Toolport/bin/toolport-gateway-1.13.0"
        };
        let stale = if cfg!(windows) {
            r"C:\Users\someone\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0.exe"
        } else {
            "/home/someone/.config/Toolport/bin/toolport-gateway-1.12.0"
        };
        assert!(
            gateway_entry_needs_rewrite("toolport", stale, current, None),
            "a superseded gateway binary is exactly what this pass exists to fix"
        );
        assert!(
            !gateway_entry_needs_rewrite("toolport", "npx", current, None),
            "a custom command must survive a pass over a secondary config"
        );
        assert!(
            !gateway_entry_needs_rewrite("toolport", "", current, None),
            "an entry with no command is not ours to rewrite"
        );
        assert!(
            !gateway_entry_needs_rewrite("toolport", current, current, None),
            "an already-current entry must not be rewritten on every launch"
        );
    }

    #[test]
    fn only_the_stale_secondary_claude_configs_are_selected_for_repair() {
        // The wiring, against real files: which of several Claude profiles actually
        // get rewritten, and with which profile preserved. This is the step that was
        // missing before - the resolved config was maintained and every other one
        // silently kept respawning whatever gateway was current the day it was
        // written.
        let dir = temp_path("claude-secondary-repair");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let current = dir
            .join("toolport-gateway-1.13.0")
            .to_string_lossy()
            .into_owned();
        std::fs::write(&current, b"binary").unwrap();

        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let stale_command = dir.join("toolport-gateway-1.12.0");
        let stale = write(
            "stale.json",
            &format!(
                r#"{{"mcpServers":{{"toolport":{{"command":{},"env":{{"TOOLPORT_PROFILE":"work"}}}}}},"projects":{{}}}}"#,
                serde_json::to_string(&stale_command.to_string_lossy().into_owned()).unwrap()
            ),
        );
        let already_current = write(
            "current.json",
            &format!(
                r#"{{"mcpServers":{{"toolport":{{"command":{}}}}}}}"#,
                serde_json::to_string(&current).unwrap()
            ),
        );
        let customized = write(
            "custom.json",
            r#"{"mcpServers":{"toolport":{"command":"npx","args":["-y","something"]}}}"#,
        );
        let no_gateway = write(
            "none.json",
            r#"{"mcpServers":{"sentry":{"command":"npx"}}}"#,
        );
        let unparseable = write("broken.json", "{ this is not json");
        let missing = dir.join("does-not-exist.json");

        let repairs = claude_configs_needing_repair(
            &[
                stale.clone(),
                already_current.clone(),
                customized,
                no_gateway,
                unparseable,
                missing,
            ],
            &current,
        );

        assert_eq!(
            repairs,
            vec![
                ClaudeRepair {
                    path: stale,
                    profile: Some("work".to_string()),
                    stored: stale_command.to_string_lossy().into_owned(),
                },
                ClaudeRepair {
                    path: already_current,
                    profile: None,
                    stored: current.clone()
                }
            ],
            "owned gateways repair missing identity as well as stale commands"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unset_or_unusable_claude_config_dir_falls_back_to_the_default() {
        assert_eq!(claude_config_dir_from(None), None);
        assert_eq!(claude_config_dir_from(Some("".into())), None);
        // Relative: resolving it would depend on Toolport's cwd, which has nothing
        // to do with where the client reads its config.
        assert_eq!(claude_config_dir_from(Some("relative/dir".into())), None);
    }

    fn relocated_abs(unix: &str, windows: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(windows)
        } else {
            PathBuf::from(unix)
        }
    }

    /// Pins the failure mode in SBS-885: an absolute `CODEX_HOME` is the
    /// directory Codex reads, so Connect must write `$CODEX_HOME/config.toml`
    /// rather than a leftover `~/.codex/config.toml`.
    #[test]
    fn an_absolute_codex_home_is_the_config_and_rules_root() {
        let relocated = relocated_abs("/work/codex", r"D:\work\codex");
        assert_eq!(
            codex_home_from(Some(relocated.clone().into_os_string())),
            Some(relocated.clone())
        );
        assert_eq!(codex_config_path(&relocated), relocated.join("config.toml"));
        let rules = codex_rules_target(&relocated, crate::instructions::Scope::Team);
        assert_eq!(rules.path, relocated.join("AGENTS.md"));
        assert_eq!(
            rules.blocked_if_present,
            Some(relocated.join("AGENTS.override.md"))
        );
    }

    #[test]
    fn an_unset_or_unusable_codex_home_falls_back_to_the_default() {
        assert_eq!(codex_home_from(None), None);
        assert_eq!(codex_home_from(Some("".into())), None);
        assert_eq!(codex_home_from(Some("relative/dir".into())), None);
    }

    /// Gemini CLI replaces the process home, then still appends `.gemini/`.
    /// Writing `$GEMINI_CLI_HOME/settings.json` would miss the live file.
    #[test]
    fn an_absolute_gemini_cli_home_nests_settings_and_rules_under_dot_gemini() {
        let relocated = relocated_abs("/work/gemini", r"D:\work\gemini");
        assert_eq!(
            gemini_cli_home_from(Some(relocated.clone().into_os_string())),
            Some(relocated.clone())
        );
        assert_eq!(
            gemini_cli_settings_path(&relocated),
            relocated.join(".gemini").join("settings.json")
        );
        assert_eq!(
            gemini_cli_rules_target(&relocated, crate::instructions::Scope::Team).path,
            relocated.join(".gemini").join("GEMINI.md")
        );
    }

    #[test]
    fn an_unset_or_unusable_gemini_cli_home_falls_back_to_the_default() {
        assert_eq!(gemini_cli_home_from(None), None);
        assert_eq!(gemini_cli_home_from(Some("".into())), None);
        assert_eq!(gemini_cli_home_from(Some("relative/dir".into())), None);
    }

    #[test]
    fn an_absolute_grok_home_is_the_config_root() {
        let relocated = relocated_abs("/work/grok", r"D:\work\grok");
        assert_eq!(
            grok_home_from(Some(relocated.clone().into_os_string())),
            Some(relocated.clone())
        );
        assert_eq!(grok_config_path(&relocated), relocated.join("config.toml"));
    }

    #[test]
    fn an_unset_or_unusable_grok_home_falls_back_to_the_default() {
        assert_eq!(grok_home_from(None), None);
        assert_eq!(grok_home_from(Some("".into())), None);
        assert_eq!(grok_home_from(Some("relative/dir".into())), None);
    }

    #[test]
    fn an_absolute_qwen_home_is_the_settings_root() {
        let relocated = relocated_abs("/work/qwen", r"D:\work\qwen");
        assert_eq!(
            qwen_home_from(Some(relocated.clone().into_os_string())),
            Some(relocated.clone())
        );
        assert_eq!(
            qwen_settings_path(&relocated),
            relocated.join("settings.json")
        );
    }

    #[test]
    fn an_unset_or_unusable_qwen_home_falls_back_to_the_default() {
        assert_eq!(qwen_home_from(None), None);
        assert_eq!(qwen_home_from(Some("".into())), None);
        assert_eq!(qwen_home_from(Some("relative/dir".into())), None);
    }

    /// Qwen's own `Storage.resolvePath` expands a leading `~` before it reads
    /// `$QWEN_HOME/settings.json`, and a quoted export or a PowerShell
    /// `$env:QWEN_HOME` never gets shell expansion. Dropping the value as "not
    /// absolute" left Connect writing `~/.qwen/settings.json` while Qwen read
    /// the expanded home.
    #[test]
    fn a_tilde_qwen_home_expands_against_the_home_dir() {
        let home = home().expect("home dir should be available in tests");

        assert_eq!(qwen_home_from(Some("~".into())), Some(home.clone()));
        assert_eq!(
            qwen_home_from(Some("~/work/qwen".into())),
            Some(home.join("work/qwen"))
        );
        assert_eq!(
            qwen_home_from(Some(r"~\work\qwen".into())),
            Some(home.join(r"work\qwen"))
        );
        assert_eq!(
            qwen_settings_path(&qwen_home_from(Some("~/work/qwen".into())).expect("expanded")),
            home.join("work/qwen").join("settings.json")
        );
        // No separator, so it is a literal directory name and not a home
        // reference, the same call Qwen's `resolvePath` makes.
        assert_eq!(qwen_home_from(Some("~work".into())), None);
    }

    /// A doubled separator after the `~` used to leave a rooted remainder, and
    /// `PathBuf::join` substitutes a rooted path for the base rather than
    /// appending to it. `~//work/qwen` resolved to `/work/qwen`, outside the home
    /// dir the tilde asked for. Every leading separator is stripped now, so an
    /// expanded value always stays under home.
    #[test]
    fn extra_separators_after_the_tilde_cannot_escape_the_home_dir() {
        let home = home().expect("home dir should be available in tests");

        for raw in ["~", "~/", r"~\", "~//work/qwen", r"~\\work\qwen", "~///"] {
            let expanded = qwen_home_from(Some(raw.into()))
                .unwrap_or_else(|| panic!("{raw} should expand to an absolute path"));
            assert!(
                expanded.starts_with(&home),
                "{raw} expanded to {expanded:?}, which escapes {home:?}"
            );
        }

        assert_eq!(
            qwen_home_from(Some("~//work/qwen".into())),
            Some(home.join("work/qwen"))
        );
        assert_eq!(
            qwen_home_from(Some(r"~\\work\qwen".into())),
            Some(home.join(r"work\qwen"))
        );
        assert_eq!(qwen_home_from(Some("~".into())), Some(home.clone()));
        assert_eq!(qwen_home_from(Some("~///".into())), Some(home));
    }

    /// The tilde rule is Qwen-only on purpose. Codex (`find_codex_home_from_env`),
    /// Grok (`resolve_grok_home_from`), Gemini CLI (`homedir()`), and Claude Code
    /// all use the env value verbatim, so a literal `~` is already broken for the
    /// client and the default path is the closer guess. Expanding it here would
    /// have Toolport write a config the client never reads.
    #[test]
    fn a_tilde_is_not_expanded_for_the_verbatim_relocate_envs() {
        assert_eq!(codex_home_from(Some("~/work/codex".into())), None);
        assert_eq!(gemini_cli_home_from(Some("~/work/gemini".into())), None);
        assert_eq!(grok_home_from(Some("~/work/grok".into())), None);
        assert_eq!(claude_config_dir_from(Some("~/work/claude".into())), None);
    }

    pub(super) fn sample_gateway(profile: Option<&str>, client_id: &str) -> ServerEntry {
        let mut env = vec![EnvVar {
            key: crate::brand::CLIENT_ID.to_string(),
            value: Some(client_id.to_string()),
            secret: false,
            unknown_fields: Default::default(),
        }];
        if let Some(p) = profile.map(str::trim).filter(|p| !p.is_empty()) {
            env.push(EnvVar {
                key: crate::brand::PROFILE.to_string(),
                value: Some(p.to_string()),
                secret: false,
                unknown_fields: Default::default(),
            });
        }
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: GATEWAY_ENTRY_NAME.to_string(),
            name: GATEWAY_ENTRY_NAME.to_string(),
            transport: "stdio".to_string(),
            command: Some("toolport-gateway".into()),
            args: Vec::new(),
            env,
            url: None,
            source: Some("toolport".into()),
            disabled_tools: Vec::new(),
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn legacy_cleanup_leaves_published_and_bundled_gateways_alone() {
        let data = crate::registry::DataDirTestEnv::new("legacy-cleanup-non-linux");
        let dir = &data.dir;
        let current = dir.join("toolport-gateway-2.0.0.exe");
        let cached = dir.join("toolport-gateway-1.23.0.exe");
        let plain = dir.join("toolport-gateway.exe");
        let old = b"MZtoolport-gateway\0TOOLPORT_CLIENT_ID\0tools/call";
        for path in [&cached, &plain] {
            std::fs::write(path, old).unwrap();
        }
        cleanup_legacy_gateway_copies(&current, dir, Some(&[]));
        for path in [&cached, &plain] {
            assert_eq!(std::fs::read(path).unwrap(), old);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn f6_legacy_gateway_cleanup_preserves_foreign_files_and_references() {
        let _lock = crate::registry::data_dir_test_lock();
        let _env_lock = env_test_lock();
        let root = std::env::temp_dir().join(format!("toolport-f6-home-{}", std::process::id()));
        let _home = EnvRestore::set("HOME", &root);
        let dir = root.join(".config/Toolport/bin");
        std::fs::create_dir_all(&dir).unwrap();
        let old = b"\x7fELFtoolport-gateway\0TOOLPORT_CLIENT_ID\0tools/call\x001.19.0";
        let current = root.join("installed with 'quotes'/toolport-gateway");
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::write(&current, b"current gateway").unwrap();
        let unused = dir.join("toolport-gateway");
        let referenced = dir.join("toolport-gateway-1.19.0");
        let foreign = dir.join("conduit-gateway");
        let wrapper = dir.join("toolport-gateway-1.17.0");
        for path in [&unused, &referenced] {
            std::fs::write(path, old).unwrap();
        }
        std::fs::write(&foreign, b"\x7fELFforeign executable").unwrap();
        std::fs::write(&wrapper, b"#!/bin/sh\nexec user-command\n").unwrap();
        cleanup_legacy_gateway_copies(&current, &dir, None);
        assert!(unused.exists());
        cleanup_legacy_gateway_copies(&current, &dir, Some(std::slice::from_ref(&referenced)));
        let plain_shim = std::fs::read_to_string(&unused).unwrap();
        assert!(plain_shim.starts_with("#!/bin/sh\n# Toolport gateway compatibility shim\n"));
        let unused_version = dir.join("toolport-gateway-1.16.0");
        std::fs::write(&unused_version, old).unwrap();
        cleanup_legacy_gateway_copies(&current, &dir, Some(&[]));
        assert!(!unused_version.exists());
        #[cfg(unix)]
        {
            let shim = std::fs::read_to_string(&referenced).unwrap();
            assert!(shim.starts_with("#!/bin/sh\n# Toolport gateway compatibility shim\nexec '"));
            assert!(shim.contains("installed with '"));
            assert!(shim.ends_with("' \"$@\"\n"));
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&current, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
            std::fs::set_permissions(&current, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                std::fs::metadata(&unused).unwrap().permissions().mode() & 0o777,
                0o755
            );
            let plain_output = std::process::Command::new(&unused)
                .args(["unsupported caller", "$literal"])
                .output()
                .unwrap();
            assert!(plain_output.status.success());
            assert_eq!(plain_output.stdout, b"unsupported caller\n$literal\n");
            let output = std::process::Command::new(&referenced)
                .args(["one argument", "$literal"])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"one argument\n$literal\n");
            let original = std::fs::read(&referenced).unwrap();
            cleanup_legacy_gateway_copies(&current, &dir, Some(&[]));
            assert_eq!(std::fs::read(&referenced).unwrap(), original);
        }
        #[cfg(not(unix))]
        assert_eq!(std::fs::read(&referenced).unwrap(), b"current gateway");
        assert_eq!(
            std::fs::read(&foreign).unwrap(),
            b"\x7fELFforeign executable"
        );
        assert_eq!(
            std::fs::read(&wrapper).unwrap(),
            b"#!/bin/sh\nexec user-command\n"
        );
        // The installed/stable destination and symlinks are never removed.
        std::fs::write(&unused, old).unwrap();
        cleanup_legacy_gateway_copies(&unused, &dir, Some(&[]));
        assert!(unused.exists());
        #[cfg(unix)]
        {
            let link = dir.join("toolport-gateway-1.18.0");
            std::os::unix::fs::symlink(&unused, &link).unwrap();
            cleanup_legacy_gateway_copies(&unused, &dir, Some(&[]));
            assert!(std::fs::symlink_metadata(link)
                .unwrap()
                .file_type()
                .is_symlink());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn legacy_gateway_shims_follow_install_moves_and_are_idempotent() {
        use std::os::unix::fs::MetadataExt;
        let root = crate::registry::DataDirTestEnv::new("legacy-shim-move");
        let dir = root.dir.join("bin");
        std::fs::create_dir(&dir).unwrap();
        let first = root.dir.join("old install/toolport-gateway");
        let second = root.dir.join("new 'install'/toolport-gateway");
        for current in [&first, &second] {
            std::fs::create_dir_all(current.parent().unwrap()).unwrap();
            std::fs::write(current, "#!/bin/sh\nprintf '%s\n' \"$@\"\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(current, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let plain = dir.join("toolport-gateway");
        let versioned = dir.join("toolport-gateway-1.23.0");
        let old = b"\x7fELFtoolport-gateway\0TOOLPORT_CLIENT_ID\0tools/call";
        for path in [&plain, &versioned] {
            std::fs::write(path, old).unwrap();
        }
        cleanup_legacy_gateway_copies(&first, &dir, Some(std::slice::from_ref(&versioned)));
        let before = std::fs::read(&plain).unwrap();
        cleanup_legacy_gateway_copies(&second, &dir, None);
        assert_eq!(std::fs::read(&plain).unwrap(), before);
        cleanup_legacy_gateway_copies(&second, &dir, Some(&[]));
        for path in [&plain, &versioned] {
            let output = std::process::Command::new(path)
                .arg("still works")
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"still works\n");
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("new '"));
            assert_ne!(text.as_bytes(), before);
            let inode = std::fs::metadata(path).unwrap().ino();
            cleanup_legacy_gateway_copies(&second, &dir, Some(&[]));
            assert_eq!(std::fs::metadata(path).unwrap().ino(), inode);
        }
    }

    #[test]
    fn activity_names_load_one_registry_snapshot_for_the_whole_pass() {
        let entries = vec![serde_json::json!({"client":"client:real"}); 1000];
        let mut loads = 0;
        let names = CallerNames::for_entries_with(&entries, || {
            loads += 1;
            let mut registry = crate::registry::Registry::default();
            registry.http_clients.push(crate::registry::HttpClient {
                id: "real".into(),
                label: "My assistant".into(),
                token_sha256: "unused".into(),
                profile: String::new(),
                unknown_fields: Default::default(),
            });
            Some(registry)
        });
        for entry in entries {
            assert_eq!(
                names.trusted_name(entry["client"].as_str(), None),
                "My assistant"
            );
            assert_eq!(
                names.trusted_name(Some("adapter:claude-code"), None),
                "Claude Code"
            );
            assert_eq!(names.trusted_name(Some("adapter:inbox"), None), "inbox");
            assert_eq!(
                names.trusted_name(Some("client:real"), Some("Recorded name")),
                "Recorded name"
            );
        }
        assert_eq!(loads, 1);
        let _ = CallerNames::for_entries_with(
            &[serde_json::json!({
                "client":"client:real", "clientName":"Recorded name"
            })],
            || panic!("recorded friendly names must not load the registry"),
        );
        let _ =
            CallerNames::for_entries_with(&[serde_json::json!({"client":"adapter:inbox"})], || {
                panic!("adapter rows must not load the registry")
            });
    }

    #[test]
    fn f6_configured_names_are_display_only_and_private() {
        assert_eq!(trusted_client_name(Some("adapter:inbox"), None), "inbox");
        // Preview.6 recorded a process guess; the configured client ID wins.
        assert_eq!(
            trusted_client_name(Some("adapter:inbox"), Some("Unknown app (via python3.14)")),
            "inbox"
        );
        assert_eq!(
            trusted_client_name(None, Some("Unknown app (via python3.14)")),
            "Unknown app (via python3.14)"
        );
        assert!(label_only_adds_version("inbox", "inbox 1"));
        assert!(label_only_adds_version("Claude Code", "claude code 2.1"));
        assert!(!label_only_adds_version(
            "Codex",
            "codex-mcp-client 0.162.1"
        ));
        assert!(!label_only_adds_version("inbox", "inbox but not really"));
        assert_eq!(
            trusted_client_name(Some("adapter:/private/customer.env"), None),
            "[private]"
        );
        assert_eq!(
            trusted_client_name(Some("adapter:sk-live-abcdefghijk123456789"), None),
            "[redacted]"
        );
        assert_eq!(
            display_caller_name(Some("Unknown client"), Some("inbox 1")),
            "inbox 1 (reported)"
        );
        assert_eq!(display_caller_name(None, None), "Unrecorded client");
        // An unlabelled modern request reads as its connection's client, or as
        // "Unknown client" when the connection has no trusted name.
        assert_eq!(display_caller_name(Some("Codex"), None), "Codex");
        assert_eq!(
            display_caller_name(Some("Unknown client"), None),
            "Unknown client"
        );
        let reg = crate::registry::Registry::default();
        assert_eq!(
            resolve_launch_profile(&reg, Some("inbox"), &None),
            resolve_launch_profile(&reg, None, &None)
        );
    }

    #[test]
    fn gateway_command_stale_detection() {
        let current = "/opt/toolport/toolport-gateway";
        // Names the pre-rename binary -> stale (even though this test path is fake).
        assert!(gateway_command_is_stale(
            "/Applications/Toolport.app/Contents/MacOS/conduit-gateway",
            current
        ));
        // Points at a path that doesn't exist -> stale.
        assert!(gateway_command_is_stale(
            "/nonexistent/toolport-gateway-xyz-does-not-exist",
            current
        ));
        // Already the current path -> not stale (short-circuits before the fs check).
        assert!(!gateway_command_is_stale(current, current));
        // Empty -> not stale.
        assert!(!gateway_command_is_stale("", current));
    }

    #[cfg(not(windows))]
    #[test]
    fn existing_old_unix_gateway_is_repointed_to_the_current_binary() {
        let dir = std::env::temp_dir().join(format!(
            "toolport-existing-gateway-repoint-{}",
            std::process::id()
        ));
        let old = dir.join("Toolport/bin/toolport-gateway");
        let wrapper = dir.join("Toolport/bin/toolport-gateway-wrapper.sh");
        let current = dir.join("new-install/toolport-gateway");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::write(&old, b"old binary").unwrap();
        std::fs::write(&wrapper, b"user wrapper").unwrap();
        std::fs::write(&current, b"current binary").unwrap();

        assert!(gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            old.to_str().unwrap(),
            current.to_str().unwrap(),
            None
        ));
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            current.to_str().unwrap(),
            current.to_str().unwrap(),
            None
        ));
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            wrapper.to_str().unwrap(),
            current.to_str().unwrap(),
            None
        ));
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            "npx",
            current.to_str().unwrap(),
            None
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn profile_extracted_across_config_formats() {
        // New keys
        assert_eq!(
            profile_from_config_text(r#"{"env":{"TOOLPORT_PROFILE":"work"}}"#).as_deref(),
            Some("work")
        );
        // Legacy keys still parse (existing installs until re-point).
        assert_eq!(
            profile_from_config_text(r#"{"env":{"CONDUIT_PROFILE":"work"}}"#).as_deref(),
            Some("work")
        );
        // TOML
        assert_eq!(
            profile_from_config_text("TOOLPORT_PROFILE = \"billing\"").as_deref(),
            Some("billing")
        );
        // YAML, quoted and bareword
        assert_eq!(
            profile_from_config_text("  CONDUIT_PROFILE: \"dev\"\n").as_deref(),
            Some("dev")
        );
        assert_eq!(
            profile_from_config_text("env:\n  TOOLPORT_PROFILE: staging\n").as_deref(),
            Some("staging")
        );
        // Prefer new over legacy when both appear.
        assert_eq!(
            profile_from_config_text(
                r#"{"env":{"TOOLPORT_PROFILE":"new","CONDUIT_PROFILE":"old"}}"#
            )
            .as_deref(),
            Some("new")
        );
        // Absent
        assert_eq!(profile_from_config_text(r#"{"env":{"OTHER":"x"}}"#), None);
    }

    #[test]
    fn app_present_distinguishes_installed_from_absent() {
        // Config file present => app is obviously present.
        assert!(app_present_for("/anywhere/config.json", true));
        // No resolvable path => not detectable.
        assert!(!app_present_for("", false));
        // Data dir exists but no MCP config yet (the "installed, no servers" case
        // that used to read as "not found") => present.
        let cfg = std::env::temp_dir().join("conduit-app-present-probe.json");
        assert!(app_present_for(&cfg.to_string_lossy(), false));
        // Parent dir absent => app not installed here.
        assert!(!app_present_for(
            "/no/such/dir/deep/conduit-absent/config.json",
            false
        ));
    }

    fn stdio(name: &str) -> ServerEntry {
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: name.to_string(),
            name: name.to_string(),
            transport: "stdio".to_string(),
            command: Some("npx".to_string()),
            args: vec![
                "-y".to_string(),
                format!("@modelcontextprotocol/server-{name}"),
            ],
            env: vec![EnvVar {
                key: "TOKEN".to_string(),
                value: Some("plain-value".to_string()),
                secret: false,
                unknown_fields: Default::default(),
            }],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    fn remote(name: &str, transport: &str) -> ServerEntry {
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: name.to_string(),
            name: name.to_string(),
            transport: transport.to_string(),
            command: None,
            args: vec![],
            env: vec![EnvVar {
                key: "Authorization".to_string(),
                value: Some("Bearer fixture".to_string()),
                secret: false,
                unknown_fields: Default::default(),
            }],
            url: Some(format!("https://{name}.example.com/mcp")),
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    pub(super) fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("conduit-w-{}-{}.cfg", std::process::id(), label))
    }

    /// Hermes resolves its home as `hermes_constants.get_hermes_home` does: the
    /// Windows build always reads `%LOCALAPPDATA%\hermes`, never `~\.hermes`, and
    /// `HERMES_HOME` / `HERMES_DATA_DIR_SUFFIX` move it on every OS.
    #[test]
    fn hermes_path_follows_hermes_home_suffix_and_windows_local_app_data() {
        let none = |_: &str| None;
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let expected = match platform {
                Platform::Windows => home.join("AppData").join("Local").join("hermes"),
                Platform::MacOs | Platform::Linux => home.join(".hermes"),
            };
            assert_eq!(
                resolve_hermes_path(&home, platform, &none),
                expected.join("config.yaml"),
                "{platform:?}"
            );
        }
        let home = mock_home(Platform::Windows);
        // Even an existing `~\.hermes` no longer wins on Windows (Hermes never reads it).
        let local = std::env::temp_dir().join("toolport-hermes-local");
        let env = |key: &str| match key {
            "LOCALAPPDATA" => Some(local.clone().into_os_string()),
            "HERMES_DATA_DIR_SUFFIX" => Some("-work".into()),
            _ => None,
        };
        assert_eq!(
            resolve_hermes_path(&home, Platform::Windows, &env),
            local.join("hermes-work").join("config.yaml")
        );
        let unix = mock_home(Platform::Linux);
        let suffix = |key: &str| (key == "HERMES_DATA_DIR_SUFFIX").then(|| "2".into());
        assert_eq!(
            resolve_hermes_path(&unix, Platform::Linux, &suffix),
            unix.join(".hermes2").join("config.yaml")
        );
        let relocated = std::env::temp_dir().join("toolport-hermes-home");
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let padded = format!("  {}  ", relocated.display());
            let env = |key: &str| (key == "HERMES_HOME").then(|| padded.clone().into());
            assert_eq!(
                resolve_hermes_path(&home, platform, &env),
                relocated.join("config.yaml"),
                "{platform:?}"
            );
            // Relative values are Hermes' cwd, which Toolport cannot know.
            let relative = |key: &str| (key == "HERMES_HOME").then(|| "work/hermes".into());
            assert_eq!(
                resolve_hermes_path(&home, platform, &relative),
                resolve_hermes_path(&home, platform, &none),
                "{platform:?}"
            );
        }
        let tilde_home = std::env::temp_dir().join("toolport-hermes-tilde");
        let tilde = |key: &str| (key == "HERMES_HOME").then(|| "~/hermes-alt".into());
        assert_eq!(
            resolve_hermes_path(&tilde_home, Platform::Linux, &tilde),
            tilde_home.join("hermes-alt").join("config.yaml")
        );
    }

    /// SOU-433: config backups carry a live Shared HTTP bearer, so the directory
    /// must not grow forever. Prune keeps the newest generations of the file it was
    /// called for, and never touches a differently-named config's backups.
    /// F3 and F4: a recorded Disconnect try prunes nothing while it runs; undo
    /// removes exactly the backups it wrote, so every old generation and any
    /// file another writer added meanwhile survive; keep prunes as usual.
    #[test]
    fn a_recorded_try_is_undone_exactly_and_prunes_only_when_kept() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = backup_dir("cursor").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let config = crate::registry::conduit_dir().unwrap().join("mcp.json");
            std::fs::write(&config, r#"{"mcpServers":{}}"#).unwrap();
            for stamp in 1..=5 {
                std::fs::write(dir.join(format!("{stamp}000000000000-mcp.json")), "{}").unwrap();
            }
            let files = || {
                let mut files: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&dir)
                    .unwrap()
                    .flatten()
                    .map(|entry| (entry.path(), std::fs::read(entry.path()).unwrap()))
                    .collect();
                files.sort();
                files
            };
            let before = files();
            let ((), attempt) = attempt::recorded(|| {
                backup_file("cursor", &config).unwrap();
                backup_file("cursor", &config).unwrap();
            });
            assert_eq!(files().len(), 7, "nothing pruned during the try");
            std::fs::write(dir.join("9000000000000-mcp.json"), "another writer").unwrap();
            attempt.undo().unwrap();
            let mut expected = before.clone();
            expected.push((
                dir.join("9000000000000-mcp.json"),
                b"another writer".to_vec(),
            ));
            expected.sort();
            assert_eq!(files(), expected);
            std::fs::remove_file(dir.join("9000000000000-mcp.json")).unwrap();
            let ((), attempt) = attempt::recorded(|| {
                backup_file("cursor", &config).unwrap();
            });
            attempt.keep();
            assert_eq!(files().len(), CONFIG_BACKUP_GENERATIONS);
        });
    }

    /// H2: undoing a refused try releases the vault entries of the backups it
    /// wrote, so nothing is left that no file names.
    #[test]
    fn an_undone_try_releases_the_vault_entries_of_its_backups() {
        crate::secrets::tests::with_isolated_vault(|| {
            let keychain = std::rc::Rc::new(backup_local::testing::FakeKeychain::default());
            backup_local::testing::with_provider(keychain, || {
                let dir = backup_dir("cursor").unwrap();
                std::fs::create_dir_all(&dir).unwrap();
                let config = crate::registry::conduit_dir().unwrap().join("mcp.json");
                let secret = "sk-undone-try-fixture-secret";
                std::fs::write(
                    &config,
                    format!(r#"{{"mcpServers":{{"a":{{"env":{{"API_KEY":"{secret}"}}}}}}}}"#),
                )
                .unwrap();
                backup_storage::register("a", "API_KEY", secret);
                let vault = crate::registry::conduit_dir()
                    .unwrap()
                    .join(backup_local::DIR_NAME);
                let records = || {
                    std::fs::read_dir(&vault)
                        .map(|entries| entries.flatten().count())
                        .unwrap_or(0)
                };
                let ((), attempt) = attempt::recorded(|| {
                    backup_file("cursor", &config).unwrap();
                });
                backup_storage::clear();
                assert_eq!(records(), 2, "payload and credential copy");
                attempt.undo().unwrap();
                assert_eq!(records(), 0);
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            });
        });
    }

    #[test]
    fn prune_backups_bounds_generations_per_config_file() {
        let dir = std::env::temp_dir().join(format!("toolport-bk-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();

        // 8 generations of config.yaml, oldest first by timestamp prefix.
        for stamp in 1000000000001u64..=1000000000008 {
            std::fs::write(
                dir.join(format!("{stamp}-config.yaml")),
                "Authorization: Bearer x",
            )
            .unwrap();
        }
        // A different config whose name ENDS with the same suffix, plus unrelated files.
        std::fs::write(dir.join("1000000000001-other-config.yaml"), "x").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();

        prune_backups(&dir, "config.yaml");

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                "1000000000001-other-config.yaml".to_string(),
                "1000000000004-config.yaml".to_string(),
                "1000000000005-config.yaml".to_string(),
                "1000000000006-config.yaml".to_string(),
                "1000000000007-config.yaml".to_string(),
                "1000000000008-config.yaml".to_string(),
                "notes.txt".to_string(),
            ],
            "keep the newest {CONFIG_BACKUP_GENERATIONS}, drop older, touch nothing else"
        );

        // Idempotent once at the cap.
        prune_backups(&dir, "config.yaml");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 7);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Age order must come from the parsed stamp, not the name. When the millisecond
    /// count gains a digit, lexical order inverts and a plain sort would delete one of
    /// the NEWEST backups while keeping older ones.
    #[test]
    fn prune_backups_orders_by_parsed_timestamp_not_lexically() {
        let dir = std::env::temp_dir().join(format!("toolport-bk-width-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();

        // Straddle a digit-width boundary: 13-digit stamps are numerically OLDER than
        // the 14-digit ones, but sort AFTER them as strings.
        let oldest = "9999999999997";
        for stamp in [
            oldest,
            "9999999999998",
            "9999999999999",
            "10000000000000",
            "10000000000001",
            "10000000000002",
        ] {
            std::fs::write(dir.join(format!("{stamp}-config.yaml")), "x").unwrap();
        }

        prune_backups(&dir, "config.yaml");

        let left: std::collections::BTreeSet<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .collect();
        assert_eq!(left.len(), CONFIG_BACKUP_GENERATIONS);
        assert!(
            !left.contains(&format!("{oldest}-config.yaml")),
            "the numerically oldest backup must be the one dropped: {left:?}"
        );
        assert!(
            left.contains("10000000000000-config.yaml"),
            "a lexical sort would have deleted this newer backup instead: {left:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// SBS-735: a stat that fails for a reason other than "missing" must abort
    /// the write, not read as "no file to back up". A metadata error on a config
    /// whose path sits on an unreadable network share was folded into the same
    /// `Ok(None)` as a genuinely absent file, so the caller started from an
    /// empty document and overwrote the user's config with no recovery copy.
    #[test]
    fn backup_propagates_stat_failures_instead_of_noop() {
        // A directory path makes metadata() succeed but is_file() fail -> still
        // the deliberate Ok(None) "nothing safe to back up" case. Use a path
        // that fails to stat for a reason other than "missing".
        let dir = std::env::temp_dir().join(format!("toolport-bk-stat-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        // A NUL byte makes the path invalid on BOTH platforms: the stat fails
        // with InvalidInput (unix) / InvalidFilename (Windows), never NotFound.
        // (The file/child ENOTDIR trick only errors non-NotFound on unix — on
        // Windows a path under a regular file reports ERROR_PATH_NOT_FOUND,
        // which maps to NotFound and would be swallowed by the missing-file arm.)
        let broken = dir.join("child\u{0}.json");

        let err = backup_file_named("claude-desktop", &broken, "child.json").unwrap_err();
        assert!(
            err.contains("could not stat"),
            "a stat failure must be reported, not treated as no backup: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// SBS-735 acceptance: a write must not proceed when the app could not tell
    /// whether an existing file was there. Drive the full caller (`write_servers`)
    /// with CLAUDE_CONFIG_DIR pointed at a path that fails to stat for a reason
    /// other than "missing", so the pre-write backup stat fails and the write
    /// must abort. Each platform gets its own non-NotFound stat failure: a NUL
    /// byte cannot go into an env var, and a path under a regular file is
    /// ENOTDIR on unix but ERROR_PATH_NOT_FOUND (NotFound) on Windows.
    #[test]
    fn write_servers_aborts_when_backup_stat_fails() {
        let _data =
            crate::registry::DataDirTestEnv::new("write_servers_aborts_when_backup_stat_fails");
        // Serialize against other tests that mutate the process-global
        // CLAUDE_CONFIG_DIR (e.g. client_config_paths_match_current_platform):
        // without the lock, that test could resolve the default home config
        // path mid-flight and make this one flaky.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!("toolport-bk-write-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();

        #[cfg(unix)]
        {
            // Parent-of-config is a regular file: metadata(config) fails ENOTDIR.
            let not_a_dir = dir.join("claude-home");
            std::fs::write(&not_a_dir, "not a directory").unwrap();
            let _restore = EnvRestore::set("CLAUDE_CONFIG_DIR", &not_a_dir);

            let err = write_servers("claude-code", &[stdio("filesystem")]).unwrap_err();
            assert!(
                err.contains("could not stat"),
                "the caller must surface the stat failure instead of writing: {err}"
            );
            // No destructive write happened: the "config" file was never created.
            assert!(!not_a_dir.join(".claude.json").exists());
        }

        #[cfg(windows)]
        {
            // A '<' is an invalid filename character on Windows: metadata fails
            // with ERROR_INVALID_NAME (InvalidFilename), not ERROR_PATH_NOT_FOUND.
            let not_a_dir = dir.join("claude-home<>");
            let _restore = EnvRestore::set("CLAUDE_CONFIG_DIR", &not_a_dir);

            let err = write_servers("claude-code", &[stdio("filesystem")]).unwrap_err();
            assert!(
                err.contains("could not stat"),
                "the caller must surface the stat failure instead of writing: {err}"
            );
            // No destructive write happened: the "config" file was never created.
            assert!(!not_a_dir.join(".claude.json").exists());
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_config_file_reads_regular_rejects_others() {
        let path = temp_path("read-cfg");
        std::fs::remove_file(&path).ok();
        // A normal small config reads back verbatim.
        std::fs::write(&path, "{\"ok\":true}").unwrap();
        assert_eq!(read_config_file(&path).unwrap(), "{\"ok\":true}");
        // A directory is not a regular file -> refused (portable stand-in for a
        // device/FIFO, which we can't create on every platform).
        assert!(read_config_file(&std::env::temp_dir()).is_err());
        // A missing file is an error.
        std::fs::remove_file(&path).ok();
        assert!(read_config_file(&path).is_err());
    }

    #[test]
    fn settings_reader_keeps_the_missing_case_but_rejects_non_files() {
        let path = temp_path("read-settings");
        std::fs::remove_file(&path).ok();
        let (missing, original) = read_settings_json(&path).unwrap();
        assert_eq!(missing, serde_json::json!({}));
        assert!(original.is_none());

        std::fs::write(&path, "{ \"model\": \"opus\" }").unwrap();
        let (value, original) = read_settings_json(&path).unwrap();
        assert_eq!(value["model"], serde_json::json!("opus"));
        assert!(original.is_some());

        assert!(read_settings_json(&std::env::temp_dir())
            .unwrap_err()
            .contains("not a regular file"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn json_mcpservers_round_trips() {
        let path = temp_path("json-mcp");
        std::fs::remove_file(&path).ok();
        let servers = vec![stdio("filesystem"), stdio("github")];
        write_json(&path, "mcpServers", &servers, false).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed = parse_json(&content, "mcpServers").unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "filesystem");
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(parsed[0].env_keys, vec!["TOKEN".to_string()]);
    }

    #[test]
    fn amp_literal_dotted_key_round_trips_and_preserves_shared_settings() {
        let path = temp_path("amp-roundtrip");
        std::fs::write(
            &path,
            r#"{"amp.theme":"dark","telemetry":false,"amp.mcpServers":{"old":{"command":"x"}}}"#,
        )
        .unwrap();

        write_json(&path, "amp.mcpServers", &[stdio("filesystem")], true).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        let parsed = parse_json(&content, "amp.mcpServers").unwrap();

        assert_eq!(root["amp.theme"], "dark");
        assert_eq!(root["telemetry"], false);
        assert!(
            root.get("amp").is_none(),
            "the dotted key must stay literal"
        );
        assert!(root["amp.mcpServers"].get("old").is_none());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "filesystem");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn amp_gateway_edit_and_uninstall_are_surgical() {
        let path = temp_path("amp-surgical");
        std::fs::write(
            &path,
            r#"{"amp.notifications":true,"amp.mcpServers":{"existing":{"command":"node","env":{"SECRET":"keepme"}},"conduit":{"command":"conduit-gateway"}}}"#,
        ).unwrap();

        let entry = sample_gateway(Some("Work"), "amp");
        edit_json_gateway(&path, "amp.mcpServers", Some(&entry), true).unwrap();
        let installed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(installed["amp.notifications"], true);
        assert_eq!(
            installed["amp.mcpServers"]["existing"]["env"]["SECRET"],
            "keepme"
        );
        assert!(installed["amp.mcpServers"].get("conduit").is_none());
        assert!(installed["amp.mcpServers"]
            .get(GATEWAY_ENTRY_NAME)
            .is_some());

        edit_json_gateway(&path, "amp.mcpServers", None, true).unwrap();
        let removed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(removed["amp.notifications"], true);
        assert!(removed["amp.mcpServers"].get("existing").is_some());
        assert!(removed["amp.mcpServers"].get(GATEWAY_ENTRY_NAME).is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn amp_malformed_nonempty_shared_settings_are_never_overwritten() {
        let path = temp_path("amp-malformed");
        let malformed = r#"{"amp.theme":"dark","amp.mcpServers": {broken"#;
        std::fs::write(&path, malformed).unwrap();
        let error = edit_json_gateway(
            &path,
            "amp.mcpServers",
            Some(&sample_gateway(None, "amp")),
            true,
        )
        .unwrap_err();
        assert!(error.contains("leaving it untouched"), "got: {error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn amp_valid_non_object_root_is_never_overwritten() {
        let path = temp_path("amp-non-object-root");
        let original = r#"["shared", "settings"]"#;
        std::fs::write(&path, original).unwrap();

        assert!(write_json(&path, "amp.mcpServers", &[stdio("filesystem")], true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(edit_json_gateway(
            &path,
            "amp.mcpServers",
            Some(&sample_gateway(None, "amp")),
            true,
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn amp_valid_non_object_server_key_is_never_overwritten() {
        let path = temp_path("amp-non-object-key");
        let original = r#"{"amp.theme":"dark","amp.mcpServers":["unexpected"]}"#;
        std::fs::write(&path, original).unwrap();

        assert!(write_json(&path, "amp.mcpServers", &[stdio("filesystem")], true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(edit_json_gateway(
            &path,
            "amp.mcpServers",
            Some(&sample_gateway(None, "amp")),
            true,
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn qwen_json_parses_cli_generated_transports() {
        // Generated with Qwen Code 0.20.1 using `qwen mcp add --scope user`.
        let content = r#"{
            "mcpServers": {
                "local-fixture": {
                    "command": "/usr/bin/printf",
                    "args": ["ready\n"],
                    "env": {"TEST_TOKEN": "fixture"}
                },
                "remote-http": {
                    "httpUrl": "https://http.example.com/mcp",
                    "headers": {"X-Test": "fixture"}
                },
                "remote-sse": {
                    "url": "https://sse.example.com/events",
                    "headers": {"Authorization": "Bearer fixture"}
                }
            },
            "$version": 4
        }"#;

        let parsed = parse_qwen_json(content).unwrap();
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].name, "local-fixture");
        assert_eq!(parsed[0].transport, "stdio");
        assert_eq!(parsed[0].command.as_deref(), Some("/usr/bin/printf"));
        assert_eq!(parsed[0].args, vec!["ready\n"]);
        assert_eq!(parsed[0].env_keys, vec!["TEST_TOKEN".to_string()]);

        assert_eq!(parsed[1].name, "remote-http");
        assert_eq!(parsed[1].transport, "http");
        assert_eq!(
            parsed[1].url.as_deref(),
            Some("https://http.example.com/mcp")
        );
        assert_eq!(parsed[1].env_keys, vec!["X-Test".to_string()]);

        assert_eq!(parsed[2].name, "remote-sse");
        assert_eq!(parsed[2].transport, "sse");
        assert_eq!(
            parsed[2].url.as_deref(),
            Some("https://sse.example.com/events")
        );
        assert_eq!(parsed[2].env_keys, vec!["Authorization".to_string()]);
    }

    #[test]
    fn qwen_transport_precedence_matches_current_cli() {
        let content = r#"{
            "mcpServers": {
                "mixed": {
                    "httpUrl": "https://http.example.com/mcp",
                    "url": "https://sse.example.com/events",
                    "command": "node",
                    "args": ["server.js"]
                }
            }
        }"#;

        let parsed = parse_qwen_json(content).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].transport, "http");
        assert_eq!(
            parsed[0].url.as_deref(),
            Some("https://http.example.com/mcp")
        );
        assert!(parsed[0].command.is_none());
        assert!(parsed[0].args.is_empty());
    }

    #[test]
    fn opencode_json_parses_local_remote_and_override_entries() {
        let content = r#"{
            "$schema": "https://opencode.ai/config.json",
            "mcp": {
                "local-tools": {
                    "type": "local",
                    "command": ["npx", "-y", "@example/mcp"],
                    "environment": {"TOKEN": "secret"},
                    "enabled": true
                },
                "remote-tools": {
                    "type": "remote",
                    "url": "https://mcp.example.com/mcp",
                    "headers": {"Authorization": "Bearer secret"},
                    "enabled": true
                },
                "inherited-toggle": {
                    "enabled": false
                }
            }
        }"#;

        let parsed = parse_opencode_json(content).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "local-tools");
        assert_eq!(parsed[0].transport, "stdio");
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(parsed[0].args, vec!["-y", "@example/mcp"]);
        assert_eq!(parsed[0].env_keys, vec!["TOKEN"]);
        assert_eq!(parsed[1].name, "remote-tools");
        assert_eq!(parsed[1].transport, "http");
        assert_eq!(
            parsed[1].url.as_deref(),
            Some("https://mcp.example.com/mcp")
        );
        assert_eq!(parsed[1].env_keys, vec!["Authorization"]);
    }

    #[test]
    fn opencode_json_rejects_malformed_command_arrays() {
        let content = r#"{"mcp":{"broken":{"type":"local","command":"npx"}}}"#;
        let error = parse_opencode_json(content).unwrap_err();
        assert!(error.contains("broken"), "got: {error}");
        assert!(error.contains("array of strings"), "got: {error}");
    }

    #[test]
    fn parse_json_snippet_disambiguates_opencode_and_crush_mcp_shapes() {
        // OpenCode shape: command is an argv array.
        let opencode = r#"{"mcp":{"fs":{"type":"local","command":["npx","-y","pkg"]}}}"#;
        let parsed = parse_json_snippet(opencode, "").unwrap();
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(parsed[0].args, vec!["-y", "pkg"]);

        // Crush shape: command is a string, args separate.
        let crush = r#"{"mcp":{"fs":{"type":"stdio","command":"npx","args":["-y","pkg"]}}}"#;
        let parsed = parse_json_snippet(crush, "").unwrap();
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(parsed[0].args, vec!["-y", "pkg"]);
    }

    #[test]
    fn parse_json_snippet_disambiguates_crush_sse_remote() {
        let crush_remote = r#"{"mcp":{"remote":{"type":"sse","url":"https://example.com/mcp","env":{"TOKEN":"secret"}}}}"#;
        let parsed = parse_json_snippet(crush_remote, "").unwrap();
        assert_eq!(parsed[0].transport, "sse");
        assert_eq!(parsed[0].url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(parsed[0].env[0].key, "TOKEN");
    }

    #[test]
    fn parse_json_snippet_unmatched_command_falls_through_to_wrapper_key() {
        let mixed =
            r#"{"mcp":{"unmatched":{"command":null}},"mcpServers":{"fallback":{"command":"npx"}}}"#;
        let parsed = parse_json_snippet(mixed, "").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "fallback");
    }

    #[test]
    fn parse_json_snippet_names_unusable_mcp_command() {
        let content = r#"{"mcp":{"foo":{"command":null}}}"#;
        let error = parse_json_snippet(content, "").unwrap_err();
        assert!(error.contains("foo"), "got: {error}");
        assert!(error.contains("string or array"), "got: {error}");
        assert!(!error.contains("no server definition"), "got: {error}");
    }

    #[test]
    fn parse_json_snippet_ignores_unusable_command_when_servers_parse() {
        let content = r#"{"mcp":{"bad":{"command":null},"crush":{"command":"npx"},"opencode":{"command":["uvx","server"]}}}"#;
        let parsed = parse_json_snippet(content, "").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "crush");
        assert_eq!(parsed[1].name, "opencode");
    }

    #[test]
    fn parse_json_snippet_rejects_explicit_opencode_with_string_command() {
        let malformed = r#"{"mcp":{"fs":{"type":"local","command":"npx"}}}"#;
        let error = parse_json_snippet(malformed, "").unwrap_err();
        assert!(error.contains("fs"), "got: {error}");
        assert!(error.contains("array of strings"), "got: {error}");
    }

    #[test]
    fn crush_json_round_trips_without_wiping_app_settings() {
        let path = temp_path("crush-json");
        std::fs::write(&path, r#"{"theme":"dark","mcp":{"old":{"command":"x"}}}"#).unwrap();
        write_crush_json(&path, &[stdio("fresh")]).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        let parsed = parse_json(&content, "mcp").unwrap();
        std::fs::remove_file(&path).ok();

        assert_eq!(root.get("theme").and_then(|v| v.as_str()), Some("dark"));
        assert_eq!(
            root.pointer("/mcp/fresh/type").and_then(|v| v.as_str()),
            Some("stdio")
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "fresh");
    }

    #[test]
    fn crush_gateway_install_includes_required_type() {
        let path = temp_path("crush-gateway");
        std::fs::write(&path, r#"{"theme":"dark","mcp":{}}"#).unwrap();
        let entry = sample_gateway(None, "crush");

        edit_crush_gateway(&path, Some(&entry)).unwrap();

        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            root.get("theme").and_then(|value| value.as_str()),
            Some("dark")
        );
        assert_eq!(
            root["mcp"][GATEWAY_ENTRY_NAME]["type"].as_str(),
            Some("stdio")
        );
    }

    #[test]
    fn crush_mutations_reject_unexpected_shapes_without_changing_the_file() {
        let path = temp_path("crush-invalid-shape");
        let gateway = sample_gateway(None, "crush");

        for original in [r#"["valid","state"]"#, r#"{"theme":"dark","mcp":[]}"#] {
            std::fs::write(&path, original).unwrap();
            assert!(write_crush_json(&path, &[stdio("fresh")]).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

            std::fs::write(&path, original).unwrap();
            assert!(edit_crush_gateway(&path, Some(&gateway)).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

            std::fs::write(&path, original).unwrap();
            assert!(edit_crush_gateway(&path, None).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn reads_windsurf_antigravity_server_url() {
        // Antigravity/Windsurf use `serverUrl` for remotes instead of `url`.
        let content = r#"{"mcpServers":{"supabase":{"serverUrl":"https://mcp.supabase.com/mcp"}}}"#;
        let parsed = parse_json(content, "mcpServers").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "supabase");
        assert_eq!(
            parsed[0].url.as_deref(),
            Some("https://mcp.supabase.com/mcp")
        );
        assert_eq!(parsed[0].transport, "http");
    }

    #[test]
    fn json_write_preserves_unrelated_keys() {
        let path = temp_path("json-preserve");
        std::fs::write(
            &path,
            r#"{"theme":"dark","mcpServers":{"old":{"command":"x"}}}"#,
        )
        .unwrap();
        write_json(&path, "mcpServers", &[stdio("fresh")], false).unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(root.get("theme").and_then(|v| v.as_str()), Some("dark"));
        let servers = root.get("mcpServers").unwrap().as_object().unwrap();
        assert!(servers.contains_key("fresh"));
        assert!(!servers.contains_key("old"));
    }

    #[test]
    fn json_parse_error_includes_line_and_column() {
        let content = r#"{"mcpServers": {broken"#;
        let err = parse_json(content, "mcpServers").unwrap_err();
        assert!(err.contains("JSON syntax error"), "got: {err}");
        assert!(err.contains("line"), "got: {err}");
    }

    #[test]
    fn json_malformed_server_entry_names_key() {
        let content = r#"{"mcpServers":{"good":{"command":"npx"},"bad":"not-an-object"}}"#;
        let err = parse_json(content, "mcpServers").unwrap_err();
        assert!(
            err.contains("bad"),
            "error should name the bad entry: {err}"
        );
        assert!(err.contains("malformed 'mcpServers' entry"));
    }

    #[test]
    fn json_wrong_key_type_is_reported() {
        let content = r#"{"mcpServers":"not-an-object"}"#;
        let err = parse_json(content, "mcpServers").unwrap_err();
        assert!(err.contains("mcpServers"), "got: {err}");
        assert!(err.contains("must be an object"), "got: {err}");
    }

    #[test]
    fn toml_malformed_mcp_server_entry_returns_error() {
        let content = r#"
[mcp_servers]
good = { command = "npx", args = ["-y", "server"] }
bad = "not-a-table"
"#;
        let err = parse_toml(content).unwrap_err();
        assert!(
            err.contains("bad"),
            "error should name the bad entry: {err}"
        );
        assert!(err.contains("malformed mcp_servers entry"));
    }

    #[test]
    fn toml_syntax_error_includes_location() {
        let content = "[mcp_servers]\nbad = { command = \"unclosed\n";
        let err = parse_toml(content).unwrap_err();
        assert!(err.contains("TOML syntax error"), "got: {err}");
        assert!(err.contains("line"), "got: {err}");
    }

    /// The parser's own message quotes the broken line; a Codex config keeps
    /// API keys inline, and the error reaches `--disconnect-all` output and the
    /// removal report.
    #[test]
    fn toml_syntax_errors_never_quote_the_source_line() {
        let key = "sk-live-canary-8Jx3QwPz";
        let content = format!(
            "[mcp_servers.a]\ncommand = \"npx\"\n[mcp_servers.a.env]\nAPI_KEY = \"{key}\" oops\n"
        );
        let err = parse_toml(&content).unwrap_err();
        assert!(!err.contains(key), "{err}");
        assert!(err.contains("at line 4"), "{err}");
        let err = read_existing_toml(&content).unwrap_err();
        assert!(!err.contains(key), "{err}");
        let err = parse_toml_snippet(&content).unwrap_err();
        assert!(!err.contains(key), "{err}");
        let err = content.parse::<toml_edit::DocumentMut>().unwrap_err();
        let err = diagnostics::offset("TOML", &content, err.span());
        assert!(!err.contains(key) && err.contains("at line 4"), "{err}");
    }

    /// Failure mode: the parser's message can quote a table name, and a
    /// registered secret used as one reached the configuration error.
    #[test]
    fn a_toml_error_never_quotes_a_registered_secret_in_a_table_name() {
        let _lock = crate::registry::data_dir_test_lock();
        let dir = std::env::temp_dir().join(format!("tp-toml-name-{}", std::process::id()));
        let _data = crate::registry::DataDirOverride::set(&dir);
        let key = "sk-live-canary-8Jx3QwPz";
        crate::secret_redact::register("toml-srv", "API_KEY", key);
        let content = format!("[mcp_servers.\"{key}\"]\ncommand = \"npx\"\ncommand = \"uvx\"\n");
        let errors = [
            parse_toml(&content).unwrap_err(),
            read_existing_toml(&content).unwrap_err(),
            {
                let err = content.parse::<toml_edit::DocumentMut>().unwrap_err();
                diagnostics::offset("TOML", &content, err.span())
            },
        ];
        let _ = std::fs::remove_dir_all(&dir);
        for err in errors {
            assert!(!err.contains(key), "{err}");
        }
    }

    #[test]
    fn yaml_extensions_syntax_error_includes_location() {
        let content = "extensions:\n  fetch:\n    cmd: uvx\n bad-indent: true\n";
        let err = parse_yaml_extensions(content).unwrap_err();
        assert!(err.contains("YAML syntax error"), "got: {err}");
        assert!(err.contains("line"), "got: {err}");
    }

    #[test]
    fn yaml_extensions_malformed_entry_names_key() {
        let content = "extensions:\n  good:\n    type: stdio\n    cmd: uvx\n  bad: not-a-mapping\n";
        let err = parse_yaml_extensions(content).unwrap_err();
        assert!(
            err.contains("bad"),
            "error should name the bad entry: {err}"
        );
        assert!(err.contains("malformed 'extensions' entry"));
    }

    #[test]
    fn hermes_yaml_syntax_error_includes_location() {
        let content =
            "mcp_servers:\n  srv:\n    url: https://example.com\n  bad:\n  - [unbalanced\n";
        let err = parse_hermes_yaml_servers(content).unwrap_err();
        assert!(err.contains("YAML syntax error"), "got: {err}");
        assert!(err.contains("line"), "got: {err}");
    }

    #[test]
    fn hermes_yaml_malformed_entry_names_key() {
        let content = "mcp_servers:\n  good:\n    url: https://example.com\n  bad: not-a-mapping\n";
        let err = parse_hermes_yaml_servers(content).unwrap_err();
        assert!(
            err.contains("bad"),
            "error should name the bad entry: {err}"
        );
        assert!(err.contains("malformed 'mcp_servers' entry"));
    }

    #[test]
    fn toml_mcp_servers_round_trips() {
        let path = temp_path("toml-mcp");
        std::fs::remove_file(&path).ok();
        write_toml(&path, &[stdio("postgres")]).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed = parse_toml(&content).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "postgres");
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn toml_write_preserves_unrelated_keys() {
        let path = temp_path("toml-preserve");
        std::fs::write(&path, "model = \"opus\"\n").unwrap();
        write_toml(&path, &[stdio("linear")]).unwrap();
        let root: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(root.get("model").and_then(|v| v.as_str()), Some("opus"));
        assert!(root
            .get("mcp_servers")
            .and_then(|v| v.as_table())
            .map(|t| t.contains_key("linear"))
            .unwrap_or(false));
    }

    #[test]
    fn install_gateway_is_surgical() {
        let path = temp_path("install-json");
        std::fs::write(
            &path,
            r#"{"theme":"dark","mcpServers":{"existing":{"command":"node","env":{"SECRET":"keepme"}}}}"#,
        )
        .unwrap();

        {
            let _e = sample_gateway(Some("Billing"), "claude-code");
            edit_json_gateway(&path, "mcpServers", Some(&_e), false)
        }
        .unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers = root["mcpServers"].as_object().unwrap();
        assert!(servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(servers.contains_key("existing"));
        // Discovery mode comes from the registry, not the client config; only the
        // profile scope is written as an env var.
        assert_eq!(
            servers[GATEWAY_ENTRY_NAME]["env"][crate::brand::PROFILE],
            "Billing"
        );
        assert!(servers[GATEWAY_ENTRY_NAME]["env"]
            .get("CONDUIT_DISCOVERY")
            .is_none());
        // Unrelated key and the existing server's secret value are untouched.
        assert_eq!(root["theme"], "dark");
        assert_eq!(servers["existing"]["env"]["SECRET"], "keepme");

        edit_json_gateway(&path, "mcpServers", None, false).unwrap();
        let root2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers2 = root2["mcpServers"].as_object().unwrap();
        assert!(!servers2.contains_key(GATEWAY_ENTRY_NAME));
        assert!(servers2.contains_key("existing"));
        std::fs::remove_file(&path).ok();
    }

    /// SBS-886: Connect (`edit_json_gateway` / `install_or_remove`) must write
    /// through a stow/chezmoi symlink. Failure mode: POSIX rename replaced
    /// `~/.claude.json -> ~/dotfiles/claude.json` with a regular file, the repo
    /// copy never got the gateway entry, and the next chezmoi apply restored
    /// the old link and the entry disappeared.
    #[cfg(unix)]
    #[test]
    fn connect_write_through_symlinked_config_keeps_link_and_updates_target() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "toolport-sbs886-connect-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("dotfiles").join("claude.json");
        let link = dir.join("home").join(".claude.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(
            &target,
            r#"{"theme":"dark","mcpServers":{"existing":{"command":"node","env":{"SECRET":"keepme"}}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        {
            let entry = sample_gateway(Some("Billing"), "claude-code");
            edit_json_gateway(&link, "mcpServers", Some(&entry), true)
        }
        .unwrap();

        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "Connect must leave the config path a symlink, became {:?}",
            meta.file_type()
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        let servers = root["mcpServers"].as_object().unwrap();
        assert!(
            servers.contains_key(GATEWAY_ENTRY_NAME),
            "gateway entry must land in the symlink target"
        );
        assert!(servers.contains_key("existing"));
        assert_eq!(root["theme"], "dark");
        assert_eq!(servers["existing"]["env"]["SECRET"], "keepme");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn droid_install_preserves_existing_factory_server() {
        let path = temp_path("droid-install-json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"filesystem":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem"],"env":{"HOME":"/home/user"}}}}"#,
        )
        .unwrap();

        // Install: gateway entry added, existing Factory server untouched.
        {
            let entry = sample_gateway(Some("Work"), "droid");
            edit_droid_json_gateway(&path, Some(&entry))
        }
        .unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers = root["mcpServers"].as_object().unwrap();
        assert!(servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(servers.contains_key("filesystem"));
        assert_eq!(servers["filesystem"]["env"]["HOME"], "/home/user");
        assert_eq!(
            servers[GATEWAY_ENTRY_NAME]["env"][crate::brand::PROFILE],
            "Work"
        );

        // Uninstall: gateway entry removed, existing Factory server still untouched.
        edit_droid_json_gateway(&path, None).unwrap();
        let root2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers2 = root2["mcpServers"].as_object().unwrap();
        assert!(!servers2.contains_key(GATEWAY_ENTRY_NAME));
        assert!(servers2.contains_key("filesystem"));
        assert_eq!(
            servers2["filesystem"]["args"],
            serde_json::json!(["-y", "@modelcontextprotocol/server-filesystem"])
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn droid_gateway_install_includes_required_type() {
        let path = temp_path("droid-gateway");
        std::fs::write(&path, r#"{"mcpServers":{}}"#).unwrap();
        let entry = sample_gateway(None, "droid");
        edit_droid_json_gateway(&path, Some(&entry)).unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root["mcpServers"][GATEWAY_ENTRY_NAME]["type"].as_str(),
            Some("stdio")
        );
        edit_droid_json_gateway(&path, None).unwrap();
        let root2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(!root2["mcpServers"]
            .as_object()
            .unwrap()
            .contains_key(GATEWAY_ENTRY_NAME));
    }

    #[test]
    fn startup_repoint_preserves_existing_shared_http_client_entries() {
        let root = temp_path("shared-http-startup");
        std::fs::create_dir_all(&root).unwrap();
        let native = root.join("native.json");
        let bridge = root.join("bridge.json");
        let stale = root.join("stale.json");
        let configs = [
            (
                &native,
                r#"{"mcpServers":{"toolport":{"url":"http://127.0.0.1:8765/mcp","headers":{"Authorization":"Bearer original"}}}}"#,
            ),
            (
                &bridge,
                r#"{"mcpServers":{"toolport":{"command":"npx","args":["-y","mcp-remote","http://127.0.0.1:8765/mcp","--header","Authorization: Bearer original"]}}}"#,
            ),
            (
                &stale,
                r#"{"mcpServers":{"toolport":{"command":"/opt/Toolport/bin/conduit-gateway-1.0.0","args":["--client","existing-2"]}}}"#,
            ),
        ];
        let mut managed = HashMap::new();
        let mut clients = Vec::new();
        for (index, (path, raw)) in configs.iter().enumerate() {
            std::fs::write(path, raw).unwrap();
            let id = format!("existing-{index}");
            let mut client = detected(&id);
            client.config_path = path.display().to_string();
            client.servers = parse_json(raw, "mcpServers").unwrap();
            let mut record = ManagedEntry {
                command: client.servers[0].command.clone().unwrap_or_default(),
                args: client.servers[0].args.clone(),
                env: Default::default(),
                transport: "sharedHttp".into(),
                url: Some("http://127.0.0.1:8765/mcp".into()),
                updated_at: 1,
                codex_settings: Vec::new(),
                config_path: None,
                unknown_fields: Default::default(),
            };
            // Even an old ownership record must not authorize a startup conversion.
            record.command = "/opt/Toolport/bin/conduit-gateway-1.0.0".into();
            managed.insert(id, record);
            clients.push(client);
        }
        let before = serde_json::to_value(&managed).unwrap();
        let outcome =
            repoint_stale_gateways_in("/opt/Toolport/bin/toolport-gateway", clients, &managed);
        assert!(outcome.repointed.is_empty());
        assert!(outcome.failed.is_empty());
        assert!(outcome.customized.is_empty());
        assert_eq!(serde_json::to_value(&managed).unwrap(), before);
        for (path, raw) in configs {
            assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A detected client with no servers, no error, and a config file present.
    fn detected(id: &str) -> DetectedClient {
        DetectedClient {
            id: id.into(),
            name: id.into(),
            uses_connectors: false,
            location_removable: false,
            location_kept_by_t3_code: false,
            discovery: discovery::capabilities(id),
            config_path: format!("/tmp/{id}.json"),
            config_exists: true,
            app_present: true,
            servers: Vec::new(),
            plugin_servers: Vec::new(),
            gateway_installed: true,
            entry_state: GatewayEntryState::Managed,
            error: None,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
        }
    }

    #[test]
    fn forgecode_migration_refuses_disabled_servers_without_changing_the_file() {
        let path = temp_path("forgecode-disabled.json");
        let mut client = detected("forgecode");
        client.config_path = path.to_string_lossy().into_owned();
        let text = r#"{"mcpServers":{
            "on":{"command":"fixture","disable":false},
            "local":{"command":"fixture","disable":true},
            "remote":{"url":"https://example.org/mcp","disable":true}
        }}"#;
        std::fs::write(&path, text).unwrap();
        client.servers = parse_client_content(Format::JsonMcpServers, text).unwrap();
        let mut registry = crate::registry::Registry::default();
        let result =
            crate::registry_controller::import_client_servers_for_migration(&mut registry, &client);
        assert!(result.is_err());
        assert!(registry.servers.is_empty());
        for name in ["local", "remote"] {
            let names = ["on".into(), name.into()];
            let error = validate_client_import(&client, &names, true).unwrap_err();
            assert!(error.contains(name), "{error}");
            validate_client_import(&client, &names, false).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn forgecode_migration_accepts_selected_enabled_and_default_servers() {
        let path = temp_path("forgecode-enabled.json");
        let mut client = detected("forgecode@work");
        client.config_path = path.to_string_lossy().into_owned();
        let text = r#"{"mcpServers":{
            "on":{"url":"https://example.org/mcp","disable":false},
            "default":{"command":"fixture"},
            "off":{"command":"fixture","disable":true},
            "invalid":{"command":"fixture","disable":"true"}
        }}"#;
        std::fs::write(&path, text).unwrap();
        validate_client_import(&client, &["on".into(), "default".into()], true).unwrap();
        for name in ["invalid", "missing"] {
            assert!(validate_client_import(&client, &[name.into()], true).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn codewhale_import_refuses_tool_filters_without_touching_native_config() {
        let path = temp_path("codewhale-tool-filters.json");
        let mut client = detected("codewhale");
        client.config_path = path.to_string_lossy().into_owned();
        for field in ["enabled_tools", "disabled_tools"] {
            let text = serde_json::json!({"servers":{"limited":{"command":"fixture",field:["read_file"]}}}).to_string();
            std::fs::write(&path, &text).unwrap();
            for migration in [false, true] {
                let error =
                    validate_client_import(&client, &["limited".into()], migration).unwrap_err();
                assert!(error.contains(field), "{error}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deep_agents_code_import_refuses_tool_filters_without_touching_native_config() {
        let path = temp_path("dcode-tool-filters.json");
        let mut client = detected("dcode");
        client.config_path = path.to_string_lossy().into_owned();
        for (field, value) in [
            ("allowedTools", serde_json::json!([])),
            ("disabledTools", serde_json::json!(["read_file"])),
        ] {
            let text = serde_json::json!({
                "mcpServers": {
                    "limited": {"command": "fixture", field: value}
                }
            })
            .to_string();
            std::fs::write(&path, &text).unwrap();
            for migration in [false, true] {
                let error =
                    validate_client_import(&client, &["limited".into()], migration).unwrap_err();
                assert!(error.contains(field), "{error}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deep_agents_code_import_preserves_explicit_cwd() {
        let path = temp_path("dcode-cwd.json");
        let text = r#"{"mcpServers":{"local":{"command":"node","args":["server.js"],"cwd":"/srv/project"}}}"#;
        std::fs::write(&path, text).unwrap();
        let mut client = detected("dcode");
        client.config_path = path.to_string_lossy().into_owned();
        client.servers = parse_client_content(Format::JsonMcpServers, text).unwrap();
        let definition = import_definition(&client, "local").unwrap().unwrap();
        let imported = crate::import_credentials::Import::prepare(
            crate::registry_controller::server_from_detected(&client.servers[0], "dcode"),
            Some(&definition),
        )
        .unwrap();
        assert_eq!(imported.entry.cwd.as_deref(), Some("/srv/project"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn deep_agents_code_import_refuses_invalid_cwd() {
        let path = temp_path("dcode-invalid-cwd.json");
        let text = r#"{"mcpServers":{"local":{"command":"node","cwd":["/srv/project"]}}}"#;
        std::fs::write(&path, text).unwrap();
        let mut client = detected("dcode");
        client.config_path = path.to_string_lossy().into_owned();
        client.servers = parse_client_content(Format::JsonMcpServers, text).unwrap();
        let definition = import_definition(&client, "local").unwrap().unwrap();
        let error = match crate::import_credentials::Import::prepare(
            crate::registry_controller::server_from_detected(&client.servers[0], "dcode"),
            Some(&definition),
        ) {
            Ok(_) => panic!("invalid cwd must be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("'cwd'"), "{error}");
        std::fs::remove_file(path).unwrap();
    }

    fn gateway_server(name: &str, command: &str) -> McpServer {
        McpServer {
            name: name.into(),
            transport: "stdio".into(),
            command: Some(command.into()),
            args: vec![],
            env_keys: vec![],
            url: None,
        }
    }

    #[test]
    fn referenced_gateway_paths_fails_closed_on_an_unreadable_client() {
        // An unreadable config means that client's references are UNKNOWN, and an unknown
        // reference must never be read as an absent one - the caller skips the whole prune.
        let mut broken = detected("claude-desktop");
        broken.error = Some("permission denied".into());
        assert_eq!(referenced_gateway_paths_in(&[broken.clone()]), None);

        // ...and it still fails closed alongside a client we CAN read, rather than
        // handing back a partial list that would make the other binary look unreferenced.
        let mut healthy = detected("cursor");
        healthy.servers = vec![gateway_server(
            GATEWAY_ENTRY_NAME,
            r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.9.5.exe",
        )];
        assert_eq!(
            referenced_gateway_paths_in(&[healthy.clone(), broken.clone()]),
            None,
            "one unreadable client must veto the whole set, not yield a partial list"
        );
        assert_eq!(referenced_gateway_paths_in(&[broken, healthy]), None);
    }

    #[test]
    fn referenced_gateway_paths_includes_plugin_and_customized_entries() {
        let plugin_path = r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.8.0.exe";
        // Plugin servers live outside the main config and can never be re-pointed, so a
        // binary only they name must still survive the prune.
        let mut plugin_only = detected("cursor");
        plugin_only.plugin_servers = vec![gateway_server(GATEWAY_ENTRY_NAME, plugin_path)];
        assert_eq!(
            referenced_gateway_paths_in(&[plugin_only.clone()]),
            Some(vec![PathBuf::from(plugin_path)])
        );

        // A customized entry (repoint leaves it alone) still names a binary the client
        // will spawn, so it is included too.
        let customized_path = r"C:\Users\me\custom\toolport-gateway-1.7.0.exe";
        let mut customized = detected("windsurf");
        customized.entry_state = GatewayEntryState::Customized;
        customized.servers = vec![gateway_server(GATEWAY_ENTRY_NAME, customized_path)];
        assert_eq!(
            referenced_gateway_paths_in(&[customized.clone()]),
            Some(vec![PathBuf::from(customized_path)])
        );

        // Both together, de-duplicated, and unrelated servers ignored.
        let mut noise = detected("cline");
        noise.servers = vec![gateway_server("github", "npx")];
        let mut dupe = detected("claude-code");
        dupe.servers = vec![gateway_server(GATEWAY_ENTRY_NAME, plugin_path)];
        assert_eq!(
            referenced_gateway_paths_in(&[plugin_only, customized, noise, dupe]),
            Some(vec![
                PathBuf::from(plugin_path),
                PathBuf::from(customized_path),
            ])
        );
    }

    #[test]
    fn referenced_gateway_paths_skips_clients_without_a_config() {
        // No config file is a KNOWN-empty reference set, unlike an error: keep going.
        let mut absent = detected("zed");
        absent.config_exists = false;
        absent.servers = vec![gateway_server(GATEWAY_ENTRY_NAME, "toolport-gateway-9.9.9")];
        assert_eq!(referenced_gateway_paths_in(&[absent]), Some(vec![]));
    }

    #[test]
    fn entry_state_from_record_and_heuristic() {
        // SOU-406: ownership record when present; SOU-405 basename heuristic when not.
        let managed_cmd = r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.9.5.exe";
        let rec = ManagedEntry {
            command: managed_cmd.to_string(),
            args: vec![],
            env: [(crate::brand::CLIENT_ID.to_string(), "claude-desktop".into())]
                .into_iter()
                .collect(),
            transport: "stdio".into(),
            url: None,
            updated_at: 1,
            codex_settings: Vec::new(),
            config_path: None,
            unknown_fields: Default::default(),
        };
        let matching = McpServer {
            name: GATEWAY_ENTRY_NAME.into(),
            transport: "stdio".into(),
            command: Some(managed_cmd.into()),
            args: vec![],
            env_keys: vec![crate::brand::CLIENT_ID.to_string()],
            url: None,
        };
        assert_eq!(
            resolve_entry_state(std::slice::from_ref(&matching), Some(&rec)),
            GatewayEntryState::Managed
        );

        let mut args_changed = matching.clone();
        args_changed.args = vec!["--extra".into()];
        assert_eq!(
            resolve_entry_state(&[args_changed], Some(&rec)),
            GatewayEntryState::Customized
        );

        let mut cmd_changed = matching.clone();
        cmd_changed.command = Some("npx".into());
        assert_eq!(
            resolve_entry_state(&[cmd_changed.clone()], Some(&rec)),
            GatewayEntryState::Customized
        );
        // No record + npx → Customized (heuristic).
        assert_eq!(
            resolve_entry_state(&[cmd_changed], None),
            GatewayEntryState::Customized
        );
        // No record + our binary → Managed (back-compat).
        assert_eq!(
            resolve_entry_state(&[matching], None),
            GatewayEntryState::Managed
        );
        // No identity entry → Absent.
        assert_eq!(resolve_entry_state(&[], None), GatewayEntryState::Absent);
        assert_eq!(
            resolve_entry_state(
                &[McpServer {
                    name: "other".into(),
                    transport: "stdio".into(),
                    command: Some("node".into()),
                    args: vec![],
                    env_keys: vec![],
                    url: None,
                }],
                Some(&rec)
            ),
            GatewayEntryState::Absent
        );
    }

    fn managed_record(command: &str) -> ManagedEntry {
        ManagedEntry {
            command: command.to_string(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            transport: "stdio".to_string(),
            url: None,
            updated_at: 0,
            codex_settings: Vec::new(),
            config_path: None,
            unknown_fields: Default::default(),
        }
    }

    fn detected_server(command: &str) -> McpServer {
        McpServer {
            name: GATEWAY_ENTRY_NAME.to_string(),
            transport: "stdio".to_string(),
            command: Some(command.to_string()),
            args: Vec::new(),
            env_keys: Vec::new(),
            url: None,
        }
    }

    #[test]
    fn a_drifted_gateway_path_stays_managed() {
        // The ownership record must not become a trap. When a republish moves our
        // binary to a content-addressed filename, the config and the record
        // disagree on the path while both still name OUR gateway. Reading that as
        // Customized makes repoint_stale_gateways skip the client forever, which
        // is how six clients on a real machine sat on a superseded gateway.
        let record =
            managed_record(r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0.exe");
        let drifted = detected_server(
            r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0-140f0e8d8cfa.exe",
        );
        assert_eq!(
            resolve_entry_state(&[drifted], Some(&record)),
            GatewayEntryState::Managed,
            "a path-only drift between two of our own binaries is not customization"
        );
    }

    #[test]
    fn a_user_owned_command_is_still_customized() {
        // The other side of the same rule: #487 must keep working. A record exists,
        // but the command now names something that is not our binary, so the user
        // has taken the entry over and we stand down.
        let record =
            managed_record(r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0.exe");
        for taken_over in ["npx", "docker", r"C:\Users\me\bin\my-wrapper.cmd"] {
            assert_eq!(
                resolve_entry_state(&[detected_server(taken_over)], Some(&record)),
                GatewayEntryState::Customized,
                "{taken_over} is not ours and must stay customized"
            );
        }
    }

    #[test]
    fn a_drifted_path_with_changed_args_is_still_customized() {
        // Only the command path is forgiven. Anything else the user touched still
        // counts as customization.
        let record =
            managed_record(r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0.exe");
        let mut server = detected_server(
            r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.12.0-140f0e8d8cfa.exe",
        );
        server.args = vec!["--their-flag".to_string()];
        assert_eq!(
            resolve_entry_state(&[server], Some(&record)),
            GatewayEntryState::Customized
        );
    }

    #[test]
    fn customized_gateway_entry_is_never_repointed() {
        // Regression for issue #487. A user repointed Claude Desktop's `toolport` entry
        // at the documented HTTP endpoint via an mcp-remote bridge; every launch of the
        // app reverted it to the default stdio command and left another backup behind.
        //
        // The entry is still ours by NAME (that's what keeps it visible and dedup'd),
        // but not by command, so the launch re-point must stand down.
        let current = r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.9.5.exe";

        // The reported command, as Claude Desktop stores it. Note it would fail every
        // staleness heuristic: `npx` is not a path that exists, and the published-bin
        // branch calls anything that isn't byte-identical to `current` stale.
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            "npx",
            current,
            Some(
                r#"{"mcpServers":{"toolport":{"command":"npx","args":["-y","mcp-remote","http://localhost:8765/mcp"]}}}"#
            )
        ));

        // Other shapes a user reasonably reaches for, all left alone.
        for command in [
            "npx",
            "cmd",
            "docker",
            "node",
            "uvx",
            r"C:\Users\me\bin\my-toolport-wrapper.cmd",
            // Lives in a dir named for the gateway, but is not the gateway. Basename
            // matching is what keeps this from being mistaken for ours.
            r"C:\tools\toolport-gateway\wrapper.exe",
            // A user-written http/sse entry has no command at all.
            "",
        ] {
            assert!(
                !gateway_entry_needs_rewrite(GATEWAY_ENTRY_NAME, command, current, None),
                "custom command {command:?} must be treated as user-managed"
            );
        }

        // The legacy-name and legacy-env branches must not sneak past the gate either:
        // a customized entry the user happened to leave named `conduit`, in a config
        // that still mentions CONDUIT_* elsewhere, is still theirs.
        assert!(!gateway_entry_needs_rewrite(
            LEGACY_GATEWAY_ENTRY_NAME,
            "npx",
            current,
            Some(r#"{"env":{"CONDUIT_CLIENT_ID":"claude-desktop"}}"#)
        ));

        // ...while real migrations still happen. These are the cases the re-point
        // exists for, and each names one of our binaries.
        for stale in [
            r"C:\Users\me\AppData\Local\Toolport\toolport-gateway.exe", // unversioned install dir
            r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.9.4.exe", // older version
            r"C:\Users\me\AppData\Roaming\Conduit\bin\toolport-gateway-1.9.5.exe", // pre-rename data dir
            "/Applications/Toolport.app/Contents/MacOS/conduit-gateway", // pre-rename binary
        ] {
            assert!(
                gateway_entry_needs_rewrite(GATEWAY_ENTRY_NAME, stale, current, None),
                "{stale:?} is one of ours and must still be re-pointed"
            );
        }
    }

    #[test]
    fn gateway_binary_provenance_matches_basename_only() {
        assert!(command_is_gateway_binary("toolport-gateway"));
        assert!(command_is_gateway_binary("conduit-gateway"));
        assert!(command_is_gateway_binary(
            r"C:\Users\me\AppData\Roaming\Toolport\bin\toolport-gateway-1.9.5.exe"
        ));
        // Case and quoting as they turn up in real client configs.
        assert!(command_is_gateway_binary(r#""C:\X\Toolport-Gateway.EXE""#));
        assert!(command_is_gateway_binary("/opt/toolport/toolport-gateway"));

        assert!(!command_is_gateway_binary(""));
        assert!(!command_is_gateway_binary("npx"));
        assert!(!command_is_gateway_binary("cmd"));
        // A substring match on the full path would wrongly claim these.
        assert!(!command_is_gateway_binary(
            r"C:\tools\toolport-gateway\wrapper.exe"
        ));
        assert!(!command_is_gateway_binary(
            "/usr/local/bin/my-toolport-gateway-shim"
        ));
    }

    #[test]
    fn gateway_identity_ignores_a_gateway_named_parent_directory() {
        assert!(!gateway_identity_matches(
            "fixture",
            "Fixture",
            Some("/tmp/toolport-gateway-reaper/mock-mcp-server")
        ));
        assert!(!gateway_identity_matches(
            "fixture",
            "Fixture",
            Some(r"C:\tools\conduit-gateway\mock-mcp-server.exe")
        ));
        assert!(gateway_identity_matches(
            "fixture",
            "Fixture",
            Some("/opt/toolport/toolport-gateway")
        ));
    }

    #[test]
    fn legacy_conduit_entry_is_recognized_and_migrated() {
        // The pre-SOU-318 name must stay recognized as our own gateway, so detection,
        // dedup, and the launch migration all still see a pre-rename entry.
        assert!(gateway_identity_matches(
            LEGACY_GATEWAY_ENTRY_NAME,
            LEGACY_GATEWAY_ENTRY_NAME,
            None
        ));
        assert!(is_gateway_server(&stdio(LEGACY_GATEWAY_ENTRY_NAME)));

        // repoint rewrites a legacy-named entry even when its command is already
        // current (that's the rename), but leaves a current-named, current-path entry
        // untouched (idempotent no-op after the first launch).
        let current = "/opt/toolport/toolport-gateway";
        assert!(gateway_entry_needs_rewrite(
            LEGACY_GATEWAY_ENTRY_NAME,
            current,
            current,
            None
        ));
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            current,
            current,
            None
        ));
        // Current name + path, but still only CONDUIT_* env keys → rewrite.
        assert!(gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            current,
            current,
            Some(r#"{"env":{"CONDUIT_CLIENT_ID":"claude-code"}}"#)
        ));
        // Already on TOOLPORT_* → leave alone.
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            current,
            current,
            Some(r#"{"env":{"TOOLPORT_CLIENT_ID":"claude-code"}}"#)
        ));
        assert!(!gateway_entry_needs_rewrite(
            GATEWAY_ENTRY_NAME,
            current,
            current,
            Some(
                r#"{"env":{"CONDUIT_CLIENT_ID":"claude-code","TOOLPORT_ATTRIBUTION_ID":"claude-code"}}"#
            )
        ));

        // Installing over a config whose only gateway entry is the legacy name renames
        // it in place: the entry is retained-out by identity and re-inserted under the
        // current name, so there's exactly one gateway entry and both the unrelated
        // server and the profile scope survive.
        let path = temp_path("migrate-legacy-json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"conduit":{"command":"toolport-gateway","env":{"CONDUIT_CLIENT_ID":"claude-code","CONDUIT_PROFILE":"Billing"}},"existing":{"command":"node"}}}"#,
        )
        .unwrap();
        {
            let _e = sample_gateway(Some("Billing"), "claude-code");
            edit_json_gateway(&path, "mcpServers", Some(&_e), false)
        }
        .unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers = root["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 2);
        assert!(servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(!servers.contains_key(LEGACY_GATEWAY_ENTRY_NAME));
        assert!(servers.contains_key("existing"));
        assert_eq!(
            servers[GATEWAY_ENTRY_NAME]["env"][crate::brand::PROFILE],
            "Billing"
        );
        // Legacy env keys are not re-written on migrate; new installs use TOOLPORT_*.
        assert!(servers[GATEWAY_ENTRY_NAME]["env"]
            .get(crate::brand::PROFILE_LEGACY)
            .is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn codex_gateway_entry_adds_its_settings_only_when_absent() {
        let data = crate::registry::DataDirTestEnv::new("codex-gateway-settings");
        assert!(gateway_entry_client_fields("grok").is_empty());
        assert!(gateway_entry_client_fields("claude-code").is_empty());
        assert_eq!(
            gateway_entry_client_fields("codex@work"),
            gateway_entry_client_fields("codex")
        );
        let mut codex = sample_gateway(None, "codex");
        codex.unknown_fields = gateway_entry_client_fields("codex");
        let entry_of = |path: &Path, name: &str| -> toml::Value {
            let doc: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            doc["mcp_servers"][name].clone()
        };

        // Fresh install: every setting is written, unrelated settings stay.
        let fresh = data.dir.join("fresh.toml");
        std::fs::write(&fresh, "model = \"gpt-5\"\n").unwrap();
        edit_toml_gateway(&fresh, Some(&codex)).unwrap();
        let written = entry_of(&fresh, GATEWAY_ENTRY_NAME);
        assert_eq!(
            written["supports_parallel_tool_calls"].as_bool(),
            Some(true)
        );
        assert_eq!(written["startup_timeout_sec"].as_integer(), Some(75));
        assert_eq!(written["tool_timeout_sec"].as_integer(), Some(600));
        assert_eq!(written["command"].as_str(), Some("toolport-gateway"));
        let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&fresh).unwrap()).unwrap();
        assert_eq!(doc["model"].as_str(), Some("gpt-5"));
        // A second write changes nothing.
        let first = std::fs::read_to_string(&fresh).unwrap();
        edit_toml_gateway(&fresh, Some(&codex)).unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), first);

        // Values the user set, either way, survive a rewrite, and so do their other
        // keys on our entry and on other servers. `startup_timeout_ms` counts as a
        // startup timeout because Codex would let `_sec` override it.
        for user_value in [false, true] {
            let path = data.dir.join(format!("existing-{user_value}.toml"));
            let text = format!(
                "[mcp_servers.toolport]\ncommand = \"toolport-gateway\"\n\
                 supports_parallel_tool_calls = {user_value} # mine\n\
                 startup_timeout_ms = 5000\ntool_timeout_sec = 90\n\
                 enabled_tools = [\"a\"]\n\n\
                 [mcp_servers.other]\ncommand = \"npx\"\n"
            );
            std::fs::write(&path, &text).unwrap();
            edit_toml_gateway(&path, Some(&codex)).unwrap();
            let after = std::fs::read_to_string(&path).unwrap();
            assert!(after.contains(&format!(
                "supports_parallel_tool_calls = {user_value} # mine"
            )));
            let ours = entry_of(&path, GATEWAY_ENTRY_NAME);
            assert_eq!(
                ours["supports_parallel_tool_calls"].as_bool(),
                Some(user_value)
            );
            assert_eq!(ours["tool_timeout_sec"].as_integer(), Some(90));
            assert_eq!(ours["startup_timeout_ms"].as_integer(), Some(5000));
            assert!(ours.get("startup_timeout_sec").is_none());
            assert_eq!(ours["enabled_tools"][0].as_str(), Some("a"));
            let other = entry_of(&path, "other");
            assert_eq!(other.as_table().unwrap().len(), 1, "{after}");
        }

        // Grok shares the TOML format but never gets the Codex settings.
        let grok = data.dir.join("grok.toml");
        std::fs::write(&grok, "").unwrap();
        edit_toml_gateway(&grok, Some(&sample_gateway(None, "grok"))).unwrap();
        let grok_entry = entry_of(&grok, GATEWAY_ENTRY_NAME);
        for setting in CODEX_GATEWAY_SETTINGS {
            assert!(
                grok_entry.get(setting.key).is_none(),
                "grok got {}",
                setting.key
            );
        }
    }

    #[test]
    fn existing_codex_installs_are_repaired_once_for_their_settings() {
        let current = "/opt/toolport/toolport-gateway";
        let head = "[mcp_servers.toolport]\ncommand = \"/opt/toolport/toolport-gateway\"\n";
        let lacking = format!("{head}env = {{ TOOLPORT_CLIENT_ID = \"codex\" }}\n");
        let complete = format!(
            "{head}supports_parallel_tool_calls = false\nstartup_timeout_ms = 3000\n\
             tool_timeout_sec = 30\n"
        );
        let partial = format!("{head}supports_parallel_tool_calls = true\n");
        let needs = |client: &str, stored: &str, text: &str| {
            client_gateway_entry_needs_rewrite(
                client,
                GATEWAY_ENTRY_NAME,
                stored,
                current,
                Some(text),
                &[],
                None,
            )
        };
        // Keys Toolport handled before never trigger a repair again.
        let all_handled = codex_setting_keys(false);
        assert!(!client_gateway_entry_needs_rewrite(
            "codex",
            GATEWAY_ENTRY_NAME,
            current,
            current,
            Some(&lacking),
            &all_handled,
            None,
        ));
        assert!(needs("codex", current, &lacking));
        assert!(needs("codex@work", current, &lacking));
        // With no record of what Toolport wrote, an entry that keeps any of the
        // settings had the rest removed on purpose.
        assert!(!needs("codex", current, &partial));
        // Present values, whatever they are, are the user's and stop the repair.
        assert!(!needs("codex", current, &complete));
        // Other clients and entries that are not ours are never touched for it.
        assert!(!needs("grok", current, &lacking));
        assert!(!needs("codex", "npx", &lacking));
        assert!(!needs("codex", current, "not toml ["));
        assert!(!client_gateway_entry_needs_rewrite(
            "codex",
            GATEWAY_ENTRY_NAME,
            current,
            current,
            None,
            &[],
            None,
        ));
    }

    #[test]
    fn gateway_edits_preserve_foreign_binary_entries_across_formats() {
        assert!(is_gateway_server(&stdio("toolport")));

        let json_path = temp_path("dedupe-json");
        std::fs::write(
            &json_path,
            r#"{
                "theme": "dark",
                "mcpServers": {
                    "toolport": { "command": "manual-wrapper" },
                    "stale": { "command": "C:\\Local\\Toolport\\toolport-gateway.exe" },
                    "existing": { "command": "node" }
                }
            }"#,
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "claude-code");
            edit_json_gateway(&json_path, "mcpServers", Some(&_e), false)
        }
        .unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        let json_servers = json["mcpServers"].as_object().unwrap();
        assert_eq!(json_servers.len(), 3);
        assert!(json_servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(json_servers.contains_key("existing"));
        assert_eq!(
            json_servers[GATEWAY_ENTRY_NAME]["env"][crate::brand::CLIENT_ID],
            "claude-code"
        );
        edit_json_gateway(&json_path, "mcpServers", None, false).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        let json_servers = json["mcpServers"].as_object().unwrap();
        assert_eq!(
            json_servers.keys().collect::<Vec<_>>(),
            vec!["existing", "stale"]
        );

        let toml_path = temp_path("dedupe-toml");
        std::fs::write(
            &toml_path,
            r#"model = "gpt-5"

[mcp_servers.toolport]
command = "manual-wrapper"

[mcp_servers.stale]
command = 'C:\Local\Toolport\conduit-gateway.exe'

[mcp_servers.existing]
command = "npx"
"#,
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "codex");
            edit_toml_gateway(&toml_path, Some(&_e))
        }
        .unwrap();
        let toml: toml::Value =
            toml::from_str(&std::fs::read_to_string(&toml_path).unwrap()).unwrap();
        let toml_servers = toml["mcp_servers"].as_table().unwrap();
        assert_eq!(toml_servers.len(), 3);
        assert!(toml_servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(toml_servers.contains_key("existing"));
        edit_toml_gateway(&toml_path, None).unwrap();
        let toml: toml::Value =
            toml::from_str(&std::fs::read_to_string(&toml_path).unwrap()).unwrap();
        let toml_servers = toml["mcp_servers"].as_table().unwrap();
        assert_eq!(
            toml_servers.keys().collect::<Vec<_>>(),
            vec!["existing", "stale"]
        );

        let goose_path = temp_path("dedupe-goose-yaml");
        std::fs::write(
            &goose_path,
            "extensions:\n  toolport:\n    cmd: manual-wrapper\n  stale:\n    cmd: C:\\Local\\Toolport\\toolport-gateway.exe\n  fetch:\n    cmd: uvx\n",
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "goose");
            edit_yaml_gateway(&goose_path, Some(&_e))
        }
        .unwrap();
        let goose: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&goose_path).unwrap()).unwrap();
        let goose_servers = goose["extensions"].as_mapping().unwrap();
        assert_eq!(goose_servers.len(), 3);
        assert!(goose_servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(goose_servers.contains_key("fetch"));
        edit_yaml_gateway(&goose_path, None).unwrap();
        let goose: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&goose_path).unwrap()).unwrap();
        let goose_servers = goose["extensions"].as_mapping().unwrap();
        assert_eq!(goose_servers.len(), 2);
        assert!(goose_servers.contains_key("stale"));
        assert!(goose_servers.contains_key("fetch"));

        let hermes_path = temp_path("dedupe-hermes-yaml");
        std::fs::write(
            &hermes_path,
            "mcp_servers:\n  toolport:\n    command: manual-wrapper\n  stale:\n    command: C:\\Local\\Toolport\\conduit-gateway.exe\n  fetch:\n    command: uvx\n",
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "hermes");
            edit_hermes_yaml_gateway(&hermes_path, Some(&_e))
        }
        .unwrap();
        let hermes: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&hermes_path).unwrap()).unwrap();
        let hermes_servers = hermes["mcp_servers"].as_mapping().unwrap();
        assert_eq!(hermes_servers.len(), 3);
        assert!(hermes_servers.contains_key(GATEWAY_ENTRY_NAME));
        assert!(hermes_servers.contains_key("fetch"));
        edit_hermes_yaml_gateway(&hermes_path, None).unwrap();
        let hermes: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&hermes_path).unwrap()).unwrap();
        let hermes_servers = hermes["mcp_servers"].as_mapping().unwrap();
        assert_eq!(hermes_servers.len(), 2);
        assert!(hermes_servers.contains_key("stale"));
        assert!(hermes_servers.contains_key("fetch"));

        let continue_path = temp_path("dedupe-continue-yaml");
        std::fs::write(
            &continue_path,
            "mcpServers:\n  - name: toolport\n    command: manual-wrapper\n  - name: stale\n    command: C:\\Local\\Toolport\\toolport-gateway.exe\n  - name: fetch\n    command: uvx\n",
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "continue");
            edit_continue_yaml_gateway(&continue_path, Some(&_e))
        }
        .unwrap();
        let continue_yaml: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&continue_path).unwrap()).unwrap();
        let continue_servers = continue_yaml["mcpServers"].as_sequence().unwrap();
        assert_eq!(continue_servers.len(), 3);
        assert!(continue_servers
            .iter()
            .any(|server| server["name"].as_str() == Some(GATEWAY_ENTRY_NAME)));
        assert!(continue_servers
            .iter()
            .any(|server| server["name"].as_str() == Some("fetch")));
        edit_continue_yaml_gateway(&continue_path, None).unwrap();
        let continue_yaml: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&continue_path).unwrap()).unwrap();
        let continue_servers = continue_yaml["mcpServers"].as_sequence().unwrap();
        assert_eq!(continue_servers.len(), 2);
        assert_eq!(continue_servers[0]["name"].as_str(), Some("stale"));
        assert_eq!(continue_servers[1]["name"].as_str(), Some("fetch"));

        for path in [json_path, toml_path, goose_path, hermes_path, continue_path] {
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn scoped_install_writes_client_id_for_live_profile_resolution() {
        // A scoped install must carry TOOLPORT_CLIENT_ID alongside TOOLPORT_PROFILE,
        // so the running gateway can re-resolve this client's profile live from
        // registry.client_scopes instead of trusting a frozen env var forever.
        let entry = gateway_entry(Some("Billing"), "cursor").unwrap();
        let env: std::collections::HashMap<_, _> = entry
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        assert_eq!(
            env.get(crate::brand::PROFILE).unwrap().as_deref(),
            Some("Billing")
        );
        assert_eq!(
            env.get(crate::brand::CLIENT_ID).unwrap().as_deref(),
            Some("cursor")
        );

        // Unscoped installs still carry TOOLPORT_CLIENT_ID (so the client can be
        // re-scoped to a named profile live later, without a restart) but omit
        // TOOLPORT_PROFILE - the gateway resolves the active profile live for them.
        let unscoped = gateway_entry(None, "cursor").unwrap();
        let uenv: std::collections::HashMap<_, _> = unscoped
            .env
            .iter()
            .map(|e| (e.key.clone(), e.value.clone()))
            .collect();
        assert_eq!(
            uenv.get(crate::brand::CLIENT_ID).unwrap().as_deref(),
            Some("cursor")
        );
        assert!(!uenv.contains_key(crate::brand::PROFILE));
    }

    #[test]
    fn secondary_identity_repair_preserves_fields_and_rechecks_ownership() {
        let data = crate::registry::DataDirTestEnv::new("f3-secondary-ownership");
        let current = data.dir.join(if cfg!(windows) {
            "toolport-gateway.exe"
        } else {
            "toolport-gateway"
        });
        std::fs::write(&current, "fixture").unwrap();
        let current = current.to_str().unwrap();
        let path = data.dir.join("secondary.json");
        let raw = serde_json::json!({"mcpServers":{"toolport":{"command":current,"args":["--private"],"env":{"TOOLPORT_PROFILE":"work","KEEP":"fixture"},"unknown":42}}});
        std::fs::write(&path, raw.to_string()).unwrap();
        assert_eq!(
            claude_configs_needing_repair(std::slice::from_ref(&path), current).len(),
            1
        );
        repair_secondary_claude_config(&path, current).unwrap();
        let mut after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after["mcpServers"]["toolport"]["env"][crate::brand::ATTRIBUTION_ID],
            "claude-code-secondary"
        );
        after["mcpServers"]["toolport"]["env"]
            .as_object_mut()
            .unwrap()
            .remove(crate::brand::ATTRIBUTION_ID);
        assert_eq!(after, raw);
        std::fs::write(&path, raw.to_string()).unwrap();
        assert_eq!(
            claude_configs_needing_repair(std::slice::from_ref(&path), current).len(),
            1
        );
        let custom =
            r#"{"mcpServers":{"toolport":{"command":"manual-wrapper","env":{"KEEP":"fixture"}}}}"#;
        std::fs::write(&path, custom).unwrap();
        assert!(repair_secondary_claude_config(&path, current).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
    }

    #[test]
    fn secondary_legacy_name_repair_preserves_scope_identity() {
        let data = crate::registry::DataDirTestEnv::new("f3-secondary-legacy-scope");
        let current = data.dir.join("toolport-gateway");
        std::fs::write(&current, "fixture").unwrap();
        let path = data.dir.join("secondary.json");
        for command in [current.clone(), data.dir.join("conduit-gateway")] {
            let raw = serde_json::json!({"mcpServers":{"conduit":{"command":command,"env":{"TOOLPORT_PROFILE":"narrow","CONDUIT_CLIENT_ID":"existing"}}}});
            std::fs::write(&path, raw.to_string()).unwrap();
            repair_secondary_claude_config(&path, current.to_str().unwrap()).unwrap();
            let after: serde_json::Value =
                serde_json::from_str(&read_config_file(&path).unwrap()).unwrap();
            let env = &after["mcpServers"][GATEWAY_ENTRY_NAME]["env"];
            assert_eq!(env[crate::brand::PROFILE], "narrow");
            assert_eq!(env[crate::brand::CLIENT_ID_LEGACY], "existing");
            assert!(env.get(crate::brand::CLIENT_ID).is_none());
            assert_eq!(env[crate::brand::ATTRIBUTION_ID], "claude-code-secondary");
        }
    }

    #[test]
    fn stale_repair_preserves_scope_environment_over_inherited_values() {
        let data = crate::registry::DataDirTestEnv::new("f3-inherited-scope");
        let path = data.dir.join("client.json");
        for env in [
            serde_json::json!({"TOOLPORT_CLIENT_ID":"", "TOOLPORT_PROFILE":"narrow"}),
            serde_json::json!({"CONDUIT_CLIENT_ID":"legacy", "TOOLPORT_PROFILE":"narrow"}),
            serde_json::json!({"TOOLPORT_PROFILE":"", "CONDUIT_PROFILE":""}),
        ] {
            let raw = serde_json::json!({"mcpServers":{"toolport":{"command":"conduit-gateway", "env":env}}});
            std::fs::write(&path, raw.to_string()).unwrap();
            let repaired = repair_gateway_entry(
                Format::JsonMcpServers,
                &path,
                GATEWAY_ENTRY_NAME,
                "claude-code",
            )
            .unwrap();
            let after: std::collections::HashMap<_, _> = repaired
                .env
                .iter()
                .map(|item| (item.key.as_str(), item.value.as_deref().unwrap_or("")))
                .collect();
            // Explicit empty values mask inherited values. Legacy values must
            // keep their precedence relative to inherited modern values.
            let resolve = |lookup: &dyn Fn(&str) -> Option<String>| {
                [
                    crate::brand::CLIENT_ID,
                    crate::brand::CLIENT_ID_LEGACY,
                    crate::brand::PROFILE,
                    crate::brand::PROFILE_LEGACY,
                ]
                .chunks(2)
                .map(|keys| {
                    keys.iter()
                        .find_map(|key| lookup(key).filter(|value| !value.trim().is_empty()))
                })
                .collect::<Vec<_>>()
            };
            let inherited = |key: &str| match key {
                crate::brand::CLIENT_ID => Some("wide-client".to_string()),
                crate::brand::PROFILE => Some("wide-profile".to_string()),
                _ => None,
            };
            let before = resolve(&|key| {
                env.get(key)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| inherited(key))
            });
            let after = resolve(&|key| {
                after
                    .get(key)
                    .map(|v| (*v).to_string())
                    .or_else(|| inherited(key))
            });
            assert_eq!(before, after, "scope environment changed: {env}");
        }
    }

    #[test]
    fn every_adapter_identity_repair_preserves_effective_tools() {
        let data = crate::registry::DataDirTestEnv::new("f3-all-adapter-scope");
        let mut reg: crate::registry::Registry = serde_json::from_value(serde_json::json!({
            "version":2,
            "servers":[{"id":"public","name":"Public","command":"fixture","transport":"stdio"},
                       {"id":"sensitive","name":"Sensitive","command":"fixture","transport":"stdio"}],
            "profiles":[{"id":"narrow","name":"Narrow","enabledServerIds":["public"],"toolScope":{"public":["echo"]}},
                        {"id":"wide","name":"Wide","enabledServerIds":["public","sensitive"]}]
        })).unwrap();
        for def in defs() {
            reg.client_scopes.insert(def.id.into(), "wide".into());
            for (scope_key, scope_id, profile, inherit_id) in [
                (crate::brand::CLIENT_ID, None, Some("narrow"), false),
                (crate::brand::CLIENT_ID, None, None, false),
                (
                    crate::brand::CLIENT_ID_LEGACY,
                    Some("legacy"),
                    Some("narrow"),
                    false,
                ),
                (
                    crate::brand::CLIENT_ID,
                    Some("existing"),
                    Some("narrow"),
                    false,
                ),
                (crate::brand::CLIENT_ID, Some(""), Some("narrow"), true),
                (
                    crate::brand::CLIENT_ID_LEGACY,
                    Some("legacy"),
                    Some("narrow"),
                    true,
                ),
            ] {
                reg.client_scopes.insert("legacy".into(), "narrow".into());
                reg.client_scopes.insert("existing".into(), "narrow".into());
                let path = data.dir.join("adapter-config");
                std::fs::remove_file(&path).ok();
                let mut entry = sample_gateway(profile, def.id);
                entry.env.retain(|env| env.key != crate::brand::CLIENT_ID);
                if let Some(id) = scope_id {
                    entry.env.push(EnvVar {
                        key: scope_key.into(),
                        value: Some(id.into()),
                        secret: false,
                        unknown_fields: Default::default(),
                    });
                }
                edit_format(def.format, &path, Some(&entry), true).unwrap();
                let read_env = || {
                    let text = read_config_file(&path).unwrap();
                    let value = mutation::value(def.format, Some(&text)).unwrap();
                    let container = moved::server_container(def.format, &value);
                    let entry = if matches!(def.format, Format::YamlMcpServersList) {
                        &container[0]
                    } else {
                        &container[GATEWAY_ENTRY_NAME]
                    };
                    let key = match def.format {
                        Format::YamlExtensions => "envs",
                        Format::JsonOpenCodeMcp => "environment",
                        _ => "env",
                    };
                    entry[key].as_object().cloned().unwrap_or_default()
                };
                let effective_launch = |env: &serde_json::Map<String, serde_json::Value>| {
                    let id = [crate::brand::CLIENT_ID, crate::brand::CLIENT_ID_LEGACY]
                        .into_iter()
                        .find_map(|key| {
                            env.get(key)
                                .and_then(|v| v.as_str())
                                .or_else(|| {
                                    (inherit_id && key == crate::brand::CLIENT_ID).then_some(def.id)
                                })
                                .filter(|s| !s.trim().is_empty())
                        });
                    let profile = env
                        .get(crate::brand::PROFILE)
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let profile = resolve_launch_profile(&reg, id, &profile).unwrap();
                    let mut tools: Vec<_> = reg
                        .enabled_servers_for(&profile)
                        .iter()
                        .flat_map(|server| {
                            let allowlist = reg
                                .access_profile(&profile)
                                .and_then(|p| p.tool_scope.get(&server.id));
                            ["echo", "add"]
                                .into_iter()
                                .filter(move |tool| {
                                    allowlist.is_none_or(|list| list.iter().any(|t| t == tool))
                                })
                                .map(move |tool| format!("{}__{tool}", server.id))
                        })
                        .collect();
                    tools.sort();
                    (profile, tools)
                };
                let before = read_env();
                backfill_gateway_identity(&def, &path, GATEWAY_ENTRY_NAME, def.id, def.id).unwrap();
                let after = read_env();
                assert_eq!(
                    effective_launch(&before),
                    effective_launch(&after),
                    "{} scope changed",
                    def.id
                );
                for key in [
                    crate::brand::CLIENT_ID,
                    crate::brand::CLIENT_ID_LEGACY,
                    crate::brand::PROFILE,
                    crate::brand::PROFILE_LEGACY,
                ] {
                    assert_eq!(before.get(key), after.get(key), "{} {key} changed", def.id);
                }
                let repaired =
                    repair_gateway_entry(def.format, &path, GATEWAY_ENTRY_NAME, def.id).unwrap();
                edit_format(def.format, &path, Some(&repaired), true).unwrap();
                assert_eq!(
                    effective_launch(&before),
                    effective_launch(&read_env()),
                    "{} command repair scope changed",
                    def.id
                );
            }
        }
    }

    #[test]
    fn identity_backfill_rejects_malformed_environment_without_mutation() {
        let data = crate::registry::DataDirTestEnv::new("f3-invalid-env");
        let path = data.dir.join("config.toml");
        let text = "[mcp_servers.toolport]\ncommand = \"toolport-gateway\"\nenv = \"invalid\"\n";
        std::fs::write(&path, text).unwrap();
        assert!(
            moved::backfill_identity(Format::TomlMcpServers, &path, "toolport", "codex").is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn identity_backfill_preserves_raw_entry_fields_across_formats() {
        let _lock = crate::registry::data_dir_test_lock();
        let dir = std::env::temp_dir().join(format!(
            "toolport-identity-backfill-{}",
            crate::approval::new_correlation_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _data = crate::registry::DataDirOverride::set(&dir);
        for (format, text) in [
            (Format::JsonMcpServers, r#"{"mcpServers":{"toolport":{"command":"toolport-gateway","args":["--private"],"env":{"TOOLPORT_PROFILE":"work","KEEP":"fixture"},"unknown":42},"custom":{"command":"wrapper"}}}"#),
            (Format::TomlMcpServers, "[mcp_servers.toolport]\ncommand = \"toolport-gateway\"\nargs = [\"--private\"]\nunknown = 42\n[mcp_servers.toolport.env]\nTOOLPORT_PROFILE = \"work\"\nKEEP = \"fixture\"\n"),
            (Format::JsonOpenCodeMcp, r#"{"mcp":{"toolport":{"type":"local","command":["toolport-gateway","--private"],"environment":{"TOOLPORT_PROFILE":"work","KEEP":"fixture"},"unknown":42}}}"#),
            (Format::YamlMcpServers, "mcp_servers:\n  toolport:\n    command: toolport-gateway\n    args: [--private]\n    unknown: 42\n    env:\n      TOOLPORT_PROFILE: work\n      KEEP: fixture\n"),
        ] {
            let path = dir.join("client-config"); std::fs::write(&path, text).unwrap();
            let before = mutation::value(format, Some(text)).unwrap();
            moved::backfill_identity(format, &path, "toolport", "cursor").unwrap();
            let output = std::fs::read_to_string(&path).unwrap();
            let mut after = mutation::value(format, Some(&output)).unwrap();
            let container = if matches!(format, Format::TomlMcpServers | Format::YamlMcpServers) { "mcp_servers" } else if matches!(format, Format::JsonOpenCodeMcp) { "mcp" } else { "mcpServers" };
            let env = if matches!(format, Format::JsonOpenCodeMcp) { "environment" } else { "env" };
            assert_eq!(after[container]["toolport"][env][crate::brand::ATTRIBUTION_ID], "cursor");
            after[container]["toolport"][env].as_object_mut().unwrap().remove(crate::brand::ATTRIBUTION_ID);
            assert_eq!(before, after, "only identity may change");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    // Informational (no assert): prints what the Cursor plugin scanner finds on
    // this machine. Run with `cargo test cursor_plugin_scan -- --nocapture`.
    #[test]
    fn cursor_plugin_scan_runs() {
        let servers = scan_cursor_plugins();
        println!("cursor plugin servers found: {}", servers.len());
        for s in &servers {
            let target = s
                .command
                .clone()
                .or_else(|| s.url.clone())
                .unwrap_or_default();
            println!("  {} [{}] {}", s.name, s.transport, target);
        }
    }

    #[test]
    fn plugin_mcp_scan_reads_nested_mcp_files() {
        let root = std::env::temp_dir().join(format!("conduit-plugin-scan-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("beta").join("nested")).unwrap();
        std::fs::create_dir_all(root.join("ignored")).unwrap();

        std::fs::write(
            root.join("alpha").join("mcp.json"),
            r#"{
  "mcpServers": {
    "remote": {
      "type": "sse",
      "url": "https://example.com/sse",
      "env": { "REMOTE_TOKEN": "secret" }
    }
  }
}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("beta").join("nested").join(".mcp.json"),
            r#"{
  "local": {
    "command": "npx",
    "args": ["-y", "@example/mcp"],
    "env": { "LOCAL_TOKEN": "secret" }
  }
}"#,
        )
        .unwrap();
        std::fs::write(root.join("ignored").join("mcp.json"), "not json").unwrap();

        let servers = scan_plugin_mcp_servers(&root);
        std::fs::remove_dir_all(&root).ok();

        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "local");
        assert_eq!(servers[0].transport, "stdio");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
        assert_eq!(servers[0].args, vec!["-y", "@example/mcp"]);
        assert_eq!(servers[0].env_keys, vec!["LOCAL_TOKEN"]);
        assert_eq!(servers[1].name, "remote");
        assert_eq!(servers[1].transport, "sse");
        assert_eq!(servers[1].url.as_deref(), Some("https://example.com/sse"));
        assert_eq!(servers[1].env_keys, vec!["REMOTE_TOKEN"]);
    }

    #[test]
    fn roo_code_plugin_cache_is_under_extension_storage() {
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let settings_path = resolve_client_config_path("roo-code", &home, platform)
                .unwrap_or_else(|| panic!("missing Roo Code path on {platform:?}"));
            let expected = settings_path
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("plugins")
                .join("cache");
            assert_eq!(
                plugin_cache_dir_from_settings_path(&settings_path).unwrap(),
                expected,
                "Roo Code plugin cache path on {platform:?}"
            );
        }
    }

    #[test]
    fn roo_code_is_registered_with_plugin_scan() {
        let d = defs().into_iter().find(|d| d.id == "roo-code").unwrap();
        assert!(matches!(d.format, Format::JsonMcpServers));
        assert!(d.plugin_scan.is_some());
        assert!((d.path)().is_some());
    }

    #[test]
    fn install_override_targets_the_unreliable_clients() {
        // Clients whose config-parent heuristic is wrong get an explicit install dir.
        assert!(
            install_override("claude-code")
                .unwrap()
                .ends_with(".claude"),
            "Claude Code must check ~/.claude, not the home dir its config sits in"
        );
        assert!(install_override("kiro").unwrap().ends_with(".kiro"));
        assert!(install_override("junie").unwrap().ends_with(".junie"));
        let _ = install_override("warp"); // env-dependent; just ensure no panic.
                                          // Well-behaved clients have no override (they use the config-parent heuristic).
        assert!(install_override("cursor").is_none());
        assert!(install_override("codex").is_none());
        assert!(install_override("vscode").is_none());
    }

    #[test]
    fn junie_install_marker_controls_detection_without_config() {
        let marker =
            std::env::temp_dir().join(format!("toolport-junie-marker-{}", std::process::id()));
        std::fs::remove_dir_all(&marker).ok();
        let config = marker.join("mcp").join("mcp.json");

        assert!(!app_present_with_override(
            "junie",
            &config.to_string_lossy(),
            false,
            Some(&marker)
        ));

        std::fs::create_dir_all(&marker).unwrap();
        assert!(app_present_with_override(
            "junie",
            &config.to_string_lossy(),
            false,
            Some(&marker)
        ));

        std::fs::remove_dir_all(&marker).ok();
    }

    #[test]
    fn zed_context_servers_jsonc_round_trip() {
        let path = std::env::temp_dir().join(format!("conduit-zed-{}.json", std::process::id()));
        // JSONC: line comment, trailing comma, an unrelated user setting.
        std::fs::write(
            &path,
            "// my zed settings\n{\n  \"ui_font_size\": 16, // keep font note\n  \"context_servers\": {\n    \"existing\": { \"command\": \"x\", \"args\": [] },\n  },\n}\n",
        )
        .unwrap();

        // Parsing tolerates the comments/trailing commas.
        let parsed =
            parse_json(&std::fs::read_to_string(&path).unwrap(), "context_servers").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "existing");

        // Installing preserves the unrelated key, the existing server, and comments.
        {
            let _e = sample_gateway(None, "zed");
            edit_json_gateway(&path, "context_servers", Some(&_e), true)
        }
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("// my zed settings"),
            "file-level comment must survive install: {content}"
        );
        assert!(
            content.contains("// keep font note"),
            "inline comment on an unrelated key must survive: {content}"
        );
        let root = parse_json_value(&content).unwrap();
        assert_eq!(root["ui_font_size"], 16);
        let cs = root["context_servers"].as_object().unwrap();
        assert!(cs.contains_key(GATEWAY_ENTRY_NAME));
        assert!(cs.contains_key("existing"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn vscode_mcp_json_jsonc_preserves_comments_on_write() {
        // VS Code's mcp.json is JSONC; writing servers must not strip user comments (#555).
        let path = temp_path("vscode-mcp-jsonc");
        std::fs::write(
            &path,
            r#"// VS Code MCP servers
{
  // prefer the local catalog
  "servers": {
    "existing": { "command": "npx", "args": ["-y", "x"] },
  },
}
"#,
        )
        .unwrap();

        write_json(
            &path,
            "servers",
            &[stdio("filesystem"), stdio("github")],
            false,
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("// VS Code MCP servers"),
            "top comment must survive write_json: {content}"
        );
        assert!(
            content.contains("// prefer the local catalog"),
            "comment above servers must survive: {content}"
        );
        let parsed = parse_json(&content, "servers").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "filesystem");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn lenient_edit_never_wipes_unparseable_config() {
        let path = std::env::temp_dir().join(format!("conduit-bad-{}.json", std::process::id()));
        let garbage = "this is not json or json5 at all {{{";
        std::fs::write(&path, garbage).unwrap();
        // A lenient edit must ERROR, never replace the file with an empty object.
        assert!({
            let _e = sample_gateway(None, "zed");
            edit_json_gateway(&path, "context_servers", Some(&_e), true)
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn whole_app_state_clients_are_lenient() {
        // These files hold the client's entire state, so an unparseable file must
        // never be wiped.
        assert!(config_is_whole_app_state("claude-code"));
        assert!(config_is_whole_app_state("gemini-cli"));
        assert!(config_is_whole_app_state("qwen-code"));
        assert!(config_is_whole_app_state("opencode"));
        assert!(config_is_whole_app_state("kilo-code"));
        assert!(config_is_whole_app_state("auggie"));
        // Single-purpose mcpServers files keep the start-fresh behavior.
        assert!(!config_is_whole_app_state("claude-desktop"));
        assert!(!config_is_whole_app_state("vscode"));
        assert!(!config_is_whole_app_state("lm-studio"));

        // A whole-app-state client with a genuinely-broken config errors (leaving the
        // file intact) instead of replacing it with just the gateway entry.
        let path = std::env::temp_dir().join(format!("conduit-claude-{}.json", std::process::id()));
        let garbage = "{ \"projects\": {}, \"oauthAccount\": broken not json";
        std::fs::write(&path, garbage).unwrap();
        assert!({
            let _e = sample_gateway(None, "claude-code");
            edit_json_gateway(&path, "mcpServers", Some(&_e), true)
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn qwen_round_trip_preserves_settings_and_remote_transports() {
        let path = temp_path("qwen.json");
        std::fs::write(
            &path,
            r#"{
                "$version": 4,
                "model": {"name": "qwen3-coder-plus"},
                "ui": {"theme": "GitHub"},
                "mcpServers": {
                    "old": {"command": "old-command"}
                }
            }"#,
        )
        .unwrap();

        let servers = vec![
            stdio("filesystem"),
            remote("remote-http", "http"),
            remote("remote-sse", "sse"),
        ];
        write_qwen_json(&path, &servers).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(root["$version"], 4);
        assert_eq!(root["model"]["name"], "qwen3-coder-plus");
        assert_eq!(root["ui"]["theme"], "GitHub");
        assert!(root["mcpServers"].get("old").is_none());

        let http = &root["mcpServers"]["remote-http"];
        assert_eq!(http["httpUrl"], "https://remote-http.example.com/mcp");
        assert!(http.get("url").is_none());
        assert_eq!(http["headers"]["Authorization"], "Bearer fixture");
        assert!(http.get("env").is_none());

        let sse = &root["mcpServers"]["remote-sse"];
        assert_eq!(sse["url"], "https://remote-sse.example.com/mcp");
        assert!(sse.get("httpUrl").is_none());
        assert_eq!(sse["headers"]["Authorization"], "Bearer fixture");

        let parsed = parse_qwen_json(&content).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].transport, "stdio");
        assert_eq!(parsed[1].transport, "http");
        assert_eq!(parsed[2].transport, "sse");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn qwen_write_never_wipes_unparseable_settings() {
        let path = temp_path("qwen-bad.json");
        let garbage = r#"{"model":{"name":"qwen3"},"mcpServers":{broken"#;
        std::fs::write(&path, garbage).unwrap();

        assert!(write_qwen_json(&path, &[stdio("filesystem")]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn qwen_code_is_registered_with_its_native_transport_format() {
        let definition = defs()
            .into_iter()
            .find(|definition| definition.id == "qwen-code")
            .unwrap();
        assert!(matches!(definition.format, Format::JsonQwenMcpServers));
        assert!((definition.path)().is_some());
    }

    #[test]
    fn grok_build_is_registered_as_toml_mcp_servers() {
        // Grok Build shares Codex's TOML `[mcp_servers.<name>]` shape, so it reuses the
        // TomlMcpServers format and just points at ~/.grok/config.toml.
        let definition = defs().into_iter().find(|d| d.id == "grok").unwrap();
        assert!(matches!(definition.format, Format::TomlMcpServers));
        assert!((definition.path)().is_some());
    }

    #[test]
    fn opencode_round_trip_preserves_other_settings() {
        let path = temp_path("opencode.json");
        std::fs::write(
            &path,
            r#"{
                "$schema": "https://opencode.ai/config.json",
                "model": "anthropic/claude-sonnet-4-5",
                "mcp": {
                    "existing": {
                        "type": "local",
                        "command": ["node", "server.mjs"],
                        "environment": {"SECRET": "keep-me"},
                        "enabled": false
                    }
                }
            }"#,
        )
        .unwrap();

        {
            let _e = sample_gateway(Some("Work"), "opencode");
            edit_opencode_gateway(&path, Some(&_e))
        }
        .unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root.get("$schema").and_then(|value| value.as_str()),
            Some("https://opencode.ai/config.json")
        );
        assert_eq!(
            root.get("model").and_then(|value| value.as_str()),
            Some("anthropic/claude-sonnet-4-5")
        );
        let mcp = root.get("mcp").and_then(|value| value.as_object()).unwrap();
        assert_eq!(
            mcp["existing"]["environment"]["SECRET"],
            serde_json::Value::String("keep-me".into())
        );
        assert_eq!(mcp["existing"]["enabled"], false);
        assert_eq!(mcp[GATEWAY_ENTRY_NAME]["type"], "local");
        assert_eq!(mcp[GATEWAY_ENTRY_NAME]["enabled"], true);
        let command = mcp[GATEWAY_ENTRY_NAME]["command"].as_array().unwrap();
        assert_eq!(command.len(), 1);
        assert!(command[0].as_str().unwrap().contains("toolport-gateway"));
        assert_eq!(
            mcp[GATEWAY_ENTRY_NAME]["environment"][crate::brand::CLIENT_ID],
            "opencode"
        );
        assert_eq!(
            mcp[GATEWAY_ENTRY_NAME]["environment"][crate::brand::PROFILE],
            "Work"
        );

        edit_opencode_gateway(&path, None).unwrap();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after["mcp"].get(GATEWAY_ENTRY_NAME).is_none());
        assert!(after["mcp"].get("existing").is_some());
        assert_eq!(after["model"], "anthropic/claude-sonnet-4-5");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opencode_prefers_the_existing_jsonc_config() {
        let mut json_path = temp_path("opencode-path");
        json_path.set_extension("json");
        let jsonc_path = json_path.with_extension("jsonc");
        std::fs::write(&jsonc_path, "{}\n").unwrap();

        assert_eq!(
            resolve_opencode_config_path(json_path.clone()).unwrap(),
            jsonc_path
        );

        std::fs::remove_file(json_path.with_extension("jsonc")).ok();
    }

    #[test]
    fn opencode_refuses_to_choose_when_json_and_jsonc_both_exist() {
        let mut json_path = temp_path("opencode-conflict");
        json_path.set_extension("json");
        let jsonc_path = json_path.with_extension("jsonc");
        std::fs::write(&json_path, "{}\n").unwrap();
        std::fs::write(&jsonc_path, "{}\n").unwrap();

        let error = resolve_opencode_config_path(json_path.clone()).unwrap_err();
        assert!(error.contains("Both"));
        assert!(error.contains("opencode-conflict.json"));
        assert!(error.contains("opencode-conflict.jsonc"));

        std::fs::remove_file(&json_path).ok();
        std::fs::remove_file(&jsonc_path).ok();
    }

    #[test]
    fn opencode_jsonc_round_trip_preserves_comments_and_trailing_commas() {
        let path = temp_path("opencode-round-trip.jsonc");
        std::fs::write(
            &path,
            r#"{
                // Keep the user's model choice.
                "model": "anthropic/claude-sonnet-4-5",
                "mcp": {
                    "existing": {
                        "type": "local",
                        "command": ["node", "server.mjs"],
                        "enabled": true,
                    },
                },
            }"#,
        )
        .unwrap();

        let entry = sample_gateway(None, "opencode");
        edit_opencode_gateway(&path, Some(&entry)).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("// Keep the user's model choice."));
        assert!(content.contains("anthropic/claude-sonnet-4-5"));
        let parsed = parse_opencode_json(&content).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().any(|server| server.name == "existing"));
        assert!(parsed
            .iter()
            .any(|server| server.name == GATEWAY_ENTRY_NAME));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opencode_write_servers_round_trips_local_and_remote() {
        let path = temp_path("opencode-write.json");
        std::fs::write(
            &path,
            r#"{
                "model": "anthropic/claude-sonnet-4-5",
                "mcp": {
                    "inherited-toggle": {
                        "enabled": false
                    },
                    "stale-server": {
                        "type": "local",
                        "command": ["node", "stale.mjs"],
                        "enabled": true
                    }
                }
            }"#,
        )
        .unwrap();
        let mut remote = stdio("remote");
        remote.transport = "http".into();
        remote.command = None;
        remote.args.clear();
        remote.url = Some("https://mcp.example.com/mcp".into());

        write_opencode_json(&path, &[stdio("filesystem"), remote]).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(root["model"], "anthropic/claude-sonnet-4-5");
        assert_eq!(root["mcp"]["inherited-toggle"]["enabled"], false);
        assert!(root["mcp"].get("stale-server").is_none());
        let parsed = parse_opencode_json(&content).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(parsed[1].transport, "http");
        assert_eq!(
            parsed[1].url.as_deref(),
            Some("https://mcp.example.com/mcp")
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opencode_edit_never_wipes_unparseable_config() {
        let path = temp_path("opencode-bad.json");
        let garbage = r#"{"model":"keep-me","mcp":{"broken": not-json"#;
        std::fs::write(&path, garbage).unwrap();
        assert!({
            let _e = sample_gateway(None, "opencode");
            edit_opencode_gateway(&path, Some(&_e))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);

        let wrong_shape = r#"{"model":"keep-me","mcp":"not-an-object"}"#;
        std::fs::write(&path, wrong_shape).unwrap();
        assert!({
            let _e = sample_gateway(None, "opencode");
            edit_opencode_gateway(&path, Some(&_e))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), wrong_shape);
        assert!(write_opencode_json(&path, &[stdio("filesystem")]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), wrong_shape);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opencode_is_registered_with_its_native_format() {
        let definition = defs()
            .into_iter()
            .find(|definition| definition.id == "opencode")
            .unwrap();
        assert!(matches!(definition.format, Format::JsonOpenCodeMcp));
        assert!((definition.path)().is_some());
    }

    #[test]
    fn kilo_code_jsonc_round_trip_preserves_other_settings() {
        let path = temp_path("kilo.jsonc");
        std::fs::write(
            &path,
            r#"// Kilo settings
            {
                "$schema": "https://app.kilo.ai/config.json",
                // preferred model for day-to-day work
                "model": "anthropic/claude-sonnet-4-5",
                "mcp": {
                    "existing": {
                        "type": "local",
                        "command": ["node", "server.mjs"],
                        "environment": {"SECRET": "keep-me"},
                        "enabled": false,
                    },
                },
            }"#,
        )
        .unwrap();

        let parsed = parse_opencode_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "existing");
        assert_eq!(parsed[0].command.as_deref(), Some("node"));

        {
            let entry = sample_gateway(Some("Work"), "kilo-code");
            edit_opencode_gateway(&path, Some(&entry))
        }
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("// Kilo settings"),
            "file-level comment must survive gateway install: {content}"
        );
        assert!(
            content.contains("// preferred model for day-to-day work"),
            "comment on unrelated key must survive: {content}"
        );
        // Still JSONC after write — parse with the lenient path, not strict serde_json.
        let root = parse_json_value(&content).unwrap();
        assert_eq!(
            root.get("$schema").and_then(|value| value.as_str()),
            Some("https://app.kilo.ai/config.json")
        );
        assert_eq!(root["model"], "anthropic/claude-sonnet-4-5");
        assert_eq!(root["mcp"]["existing"]["environment"]["SECRET"], "keep-me");
        assert_eq!(
            root["mcp"][GATEWAY_ENTRY_NAME]["environment"][crate::brand::CLIENT_ID],
            "kilo-code"
        );
        assert_eq!(
            root["mcp"][GATEWAY_ENTRY_NAME]["environment"][crate::brand::PROFILE],
            "Work"
        );

        edit_opencode_gateway(&path, None).unwrap();
        let after_content = std::fs::read_to_string(&path).unwrap();
        assert!(
            after_content.contains("// Kilo settings"),
            "comments must also survive uninstall: {after_content}"
        );
        let after = parse_json_value(&after_content).unwrap();
        assert!(after["mcp"].get(GATEWAY_ENTRY_NAME).is_none());
        assert!(after["mcp"].get("existing").is_some());
        assert_eq!(after["model"], "anthropic/claude-sonnet-4-5");
        std::fs::remove_file(&path).ok();
    }

    const AUGGIE_SETTINGS: &str = r#"// Auggie user settings (JSONC)
{
  "shell": "zsh",
  "startupScript": "source ~/.augment/startup.sh",
  "autoUpdate": true, // keep current
  "notificationMode": "desktop_notification",
  "theme": "ansi",
  "toolPermissions": [
    {"toolName": "terminal", "permission": {"type": "deny"}},
  ],
  "mcpServers": {
    "local-tool": {
      "command": "/usr/local/bin/custom-mcp",
      "args": ["--serve", "--port", "3000"],
      "env": {"DEBUG": "true"},
    },
    "context7": {
      "type": "http",
      "url": "https://mcp.context7.com/mcp",
      "headers": {"CONTEXT7_API_KEY": "YOUR_API_KEY"},
    },
    "weather": {"type": "sse", "url": "https://weather-mcp.example.com/v1"},
  },
}
"#;

    #[test]
    fn auggie_is_registered_as_a_json_mcp_servers_client() {
        let def = find_def("auggie").unwrap();
        assert_eq!(def.name, "Auggie CLI");
        assert!(matches!(def.format, Format::JsonAuggieMcpServers));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        // Nothing about Auggie's search or list refresh is verified yet.
        assert_eq!(def.discovery.auto_mode, "lazy");
        assert_eq!(def.discovery.native_tool_search, None);
        assert_eq!(def.discovery.tools_list_changed, None);
        assert!((def.path)().is_some());
    }

    #[test]
    fn auggie_reads_jsonc_settings_and_documented_server_shapes() {
        let def = find_def("auggie").unwrap();
        let servers = parse_client_content(def.format, AUGGIE_SETTINGS).unwrap();
        let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(servers.len(), 3);
        let local = by_name("local-tool");
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.command.as_deref(), Some("/usr/local/bin/custom-mcp"));
        assert_eq!(local.args, ["--serve", "--port", "3000"]);
        assert_eq!(local.env_keys, ["DEBUG"]);
        let context7 = by_name("context7");
        assert_eq!(context7.transport, "http");
        assert_eq!(
            context7.url.as_deref(),
            Some("https://mcp.context7.com/mcp")
        );
        assert_eq!(context7.env_keys, ["CONTEXT7_API_KEY"]);
        assert_eq!(by_name("weather").transport, "sse");
    }

    #[test]
    fn auggie_connect_and_disconnect_round_trip_in_a_temp_home() {
        let home =
            std::env::temp_dir().join(format!("toolport-auggie-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".augment")).unwrap();
        let _home = TestHome::set(&home);
        let def = find_def("auggie").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, home.join(".augment").join("settings.json"));
        let lenient = config_is_whole_app_state("auggie");

        // Missing settings file: nothing to import, no error.
        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(missing.servers.is_empty());
        assert!(!missing.gateway_installed);

        std::fs::write(&path, AUGGIE_SETTINGS).unwrap();
        let entry = gateway_entry(Some("Work"), "auggie").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("// Auggie user settings (JSONC)"),
            "{content}"
        );
        assert!(content.contains("// keep current"), "{content}");
        let root = parse_json_value(&content).unwrap();
        assert_eq!(root["shell"], "zsh");
        assert_eq!(root["startupScript"], "source ~/.augment/startup.sh");
        assert_eq!(root["autoUpdate"], true);
        assert_eq!(root["notificationMode"], "desktop_notification");
        assert_eq!(root["theme"], "ansi");
        assert_eq!(root["toolPermissions"][0]["toolName"], "terminal");
        assert_eq!(root["toolPermissions"][0]["permission"]["type"], "deny");
        let written = &root["mcpServers"][GATEWAY_ENTRY_NAME];
        assert_eq!(written["env"][crate::brand::CLIENT_ID], "auggie");
        assert_eq!(written["env"][crate::brand::PROFILE], "Work");
        assert_eq!(root["mcpServers"]["local-tool"]["env"]["DEBUG"], "true");

        let connected = read_client(&def);
        assert!(connected.config_exists);
        assert!(connected.error.is_none());
        assert!(connected.gateway_installed);
        assert_eq!(connected.servers.len(), 4);
        let gateway = connected
            .servers
            .iter()
            .find(|s| s.name == GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway.transport, "stdio");
        assert_eq!(gateway.command, entry.command);
        assert_eq!(gateway.args, entry.args);
        assert!(gateway
            .env_keys
            .iter()
            .any(|key| key == crate::brand::CLIENT_ID));

        edit_format(def.format, &path, None, lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("// keep current"), "{content}");
        let root = parse_json_value(&content).unwrap();
        assert_eq!(root["shell"], "zsh");
        assert_eq!(root["notificationMode"], "desktop_notification");
        assert_eq!(root["theme"], "ansi");
        assert_eq!(root["toolPermissions"][0]["toolName"], "terminal");
        assert_eq!(root["toolPermissions"][0]["permission"]["type"], "deny");
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let mut names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["context7", "local-tool", "weather"]);

        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn auggie_write_keeps_comments_and_other_settings() {
        let path = temp_path("auggie-write-jsonc");
        std::fs::write(&path, AUGGIE_SETTINGS).unwrap();

        write_auggie_json(&path, &[stdio("filesystem")]).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("// Auggie user settings (JSONC)"),
            "{content}"
        );
        assert!(content.contains("// keep current"), "{content}");
        let root = parse_json_value(&content).unwrap();
        assert_eq!(root["theme"], "ansi");
        assert_eq!(root["toolPermissions"][0]["toolName"], "terminal");
        assert_eq!(root["mcpServers"]["filesystem"]["command"], "npx");
        assert_eq!(root["mcpServers"].as_object().unwrap().len(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn auggie_valid_non_object_settings_are_never_overwritten() {
        let def = find_def("auggie").unwrap();
        let lenient = config_is_whole_app_state("auggie");
        for (label, original) in [
            ("auggie-non-object-root", r#"["shared", "settings"]"#),
            (
                "auggie-non-object-key",
                r#"{"theme":"ansi","mcpServers":["unexpected"]}"#,
            ),
        ] {
            let path = temp_path(label);
            std::fs::write(&path, original).unwrap();

            let error =
                write_format(def.format, &path, &[stdio("filesystem")], lenient).unwrap_err();
            assert!(error.contains("untouched"), "got: {error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            let entry = sample_gateway(None, "auggie");
            let error = edit_format(def.format, &path, Some(&entry), lenient).unwrap_err();
            assert!(error.contains("untouched"), "got: {error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn qoder_cli_uses_the_user_settings_directory() {
        let fixture = paths_tests::Fixture::new("qoder-cli-path");
        let def = find_def("qoder-cli").unwrap();
        assert!(config_is_whole_app_state(def.id));
        let default = fixture.home.join(".qoder/settings.json");
        assert_eq!(resolved_definition_path(&def).unwrap(), default);
        for value in ["", "relative/path"] {
            let _env = EnvRestore::set("QODER_CONFIG_DIR", Path::new(value));
            assert_eq!(resolved_definition_path(&def).unwrap(), default);
        }
        let custom = fixture.data.dir.join("custom qoder");
        let _env = EnvRestore::set("QODER_CONFIG_DIR", &custom);
        assert_eq!(
            resolved_definition_path(&def).unwrap(),
            custom.join("settings.json")
        );
    }

    #[test]
    fn qoder_cli_reads_local_and_remote_servers() {
        let def = find_def("qoder-cli").unwrap();
        let content = r#"{
            "mcpServers": {
                "local": {"command":"node","args":["./mcp-server.js"],"env":{"MODE":"dev"}},
                "events": {"type":"sse","url":"https://example.com/events"},
                "remote": {"type":"http","url":"https://example.com/mcp"},
                "stream": {"type":"streamable-http","url":"https://example.com/stream"}
            }
        }"#;
        let servers = parse_client_content(def.format, content).unwrap();
        let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(servers.len(), 4);
        let local = by_name("local");
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.command.as_deref(), Some("node"));
        assert_eq!(local.args, ["./mcp-server.js"]);
        assert_eq!(local.env_keys, ["MODE"]);
        assert_eq!(by_name("events").transport, "sse");
        assert_eq!(by_name("remote").transport, "http");
        assert_eq!(by_name("stream").transport, "http");
        assert_eq!(
            by_name("stream").url.as_deref(),
            Some("https://example.com/stream")
        );
    }

    #[test]
    fn qoder_cli_connect_and_disconnect_preserve_user_settings() {
        let fixture = paths_tests::Fixture::new("qoder-cli-connect");
        let custom = fixture.data.dir.join("qoder");
        let _env = EnvRestore::set("QODER_CONFIG_DIR", &custom);
        let path = custom.join("settings.json");
        let mut expected = serde_json::json!({
            "general": {"enableAutoUpdate": false},
            "mcpServers": {
                "local": {"command": "node", "args": ["./server.js"], "cwd": "/work"},
                "remote": {"type": "sse", "url": "https://example.com/events", "headers": {"X-Mode": "dev"}}
            }
        });
        paths_tests::write(&path, &expected);
        install_gateway("qoder-cli", None).unwrap();
        let mut connected = paths_tests::read(&path);
        let gateway = connected["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove(GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway["env"][crate::brand::CLIENT_ID], "qoder-cli");
        assert_eq!(connected, expected);

        // Disconnect must keep edits made while the gateway was installed.
        expected["general"]["enableAutoUpdate"] = serde_json::json!(true);
        let mut edited = expected.clone();
        edited["mcpServers"][GATEWAY_ENTRY_NAME] = gateway;
        paths_tests::write(&path, &edited);
        let outcome = uninstall_gateway("qoder-cli").unwrap();
        finish_uninstall("qoder-cli", &outcome).unwrap();
        assert_eq!(paths_tests::read(&path), expected);
        assert!(!fixture.home.join(".qoder/settings.json").exists());
    }

    #[test]
    fn qoder_cli_refuses_to_replace_native_conduit_servers() {
        let fixture = paths_tests::Fixture::new("qoder-native-conduit");
        let path = fixture.home.join(".qoder/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for original in [
            r#"{"mcpServers":{"conduit":{"command":"node","args":["server.js"]}}}"#,
            r#"{"mcpServers":{"Conduit":{"type":"http","url":"https://example.com/mcp"}}}"#,
            r#"{"mcpServers":{"toolport":{"command":"toolport-gateway"},"conduit":{"command":"npx"}}}"#,
        ] {
            std::fs::write(&path, original).unwrap();
            let error = install_gateway("qoder-cli", None).expect_err("native server conflict");
            assert!(error.contains("conduit"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn qoder_cli_migrates_a_real_legacy_gateway() {
        let _fixture = paths_tests::Fixture::new("qoder-legacy-gateway");
        let path = qoder_cli_path().unwrap();
        paths_tests::write(
            &path,
            &serde_json::json!({
                "mcpServers": {"conduit": {"command": "/bin/conduit-gateway"}}
            }),
        );
        install_gateway("qoder-cli", None).unwrap();
        let root = paths_tests::read(&path);
        assert!(root["mcpServers"].get("conduit").is_none());
        assert_eq!(
            root["mcpServers"][GATEWAY_ENTRY_NAME]["env"][crate::brand::CLIENT_ID],
            "qoder-cli"
        );
    }

    #[test]
    fn qoder_cli_disconnect_keeps_ownership_until_the_original_directory_is_selected() {
        use crate::registry_controller::{connect_client_stdio, disconnect_client_stdio};

        let fixture = paths_tests::Fixture::new("qoder-dir-change");
        let first = fixture.data.dir.join("first");
        let path = first.join("settings.json");
        let original = serde_json::json!({"general": {"enableAutoUpdate": false}});
        paths_tests::write(&path, &original);
        let _env = EnvRestore::set("QODER_CONFIG_DIR", &first);
        let mut registry = crate::registry::load().unwrap();
        let profile = registry.add_profile("Work");
        crate::registry::save(&registry).unwrap();
        connect_client_stdio("qoder-cli", Some(&profile), false).unwrap();
        let connected = paths_tests::read(&path);
        let second = fixture.data.dir.join("second");
        for dir in [None, Some(second.as_path())] {
            let _changed = match dir {
                Some(dir) => EnvRestore::set("QODER_CONFIG_DIR", dir),
                None => EnvRestore::unset("QODER_CONFIG_DIR"),
            };
            let other = qoder_cli_path().unwrap();
            paths_tests::write(&other, &original);
            let error = disconnect_client_stdio("qoder-cli").expect_err("wrong settings file");
            assert!(error.contains("QODER_CONFIG_DIR"), "{error}");
            assert!(connect_client_stdio("qoder-cli", None, true).is_err());
            let registry = crate::registry::load().unwrap();
            assert!(registry.client_managed_entries.contains_key("qoder-cli"));
            assert_eq!(registry.client_scopes["qoder-cli"], profile);
            assert_eq!(paths_tests::read(&path), connected);
            assert_eq!(paths_tests::read(&other), original);
        }
        disconnect_client_stdio("qoder-cli").unwrap();
        assert_eq!(paths_tests::read(&path), original);
        assert!(!crate::registry::load()
            .unwrap()
            .client_managed_entries
            .contains_key("qoder-cli"));
        let _changed = EnvRestore::set("QODER_CONFIG_DIR", &second);
        connect_client_stdio("qoder-cli", None, false).unwrap();
        disconnect_client_stdio("qoder-cli").unwrap();
        assert_eq!(paths_tests::read(&second.join("settings.json")), original);
    }

    #[test]
    fn qoder_cli_refuses_to_replace_invalid_settings() {
        let fixture = paths_tests::Fixture::new("qoder-cli-invalid");
        let path = fixture.home.join(".qoder/settings.json");
        for original in [serde_json::json!([]), serde_json::json!({"mcpServers": []})] {
            paths_tests::write(&path, &original);
            assert!(install_gateway("qoder-cli", None).is_err());
            assert_eq!(paths_tests::read(&path), original);
        }
    }

    #[test]
    fn deepseek_harness_is_registered_with_its_home_patch_layer() {
        let def = find_def("deepseek-harness").unwrap();
        assert_eq!(def.name, "DeepSeek Harness");
        assert!(matches!(def.format, Format::YamlDshPatch));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        assert!(config_is_whole_app_state("deepseek-harness"));
        // Observed: dsh re-lists tools after a list_changed notification.
        assert_eq!(def.discovery.auto_mode, "lazy");
        assert_eq!(def.discovery.native_tool_search, None);
        assert_eq!(def.discovery.tools_list_changed, Some(true));
    }

    #[test]
    fn deepseek_harness_follows_dsh_home_like_dsh_does() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("toolport-dsh-home-{}", std::process::id()));
        let _restore = EnvRestore::set("DSH_HOME", &root);
        assert_eq!(dsh_path(), Some(root.join("cordis.patch.yml")));
        let rules = client_rules_target("deepseek-harness", crate::instructions::Scope::Team)
            .expect("dsh rules");
        assert_eq!(rules.path, root.join("AGENTS.md"));
        drop(_restore);
        let home = home().unwrap();
        let _tilde = EnvRestore::set("DSH_HOME", Path::new("~/dsh-elsewhere"));
        assert_eq!(
            dsh_path(),
            Some(home.join("dsh-elsewhere").join("cordis.patch.yml"))
        );
        drop(_tilde);
        // Blank and relative values: dsh uses its default, or a cwd Toolport
        // cannot see; both resolve to the default home layer.
        for value in ["", "   ", "relative/dsh"] {
            let _value = EnvRestore::set("DSH_HOME", Path::new(value));
            assert_eq!(
                dsh_path(),
                Some(home.join(".dsh").join("cordis.patch.yml")),
                "{value:?}"
            );
        }
    }

    const DSH_PATCH: &str = r#"# machine-wide dsh settings
- id: llm-pi-ai
  config:
    providers:
      my-gateway:
        apiKeyEnv: GATEWAY_API_KEY
- insert:
    - id: memory-mcp-reference
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: reference_memory
        transport: stdio
        command: mcp-server-memory
        cwd: !!js process.cwd()
"#;

    #[test]
    fn deepseek_harness_connect_and_disconnect_round_trip_in_a_temp_home() {
        let home =
            std::env::temp_dir().join(format!("toolport-dsh-home-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".dsh")).unwrap();
        let _home = TestHome::set(&home);
        let def = find_def("deepseek-harness").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, home.join(".dsh").join("cordis.patch.yml"));
        let lenient = config_is_whole_app_state("deepseek-harness");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        std::fs::write(&path, DSH_PATCH).unwrap();
        let entry = gateway_entry(Some("Work"), "deepseek-harness").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with(DSH_PATCH), "{content}");
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let gateway = connected
            .servers
            .iter()
            .find(|s| s.name == GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway.transport, "stdio");
        assert_eq!(gateway.command, entry.command);
        assert_eq!(gateway.args, entry.args);
        assert!(gateway
            .env_keys
            .iter()
            .any(|k| k == crate::brand::CLIENT_ID));
        let normalized = dsh::normalized(&content).unwrap();
        let env = &normalized[dsh::KEY][GATEWAY_ENTRY_NAME]["env"];
        assert_eq!(env[crate::brand::CLIENT_ID], "deepseek-harness");
        assert_eq!(env[crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.trim_end(), DSH_PATCH.trim_end());
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["reference_memory"]);

        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn reasonix_is_registered_with_its_global_config() {
        let def = find_def("reasonix").unwrap();
        assert_eq!(def.name, "Reasonix");
        assert!(matches!(def.format, Format::TomlReasonixPlugins));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        assert!(config_is_whole_app_state("reasonix"));
        // Reasonix searches deferred MCP tools itself and keeps the first list.
        assert_eq!(def.discovery.auto_mode, "full");
        assert_eq!(def.discovery.native_tool_search, Some(true));
        assert_eq!(def.discovery.tools_list_changed, Some(false));
    }

    #[test]
    fn reasonix_follows_its_home_and_state_root() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::env::temp_dir().join(format!("toolport-reasonix-home-{}", std::process::id()));
        let _restore = EnvRestore::set("REASONIX_HOME", &root);
        assert_eq!(reasonix_path(), Some(root.join("config.toml")));
        let rules =
            client_rules_target("reasonix", crate::instructions::Scope::Team).expect("rules");
        assert_eq!(rules.path, root.join("AGENTS.md"));
        let state = root.join("state");
        let _state = EnvRestore::set("REASONIX_STATE_HOME", &state);
        let rules =
            client_rules_target("reasonix", crate::instructions::Scope::Team).expect("rules");
        assert_eq!(rules.path, state.join("AGENTS.md"));
        assert_eq!(reasonix_path(), Some(root.join("config.toml")));
        drop(_state);
        drop(_restore);
        let home = home().unwrap();
        // Reasonix trims the value and expands a leading `~`.
        let _tilde = EnvRestore::set("REASONIX_HOME", Path::new("  ~/rx-elsewhere "));
        assert_eq!(
            reasonix_path(),
            Some(home.join("rx-elsewhere").join("config.toml"))
        );
        drop(_tilde);
        for value in ["", "   ", "relative/rx"] {
            let _value = EnvRestore::set("REASONIX_HOME", Path::new(value));
            assert_eq!(reasonix_path(), client_config_path("reasonix"), "{value:?}");
        }
    }

    #[test]
    fn reasonix_rules_follow_configured_state() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::env::temp_dir().join(format!("toolport-reasonix-state-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _restore = EnvRestore::set("REASONIX_HOME", &root);
        let _state = EnvRestore::set("REASONIX_STATE_HOME", Path::new(""));
        let state = root.join("configured-state");
        std::fs::write(
            root.join("config.toml"),
            format!("[storage]\nstate = {:?}\n", state.to_string_lossy()),
        )
        .unwrap();
        let rules = client_rules_target("reasonix", crate::instructions::Scope::Team).unwrap();
        assert_eq!(rules.path, state.join("AGENTS.md"));
        std::fs::remove_dir_all(root).unwrap();
    }

    const REASONIX_CONFIG: &str = r#"# Reasonix configuration.
default_model = "deepseek-flash"

[skills]
disabled_skills = ["review"]

[[plugins]]
name    = "memory"
command = "mcp-server-memory"   # keep this note
"#;

    #[test]
    fn reasonix_connect_and_disconnect_round_trip_in_a_temp_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-reasonix-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join(".reasonix");
        std::fs::create_dir_all(&dir).unwrap();
        let _home = TestHome::set(&home);
        let _restore = EnvRestore::set("REASONIX_HOME", &dir);
        let def = find_def("reasonix").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, dir.join("config.toml"));
        let lenient = config_is_whole_app_state("reasonix");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        std::fs::write(&path, REASONIX_CONFIG).unwrap();
        let entry = gateway_entry(Some("Work"), "reasonix").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with(REASONIX_CONFIG), "{content}");
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let gateway = connected
            .servers
            .iter()
            .find(|s| s.name == GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway.transport, "stdio");
        assert_eq!(gateway.command, entry.command);
        assert_eq!(gateway.args, entry.args);
        let normalized = reasonix::normalized(&content).unwrap();
        let env = &normalized[reasonix::KEY][GATEWAY_ENTRY_NAME]["env"];
        assert_eq!(env[crate::brand::CLIENT_ID], "reasonix");
        assert_eq!(env[crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, REASONIX_CONFIG);
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["memory"]);

        drop(_restore);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn mistral_vibe_is_registered_with_its_user_config() {
        let def = find_def("mistral-vibe").unwrap();
        assert_eq!(def.name, "Mistral Vibe");
        assert!(matches!(def.format, Format::TomlVibeMcpServers));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        assert!(config_is_whole_app_state("mistral-vibe"));
    }

    #[test]
    fn mistral_vibe_follows_vibe_home() {
        let home = home().unwrap();
        let default = client_config_path("mistral-vibe");
        assert_eq!(default, Some(home.join(".vibe").join("config.toml")));
        assert_eq!(vibe_path(), default);
        let root = home.join("vibe-elsewhere");
        let _root = EnvRestore::set("VIBE_HOME", &root);
        assert_eq!(vibe_path(), Some(root.join("config.toml")));
        drop(_root);
        // Vibe expands a leading `~` itself (`Path.expanduser`).
        for (value, under) in [("~", ""), ("~/work/vibe", "work/vibe")] {
            let _value = EnvRestore::set("VIBE_HOME", Path::new(value));
            let dir = if under.is_empty() {
                home.clone()
            } else {
                home.join(under)
            };
            assert_eq!(vibe_path(), Some(dir.join("config.toml")), "{value}");
        }
        // Empty is unset to Vibe; a relative value depends on Vibe's working folder.
        for value in ["", "relative/vibe", "~work"] {
            let _value = EnvRestore::set("VIBE_HOME", Path::new(value));
            assert_eq!(vibe_path(), default, "{value:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn mistral_vibe_home_takes_windows_paths() {
        let home = home().unwrap();
        let _value = EnvRestore::set("VIBE_HOME", Path::new(r"D:\Vibe Home"));
        assert_eq!(
            vibe_path(),
            Some(PathBuf::from(r"D:\Vibe Home\config.toml"))
        );
        drop(_value);
        // Python's `ntpath.expanduser` takes `~\` as well as `~/`.
        let _value = EnvRestore::set("VIBE_HOME", Path::new(r"~\work\vibe"));
        assert_eq!(
            vibe_path(),
            Some(home.join("work").join("vibe").join("config.toml"))
        );
    }

    const VIBE_CONFIG: &str = r#"# Mistral Vibe configuration.
active_model = "devstral"

[[mcp_servers]]
name = "fetch_server"
transport = "stdio"
command = "uvx"   # keep this note
args = ["mcp-server-fetch"]

[[mcp_servers]]
name = "docs"
transport = "streamable-http"
url = "https://docs.example.test/mcp"

[mcp_servers.auth]
type = "oauth"
scopes = []
"#;

    #[test]
    fn mistral_vibe_connect_and_disconnect_round_trip_in_a_temp_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("toolport-vibe-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join(".vibe");
        std::fs::create_dir_all(&dir).unwrap();
        let _home = TestHome::set(&home);
        let def = find_def("mistral-vibe").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, dir.join("config.toml"));
        let lenient = config_is_whole_app_state("mistral-vibe");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        std::fs::write(&path, VIBE_CONFIG).unwrap();
        let entry = gateway_entry(Some("Work"), "mistral-vibe").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with(VIBE_CONFIG), "{content}");
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let gateway = connected
            .servers
            .iter()
            .find(|s| s.name == GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway.transport, "stdio");
        assert_eq!(gateway.command, entry.command);
        assert_eq!(gateway.args, entry.args);
        let normalized = vibe::normalized(&content).unwrap();
        let written = &normalized[reasonix::KEY][GATEWAY_ENTRY_NAME];
        assert_eq!(written["transport"], "stdio");
        assert_eq!(written["env"][crate::brand::CLIENT_ID], "mistral-vibe");
        assert_eq!(written["env"][crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, VIBE_CONFIG);
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["docs", "fetch_server"]);

        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn codewhale_is_registered_with_its_mcp_json() {
        let def = find_def("codewhale").unwrap();
        assert_eq!(def.name, "Codewhale");
        assert!(matches!(def.format, Format::JsonCodewhaleServers));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        // Codewhale defers MCP tools behind tool_search and never re-lists them.
        assert_eq!(def.discovery.auto_mode, "full");
        assert_eq!(def.discovery.native_tool_search, Some(true));
        assert_eq!(def.discovery.tools_list_changed, Some(false));
    }

    #[test]
    fn codewhale_rules_go_into_the_global_file_it_already_reads() {
        let home = std::env::temp_dir().join(format!("toolport-cw-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let path = |home: &Path| {
            team_rules_target("codewhale", home, Platform::Linux)
                .unwrap()
                .path
        };
        assert_eq!(path(&home), home.join(".codewhale/AGENTS.md"));
        std::fs::create_dir_all(home.join(".deepseek")).unwrap();
        std::fs::write(home.join(".deepseek/instructions.md"), "# mine\n").unwrap();
        assert_eq!(path(&home), home.join(".deepseek/instructions.md"));
        std::fs::create_dir_all(home.join(".agents")).unwrap();
        std::fs::write(home.join(".agents/AGENTS.md"), "# shared\n").unwrap();
        assert_eq!(path(&home), home.join(".agents/AGENTS.md"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn openclaw_is_registered_with_its_gateway_config() {
        let def = find_def("openclaw").unwrap();
        assert_eq!(def.name, "OpenClaw");
        assert!(matches!(def.format, Format::JsonOpenClawMcp));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        assert!(config_is_whole_app_state("openclaw"));
        // Tool Search defers MCP schemas and the client re-lists on change.
        assert_eq!(def.discovery.auto_mode, "full");
        assert_eq!(def.discovery.native_tool_search, Some(true));
        assert_eq!(def.discovery.tools_list_changed, Some(true));
    }

    #[test]
    fn openclaw_follows_its_environment_for_config_and_rules() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-openclaw-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        let rules = || {
            client_rules_target("openclaw", crate::instructions::Scope::Team)
                .unwrap()
                .path
        };
        assert_eq!(
            openclaw_path(),
            Some(home.join(".openclaw").join("openclaw.json"))
        );
        assert_eq!(
            rules(),
            home.join(".openclaw").join("workspace").join("AGENTS.md")
        );
        let state = home.join("state");
        let _state = EnvRestore::set("OPENCLAW_STATE_DIR", &state);
        assert_eq!(openclaw_path(), Some(state.join("openclaw.json")));
        assert_eq!(rules(), state.join("workspace").join("AGENTS.md"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("openclaw.json"),
            "{ agents: { defaults: { workspace: '~/agent' } } }",
        )
        .unwrap();
        assert_eq!(rules(), home.join("agent").join("AGENTS.md"));
        for key in [
            "OPENCLAW_HOME",
            "OPENCLAW_STATE_DIR",
            "OPENCLAW_CONFIG_PATH",
        ] {
            let _relative = EnvRestore::set(key, Path::new("relative"));
            assert_eq!(openclaw_path(), None, "{key}");
            assert!(
                client_rules_target("openclaw", crate::instructions::Scope::Team).is_none(),
                "{key}"
            );
        }
        {
            let _workspace = EnvRestore::set("OPENCLAW_WORKSPACE_DIR", Path::new("relative"));
            // Config workspace wins; a relative env fallback must not hide it.
            assert_eq!(rules(), home.join("agent").join("AGENTS.md"));
            std::fs::write(state.join("openclaw.json"), "{}").unwrap();
            assert!(client_rules_target("openclaw", crate::instructions::Scope::Team).is_none());
            assert_eq!(openclaw_path(), Some(state.join("openclaw.json")));
        }
        let file = home.join("elsewhere.json");
        let _file = EnvRestore::set("OPENCLAW_CONFIG_PATH", &file);
        assert_eq!(openclaw_path(), Some(file));
        drop(_file);
        drop(_state);
        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn openclaw_connect_and_disconnect_round_trip_in_a_temp_home() {
        // Data dir lock first, as the other tests take them.
        let _data = crate::registry::DataDirTestEnv::new("openclaw-rt");
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-openclaw-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".openclaw")).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        let def = find_def("openclaw").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, home.join(".openclaw").join("openclaw.json"));
        let lenient = config_is_whole_app_state("openclaw");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        let config = "{\n  // mine\n  gateway: { port: 18789 },\n  mcp: {\n    servers: {\n      git: { command: 'uvx', args: ['mcp-server-git'] },\n    },\n  },\n}\n";
        std::fs::write(&path, config).unwrap();
        let entry = gateway_entry(Some("Work"), "openclaw").unwrap();
        // Through the mutation guard, as Connect runs it: JSON5 is allowed.
        mutation::run("openclaw", &path, def.format, || {
            edit_format(def.format, &path, Some(&entry), lenient)
        })
        .unwrap();
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("// mine"), "{content}");
        let root = parse_json_value(&content).unwrap();
        let env = &root["mcp"]["servers"][GATEWAY_ENTRY_NAME]["env"];
        assert_eq!(env[crate::brand::CLIENT_ID], "openclaw");
        assert_eq!(env[crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["git"]);

        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn nanobot_is_registered_with_nested_mcp_and_workspace_rules() {
        let def = find_def("nanobot").unwrap();
        assert_eq!(def.name, "nanobot");
        assert!(matches!(def.format, Format::JsonNanobotMcp));
        assert!(config_is_whole_app_state("nanobot"));
        assert_eq!(def.discovery.auto_mode, "lazy");
        assert_eq!(def.discovery.native_tool_search, Some(false));
        assert_eq!(def.discovery.tools_list_changed, Some(false));
        let user_home = std::env::temp_dir().join("toolport-nanobot-home");
        assert!(user_home.is_absolute());
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            assert_eq!(
                resolve_client_config_path("nanobot", &user_home, platform),
                Some(user_home.join(".nanobot/config.json"))
            );
        }
    }

    #[test]
    fn openhands_is_registered_with_its_cli_mcp_json() {
        let def = find_def("openhands").unwrap();
        assert_eq!(def.name, "OpenHands");
        assert!(matches!(def.format, Format::JsonOpenHandsMcpServers));
        assert!(!def.uses_connectors);
        assert!(def.plugin_scan.is_none());
        assert!(!config_is_whole_app_state("openhands"));
        // Every MCP tool goes into the agent's list and nothing re-lists.
        assert_eq!(def.discovery.auto_mode, "lazy");
        assert_eq!(def.discovery.native_tool_search, Some(false));
        assert_eq!(def.discovery.tools_list_changed, Some(false));
    }

    #[test]
    fn openhands_follows_its_persistence_dir() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-openhands-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        assert_eq!(
            openhands_path(),
            Some(home.join(".openhands").join("mcp.json"))
        );
        assert_eq!(install_override("openhands"), Some(home.join(".openhands")));
        assert_eq!(
            client_rules_target("openhands", crate::instructions::Scope::Team)
                .unwrap()
                .path,
            home.join(".openhands")
                .join("microagents")
                .join("toolport-team-rules.md")
        );
        let dir = home.join("state");
        let _dir = EnvRestore::set("OPENHANDS_PERSISTENCE_DIR", &dir);
        assert_eq!(openhands_path(), Some(dir.join("mcp.json")));
        // OpenHands neither expands `~` nor trims, and a relative or blank dir
        // depends on its working directory.
        for raw in ["", "state", "~/state", " /abs"] {
            let _raw = EnvRestore::set("OPENHANDS_PERSISTENCE_DIR", Path::new(raw));
            assert_eq!(openhands_path(), None, "{raw:?}");
        }
        drop(_dir);
        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rovo_clients_read_their_own_config_and_keep_disabled_servers() {
        let _lock = crate::registry::data_dir_test_lock();
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = temp_path("rovo-home");
        std::fs::create_dir_all(&home).unwrap();
        let data = home.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let _data = crate::registry::DataDirOverride::set(&data);
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        for (id, dir) in [("rovo-dev", ".rovodev"), ("rovo", ".rovo")] {
            let def = find_def(id).unwrap();
            let state = home.join(dir);
            std::fs::create_dir_all(&state).unwrap();
            assert_eq!(
                resolved_definition_path(&def).unwrap(),
                state.join("mcp.json")
            );

            let yaml = state.join("config.yml");
            for empty_or_null in [
                "",
                "# comment only\n",
                "mcp:\n",
                "mcp:\n  mcpConfigPath:\n  disabledMcpServers:\n",
            ] {
                std::fs::write(&yaml, empty_or_null).unwrap();
                assert_eq!(
                    resolved_definition_path(&def).unwrap(),
                    state.join("mcp.json"),
                    "{id}: {empty_or_null:?}"
                );
            }
            let path = home.join(format!("{id}.json"));
            let settings =
                format!("mcp:\n  mcpConfigPath: ~/{id}.json\n  disabledMcpServers: [paused, 'stdio:python:hello.py --verbose', 'url:https://disabled.example/mcp']\n");
            std::fs::write(&yaml, &settings).unwrap();
            assert_eq!(resolved_definition_path(&def).unwrap(), path);
            let original = r#"{
  "mcpServers": {
    "local": {"command":"node","args":["server.js"],"env":{"MODE":"dev"},"transport":"stdio"},
    "docs": {"url":"https://example.com/mcp","headers":{"X-Test":"fixture"},"transport":"http"},
    "events": {"url":"https://example.com/events","transport":"sse"},
    "paused": {"command":"keep","transport":"stdio"},
    "by-command": {"command":"python","args":["hello.py","--verbose"]},
    "by-url": {"url":"https://disabled.example/mcp","transport":"http"}
  }
}
"#;
            std::fs::write(&path, original).unwrap();
            let detected = read_client(&def);
            assert!(detected.error.is_none(), "{:?}", detected.error);
            let names: Vec<_> = detected
                .servers
                .iter()
                .map(|s| (s.name.as_str(), s.transport.as_str()))
                .collect();
            assert_eq!(
                names,
                [("docs", "http"), ("events", "sse"), ("local", "stdio")]
            );
            assert_eq!(detected.servers[0].env_keys, ["X-Test"]);
            assert_eq!(detected.servers[2].env_keys, ["MODE"]);

            // Replacing the whole list must not silently drop an invisible server.
            let result = mutation::run(id, &path, def.format, || {
                write_format(def.format, &path, &[stdio("local")], false)
            });
            assert!(result.unwrap_err().contains("disabled"), "{id}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            let entry = gateway_entry(Some("Work"), id).unwrap();
            mutation::run(id, &path, def.format, || {
                edit_format(def.format, &path, Some(&entry), false)
            })
            .unwrap();
            assert!(read_client(&def).gateway_installed);
            let json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(json["mcpServers"][GATEWAY_ENTRY_NAME]["transport"], "stdio");
            assert_eq!(json["mcpServers"]["paused"]["command"], "keep");
            mutation::run(id, &path, def.format, || {
                edit_format(def.format, &path, None, false)
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&yaml).unwrap(), settings);
            std::fs::write(
                &yaml,
                format!("mcp:\n  mcpConfigPath: '{}'\n", path.display()),
            )
            .unwrap();
            assert_eq!(resolved_definition_path(&def).unwrap(), path);

            // JSON is also valid YAML. An alias must not let a gateway edit target config.yml.
            std::fs::write(
                &yaml,
                serde_json::json!({"mcp": {"mcpConfigPath": format!("~/{dir}/../{dir}/config.yml")}}).to_string(),
            )
            .unwrap();
            assert!(resolved_definition_path(&def).is_err());
            std::fs::write(&yaml, "mcp: {mcpConfigPath: relative.json}").unwrap();
            let relative = read_client(&def);
            assert!(relative.error.unwrap().contains("mcpConfigPath"));
            assert_eq!(PathBuf::from(relative.config_path), yaml);
            std::fs::write(&yaml, "mcp: [").unwrap();
            let malformed = read_client(&def);
            assert!(malformed.error.unwrap().contains("config.yml"));
            assert_eq!(PathBuf::from(malformed.config_path), yaml);
            assert!(referenced_gateway_paths().is_none());
            std::fs::remove_file(yaml).unwrap();
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn rovo_disabled_gateways_still_protect_their_binaries() {
        let data = crate::registry::DataDirTestEnv::new("rovo-disabled-gateways");
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TestHome::set(&data.dir);
        let _clear = isolated_client_env(&data.dir);
        for (id, dir) in [("rovo-dev", ".rovodev"), ("rovo", ".rovo")] {
            let state = data.dir.join(dir);
            std::fs::create_dir_all(&state).unwrap();
            let old = state.join("toolport-gateway-1.24.0");
            let json = serde_json::json!({"mcpServers":{"toolport":{"command":old}}});
            std::fs::write(state.join("mcp.json"), json.to_string()).unwrap();
            let disabled = if id == "rovo" {
                format!("stdio:{}:", old.display())
            } else {
                "toolport".into()
            };
            let config = serde_json::json!({"mcp":{"disabledMcpServers":[disabled]}});
            std::fs::write(state.join("config.yml"), config.to_string()).unwrap();

            let client = detect_client(id).unwrap();
            assert!(client.error.is_none() && client.servers.is_empty());
            assert!(!client.gateway_installed);
            assert!(referenced_gateway_paths().unwrap().contains(&old));

            let mut manual = find_def(id).unwrap();
            let path = state.join("manual.json");
            std::fs::write(&path, json.to_string()).unwrap();
            manual.location = Some(locations::ClientLocation {
                id: format!("{id}@manual"),
                manual: true,
                client_type: id.into(),
                name: "Manual".into(),
                config_path: path,
            });
            assert_eq!(read_client(&manual).servers.len(), 1);
        }
    }

    #[test]
    fn rovo_rechecks_the_selected_file_before_commit() {
        let data = crate::registry::DataDirTestEnv::new("rovo-recheck");
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TestHome::set(&data.dir);
        let _clear = isolated_client_env(&data.dir);
        let def = find_def("rovo").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let yaml = path.with_file_name("config.yml");
        let entry = gateway_entry(None, def.id).unwrap();
        for change in [
            "mcp: {mcpConfigPath: ~/new.json}",
            "mcp: {disabledMcpServers: [toolport]}",
        ] {
            std::fs::write(&yaml, "{}").unwrap();
            let settings = yaml.clone();
            mutation::BEFORE_COMMIT.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |_| {
                    std::fs::write(settings, change).unwrap();
                }));
            });
            let result = mutation::run(def.id, &path, def.format, || {
                edit_format(def.format, &path, Some(&entry), false)
            });
            assert!(result.is_err(), "{change}");
            assert!(!path.exists() && !data.dir.join("new.json").exists());
            assert!(!restore::record_path(def.id, &path).unwrap().exists());
        }
    }

    #[test]
    fn rovo_disconnect_restores_only_the_recorded_file_after_a_switch() {
        let data = crate::registry::DataDirTestEnv::new("rovo-restore");
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TestHome::set(&data.dir);
        let _clear = isolated_client_env(&data.dir);
        let def = find_def("rovo-dev").unwrap();
        let old = resolved_definition_path(&def).unwrap();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        let native = r#"{"mcpServers":{"local":{"command":"keep"}}}"#;
        std::fs::write(&old, native).unwrap();
        let entry = gateway_entry(None, def.id).unwrap();
        mutation::run(def.id, &old, def.format, || {
            edit_format(def.format, &old, Some(&entry), false)
        })
        .unwrap();
        let connected = std::fs::read_to_string(&old).unwrap();
        assert_ne!(connected, native);

        let yaml = old.with_file_name("config.yml");
        // A receipt must not bypass disabled entries on the active file.
        std::fs::write(&yaml, "mcp: {disabledMcpServers: [toolport]}").unwrap();
        let denied = disconnect::restore_path(def.id, &old, def.format, None).unwrap_err();
        assert!(denied.contains("disabled"));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), connected);

        let next = data.dir.join("new.json");
        let settings = "mcp: {mcpConfigPath: ~/new.json, disabledMcpServers: [toolport]}";
        std::fs::write(&next, &connected).unwrap();
        std::fs::write(&yaml, settings).unwrap();
        assert_eq!(resolved_definition_path(&def).unwrap(), next);
        // A receipt does not authorize ordinary edits to a stale path.
        assert!(mutation::run(def.id, &old, def.format, || {
            edit_format(def.format, &old, None, false)
        })
        .is_err());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), connected);
        disconnect::restore_path(def.id, &old, def.format, None).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), native);
        assert_eq!(std::fs::read_to_string(&next).unwrap(), connected);
        assert_eq!(std::fs::read_to_string(&yaml).unwrap(), settings);
    }

    #[test]
    fn rovo_round_trips_explicit_transports_and_remote_headers() {
        let path = temp_path("rovo-roundtrip");
        let format = find_def("rovo-dev").unwrap().format;
        let entries = [
            stdio("local"),
            remote("docs", "http"),
            remote("events", "sse"),
        ];
        write_format(format, &path, &entries, false).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let root: serde_json::Value = serde_json::from_str(&content).unwrap();
        let parsed = parse_client_content(format, &content).unwrap();
        assert_eq!(parsed.len(), entries.len());
        for entry in entries {
            let value = &root["mcpServers"][&entry.name];
            assert_eq!(value["transport"], entry.transport);
            assert!(value.get("type").is_none());
            let server = parsed.iter().find(|s| s.name == entry.name).unwrap();
            assert_eq!(server.transport, entry.transport);
            assert_eq!(server.command, entry.command);
            assert_eq!(server.url, entry.url);
            assert_eq!(server.args, entry.args);
        }
        assert_eq!(
            root["mcpServers"]["events"]["headers"]["Authorization"],
            "Bearer fixture"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn openhands_connect_and_disconnect_round_trip_in_a_temp_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-openhands-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".openhands")).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        let def = find_def("openhands").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, home.join(".openhands").join("mcp.json"));
        let lenient = config_is_whole_app_state("openhands");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        let config = "{\n  \"mcpServers\": {\n    \"git\": {\n      \"command\": \"uvx\",\n      \"args\": [\"mcp-server-git\"]\n    },\n    \"off\": {\"command\": \"x\", \"enabled\": false}\n  }\n}\n";
        std::fs::write(&path, config).unwrap();
        let entry = gateway_entry(Some("Work"), "openhands").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let env = &root["mcpServers"][GATEWAY_ENTRY_NAME]["env"];
        assert_eq!(env[crate::brand::CLIENT_ID], "openhands");
        assert_eq!(env[crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["git"]);

        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn codewhale_resolves_its_mcp_json_like_codewhale_does() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-codewhale-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        assert_eq!(
            codewhale_path(),
            Some(home.join(".codewhale").join("mcp.json"))
        );
        // Only the legacy file: Codewhale reads it.
        std::fs::create_dir_all(home.join(".deepseek")).unwrap();
        std::fs::write(home.join(".deepseek").join("mcp.json"), "{}").unwrap();
        assert_eq!(
            codewhale_path(),
            Some(home.join(".deepseek").join("mcp.json"))
        );
        std::fs::create_dir_all(home.join(".codewhale")).unwrap();
        std::fs::write(home.join(".codewhale").join("mcp.json"), "{}").unwrap();
        assert_eq!(
            codewhale_path(),
            Some(home.join(".codewhale").join("mcp.json"))
        );
        // `mcp_config_path` in config.toml, then the env overrides.
        let custom = home.join("custom").join("mcp.json");
        std::fs::write(
            home.join(".codewhale").join("config.toml"),
            "mcp_config_path = \"~/custom/mcp.json\"\n",
        )
        .unwrap();
        assert_eq!(codewhale_path(), Some(custom.clone()));
        let state = home.join("state");
        let _state = EnvRestore::set("CODEWHALE_HOME", &state);
        assert_eq!(codewhale_path(), Some(state.join("mcp.json")));
        let _legacy_env = EnvRestore::set("DEEPSEEK_MCP_CONFIG", &custom);
        assert_eq!(codewhale_path(), Some(custom.clone()));
        let _env_path = EnvRestore::set("CODEWHALE_MCP_CONFIG", Path::new("relative.json"));
        assert_eq!(codewhale_path(), Some(state.join("mcp.json")));
        // A blank or padded override still wins over the legacy one and, being
        // relative, falls back to the default.
        for blank in ["", "  ", " /abs/mcp.json"] {
            let _blank = EnvRestore::set("CODEWHALE_MCP_CONFIG", Path::new(blank));
            assert_eq!(codewhale_path(), Some(state.join("mcp.json")), "{blank:?}");
        }
        drop(_env_path);
        drop(_legacy_env);
        drop(_state);
        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    const CODEWHALE_CONFIG: &str = r#"{
  "timeouts": {
    "connect_timeout": 30
  },
  "servers": {
    "git": {
      "command": "uvx",
      "args": ["mcp-server-git"]
    }
  }
}
"#;

    #[test]
    fn codewhale_connect_and_disconnect_round_trip_in_a_temp_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("toolport-codewhale-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".codewhale")).unwrap();
        let _home = TestHome::set(&home);
        let _clear = isolated_client_env(&home);
        let def = find_def("codewhale").unwrap();
        let path = resolved_definition_path(&def).unwrap();
        assert_eq!(path, home.join(".codewhale").join("mcp.json"));
        let lenient = config_is_whole_app_state("codewhale");

        let missing = read_client(&def);
        assert!(!missing.config_exists);
        assert!(missing.error.is_none());
        assert!(!missing.gateway_installed);

        std::fs::write(&path, CODEWHALE_CONFIG).unwrap();
        let entry = gateway_entry(Some("Work"), "codewhale").unwrap();
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let connected = read_client(&def);
        assert!(connected.error.is_none(), "{:?}", connected.error);
        assert!(connected.gateway_installed);
        let content = std::fs::read_to_string(&path).unwrap();
        let normalized = codewhale::normalized(&content).unwrap();
        let env = &normalized[codewhale::KEY][GATEWAY_ENTRY_NAME]["env"];
        assert_eq!(env[crate::brand::CLIENT_ID], "codewhale");
        assert_eq!(env[crate::brand::PROFILE], "Work");

        edit_format(def.format, &path, None, lenient).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CODEWHALE_CONFIG);
        let disconnected = read_client(&def);
        assert!(!disconnected.gateway_installed);
        let names: Vec<_> = disconnected
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["git"]);

        drop(_clear);
        drop(_home);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rewrite_json_key_preserving_keeps_unrelated_text() {
        let original = r#"// header
{
  "ui_font_size": 16, // note
  "context_servers": {
    "old": { "command": "x" },
  },
}
"#;
        let new_servers = serde_json::json!({
            "old": { "command": "x" },
            "Toolport": { "command": "toolport-gateway", "args": [] }
        });
        let rewritten =
            rewrite_json_key_preserving(original, "context_servers", &new_servers).unwrap();
        assert!(rewritten.contains("// header"));
        assert!(rewritten.contains("// note"));
        assert!(rewritten.contains("\"Toolport\""));
        assert!(rewritten.contains("\"ui_font_size\""));
        let root = parse_json_value(&rewritten).unwrap();
        assert_eq!(root["ui_font_size"], 16);
        assert!(root["context_servers"].get("Toolport").is_some());
    }

    /// SBS-884: a `#` comment and an `&anchor` sitting outside `extensions`
    /// must survive a surgical YAML rewrite. Pretty-printing the whole file
    /// expands the alias and drops both.
    #[test]
    fn rewrite_yaml_key_preserving_keeps_unrelated_text() {
        let original = r#"# Goose config
GOOSE_MODEL: gpt-4o
defaults: &anchor
  timeout: 300
  enabled: true
extensions:
  fetch:
    cmd: uvx
"#;
        let new_exts = serde_yaml::from_str::<serde_yaml::Value>(
            "fetch:\n  cmd: uvx\ntoolport:\n  cmd: toolport-gateway\n",
        )
        .unwrap();
        let rewritten = rewrite_yaml_key_preserving(original, "extensions", &new_exts).unwrap();
        assert!(
            rewritten.contains("# Goose config"),
            "file-level comment must survive: {rewritten}"
        );
        assert!(
            rewritten.contains("&anchor"),
            "anchor outside extensions must survive: {rewritten}"
        );
        assert!(rewritten.contains("GOOSE_MODEL: gpt-4o"));
        assert!(rewritten.contains("toolport"));
        let root: serde_yaml::Value = serde_yaml::from_str(&rewritten).unwrap();
        assert!(root["extensions"].get("toolport").is_some());
        assert!(root.get("defaults").is_some());
    }

    /// SBS-884: a `|` block scalar can contain a line that looks like
    /// `extensions:`; that line is not a top-level key and must not be rewritten.
    #[test]
    fn rewrite_yaml_key_preserving_ignores_keys_inside_block_scalars() {
        let original = r#"prompt: |
  extensions:
    fake: true
extensions:
  real:
    cmd: uvx
"#;
        let new_exts =
            serde_yaml::from_str::<serde_yaml::Value>("real:\n  cmd: uvx\nextra: 1\n").unwrap();
        let rewritten = rewrite_yaml_key_preserving(original, "extensions", &new_exts).unwrap();
        assert!(
            rewritten.contains("  extensions:\n    fake: true"),
            "text inside a block scalar must stay: {rewritten}"
        );
        assert!(rewritten.contains("extra: 1") || rewritten.contains("extra:1"));
        let root: serde_yaml::Value = serde_yaml::from_str(&rewritten).unwrap();
        assert_eq!(
            root["prompt"].as_str().map(str::trim),
            Some("extensions:\n  fake: true")
        );
        assert!(root["extensions"].get("extra").is_some());
    }

    /// SBS-884 review: `yaml_leading_indent` counted characters while the caller
    /// used the count as a byte index. A U+00A0 in a block scalar's indentation
    /// made the slice land mid-character and panicked before this fix.
    #[test]
    fn rewrite_yaml_key_preserving_survives_multi_byte_whitespace() {
        let original = concat!(
            "# Goose config\n",
            "instructions: |\n",
            "  \u{a0}review the plan\n",
            "  then run it\n",
            "extensions:\n",
            "  fetch:\n",
            "    cmd: uvx\n",
        );
        // The fixture is valid YAML, so it really can reach the line scanner.
        serde_yaml::from_str::<serde_yaml::Value>(original).unwrap();
        let new_exts = serde_yaml::from_str::<serde_yaml::Value>(
            "fetch:\n  cmd: uvx\ntoolport:\n  cmd: toolport-gateway\n",
        )
        .unwrap();
        let rewritten = rewrite_yaml_key_preserving(original, "extensions", &new_exts).unwrap();
        let root: serde_yaml::Value = serde_yaml::from_str(&rewritten).unwrap();
        assert!(root["extensions"].get("toolport").is_some());
        assert!(
            root["instructions"]
                .as_str()
                .is_some_and(|s| s.contains('\u{a0}')),
            "block scalar content must be untouched: {rewritten}"
        );
        assert!(rewritten.contains("# Goose config"));
    }

    /// SBS-884 review: an anchor on the rewritten key is referenced by aliases
    /// elsewhere. Dropping it leaves `*exts` undefined and the config unloadable.
    #[test]
    fn rewrite_yaml_key_preserving_keeps_anchor_on_the_rewritten_key() {
        let original = concat!(
            "extensions: &exts\n",
            "  fetch:\n",
            "    cmd: uvx\n",
            "shared:\n",
            "  copy: *exts\n",
        );
        let new_exts = serde_yaml::from_str::<serde_yaml::Value>(
            "fetch:\n  cmd: uvx\ntoolport:\n  cmd: toolport-gateway\n",
        )
        .unwrap();
        let rewritten = rewrite_yaml_key_preserving(original, "extensions", &new_exts).unwrap();
        assert!(
            rewritten.contains("extensions: &exts"),
            "anchor on the rewritten key must survive: {rewritten}"
        );
        // The real failure was an unparseable file, so parsing is the assertion
        // that matters: an undefined alias is a hard error in serde_yaml.
        let root: serde_yaml::Value = serde_yaml::from_str(&rewritten).unwrap();
        assert!(root["extensions"].get("toolport").is_some());
        assert!(root["shared"]["copy"].get("toolport").is_some());
    }

    /// SBS-884 review: a 4-space config must not get one node reformatted to
    /// serde_yaml's 2 spaces.
    #[test]
    fn rewrite_yaml_key_preserving_matches_existing_indent_width() {
        let original = concat!(
            "extensions:\n",
            "    fetch:\n",
            "        cmd: uvx\n",
            "other: 1\n",
        );
        let new_exts = serde_yaml::from_str::<serde_yaml::Value>(
            "fetch:\n  cmd: uvx\ntoolport:\n  cmd: toolport-gateway\n",
        )
        .unwrap();
        let rewritten = rewrite_yaml_key_preserving(original, "extensions", &new_exts).unwrap();
        assert!(
            rewritten.contains("\n    toolport:"),
            "children must keep the file's 4-space indent: {rewritten}"
        );
        let root: serde_yaml::Value = serde_yaml::from_str(&rewritten).unwrap();
        assert!(root["extensions"].get("toolport").is_some());
        assert_eq!(root["other"].as_i64(), Some(1));
    }

    #[test]
    fn rewrite_yaml_key_preserving_rejects_duplicate_top_level_keys() {
        let original = r#"# keep me
extensions:
  a:
    cmd: old-a
other: 1
extensions:
  b:
    cmd: old-b
"#;
        let err = rewrite_yaml_key_preserving(
            original,
            "extensions",
            &serde_yaml::from_str::<serde_yaml::Value>("toolport:\n  cmd: x\n").unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("appears") && err.contains("2"), "got: {err}");
    }

    #[test]
    fn atomic_write_yaml_config_rejects_duplicate_top_level_keys() {
        let path = temp_path("dup-extensions.yaml");
        let original = r#"# keep me
extensions:
  a:
    cmd: old-a
other: 1
extensions:
  b:
    cmd: old-b
"#;
        std::fs::write(&path, original).unwrap();
        let root: serde_yaml::Value =
            serde_yaml::from_str("other: 1\nextensions:\n  toolport:\n    cmd: toolport-gateway\n")
                .unwrap();
        let err = atomic_write_yaml_config(&path, Some(original), &root, "extensions").unwrap_err();
        assert!(
            err.contains("malformed") && err.contains("extensions"),
            "expected malformed duplicate-key error, got: {err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn atomic_write_json_config_rejects_duplicate_top_level_keys() {
        // Duplicate top-level mcpServers: rewriting only the first would leave a stale second.
        let path = temp_path("dup-mcpServers.json");
        let original = r#"{
  // keep me
  "mcpServers": { "a": { "command": "old-a" } },
  "other": 1,
  "mcpServers": { "b": { "command": "old-b" } }
}
"#;
        std::fs::write(&path, original).unwrap();
        let root = serde_json::json!({
            "mcpServers": { "Toolport": { "command": "toolport-gateway" } },
            "other": 1
        });
        let err = atomic_write_json_config(&path, Some(original), &root, "mcpServers").unwrap_err();
        assert!(
            err.contains("malformed") && err.contains("mcpServers"),
            "expected malformed duplicate-key error, got: {err}"
        );
        // File must stay unchanged (no pretty-JSON fallback).
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rewrite_json_key_preserving_rejects_duplicate_top_level_keys() {
        let original = r#"{
  "context_servers": { "a": {} },
  "context_servers": { "b": {} }
}"#;
        let err = rewrite_json_key_preserving(
            original,
            "context_servers",
            &serde_json::json!({ "Toolport": {} }),
        )
        .unwrap_err();
        assert!(err.contains("appears") && err.contains("2"), "got: {err}");
    }

    #[test]
    fn kilo_code_edit_never_wipes_unparseable_config() {
        let path = temp_path("kilo-bad.jsonc");
        let garbage = r#"{"model":"keep-me","mcp":{"broken": not-json"#;
        std::fs::write(&path, garbage).unwrap();

        assert!({
            let entry = sample_gateway(None, "kilo-code");
            edit_opencode_gateway(&path, Some(&entry))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn kilo_code_is_registered_with_the_shared_opencode_format() {
        let definition = defs()
            .into_iter()
            .find(|definition| definition.id == "kilo-code")
            .unwrap();
        assert_eq!(definition.name, "Kilo Code");
        assert!(matches!(definition.format, Format::JsonOpenCodeMcp));
        assert!((definition.path)().is_some());
    }

    #[test]
    fn single_purpose_edit_never_wipes_unparseable_config() {
        // A single-purpose mcpServers file (Cursor/VS Code/claude-desktop/etc.) that won't
        // parse must ERROR and be left intact — NOT silently replaced with a file holding
        // only the gateway entry, which would drop every other MCP server the user had. This
        // path used to fall back to an empty object (lenient=false); SOU-20 closed that.
        assert!(!config_is_whole_app_state("claude-desktop"));
        let path = std::env::temp_dir().join(format!("conduit-single-{}.json", std::process::id()));
        let garbage = "{ \"mcpServers\": { \"other\": broken not json";
        std::fs::write(&path, garbage).unwrap();
        assert!({
            let _e = sample_gateway(None, "claude-desktop");
            edit_json_gateway(&path, "mcpServers", Some(&_e), false)
        }
        .is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            garbage,
            "unparseable file left untouched"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn toml_edit_never_wipes_unparseable_config() {
        // Codex's config.toml holds the user's whole config; a parse failure must
        // ERROR and leave the file byte-for-byte intact, never rewrite it down to
        // just our [mcp_servers.Toolport] entry.
        let path = std::env::temp_dir().join(format!("conduit-bad-{}.toml", std::process::id()));
        let garbage = "model = \"o3\"\n[[[ this is not valid toml";
        std::fs::write(&path, garbage).unwrap();
        assert!({
            let _e = sample_gateway(None, "codex");
            edit_toml_gateway(&path, Some(&_e))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn toml_edit_preserves_other_settings() {
        // A parseable config.toml keeps every unrelated key when we add our entry.
        let path = std::env::temp_dir().join(format!("conduit-ok-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            "model = \"o3\"\napproval_policy = \"on-request\"\n\n[profiles.work]\nmodel = \"gpt-5\"\n",
        )
        .unwrap();
        {
            let _e = sample_gateway(None, "codex");
            edit_toml_gateway(&path, Some(&_e))
        }
        .unwrap();
        let v: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v.get("model").and_then(|x| x.as_str()), Some("o3"));
        assert_eq!(
            v.get("approval_policy").and_then(|x| x.as_str()),
            Some("on-request")
        );
        assert!(v.get("profiles").is_some());
        assert!(v
            .get("mcp_servers")
            .and_then(|m| m.get(GATEWAY_ENTRY_NAME))
            .is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884: `toml::to_string_pretty` dropped every `#` comment in Codex/Grok
    /// `config.toml` on Connect and again on uninstall. Hash comments outside
    /// `mcp_servers` must survive both writes.
    #[test]
    fn toml_connect_and_uninstall_preserve_hash_comments() {
        let path = temp_path("toml-comments-connect");
        std::fs::write(
            &path,
            r#"# Codex configuration
model = "o3"  # default model
approval_policy = "on-request"

[profiles.work]
model = "gpt-5"

[mcp_servers.existing]
command = "npx"
"#,
        )
        .unwrap();

        {
            let entry = sample_gateway(None, "codex");
            edit_toml_gateway(&path, Some(&entry))
        }
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("# Codex configuration"),
            "file-level comment must survive Connect: {connected}"
        );
        assert!(
            connected.contains("# default model"),
            "inline comment on an unrelated key must survive Connect: {connected}"
        );
        let parsed: toml::Value = toml::from_str(&connected).unwrap();
        assert_eq!(parsed.get("model").and_then(|v| v.as_str()), Some("o3"));
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get(GATEWAY_ENTRY_NAME))
            .is_some());
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get("existing"))
            .is_some());

        edit_toml_gateway(&path, None).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Codex configuration"),
            "file-level comment must survive uninstall: {after}"
        );
        assert!(
            after.contains("# default model"),
            "inline comment must survive uninstall: {after}"
        );
        let parsed: toml::Value = toml::from_str(&after).unwrap();
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get(GATEWAY_ENTRY_NAME))
            .is_none());
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get("existing"))
            .is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884 review: a comment on the `[mcp_servers]` header itself only
    /// survives while the table stays explicit. An implicit table emits no
    /// header line, so both write paths dropped it.
    #[test]
    fn toml_preserves_mcp_servers_header_comment() {
        let path = temp_path("toml-servers-header");
        let original = r#"# Codex configuration
model = "o3"

# gateway servers live below
[mcp_servers]

[mcp_servers.existing]
command = "npx"
"#;
        std::fs::write(&path, original).unwrap();

        {
            let entry = sample_gateway(None, "codex");
            edit_toml_gateway(&path, Some(&entry))
        }
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("# gateway servers live below"),
            "comment on the [mcp_servers] header must survive Connect: {connected}"
        );
        let parsed: toml::Value = toml::from_str(&connected).unwrap();
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get(GATEWAY_ENTRY_NAME))
            .is_some());
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get("existing"))
            .is_some());

        // The inventory write path rebuilds the table from scratch, so it has to
        // carry the header decor over too.
        std::fs::write(&path, original).unwrap();
        write_toml(&path, &[stdio("linear")]).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# gateway servers live below"),
            "comment on the [mcp_servers] header must survive write_toml: {written}"
        );
        let parsed: toml::Value = toml::from_str(&written).unwrap();
        assert!(parsed
            .get("mcp_servers")
            .and_then(|m| m.get("linear"))
            .is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884: inventory write (`write_toml`) used the same pretty-print path
    /// and stripped comments even when it kept unrelated keys as data.
    #[test]
    fn toml_write_preserves_hash_comments() {
        let path = temp_path("toml-comments-write");
        std::fs::write(&path, "# keep this comment\nmodel = \"opus\"\n").unwrap();
        write_toml(&path, &[stdio("linear")]).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("# keep this comment"),
            "comment must survive write_toml: {content}"
        );
        let root: toml::Value = toml::from_str(&content).unwrap();
        assert_eq!(root.get("model").and_then(|v| v.as_str()), Some("opus"));
        assert!(root
            .get("mcp_servers")
            .and_then(|v| v.as_table())
            .map(|t| t.contains_key("linear"))
            .unwrap_or(false));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn zed_is_registered_as_context_servers() {
        let d = defs().into_iter().find(|d| d.id == "zed").unwrap();
        assert!(matches!(d.format, Format::JsonContextServers));
        assert!((d.path)().is_some());
    }

    #[test]
    fn crush_is_registered_as_mcp_json() {
        let d = defs().into_iter().find(|d| d.id == "crush").unwrap();
        assert!(matches!(d.format, Format::JsonMcp));
        assert!((d.path)().is_some());
        assert!(config_is_whole_app_state("crush"));
        assert_eq!(
            crush_override_path(Some(std::ffi::OsString::from("custom-config"))),
            Some(PathBuf::from("custom-config").join("crush.json"))
        );
        let home = Path::new("mock-home");
        assert_eq!(
            resolve_crush_path(home, None, None),
            home.join(".config").join("crush").join("crush.json")
        );
        assert_eq!(
            resolve_crush_path(home, None, Some(std::ffi::OsString::from("xdg-config")),),
            PathBuf::from("xdg-config").join("crush").join("crush.json")
        );
        assert_eq!(
            resolve_crush_path(
                home,
                Some(std::ffi::OsString::from("custom-config")),
                Some(std::ffi::OsString::from("xdg-config")),
            ),
            PathBuf::from("custom-config").join("crush.json")
        );
    }

    #[test]
    fn new_json_clients_are_registered() {
        // These clients all use the standard mcpServers JSON shape, so a ClientDef
        // plus a path is all they need. Lock in their registration, format, and
        // that their config paths resolve on this OS.
        for id in [
            "warp",
            "amazon-q",
            "kiro",
            "lm-studio",
            "jan",
            "anythingllm",
            "witsy",
            "junie",
            "devin-cli",
            "command-code",
            "workbuddy",
            "workbuddy-ai",
            "codebuddy-code",
            "forgecode",
            "aiderdesk",
            "tabnine",
            "dcode",
        ] {
            let d = defs()
                .into_iter()
                .find(|d| d.id == id)
                .unwrap_or_else(|| panic!("missing client def: {id}"));
            assert!(
                matches!(d.format, Format::JsonMcpServers),
                "{id} should use mcpServers JSON"
            );
            assert!((d.path)().is_some(), "{id} path should resolve");
        }
    }

    #[test]
    fn devin_desktop_and_cli_share_the_devin_config() {
        // Cascade reads the Devin file now; `~/.codeium/windsurf` only feeds its
        // optional discovery, so it is a legacy file that Toolport cleans up.
        let desktop = defs().into_iter().find(|d| d.id == "windsurf").unwrap();
        let cli = defs().into_iter().find(|d| d.id == "devin-cli").unwrap();
        assert_eq!(desktop.name, "Devin Desktop (Cascade)");
        assert_eq!(cli.name, "Devin Local / CLI");
        assert!(matches!(desktop.format, Format::JsonMcpServers));
        assert!(matches!(cli.format, Format::JsonMcpServers));
        assert_eq!((desktop.path)(), (cli.path)());
        for platform in Platform::ALL {
            let home = mock_home(platform);
            assert_eq!(
                relocate::resolve_legacy_config_paths("windsurf", &home, platform, &|_| None),
                vec![home
                    .join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json")],
                "{platform:?}"
            );
            assert!(
                relocate::resolve_legacy_config_paths("devin-cli", &home, platform, &|_| None)
                    .is_empty()
            );
        }
    }

    #[test]
    fn github_copilot_cli_is_registered_with_required_tools_format() {
        let definition = defs()
            .into_iter()
            .find(|definition| definition.id == "github-copilot-cli")
            .unwrap();
        assert_eq!(definition.name, "GitHub Copilot CLI");
        assert!(matches!(definition.format, Format::JsonCopilotMcpServers));
        assert!((definition.path)().is_some());
    }

    #[test]
    fn github_copilot_cli_mcp_config_round_trips() {
        let path = temp_path("github-copilot-cli-mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"existing":{"command":"node","args":["server.js"],"env":{"TOKEN":"keep"}}}}"#,
        )
        .unwrap();

        let original: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let original_existing = original["mcpServers"]["existing"].clone();

        let before = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].name, "existing");

        {
            let gateway = sample_gateway(None, "github-copilot-cli");
            edit_copilot_json_gateway(&path, Some(&gateway))
        }
        .unwrap();
        let installed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(installed.len(), 2);
        assert!(installed.iter().any(|server| server.name == "existing"));
        assert!(installed
            .iter()
            .any(|server| server.name == GATEWAY_ENTRY_NAME));
        let installed_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(installed_json["mcpServers"]["existing"], original_existing);
        assert_eq!(
            installed_json["mcpServers"][GATEWAY_ENTRY_NAME]["tools"],
            serde_json::json!(["*"])
        );
        assert_eq!(
            installed_json["mcpServers"][GATEWAY_ENTRY_NAME]["type"],
            serde_json::json!("local")
        );

        edit_copilot_json_gateway(&path, None).unwrap();
        let removed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].name, "existing");
        let removed_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(removed_json["mcpServers"]["existing"], original_existing);

        write_copilot_json(&path, &[stdio("replacement")]).unwrap();
        let replaced_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            replaced_json["mcpServers"]["replacement"]["tools"],
            serde_json::json!(["*"])
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn junie_mcp_config_round_trips() {
        let path = temp_path("junie-mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"existing":{"command":"node","args":["server.js"],"env":{"TOKEN":"keep"}}}}"#,
        )
        .unwrap();

        let original: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let original_existing = original["mcpServers"]["existing"].clone();

        let before = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].name, "existing");

        {
            let _e = sample_gateway(None, "junie");
            edit_json_gateway(&path, "mcpServers", Some(&_e), false)
        }
        .unwrap();
        let installed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(installed.len(), 2);
        assert!(installed.iter().any(|server| server.name == "existing"));
        assert!(installed
            .iter()
            .any(|server| server.name == GATEWAY_ENTRY_NAME));
        let installed_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(installed_json["mcpServers"]["existing"], original_existing);

        edit_json_gateway(&path, "mcpServers", None, false).unwrap();
        let removed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].name, "existing");
        let removed_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(removed_json["mcpServers"]["existing"], original_existing);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn kimi_code_is_registered_with_its_native_transport_format() {
        let definition = defs()
            .into_iter()
            .find(|definition| definition.id == "kimi-code")
            .unwrap();
        assert_eq!(definition.name, "Kimi Code");
        assert!(matches!(definition.format, Format::JsonKimiMcpServers));
        assert!(!definition.uses_connectors);
        assert!((definition.path)().is_some());
    }

    #[test]
    fn command_code_paths_are_under_its_home_dir() {
        for platform in [Platform::Linux, Platform::MacOs, Platform::Windows] {
            let home = mock_home(platform);
            assert_eq!(
                resolve_client_config_path("command-code", &home, platform),
                Some(home.join(".commandcode").join("mcp.json")),
                "command-code MCP path on {platform:?}"
            );
            let rules = team_rules_target("command-code", &home, platform).expect("supported");
            assert_eq!(rules.path, home.join(".commandcode").join("AGENTS.md"));
            assert_eq!(rules.strategy, crate::instructions::Strategy::SentinelBlock);
        }
    }

    #[test]
    fn cortex_code_reads_typed_and_untyped_servers() {
        let content = r#"{
          "mcpServers": {
            "local": {"type": "stdio", "command": "uvx", "args": ["example-mcp"], "env": {"MODE": "dev"}},
            "remote": {"type": "http", "url": "https://example.com/mcp", "headers": {"Authorization": "Bearer fixture"}},
            "events": {"type": "sse", "url": "https://example.com/events"},
            "desktop-local": {"command": "npx"},
            "desktop-remote": {"url": "https://example.com/desktop"}
          }
        }"#;
        let def = find_def("cortex-code").unwrap();
        let servers = parse_client_content(def.format, content).unwrap();
        assert_eq!(servers.len(), 5);
        let by_name = |name: &str| servers.iter().find(|server| server.name == name).unwrap();

        let local = by_name("local");
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.command.as_deref(), Some("uvx"));
        assert_eq!(local.args, ["example-mcp"]);
        assert_eq!(local.env_keys, ["MODE"]);
        let remote = by_name("remote");
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(remote.env_keys, ["Authorization"]);
        assert_eq!(by_name("events").transport, "sse");
        assert_eq!(by_name("desktop-local").transport, "stdio");
        assert_eq!(by_name("desktop-remote").transport, "http");
    }

    #[test]
    fn cortex_code_writes_explicit_transport_types() {
        let fixture = paths_tests::Fixture::new("cortex-code-transports");
        let path = fixture.home.join(".snowflake/cortex/mcp.json");
        let servers = [
            stdio("local"),
            remote("remote-http", "http"),
            remote("remote-sse", "sse"),
        ];
        write_servers("cortex-code", &servers).unwrap();

        let root = paths_tests::read(&path);
        let written = &root["mcpServers"];
        assert_eq!(written["local"]["type"], "stdio");
        assert_eq!(written["local"]["env"]["TOKEN"], "plain-value");
        for (name, transport) in [("remote-http", "http"), ("remote-sse", "sse")] {
            assert_eq!(written[name]["type"], transport);
            assert_eq!(written[name]["headers"]["Authorization"], "Bearer fixture");
        }
    }

    #[test]
    fn cortex_code_connect_and_disconnect_preserve_unrelated_config() {
        let fixture = paths_tests::Fixture::new("cortex-code-connect");
        let custom_home = fixture.data.dir.join("custom-snowflake");
        let _env = EnvRestore::set("SNOWFLAKE_HOME", &custom_home);
        let path = custom_home.join("cortex/mcp.json");
        let original = serde_json::json!({
            "mcpServers": {
                "local": {"command": "uvx", "args": ["example-mcp"], "enabled": true},
                "remote": {"type": "http", "url": "https://example.com/mcp", "headers": {"X-Mode": "dev"}}
            },
            "preferences": {"enabled": true}
        });
        paths_tests::write(&path, &original);

        install_gateway("cortex-code", None).unwrap();
        let mut connected = paths_tests::read(&path);
        let gateway = connected["mcpServers"]
            .as_object_mut()
            .unwrap()
            .remove(GATEWAY_ENTRY_NAME)
            .unwrap();
        assert_eq!(gateway["type"], "stdio");
        assert_eq!(gateway["env"][crate::brand::CLIENT_ID], "cortex-code");
        assert_eq!(connected, original);

        // Disconnect also preserves user edits made since Connect.
        connected["mcpServers"]["local"]["enabled"] = serde_json::json!(false);
        let mut edited = connected.clone();
        edited["mcpServers"][GATEWAY_ENTRY_NAME] = gateway;
        paths_tests::write(&path, &edited);
        let outcome = uninstall_gateway("cortex-code").unwrap();
        finish_uninstall("cortex-code", &outcome).unwrap();
        assert_eq!(paths_tests::read(&path), connected);
    }

    #[test]
    fn deep_agents_code_reads_its_documented_local_and_remote_examples() {
        let content = r#"{
          "mcpServers": {
            "filesystem": {
              "command": "npx",
              "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
              "env": {"MODE": "dev"}
            },
            "remote-http": {
              "url": "https://api.example.com/mcp",
              "headers": {"Authorization": "Bearer token"}
            },
            "remote-sse": {
              "transport": "sse",
              "url": "https://api.example.com/events",
              "headers": {"X-Mode": "dev"}
            }
          }
        }"#;
        let def = find_def("dcode").unwrap();
        let servers = parse_client_content(def.format, content).unwrap();
        let by_name = |name: &str| servers.iter().find(|server| server.name == name).unwrap();

        let local = by_name("filesystem");
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.command.as_deref(), Some("npx"));
        assert_eq!(
            local.args,
            ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
        );
        assert_eq!(local.env_keys, ["MODE"]);

        let http = by_name("remote-http");
        assert_eq!(http.transport, "http");
        assert_eq!(http.url.as_deref(), Some("https://api.example.com/mcp"));
        assert_eq!(http.env_keys, ["Authorization"]);

        let sse = by_name("remote-sse");
        assert_eq!(sse.transport, "sse");
        assert_eq!(sse.url.as_deref(), Some("https://api.example.com/events"));
        assert_eq!(sse.env_keys, ["X-Mode"]);
    }

    #[test]
    fn nullclaw_reads_native_stdio_and_http_without_exposing_values() {
        let format = find_def("nullclaw").unwrap().format;
        let content = r#"{"mcp_servers":{
            "local":{"command":"uvx","args":["example"],"env":{"MODE":"dev"}},
            "remote":{"transport":"http","url":"https://example.com/mcp","headers":{"Authorization":"Bearer fixture"}},
            "inferred":{"url":"https://example.org/mcp"}
        }}"#;
        let servers = parse_client_content(format, content).unwrap();
        assert_eq!(servers.len(), 3);
        assert_eq!(servers[0].transport, "http");
        assert_eq!(servers[1].transport, "stdio");
        assert_eq!(servers[1].command.as_deref(), Some("uvx"));
        assert_eq!(servers[1].args, ["example"]);
        assert_eq!(servers[1].env_keys, ["MODE"]);
        assert_eq!(servers[2].transport, "http");
        assert_eq!(servers[2].url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(servers[2].env_keys, ["Authorization"]);
        assert!(!serde_json::to_string(&servers)
            .unwrap()
            .contains("Bearer fixture"));
    }

    #[test]
    fn nullclaw_import_only_uses_the_selected_transport() {
        let def = serde_json::json!({
            "transport":"http", "url":"https://example.org/mcp", "headers":{"X-Mode":"dev"},
            "command":"unused", "env":{"IGNORED":"value"}, "type":"sse"
        });
        let http = nullclaw::normalized_server("test", &def).unwrap();
        assert_eq!(
            http,
            serde_json::json!({"url":"https://example.org/mcp", "headers":{"X-Mode":"dev"}})
        );
        let local = nullclaw::normalized_server(
            "test",
            &serde_json::json!({
                "transport":"stdio", "command":"uvx", "url":"https://unused.example.com"
            }),
        )
        .unwrap();
        assert_eq!(local, serde_json::json!({"command":"uvx"}));
    }

    #[test]
    fn nullclaw_import_ignores_inactive_gateway_commands() {
        let fixture = paths_tests::Fixture::new("nullclaw-http-import");
        let path = fixture.home.join(".nullclaw/config.json");
        let root = serde_json::json!({"mcp_servers":{
            "remote":{"transport":"http","url":"https://example.org/mcp",
                "command":"/old/toolport-gateway","headers":{"Authorization":"Bearer fixture"}},
            "local":{"transport":"stdio","command":"/old/toolport-gateway","url":"https://unused.example.org"}
        }});
        paths_tests::write(&path, &root);
        let client = detect_client("nullclaw").unwrap();
        let imported = import_definition(&client, "remote").unwrap().unwrap();
        assert_eq!(imported["headers"]["Authorization"], "Bearer fixture");
        assert!(imported.get("command").is_none());
        assert!(import_definition(&client, "local").unwrap().is_none());
    }

    #[test]
    fn nullclaw_gateway_edits_preserve_http_servers_with_old_commands() {
        let fixture = paths_tests::Fixture::new("nullclaw-http-edit");
        let path = fixture.home.join(".nullclaw/config.json");
        let root = serde_json::json!({"mcp_servers":{
            "inferred":{"url":"https://example.org/mcp","command":"/old/toolport-gateway"},
            "explicit":{"transport":"http","url":"https://example.org/mcp","command":"conduit-gateway","timeout_ms":90000}
        }});
        paths_tests::write(&path, &root);
        install_gateway("nullclaw", None).unwrap();
        let connected = paths_tests::read(&path);
        for name in ["inferred", "explicit"] {
            assert_eq!(connected["mcp_servers"][name], root["mcp_servers"][name]);
        }
        let outcome = uninstall_gateway("nullclaw").unwrap();
        finish_uninstall("nullclaw", &outcome).unwrap();
        assert_eq!(paths_tests::read(&path), root);
    }

    #[test]
    fn nullclaw_migration_reuses_saved_server_with_native_timeout() {
        let fixture = paths_tests::Fixture::new("nullclaw-reuse");
        let path = fixture.home.join(".nullclaw/config.json");
        paths_tests::write(
            &path,
            &serde_json::json!({"mcp_servers":{
                "local":{"command":"node","timeout_ms":90000}
            }}),
        );
        let client = detect_client("nullclaw").unwrap();
        let mut registry = crate::registry::Registry::default();
        let saved =
            crate::registry_controller::server_from_detected(&client.servers[0], "nullclaw");
        let id = registry.add_server(saved);
        let (count, _) =
            crate::registry_controller::import_client_servers_for_migration(&mut registry, &client)
                .unwrap();
        assert_eq!(count, 0);
        assert_eq!(registry.servers[0].id, id);
        assert_eq!(registry.servers[0].request_timeout_ms, Some(90_000));
    }

    #[test]
    fn nullclaw_import_preserves_request_timeouts_and_refuses_unsupported_values() {
        let fixture = paths_tests::Fixture::new("nullclaw-timeout");
        let path = fixture.home.join(".nullclaw/config.json");
        let root = serde_json::json!({"mcp_servers": {
            "local": {"command":"node","timeout_ms":1234},
            "remote": {"url":"https://example.org/mcp","timeout_ms":90000},
            "default": {"command":"node"},
            "zero": {"command":"node","timeout_ms":0},
            "long": {"command":"node","timeout_ms":86400001},
            "invalid": {"command":"node","timeout_ms":"unknown"}
        }});
        paths_tests::write(&path, &root);
        let client = detect_client("nullclaw").unwrap();
        let prepare = |name: &str| {
            let server = client.servers.iter().find(|s| s.name == name).unwrap();
            let definition = import_definition(&client, name).unwrap().unwrap();
            crate::import_credentials::Import::prepare(
                crate::registry_controller::server_from_detected(server, "nullclaw"),
                Some(&definition),
            )
            .map(|import| import.entry.request_timeout_ms)
        };
        assert_eq!(prepare("local").unwrap(), Some(1234));
        assert_eq!(prepare("remote").unwrap(), Some(90000));
        assert_eq!(prepare("default").unwrap(), Some(10000));
        for name in ["zero", "long", "invalid"] {
            assert!(prepare(name).unwrap_err().contains("timeout_ms"));
        }
        assert_eq!(paths_tests::read(&path), root);
        install_gateway("nullclaw", None).unwrap();
        let outcome = uninstall_gateway("nullclaw").unwrap();
        finish_uninstall("nullclaw", &outcome).unwrap();
        assert_eq!(paths_tests::read(&path), root);
    }

    #[test]
    fn nullclaw_writes_round_trip_and_rejects_sse() {
        let fixture = paths_tests::Fixture::new("nullclaw-write");
        let path = fixture.home.join(".nullclaw/config.json");
        let _relative = EnvRestore::set("NULLCLAW_HOME", Path::new("relative"));
        paths_tests::write(&path, &serde_json::json!({"agents":{"defaults":{}}}));
        let mut local = stdio("local");
        local.request_timeout_ms = Some(1234);
        write_servers("nullclaw", &[local, remote("remote", "http")]).unwrap();
        let root = paths_tests::read(&path);
        assert_eq!(root["agents"]["defaults"], serde_json::json!({}));
        assert_eq!(root["mcp_servers"]["local"]["timeout_ms"], 1234);
        assert_eq!(root["mcp_servers"]["local"]["env"]["TOKEN"], "plain-value");
        let http = &root["mcp_servers"]["remote"];
        assert_eq!(http["transport"], "http");
        assert_eq!(http["headers"]["Authorization"], "Bearer fixture");
        assert!(http.get("type").is_none());
        let format = find_def("nullclaw").unwrap().format;
        let servers = parse_client_content(format, &root.to_string()).unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].transport, "stdio");
        assert_eq!(servers[1].transport, "http");
        assert_eq!(
            servers[1].url.as_deref(),
            Some("https://remote.example.com/mcp")
        );
        assert!(write_servers("nullclaw", &[remote("events", "sse")]).is_err());
        assert_eq!(paths_tests::read(&path), root);
    }

    #[test]
    fn nullclaw_connect_and_disconnect_preserve_user_changes_in_custom_home() {
        let fixture = paths_tests::Fixture::new("nullclaw-connect");
        let custom = fixture.data.dir.join("custom-nullclaw");
        let _env = EnvRestore::set("NULLCLAW_HOME", &custom);
        let path = custom.join("config.json");
        let mut original = serde_json::json!({
            "mcp_servers":{"native":{"command":"node","timeout_ms":1234}},
            "agents":{"defaults":{"model":"before"}}
        });
        paths_tests::write(&path, &original);
        let installed = install_gateway("nullclaw", None).unwrap();
        let mut connected = paths_tests::read(&path);
        let gateway = &connected["mcp_servers"][GATEWAY_ENTRY_NAME];
        assert_eq!(gateway["env"][crate::brand::CLIENT_ID], "nullclaw");
        assert_eq!(gateway["timeout_ms"], 600_000);
        assert_eq!(gateway["command"], installed.managed.unwrap().command);
        connected["agents"]["defaults"]["model"] = serde_json::json!("after");
        original["agents"] = connected["agents"].clone();
        paths_tests::write(&path, &connected);
        let outcome = uninstall_gateway("nullclaw").unwrap();
        finish_uninstall("nullclaw", &outcome).unwrap();
        assert_eq!(paths_tests::read(&path), original);
    }

    #[test]
    fn nullclaw_refuses_to_overwrite_invalid_shared_config() {
        assert!(find_def("nullclaw").is_some());
        let fixture = paths_tests::Fixture::new("nullclaw-invalid");
        let path = fixture.home.join(".nullclaw/config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for content in [
            "[]",
            r#"{"mcp_servers":[]}"#,
            r#"{"mcp_servers":{},"mcp_servers":{}}"#,
            r#"{"mcp_servers":{"bad":{"transport":"sse","url":"https://example.org"}}}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(install_gateway("nullclaw", None).is_err());
            assert!(write_servers("nullclaw", &[stdio("local")]).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn tabnine_reads_its_documented_examples() {
        // Shapes from Tabnine's MCP setup page: stdio, Streamable HTTP with
        // `requestInit.headers`, and legacy SSE marked by `transport`.
        let content = r#"{
          "mcpServers": {
            "filesystem": {
              "command": "npx",
              "args": ["-y", "@modelcontextprotocol/server-filesystem", "/Users/me/projects"]
            },
            "remote-api": {
              "url": "https://api.example.com/mcp",
              "requestInit": {
                "headers": {"Authorization": "Bearer token", "Content-Type": "application/json"}
              }
            },
            "legacy": {"url": "https://legacy.example.com/sse", "transport": "sse"}
          }
        }"#;
        let def = find_def("tabnine").unwrap();
        let servers = parse_client_content(def.format, content).unwrap();
        let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(by_name("filesystem").transport, "stdio");
        assert_eq!(by_name("filesystem").command.as_deref(), Some("npx"));
        let remote = by_name("remote-api");
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.url.as_deref(), Some("https://api.example.com/mcp"));
        assert_eq!(remote.env_keys, ["Authorization", "Content-Type"]);
        assert_eq!(by_name("legacy").transport, "sse");
    }

    #[test]
    fn tabnine_connect_and_disconnect_keep_other_servers() {
        let path = temp_path("tabnine-mcp-servers");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"remote-api":{"url":"https://api.example.com/mcp","requestInit":{"headers":{"Authorization":"Bearer token"}}}}}"#,
        )
        .unwrap();
        let def = find_def("tabnine").unwrap();
        let lenient = config_is_whole_app_state("tabnine");
        let entry = sample_gateway(None, "tabnine");

        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers = root["mcpServers"].as_object().unwrap();
        assert!(servers.contains_key(GATEWAY_ENTRY_NAME));
        assert_eq!(
            servers["remote-api"]["requestInit"]["headers"]["Authorization"],
            "Bearer token"
        );

        edit_format(def.format, &path, None, lenient).unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        let servers = root["mcpServers"].as_object().unwrap();
        assert!(!servers.contains_key(GATEWAY_ENTRY_NAME));
        assert_eq!(servers["remote-api"]["url"], "https://api.example.com/mcp");
    }

    #[test]
    fn import_reads_credentials_saved_under_request_init_headers() {
        let fixture = paths_tests::Fixture::new("request-init-import");
        let path = client_config_path("tabnine").unwrap();
        assert!(path.starts_with(&fixture.home));
        paths_tests::write(
            &path,
            &serde_json::json!({"mcpServers":{
                "bearer":{"url":"https://api.example.com/mcp",
                    "requestInit":{"headers":{"Authorization":"Bearer secret"}}},
                "custom":{"url":"https://api.example.com/mcp",
                    "requestInit":{"headers":{"X-Api-Key":"secret"}}}
            }}),
        );
        let client = detect_client("tabnine").unwrap();
        let definition = import_definition(&client, "bearer").unwrap().unwrap();
        assert_eq!(definition["headers"]["Authorization"], "Bearer secret");
        let custom = client.servers.iter().find(|s| s.name == "custom").unwrap();
        let definition = import_definition(&client, "custom").unwrap();
        let import = crate::import_credentials::Import::prepare(
            crate::registry_controller::server_from_detected(custom, "tabnine"),
            definition.as_ref(),
        );
        assert!(import.err().unwrap().contains("custom HTTP headers"));
    }

    #[test]
    fn copilot_xcode_connect_and_disconnect_keep_other_servers() {
        // The local and remote entries MCPRegistryInstallation.swift writes.
        let path = temp_path("copilot-xcode-mcp");
        let original: serde_json::Value = serde_json::json!({"servers": {
            "local-tools": {
                "type": "stdio", "command": "npx", "args": ["-y", "server@1.0.0"], "env": {"API_KEY": "secret"}
            },
            "remote-docs": {
                "type": "http", "url": "https://api.example.com/mcp",
                "requestInit": {"headers": {"Authorization": "Bearer secret"}}
            }
        }});
        std::fs::write(&path, original.to_string()).unwrap();
        let def = find_def("copilot-xcode").unwrap();
        let lenient = config_is_whole_app_state("copilot-xcode");
        let read = || std::fs::read_to_string(&path).unwrap();

        let servers = parse_client_content(def.format, &read()).unwrap();
        let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(by_name("local-tools").transport, "stdio");
        assert_eq!(by_name("local-tools").env_keys, ["API_KEY"]);
        assert_eq!(by_name("remote-docs").transport, "http");
        assert_eq!(by_name("remote-docs").env_keys, ["Authorization"]);

        let entry = sample_gateway(None, "copilot-xcode");
        edit_format(def.format, &path, Some(&entry), lenient).unwrap();
        let root: serde_json::Value = serde_json::from_str(&read()).unwrap();
        assert_eq!(root["servers"][GATEWAY_ENTRY_NAME]["type"], "stdio");
        for name in ["local-tools", "remote-docs"] {
            assert_eq!(root["servers"][name], original["servers"][name]);
        }

        edit_format(def.format, &path, None, lenient).unwrap();
        let root: serde_json::Value = serde_json::from_str(&read()).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(root, original);
    }

    #[test]
    fn vscode_insiders_reads_its_documented_examples() {
        let content = r#"// VS Code Insiders MCP servers
{
  "servers": {
    "local-tools": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"]
    },
    "remote-docs": {
      "type": "http",
      "url": "https://api.example.com/mcp",
      "headers": {"Authorization": "Bearer secret"}
    }
  }
}"#;
        let def = find_def("vscode-insiders").unwrap();
        let servers = parse_client_content(def.format, content).unwrap();
        let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(by_name("local-tools").transport, "stdio");
        assert_eq!(by_name("local-tools").command.as_deref(), Some("npx"));
        let remote = by_name("remote-docs");
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.url.as_deref(), Some("https://api.example.com/mcp"));
        assert_eq!(remote.env_keys, ["Authorization"]);
    }

    #[test]
    fn vscode_insiders_connect_and_disconnect_preserve_jsonc_and_other_servers() {
        let _data = crate::registry::DataDirTestEnv::new("vscode-insiders-jsonc");
        let path = temp_path("vscode-insiders-mcp-jsonc");
        std::fs::write(
            &path,
            r#"// Keep this JSONC comment
{
  "servers": {
    "native": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "x"]
    }
  }
}
"#,
        )
        .unwrap();
        let def = find_def("vscode-insiders").unwrap();
        let lenient = config_is_whole_app_state("vscode-insiders");
        let entry = sample_gateway(None, "vscode-insiders");

        mutation::run("vscode-insiders", &path, def.format, || {
            edit_format(def.format, &path, Some(&entry), lenient)
        })
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("// Keep this JSONC comment"),
            "{connected}"
        );
        let parsed = parse_client_content(def.format, &connected).unwrap();
        assert!(parsed.iter().any(|s| s.name == GATEWAY_ENTRY_NAME));
        assert!(parsed.iter().any(|s| s.name == "native"));

        mutation::run("vscode-insiders", &path, def.format, || {
            edit_format(def.format, &path, None, lenient)
        })
        .unwrap();
        let disconnected = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(
            disconnected.contains("// Keep this JSONC comment"),
            "{disconnected}"
        );
        let parsed = parse_client_content(def.format, &disconnected).unwrap();
        assert!(!parsed.iter().any(|s| s.name == GATEWAY_ENTRY_NAME));
        assert!(parsed.iter().any(|s| s.name == "native"));
    }

    #[test]
    fn kimi_code_config_path_is_under_home_data_root() {
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let path =
                resolve_client_config_path("kimi-code", &home, platform).expect("kimi-code path");
            assert_eq!(
                path,
                home.join(".kimi-code").join("mcp.json"),
                "kimi-code path on {platform:?}"
            );
        }
    }

    #[test]
    fn kimi_code_path_honors_kimi_code_home_override() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("toolport-kimi-home-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _restore = EnvRestore::set("KIMI_CODE_HOME", &root);
        let resolved = kimi_code_path().expect("kimi-code path with override");
        assert_eq!(resolved, root.join("mcp.json"));
        drop(_restore);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn codex_path_and_rules_honor_an_absolute_codex_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("toolport-codex-home-{}", std::process::id()));
        let _restore = EnvRestore::set("CODEX_HOME", &root);
        assert_eq!(codex_path(), Some(root.join("config.toml")));
        let rules =
            client_rules_target("codex", crate::instructions::Scope::Team).expect("codex rules");
        assert_eq!(rules.path, root.join("AGENTS.md"));
        assert_eq!(
            rules.blocked_if_present,
            Some(root.join("AGENTS.override.md"))
        );
    }

    #[test]
    fn gemini_cli_path_and_rules_honor_an_absolute_gemini_cli_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::env::temp_dir().join(format!("toolport-gemini-cli-home-{}", std::process::id()));
        let _restore = EnvRestore::set("GEMINI_CLI_HOME", &root);
        assert_eq!(
            gemini_cli_path(),
            Some(root.join(".gemini").join("settings.json"))
        );
        let rules = client_rules_target("gemini-cli", crate::instructions::Scope::Team)
            .expect("gemini rules");
        assert_eq!(rules.path, root.join(".gemini").join("GEMINI.md"));
        // Antigravity is a different product; GEMINI_CLI_HOME must not move it.
        let home = home().expect("home");
        let antigravity = resolve_rules_target(
            "antigravity",
            &home,
            Platform::current(),
            crate::instructions::Scope::Team,
        )
        .expect("antigravity rules");
        assert_eq!(antigravity.path, home.join(".gemini").join("GEMINI.md"));
    }

    #[test]
    fn grok_path_honors_an_absolute_grok_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("toolport-grok-home-{}", std::process::id()));
        let _restore = EnvRestore::set("GROK_HOME", &root);
        assert_eq!(grok_path(), Some(root.join("config.toml")));
    }

    #[test]
    fn qwen_code_path_honors_an_absolute_qwen_home() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("toolport-qwen-home-{}", std::process::id()));
        let _restore = EnvRestore::set("QWEN_HOME", &root);
        assert_eq!(qwen_code_path(), Some(root.join("settings.json")));
    }

    #[test]
    fn kimi_json_parses_sse_transport_hint_and_bearer_env_var() {
        let content = r#"{
            "mcpServers": {
                "filesystem": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
                },
                "context7": {
                    "url": "https://mcp.context7.com/mcp",
                    "headers": { "CONTEXT7_API_KEY": "your-key" }
                },
                "legacy-events": {
                    "transport": "sse",
                    "url": "https://mcp.example.com/sse"
                },
                "authed": {
                    "url": "https://mcp.example.com/mcp",
                    "bearerTokenEnvVar": "MY_MCP_TOKEN"
                }
            }
        }"#;
        let servers = parse_json(content, "mcpServers").unwrap();
        assert_eq!(servers.len(), 4);

        let filesystem = servers.iter().find(|s| s.name == "filesystem").unwrap();
        assert_eq!(filesystem.transport, "stdio");
        assert_eq!(filesystem.command.as_deref(), Some("npx"));

        let http = servers.iter().find(|s| s.name == "context7").unwrap();
        assert_eq!(http.transport, "http");
        assert_eq!(http.env_keys, vec!["CONTEXT7_API_KEY".to_string()]);

        let sse = servers.iter().find(|s| s.name == "legacy-events").unwrap();
        assert_eq!(sse.transport, "sse");
        assert_eq!(sse.url.as_deref(), Some("https://mcp.example.com/sse"));

        let authed = servers.iter().find(|s| s.name == "authed").unwrap();
        assert_eq!(authed.transport, "http");
        assert_eq!(authed.env_keys, vec!["MY_MCP_TOKEN".to_string()]);
    }

    #[test]
    fn kimi_write_round_trips_stdio_http_and_sse() {
        let path = temp_path("kimi-mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"existing":{"command":"node","args":["server.js"],"env":{"TOKEN":"keep"}}}}"#,
        )
        .unwrap();

        // Value-less env keys model Kimi's bearerTokenEnvVar import path; they are
        // vaulted for remote::first_vaulted_secret, but entry_to_json drops them and
        // entry_to_kimi_json never rewrites bearerTokenEnvVar — pin that asymmetry.
        let mut bearer_remote = remote("bearer-remote", "http");
        bearer_remote.env = vec![EnvVar {
            key: "MY_MCP_TOKEN".to_string(),
            value: None,
            secret: true,
            unknown_fields: Default::default(),
        }];

        let servers = vec![
            stdio("filesystem"),
            remote("remote-http", "http"),
            remote("remote-sse", "sse"),
            bearer_remote,
        ];
        write_kimi_json(&path, &servers).unwrap();

        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["mcpServers"].get("existing").is_none());

        let http = &root["mcpServers"]["remote-http"];
        assert_eq!(http["url"], "https://remote-http.example.com/mcp");
        assert!(http.get("type").is_none());
        assert!(http.get("transport").is_none());
        assert_eq!(http["headers"]["Authorization"], "Bearer fixture");

        let sse = &root["mcpServers"]["remote-sse"];
        assert_eq!(sse["url"], "https://remote-sse.example.com/mcp");
        assert_eq!(sse["transport"], "sse");
        assert!(sse.get("type").is_none());
        assert_eq!(sse["headers"]["Authorization"], "Bearer fixture");

        let bearer = &root["mcpServers"]["bearer-remote"];
        assert_eq!(bearer["url"], "https://bearer-remote.example.com/mcp");
        assert!(bearer.get("bearerTokenEnvVar").is_none());
        assert!(bearer.get("headers").is_none());
        assert!(bearer.get("env").is_none());

        let parsed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(
            parsed
                .iter()
                .find(|s| s.name == "filesystem")
                .unwrap()
                .transport,
            "stdio"
        );
        assert_eq!(
            parsed
                .iter()
                .find(|s| s.name == "remote-http")
                .unwrap()
                .transport,
            "http"
        );
        assert_eq!(
            parsed
                .iter()
                .find(|s| s.name == "remote-sse")
                .unwrap()
                .transport,
            "sse"
        );
        assert!(parsed
            .iter()
            .find(|s| s.name == "bearer-remote")
            .unwrap()
            .env_keys
            .is_empty());

        // Gateway install preserves existing servers and uses the standard stdio shape.
        {
            let _e = sample_gateway(None, "kimi-code");
            edit_json_gateway(&path, "mcpServers", Some(&_e), true)
        }
        .unwrap();
        let installed = parse_json(&std::fs::read_to_string(&path).unwrap(), "mcpServers").unwrap();
        assert!(installed.iter().any(|s| s.name == "filesystem"));
        assert!(installed.iter().any(|s| s.name == GATEWAY_ENTRY_NAME));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn goose_yaml_round_trip_preserves_config() {
        let path = temp_path("goose.yaml");
        // A real config.yaml has model settings AND extensions; touch neither but ours.
        std::fs::write(
            &path,
            "GOOSE_MODEL: gpt-4o\nextensions:\n  fetch:\n    enabled: true\n    type: stdio\n    name: fetch\n    cmd: uvx\n    args:\n      - mcp-server-fetch\n    envs: {}\n    timeout: 300\n",
        )
        .unwrap();

        // Parse reads the existing extension as a stdio server.
        let parsed = parse_yaml_extensions(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "fetch");
        assert_eq!(parsed[0].command.as_deref(), Some("uvx"));
        assert_eq!(parsed[0].transport, "stdio");

        // Installing the gateway preserves the model key and the existing extension.
        {
            let _e = sample_gateway(None, "goose");
            edit_yaml_gateway(&path, Some(&_e))
        }
        .unwrap();
        let v: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v.get("GOOSE_MODEL").and_then(|x| x.as_str()),
            Some("gpt-4o")
        );
        let exts = v.get("extensions").and_then(|x| x.as_mapping()).unwrap();
        assert!(exts.get("fetch").is_some());
        let gateway = exts
            .get(GATEWAY_ENTRY_NAME)
            .and_then(|x| x.as_mapping())
            .unwrap();
        assert_eq!(gateway.get("type").and_then(|x| x.as_str()), Some("stdio"));
        assert_eq!(gateway.get("enabled").and_then(|x| x.as_bool()), Some(true));
        assert!(gateway.get("cmd").and_then(|x| x.as_str()).is_some());

        // Uninstall removes only the gateway entry.
        edit_yaml_gateway(&path, None).unwrap();
        let after: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let exts2 = after
            .get("extensions")
            .and_then(|x| x.as_mapping())
            .unwrap();
        assert!(exts2.get(GATEWAY_ENTRY_NAME).is_none());
        assert!(exts2.get("fetch").is_some());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn goose_yaml_edit_never_wipes_unparseable() {
        let path = temp_path("goose-bad.yaml");
        let garbage = "key: value\n  - [unbalanced flow sequence\n:::not valid";
        std::fs::write(&path, garbage).unwrap();
        // A parse failure must error, never replace config.yaml (it holds model config).
        assert!({
            let _e = sample_gateway(None, "goose");
            edit_yaml_gateway(&path, Some(&_e))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn goose_inventory_write_preserves_non_mcp_extensions() {
        let path = temp_path("goose-preserve-builtins.yaml");
        std::fs::write(
            &path,
            "GOOSE_MODEL: gpt-4o\nextensions:\n  developer:\n    type: builtin\n    enabled: true\n  platform-tools:\n    type: platform\n    cmd: internal\n  future-shape:\n    enabled: true\n  fetch:\n    type: stdio\n    cmd: uvx\n    args: [mcp-server-fetch]\n",
        )
        .unwrap();

        let gateway = sample_gateway(None, "goose");
        write_yaml_extensions(&path, &[gateway]).unwrap();

        let root: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["GOOSE_MODEL"].as_str(), Some("gpt-4o"));
        let extensions = root["extensions"].as_mapping().unwrap();
        assert!(extensions.get("developer").is_some());
        assert!(extensions.get("platform-tools").is_some());
        assert!(extensions.get("future-shape").is_some());
        assert!(extensions.get("fetch").is_none());
        assert!(extensions.get(GATEWAY_ENTRY_NAME).is_some());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn goose_is_registered_as_yaml_extensions() {
        let d = defs().into_iter().find(|d| d.id == "goose").unwrap();
        assert!(matches!(d.format, Format::YamlExtensions));
        assert!((d.path)().is_some());
    }

    #[test]
    fn omp_is_registered_as_json_mcp_servers() {
        let d = defs().into_iter().find(|d| d.id == "omp").unwrap();
        assert!(matches!(d.format, Format::JsonMcpServers));
        assert!((d.path)().is_some());
    }

    #[test]
    fn continue_yaml_parses_stdio_server() {
        let content = "mcpServers:\n  - name: fetch\n    command: uvx\n    args:\n      - mcp-server-fetch\n    env:\n      TOKEN: abc123\n";

        let parsed = parse_continue_yaml_servers(content).unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "fetch");
        assert_eq!(parsed[0].command.as_deref(), Some("uvx"));
        assert_eq!(parsed[0].transport, "stdio");
        assert_eq!(parsed[0].args, vec!["mcp-server-fetch"]);
        assert_eq!(parsed[0].env_keys, vec!["TOKEN".to_string()]);
    }

    #[test]
    fn continue_yaml_parses_remote_server() {
        let content = "mcpServers:\n  - name: remote-http\n    type: streamable-http\n    url: https://example.com/mcp\n  - name: remote-sse\n    type: sse\n    url: https://example.com/events\n";

        let parsed = parse_continue_yaml_servers(content).unwrap();

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "remote-http");
        assert_eq!(parsed[0].transport, "http");
        assert_eq!(parsed[0].url.as_deref(), Some("https://example.com/mcp"));
        assert!(parsed[0].command.is_none());
        assert_eq!(parsed[1].name, "remote-sse");
        assert_eq!(parsed[1].transport, "sse");
        assert_eq!(parsed[1].url.as_deref(), Some("https://example.com/events"));
        assert!(parsed[1].command.is_none());
    }

    #[test]
    fn continue_yaml_parses_request_options_headers() {
        // Continue's remote auth contract (not top-level env / headers).
        let content = "mcpServers:\n  - name: secured\n    type: streamable-http\n    url: https://example.com/mcp\n    requestOptions:\n      headers:\n        Authorization: Bearer remote-tok\n        TOOLPORT_CLIENT_ID: continue\n";

        let parsed = parse_continue_yaml_servers(content).unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "secured");
        assert_eq!(
            parsed[0].env_keys,
            vec![
                "Authorization".to_string(),
                "TOOLPORT_CLIENT_ID".to_string()
            ]
        );
    }

    #[test]
    fn continue_yaml_malformed_entry_returns_error() {
        let content = "mcpServers:\n  - name: fetch\n    command: uvx\n  - not-a-mapping\n";

        let err = parse_continue_yaml_servers(content).unwrap_err();

        assert!(
            err.contains("mcpServers[1]"),
            "error should identify the malformed entry: {err}"
        );
        assert!(err.contains("malformed 'mcpServers' entry"));
    }

    #[test]
    fn continue_yaml_round_trip_preserves_config() {
        let path = temp_path("continue.yaml");
        std::fs::write(
            &path,
            "models:\n  - title: GPT-4o\n    provider: openai\n    model: gpt-4o\nrules:\n  - Keep responses concise\nmcpServers:\n  - name: old-server\n    command: old-command\n",
        )
        .unwrap();

        let servers = vec![
            stdio("filesystem"),
            stdio("github"),
            remote("remote", "http"),
            remote("remote-sse", "sse"),
        ];
        write_continue_yaml_servers(&path, &servers).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let parsed = parse_continue_yaml_servers(&content).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].name, "filesystem");
        assert_eq!(parsed[0].command.as_deref(), Some("npx"));
        assert_eq!(
            parsed[0].args,
            vec!["-y", "@modelcontextprotocol/server-filesystem"]
        );
        assert_eq!(parsed[0].env_keys, vec!["TOKEN".to_string()]);
        assert_eq!(parsed[1].name, "github");
        assert_eq!(parsed[2].name, "remote");
        assert_eq!(parsed[2].transport, "http");
        assert_eq!(
            parsed[2].url.as_deref(),
            Some("https://remote.example.com/mcp")
        );
        assert!(parsed[2].command.is_none());
        assert_eq!(parsed[2].env_keys, vec!["Authorization".to_string()]);
        assert_eq!(parsed[3].name, "remote-sse");
        assert_eq!(parsed[3].transport, "sse");
        assert_eq!(
            parsed[3].url.as_deref(),
            Some("https://remote-sse.example.com/mcp")
        );
        assert!(parsed[3].command.is_none());

        let root: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert_eq!(
            root.get("models")
                .and_then(|models| models.as_sequence())
                .and_then(|models| models.first())
                .and_then(|model| model.get("title"))
                .and_then(|title| title.as_str()),
            Some("GPT-4o")
        );
        assert_eq!(
            root.get("rules")
                .and_then(|rules| rules.as_sequence())
                .and_then(|rules| rules.first())
                .and_then(|rule| rule.as_str()),
            Some("Keep responses concise")
        );
        assert!(content.contains("plain-value"));
        // Remote credentials must be under requestOptions.headers (Continue wire contract).
        let remotes: Vec<_> = root
            .get("mcpServers")
            .and_then(|v| v.as_sequence())
            .into_iter()
            .flatten()
            .filter(|s| s.get("url").is_some())
            .collect();
        assert_eq!(remotes.len(), 2);
        for remote in remotes {
            assert_eq!(
                remote
                    .get("requestOptions")
                    .and_then(|ro| ro.get("headers"))
                    .and_then(|h| h.get("Authorization"))
                    .and_then(|v| v.as_str()),
                Some("Bearer fixture"),
                "remote Continue entry must use requestOptions.headers: {content}"
            );
            assert!(
                remote.get("env").is_none(),
                "remote Continue entry must not use env: {content}"
            );
        }

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn continue_yaml_write_never_wipes_unparseable() {
        let path = temp_path("continue-bad.yaml");
        let garbage = "models:\n  - title: GPT-4o\nmcpServers: [unbalanced\n";
        std::fs::write(&path, garbage).unwrap();

        assert!(write_continue_yaml_servers(&path, &[stdio("github")]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn continue_is_registered_as_yaml_mcp_servers_list() {
        let d = defs().into_iter().find(|d| d.id == "continue").unwrap();
        assert!(matches!(d.format, Format::YamlMcpServersList));
        assert!((d.path)().is_some());
    }

    #[test]
    fn hermes_yaml_round_trip_preserves_config() {
        let path = temp_path("hermes.yaml");
        // A real config.yaml has model settings AND mcp_servers; touch neither but ours.
        std::fs::write(
            &path,
            "model:\n  default: gpt-4o\nmcp_servers:\n  zread:\n    connect_timeout: 30\n    headers:\n      Authorization: Bearer token\n    timeout: 120\n    url: https://mcp.example.com/mcp\n",
        )
        .unwrap();

        // Parse reads the existing server as an HTTP server.
        let parsed = parse_hermes_yaml_servers(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "zread");
        assert_eq!(
            parsed[0].url.as_deref(),
            Some("https://mcp.example.com/mcp")
        );
        assert_eq!(parsed[0].transport, "http");
        assert_eq!(parsed[0].env_keys, vec!["Authorization".to_string()]);

        // Installing the gateway preserves the model key and the existing server.
        {
            let _e = sample_gateway(None, "hermes");
            edit_hermes_yaml_gateway(&path, Some(&_e))
        }
        .unwrap();
        let v: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v.get("model")
                .and_then(|m| m.get("default"))
                .and_then(|x| x.as_str()),
            Some("gpt-4o")
        );
        let servers = v.get("mcp_servers").and_then(|x| x.as_mapping()).unwrap();
        assert!(servers.get("zread").is_some());
        let gateway = servers
            .get(GATEWAY_ENTRY_NAME)
            .and_then(|x| x.as_mapping())
            .unwrap();
        assert!(gateway.get("command").and_then(|x| x.as_str()).is_some());

        // Uninstall removes only the gateway entry.
        edit_hermes_yaml_gateway(&path, None).unwrap();
        let after: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers2 = after
            .get("mcp_servers")
            .and_then(|x| x.as_mapping())
            .unwrap();
        assert!(servers2.get(GATEWAY_ENTRY_NAME).is_none());
        assert!(servers2.get("zread").is_some());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn hermes_yaml_edit_never_wipes_unparseable() {
        let path = temp_path("hermes-bad.yaml");
        let garbage = "key: value\n  - [unbalanced flow sequence\n:::not valid";
        std::fs::write(&path, garbage).unwrap();
        // A parse failure must error, never replace config.yaml (it holds model config).
        assert!({
            let _e = sample_gateway(None, "hermes");
            edit_hermes_yaml_gateway(&path, Some(&_e))
        }
        .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), garbage);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn hermes_mcp_servers_mut_recovers_from_non_mapping() {
        // If mcp_servers is a scalar (corrupt but parseable YAML), the helper
        // must replace it with an empty map instead of panicking.
        let mut root: serde_yaml::Value = serde_yaml::from_str("mcp_servers: oops").unwrap();
        let m = hermes_mcp_servers_mut(&mut root);
        assert!(m.is_empty());
        // After inserting a gateway, the key is a proper mapping.
        m.insert(
            serde_yaml::Value::String("conduit".into()),
            serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        );
        let back: serde_yaml::Value =
            serde_yaml::from_str(&serde_yaml::to_string(&root).unwrap()).unwrap();
        assert!(back.get("mcp_servers").unwrap().is_mapping());
    }

    #[test]
    fn hermes_is_registered_as_yaml_mcp_servers() {
        let d = defs().into_iter().find(|d| d.id == "hermes").unwrap();
        assert!(matches!(d.format, Format::YamlMcpServers));
        assert!((d.path)().is_some());
    }

    /// SBS-884: Goose Connect/uninstall pretty-printed `config.yaml` and dropped
    /// `#` comments plus `&anchor` definitions sitting outside `extensions`.
    #[test]
    fn goose_yaml_connect_and_uninstall_preserve_comments_and_anchors() {
        let path = temp_path("goose-comments-anchors.yaml");
        std::fs::write(
            &path,
            r#"# Goose config
GOOSE_MODEL: gpt-4o
defaults: &anchor
  timeout: 300
  enabled: true
extensions:
  developer:
    type: builtin
    enabled: true
  fetch:
    type: stdio
    cmd: uvx
    args: [mcp-server-fetch]
"#,
        )
        .unwrap();

        {
            let entry = sample_gateway(None, "goose");
            edit_yaml_gateway(&path, Some(&entry))
        }
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("# Goose config"),
            "hash comment must survive Connect: {connected}"
        );
        assert!(
            connected.contains("&anchor"),
            "anchor outside extensions must survive Connect: {connected}"
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&connected).unwrap();
        assert_eq!(v["GOOSE_MODEL"].as_str(), Some("gpt-4o"));
        assert!(v["extensions"].get(GATEWAY_ENTRY_NAME).is_some());
        assert!(v["extensions"].get("fetch").is_some());
        assert!(v["extensions"].get("developer").is_some());

        edit_yaml_gateway(&path, None).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Goose config"),
            "hash comment must survive uninstall: {after}"
        );
        assert!(
            after.contains("&anchor"),
            "anchor must survive uninstall: {after}"
        );
        let after_v: serde_yaml::Value = serde_yaml::from_str(&after).unwrap();
        assert!(after_v["extensions"].get(GATEWAY_ENTRY_NAME).is_none());
        assert!(after_v["extensions"].get("fetch").is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884: inventory write must not pretty-print the whole Goose file.
    #[test]
    fn goose_yaml_write_preserves_comments_and_anchors() {
        let path = temp_path("goose-write-comments.yaml");
        std::fs::write(
            &path,
            "# keep this comment\ndefaults: &anchor\n  timeout: 300\nGOOSE_MODEL: gpt-4o\nextensions:\n  developer:\n    type: builtin\n    enabled: true\n",
        )
        .unwrap();
        write_yaml_extensions(&path, &[sample_gateway(None, "goose")]).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("# keep this comment"),
            "comment must survive write_yaml_extensions: {content}"
        );
        assert!(
            content.contains("&anchor"),
            "anchor must survive write_yaml_extensions: {content}"
        );
        let root: serde_yaml::Value = serde_yaml::from_str(&content).unwrap();
        assert!(root["extensions"].get("developer").is_some());
        assert!(root["extensions"].get(GATEWAY_ENTRY_NAME).is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884: Hermes Connect/uninstall must keep `#` comments and `&anchor`
    /// outside `mcp_servers`.
    #[test]
    fn hermes_yaml_connect_and_uninstall_preserve_comments_and_anchors() {
        let path = temp_path("hermes-comments-anchors.yaml");
        std::fs::write(
            &path,
            r#"# Hermes config
model:
  default: gpt-4o
shared_headers: &anchor
  Authorization: Bearer token
mcp_servers:
  zread:
    url: https://mcp.example.com/mcp
    timeout: 120
"#,
        )
        .unwrap();

        {
            let entry = sample_gateway(None, "hermes");
            edit_hermes_yaml_gateway(&path, Some(&entry))
        }
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("# Hermes config"),
            "hash comment must survive Connect: {connected}"
        );
        assert!(
            connected.contains("&anchor"),
            "anchor outside mcp_servers must survive Connect: {connected}"
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&connected).unwrap();
        assert_eq!(v["model"]["default"].as_str(), Some("gpt-4o"));
        assert!(v["mcp_servers"].get(GATEWAY_ENTRY_NAME).is_some());
        assert!(v["mcp_servers"].get("zread").is_some());

        edit_hermes_yaml_gateway(&path, None).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Hermes config"),
            "hash comment must survive uninstall: {after}"
        );
        assert!(
            after.contains("&anchor"),
            "anchor must survive uninstall: {after}"
        );
        let after_v: serde_yaml::Value = serde_yaml::from_str(&after).unwrap();
        assert!(after_v["mcp_servers"].get(GATEWAY_ENTRY_NAME).is_none());
        assert!(after_v["mcp_servers"].get("zread").is_some());
        std::fs::remove_file(&path).ok();
    }

    /// SBS-884: Continue Connect/uninstall must keep `#` comments and `&anchor`
    /// outside the `mcpServers` list (column-0 sequence items stay in that node).
    #[test]
    fn continue_yaml_connect_and_uninstall_preserve_comments_and_anchors() {
        let path = temp_path("continue-comments-anchors.yaml");
        std::fs::write(
            &path,
            r#"# Continue config
models:
  - title: GPT-4o
shared: &anchor
  env:
    TOKEN: abc
mcpServers:
- name: fetch
  command: uvx
rules:
  - Keep responses concise
"#,
        )
        .unwrap();

        {
            let entry = sample_gateway(None, "continue");
            edit_continue_yaml_gateway(&path, Some(&entry))
        }
        .unwrap();
        let connected = std::fs::read_to_string(&path).unwrap();
        assert!(
            connected.contains("# Continue config"),
            "hash comment must survive Connect: {connected}"
        );
        assert!(
            connected.contains("&anchor"),
            "anchor outside mcpServers must survive Connect: {connected}"
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&connected).unwrap();
        let servers = v["mcpServers"].as_sequence().unwrap();
        assert!(servers
            .iter()
            .any(|s| s.get("name").and_then(|n| n.as_str()) == Some(GATEWAY_ENTRY_NAME)));
        assert!(servers
            .iter()
            .any(|s| s.get("name").and_then(|n| n.as_str()) == Some("fetch")));
        assert_eq!(v["models"][0]["title"].as_str(), Some("GPT-4o"));

        edit_continue_yaml_gateway(&path, None).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Continue config"),
            "hash comment must survive uninstall: {after}"
        );
        assert!(
            after.contains("&anchor"),
            "anchor must survive uninstall: {after}"
        );
        let after_v: serde_yaml::Value = serde_yaml::from_str(&after).unwrap();
        let servers = after_v["mcpServers"].as_sequence().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"].as_str(), Some("fetch"));
        std::fs::remove_file(&path).ok();
    }

    fn mock_home(platform: Platform) -> PathBuf {
        match platform {
            Platform::Windows => PathBuf::from(r"C:\Users\alice"),
            Platform::MacOs => PathBuf::from("/Users/alice"),
            Platform::Linux => PathBuf::from("/home/alice"),
        }
    }

    /// Team-scope resolution, the default for these path tests.
    fn team_rules_target(
        client_id: &str,
        home: &Path,
        platform: Platform,
    ) -> Option<crate::instructions::Target> {
        resolve_rules_target(client_id, home, platform, crate::instructions::Scope::Team)
    }

    #[test]
    fn rules_target_claude_code_is_owned_file_all_platforms() {
        use crate::instructions::Strategy;
        for p in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            let t = team_rules_target("claude-code", &mock_home(p), p).expect("supported");
            assert_eq!(t.strategy, Strategy::OwnedFile);
            assert!(
                t.path
                    .ends_with(PathBuf::from("rules").join("toolport-team-rules.md")),
                "unexpected claude-code rules path on {p:?}: {:?}",
                t.path
            );
            assert!(t.path.to_string_lossy().contains(".claude"));
        }
    }

    #[test]
    fn rules_target_codex_is_sentinel_and_flags_override() {
        use crate::instructions::Strategy;
        let home = mock_home(Platform::MacOs);
        let t = team_rules_target("codex", &home, Platform::MacOs).expect("supported");
        assert_eq!(t.strategy, Strategy::SentinelBlock);
        assert!(t.path.ends_with(PathBuf::from(".codex").join("AGENTS.md")));
        assert_eq!(
            t.blocked_if_present,
            Some(home.join(".codex").join("AGENTS.override.md")),
            "Codex AGENTS.override.md must shadow AGENTS.md"
        );
    }

    #[test]
    fn rules_target_windsurf_carries_hard_cap() {
        let t = team_rules_target("windsurf", &mock_home(Platform::Linux), Platform::Linux)
            .expect("supported");
        assert_eq!(t.char_cap, Some(6000));
    }

    #[test]
    fn rules_target_devin_cli_matches_user_config_directory() {
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let rules = team_rules_target("devin-cli", &home, platform).expect("supported");
            let config = resolve_client_config_path("devin-cli", &home, platform).unwrap();
            assert_eq!(rules.path.parent(), config.parent(), "{platform:?}");
            assert!(rules.path.ends_with("AGENTS.md"));
        }
    }

    #[test]
    fn rules_target_zed_is_platform_specific() {
        let win = team_rules_target("zed", &mock_home(Platform::Windows), Platform::Windows)
            .expect("supported");
        assert!(win.path.to_string_lossy().contains("Zed"));
        let mac = team_rules_target("zed", &mock_home(Platform::MacOs), Platform::MacOs)
            .expect("supported");
        assert!(mac
            .path
            .ends_with(PathBuf::from(".config").join("zed").join("AGENTS.md")));
    }

    #[test]
    fn rules_target_goose_matches_config_directory() {
        // Rules sit beside config.yaml so the two path families cannot drift
        // (SBS-899). Windows uses the etcetera config dir; macOS/Linux stay on
        // Goose's documented ~/.config/goose (macOS config in Toolport is
        // Application Support — a pre-existing split, listed in the PR).
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let rules = team_rules_target("goose", &home, platform).expect("supported");
            let config =
                resolve_client_config_path("goose", &home, platform).expect("goose config");
            match platform {
                Platform::Windows => {
                    assert_eq!(
                        rules.path,
                        home.join("AppData")
                            .join("Roaming")
                            .join("Block")
                            .join("goose")
                            .join("config")
                            .join(".goosehints")
                    );
                    assert_eq!(rules.path.parent(), config.parent());
                }
                Platform::MacOs | Platform::Linux => {
                    assert_eq!(
                        rules.path,
                        home.join(".config").join("goose").join(".goosehints")
                    );
                }
            }
        }
    }

    #[test]
    fn rules_target_unsupported_clients_return_none() {
        // Cursor/Warp store globals in UI/cloud; chat/identity apps have no global rules file
        // we manage. Continue has no global rules FILE either: `.continue/rules/` is
        // workspace-local, and its user-level rules are a `rules:` array inside
        // `~/.continue/config.yaml` whose entries are hub refs or `file://` paths. That fits
        // neither strategy here - it is a YAML list in the same file we already write MCP config
        // into, not a markdown file we can own or bracket with sentinels. With
        // `continuedev/continue` archived read-only in June 2026, a third strategy for one dead
        // client is not worth building. It stays a detected MCP client for pinned builds and forks.
        for id in [
            "cursor",
            "warp",
            "continue",
            "claude-desktop",
            "lm-studio",
            "jan",
            "hermes",
        ] {
            assert!(
                team_rules_target(id, &mock_home(Platform::MacOs), Platform::MacOs).is_none(),
                "{id} should have no managed rules target"
            );
        }
    }

    #[test]
    fn rules_target_transitive_clients_share_the_covering_file() {
        // A standalone Antigravity / VS Code install must still be covered: each resolves to the
        // same file as the client whose format it reads, and `apply_instructions` de-dupes the
        // shared path so it's written once when both are installed.
        let home = mock_home(Platform::MacOs);
        let p = Platform::MacOs;
        assert_eq!(
            team_rules_target("antigravity", &home, p),
            team_rules_target("gemini-cli", &home, p),
            "Antigravity shares Gemini's GEMINI.md"
        );
        assert_eq!(
            team_rules_target("vscode", &home, p),
            team_rules_target("claude-code", &home, p),
            "VS Code Copilot shares Claude Code's rules file"
        );
    }

    /// Serializes tests that read or mutate the process-global XDG env vars. Rust
    /// runs tests in parallel, so without this the test that sets `XDG_CONFIG_HOME`
    /// could change `dirs::config_dir()` mid-flight under a test that reads it,
    /// which is exactly what made `client_config_paths_match_current_platform`
    /// flake on CI. Lives on the module (see [`super::env_test_lock`]) so tests in
    /// other modules that set the same keys take the SAME lock.
    use super::ENV_TEST_LOCK as ENV_LOCK;

    #[test]
    fn amp_is_registered() {
        let definition = defs().into_iter().find(|def| def.id == "amp").unwrap();
        assert_eq!(definition.name, "Amp");
        assert!(matches!(definition.format, Format::JsonAmpMcpServers));
        assert!(!definition.uses_connectors);
        assert!(definition.plugin_scan.is_none());
        assert!((definition.path)().is_some());
        assert!(config_is_whole_app_state("amp"));
    }

    #[test]
    fn amp_default_config_paths_match_each_platform() {
        for platform in Platform::ALL {
            let home = mock_home(platform);
            let expected = home.join(".config").join("amp").join("settings.json");
            assert_eq!(
                resolve_client_config_path("amp", &home, platform),
                Some(expected),
                "Amp on {platform:?}"
            );
        }
    }

    #[test]
    fn amp_settings_file_overrides_production_path() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let override_path = std::env::temp_dir().join("amp-custom-settings.json");
        let _restore = EnvRestore::set("AMP_SETTINGS_FILE", &override_path);
        assert_eq!(amp_path(), Some(override_path));
    }

    #[test]
    fn github_copilot_cli_home_overrides_default_path() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let override_path = std::env::temp_dir().join("copilot-custom-home");
        let _restore = EnvRestore::set("COPILOT_HOME", &override_path);
        assert_eq!(
            github_copilot_cli_path(),
            Some(override_path.join("mcp-config.json"))
        );
    }

    #[test]
    fn client_config_paths_match_current_platform() {
        // Hold the env lock: the path resolution reads `dirs::config_dir()`, which
        // another test mutates via `XDG_CONFIG_HOME`. Serialize so we never read it
        // mid-change.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _copilot_home = EnvRestore::set("COPILOT_HOME", Path::new(""));
        // kimi_code_path() honors KIMI_CODE_HOME; clear it so the wrapper matches
        // the static resolver used for the expected path.
        let _kimi_home = EnvRestore::set("KIMI_CODE_HOME", Path::new(""));
        // This asserts the documented default table, so neutralize the Claude Code
        // config-dir override the host may have exported (a Claude Code session
        // running these tests has it set, which legitimately relocates
        // `.claude.json`). The override itself is covered by
        // `claude_code_config_follows_a_relocated_config_dir`.
        let _claude_config_dir = EnvRestore::set("CLAUDE_CONFIG_DIR", Path::new(""));
        // Same class as CLAUDE_CONFIG_DIR: neutralize relocate envs the host
        // (or a parallel test) may have exported so this asserts the default table.
        let _codex_home = EnvRestore::set("CODEX_HOME", Path::new(""));
        let _gemini_cli_home = EnvRestore::set("GEMINI_CLI_HOME", Path::new(""));
        let _grok_home = EnvRestore::set("GROK_HOME", Path::new(""));
        let _qwen_home = EnvRestore::set("QWEN_HOME", Path::new(""));
        // goose_path / client_config_path honor GOOSE_PATH_ROOT; clear it so this
        // table assertion stays on the documented default (SBS-899).
        let _goose_root = EnvRestore::set("GOOSE_PATH_ROOT", Path::new(""));
        let home = home().expect("home dir should be available in tests");
        // Only the non-Linux expectation takes a Platform; the Linux branch below
        // resolves without one, so gate the binding the same way to keep the
        // Linux build warning-free.
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let platform = Platform::current();
        for client in defs() {
            // These probe alternate on-disk locations (Antigravity subdirs, Claude
            // Desktop MSIX virtualized config), so the resolved path legitimately
            // depends on what is installed on the host rather than on the static
            // table.
            if matches!(client.id, "antigravity" | "claude-desktop") {
                continue;
            }
            // Hermes only probes on Windows, where `%LOCALAPPDATA%\hermes` makes the
            // answer host-dependent. Everywhere else `hermes_path` passes no platform
            // root at all and is a pure function of home, so it stays covered here.
            // The Windows behaviour is covered by
            // `hermes_path_falls_back_to_the_platform_dir_only_when_home_has_no_config`.
            if cfg!(windows) && client.id == "hermes" {
                continue;
            }
            if !supported_on_current_os(client.id) {
                assert!(
                    (client.path)().is_none(),
                    "{} should not resolve on this OS",
                    client.id
                );
                continue;
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            let expected = resolve_client_config_path(client.id, &home, platform)
                .unwrap_or_else(|| panic!("missing path expectation for {}", client.id));
            #[cfg(all(unix, not(target_os = "macos")))]
            let expected = resolve_client_config_path_linux(client.id, &home)
                .unwrap_or_else(|| panic!("missing linux path expectation for {}", client.id));
            let actual = (client.path)()
                .unwrap_or_else(|| panic!("{} path should resolve on this host", client.id));
            assert_eq!(actual, expected, "{}", client.id);
        }
    }

    #[test]
    fn client_config_paths_are_stable_across_platforms() {
        type ConfigPathCase = (&'static str, fn(&Path, Platform) -> PathBuf);
        let cases: &[ConfigPathCase] = &[
            ("cursor", |home, _| home.join(".cursor").join("mcp.json")),
            ("droid", |home, _| home.join(".factory").join("mcp.json")),
            ("crush", |home, _| {
                home.join(".config").join("crush").join("crush.json")
            }),
            ("grok", |home, _| home.join(".grok").join("config.toml")),
            ("github-copilot-cli", |home, _| {
                home.join(".copilot").join("mcp-config.json")
            }),
            ("devin-cli", |home, platform| match platform {
                Platform::Windows => roaming_config_dir(home, platform)
                    .join("devin")
                    .join("mcp_config.json"),
                Platform::MacOs | Platform::Linux => {
                    home.join(".config").join("devin").join("mcp_config.json")
                }
            }),
            ("opencode", |home, _| {
                home.join(".config").join("opencode").join("opencode.json")
            }),
            ("kilo-code", |home, _| {
                home.join(".config").join("kilo").join("kilo.jsonc")
            }),
            ("qwen-code", |home, _| {
                home.join(".qwen").join("settings.json")
            }),
            ("junie", |home, _| {
                home.join(".junie").join("mcp").join("mcp.json")
            }),
            ("kimi-code", |home, _| {
                home.join(".kimi-code").join("mcp.json")
            }),
            ("codebuddy-code", |home, _| {
                home.join(".codebuddy").join(".mcp.json")
            }),
            ("forgecode", |home, _| home.join(".forge").join(".mcp.json")),
            ("aiderdesk", |home, _| {
                home.join(".aider-desk").join("mcp-servers.json")
            }),
            ("tabnine", |home, _| {
                home.join(".tabnine").join("mcp_servers.json")
            }),
            ("continue", |home, _| {
                home.join(".continue").join("config.yaml")
            }),
            ("pi", |home, _| {
                home.join(".pi").join("agent").join("mcp.json")
            }),
            ("vscode", |home, platform| {
                roaming_config_dir(home, platform)
                    .join("Code")
                    .join("User")
                    .join("mcp.json")
            }),
            ("claude-desktop", |home, platform| {
                roaming_config_dir(home, platform)
                    .join("Claude")
                    .join("claude_desktop_config.json")
            }),
            // Cline 4.1 moved out of VS Code storage on every OS.
            ("cline", |home, _| {
                home.join(".cline")
                    .join("data")
                    .join("settings")
                    .join("cline_mcp_settings.json")
            }),
            // Goose uses etcetera's XDG strategy on macOS as well as Linux.
            ("goose", |home, platform| match platform {
                Platform::Windows => home
                    .join("AppData")
                    .join("Roaming")
                    .join("Block")
                    .join("goose")
                    .join("config")
                    .join("config.yaml"),
                Platform::MacOs | Platform::Linux => {
                    home.join(".config").join("goose").join("config.yaml")
                }
            }),
            ("zed", |home, platform| match platform {
                Platform::Windows => home
                    .join("AppData")
                    .join("Roaming")
                    .join("Zed")
                    .join("settings.json"),
                Platform::MacOs | Platform::Linux => {
                    home.join(".config").join("zed").join("settings.json")
                }
            }),
            ("jan", |home, platform| match platform {
                Platform::Windows | Platform::MacOs => app_data_dir(home, platform)
                    .join("Jan")
                    .join("data")
                    .join("mcp_config.json"),
                Platform::Linux => home
                    .join(".local")
                    .join("share")
                    .join("Jan")
                    .join("data")
                    .join("mcp_config.json"),
            }),
            // Confirmed against Witsy's own file-location wiki: same "Witsy" folder
            // name under the OS-standard roaming config root on every platform.
            ("witsy", |home, platform| {
                roaming_config_dir(home, platform)
                    .join("Witsy")
                    .join("settings.json")
            }),
            // Auggie documents `~/.augment/settings.json` on macOS/Linux and
            // `C:\Users\<username>\.augment\settings.json` on Windows.
            ("auggie", |home, _| {
                home.join(".augment").join("settings.json")
            }),
            // dsh resolves `~/.dsh` from the OS home on every platform.
            ("deepseek-harness", |home, _| {
                home.join(".dsh").join("cordis.patch.yml")
            }),
            // Codewhale resolves `~/.codewhale` from HOME/USERPROFILE everywhere.
            ("codewhale", |home, _| {
                home.join(".codewhale").join("mcp.json")
            }),
            // Reasonix uses os.UserConfigDir on Windows and `~/.reasonix` elsewhere.
            ("reasonix", |home, platform| match platform {
                Platform::Windows => roaming_config_dir(home, platform)
                    .join("reasonix")
                    .join("config.toml"),
                Platform::MacOs | Platform::Linux => home.join(".reasonix").join("config.toml"),
            }),
        ];

        for (client_id, build_expected) in cases {
            for platform in Platform::ALL {
                let home = mock_home(platform);
                let path = resolve_client_config_path(client_id, &home, platform)
                    .unwrap_or_else(|| panic!("missing path for {client_id} on {platform:?}"));
                let expected = build_expected(&home, platform);
                assert_eq!(path, expected, "{client_id} on {platform:?}");
            }
        }
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn client_config_paths_honor_xdg_dirs_on_linux() {
        // Hold the env lock across the set/read/remove so no concurrent test reads
        // `dirs::config_dir()` while XDG is temporarily overridden here.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("conduit-xdg-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let xdg_config = base.join("xdg-config");
        let xdg_data = base.join("xdg-data");
        std::fs::create_dir_all(&xdg_config).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();

        let _config = EnvRestore::set("XDG_CONFIG_HOME", &xdg_config);
        let _data = EnvRestore::set("XDG_DATA_HOME", &xdg_data);
        // Absolute GOOSE_PATH_ROOT wins over XDG; neutralize it so this test
        // pins the XDG branch (SBS-899).
        let _goose_root = EnvRestore::set("GOOSE_PATH_ROOT", Path::new(""));

        let home = home().expect("home dir");
        let auggie = client_config_path("auggie").unwrap();
        let vscode = client_config_path("vscode").unwrap();
        let jan = client_config_path("jan").unwrap();
        let crush = client_config_path("crush").unwrap();
        let zed = client_config_path("zed").unwrap();
        let goose = client_config_path("goose").unwrap();
        let anythingllm = client_config_path("anythingllm").unwrap();
        let devin_cli = client_config_path("devin-cli").unwrap();
        let opencode = client_config_path("opencode").unwrap();
        let kilo_code = client_config_path("kilo-code").unwrap();
        let tabnine = client_config_path("tabnine").unwrap();

        drop(_config);
        drop(_data);
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            vscode,
            xdg_config.join("Code").join("User").join("mcp.json")
        );
        // Auggie's settings stay home-relative; it does not follow XDG.
        assert_eq!(auggie, home.join(".augment").join("settings.json"));
        assert_eq!(
            jan,
            xdg_data.join("Jan").join("data").join("mcp_config.json")
        );
        assert_eq!(crush, xdg_config.join("crush").join("crush.json"));
        assert_eq!(zed, xdg_config.join("zed").join("settings.json"));
        assert_eq!(goose, xdg_config.join("goose").join("config.yaml"));
        assert_eq!(devin_cli, xdg_config.join("devin").join("mcp_config.json"));
        assert_eq!(
            anythingllm,
            xdg_config
                .join("anythingllm-desktop")
                .join("storage")
                .join("plugins")
                .join("anythingllm_mcp_servers.json")
        );
        assert_eq!(
            opencode,
            home.join(".config").join("opencode").join("opencode.json")
        );
        assert_eq!(
            kilo_code,
            home.join(".config").join("kilo").join("kilo.jsonc")
        );
        assert_eq!(tabnine, home.join(".tabnine").join("mcp_servers.json"));
    }

    /// SBS-899: Team Instructions for Goose/Zed must land in the same XDG
    /// config dir as Connect already writes (`client_config_path`). Without
    /// this, a user with `XDG_CONFIG_HOME=/data/cfg` gets a successful write
    /// to `~/.config/...` that Goose/Zed never read.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn client_rules_paths_honor_xdg_dirs_on_linux() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("conduit-xdg-rules-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let xdg_config = base.join("xdg-config");
        std::fs::create_dir_all(&xdg_config).unwrap();

        let _xdg = EnvRestore::set("XDG_CONFIG_HOME", &xdg_config);
        let _goose_root = EnvRestore::set("GOOSE_PATH_ROOT", Path::new(""));

        let goose = client_rules_target("goose", crate::instructions::Scope::Team)
            .expect("goose has a rules target");
        let zed = client_rules_target("zed", crate::instructions::Scope::Team)
            .expect("zed has a rules target");
        let devin_cli = client_rules_target("devin-cli", crate::instructions::Scope::Team)
            .expect("Devin CLI has a rules target");
        let goose_config = client_config_path("goose").expect("goose config");
        let zed_config = client_config_path("zed").expect("zed config");
        let devin_cli_config = client_config_path("devin-cli").expect("Devin CLI config");

        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            goose.path,
            xdg_config.join("goose").join(".goosehints"),
            "Goose Team Instructions must follow XDG_CONFIG_HOME"
        );
        assert_eq!(
            zed.path,
            xdg_config.join("zed").join("AGENTS.md"),
            "Zed Team Instructions must follow XDG_CONFIG_HOME"
        );
        assert_eq!(
            goose.path.parent(),
            goose_config.parent(),
            "Goose rules and config must share a directory so the two families cannot drift"
        );
        assert_eq!(
            zed.path.parent(),
            zed_config.parent(),
            "Zed rules and config must share a directory so the two families cannot drift"
        );
        assert_eq!(
            devin_cli.path,
            xdg_config.join("devin").join("AGENTS.md"),
            "Devin CLI rules must follow XDG_CONFIG_HOME"
        );
        assert_eq!(devin_cli.path.parent(), devin_cli_config.parent());
    }

    /// SBS-899: absolute GOOSE_PATH_ROOT relocates both config.yaml and
    /// .goosehints to `<root>/config/`, matching Goose `Paths::get_dir`.
    #[test]
    fn goose_path_root_relocates_config_and_rules() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("goose-root-{}", std::process::id()));
        let _restore = EnvRestore::set("GOOSE_PATH_ROOT", &root);

        assert_eq!(
            client_config_path("goose"),
            Some(root.join("config").join("config.yaml"))
        );
        assert_eq!(
            client_rules_target("goose", crate::instructions::Scope::Team)
                .expect("goose has a rules target")
                .path,
            root.join("config").join(".goosehints")
        );
    }

    /// SBS-899: an absolute GOOSE_PATH_ROOT names the live config outright, so it must
    /// resolve with no home directory at all. `client_rules_target` already did, so
    /// without this the rules file relocates but the config beside it comes back `None`
    /// and Connect cannot write the gateway entry. Same rule `codex_path` applies to
    /// `CODEX_HOME` (SBS-885).
    #[test]
    fn goose_path_root_resolves_without_a_home_dir() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("goose-nohome-{}", std::process::id()));
        let _restore = EnvRestore::set("GOOSE_PATH_ROOT", &root);

        assert_eq!(
            client_config_path_with_home("goose", None),
            Some(root.join("config").join("config.yaml")),
            "an absolute GOOSE_PATH_ROOT must not depend on a resolvable home dir"
        );
        // The override is Goose-only: every other client still needs a home.
        assert_eq!(client_config_path_with_home("zed", None), None);
    }

    /// Relative / empty GOOSE_PATH_ROOT is ignored — same rule as
    /// `CLAUDE_CONFIG_DIR` and Goose's own `validated_path_root`.
    #[test]
    fn goose_path_root_relative_or_empty_is_ignored() {
        assert_eq!(goose_path_root_from(None), None);
        assert_eq!(
            goose_path_root_from(Some(std::ffi::OsString::from(""))),
            None
        );
        assert_eq!(
            goose_path_root_from(Some(std::ffi::OsString::from("relative/goose"))),
            None
        );
        let absolute = if cfg!(windows) {
            PathBuf::from(r"C:\\abs\\goose")
        } else {
            PathBuf::from("/abs/goose")
        };
        assert_eq!(
            goose_path_root_from(Some(absolute.clone().into_os_string())),
            Some(absolute)
        );
    }

    // --- parse_snippet tests ---

    #[test]
    fn parse_cursor_json_snippet() {
        let json = r#"{"mcpServers":{"open-design":{"command":"/usr/bin/node","args":["server.mjs"],"env":{"KEY":"val"}}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "open-design");
        assert_eq!(servers[0].command.as_deref(), Some("/usr/bin/node"));
        assert_eq!(servers[0].args, vec!["server.mjs"]);
        assert_eq!(servers[0].env.len(), 1);
        assert_eq!(servers[0].env[0].key, "KEY");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("val"));
    }

    #[test]
    fn parse_vscode_json_snippet() {
        let json =
            r#"{"servers":{"my-server":{"type":"stdio","command":"npx","args":["-y","foo"]}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].transport, "stdio");
    }

    #[test]
    fn parse_opencode_json_snippet() {
        let json = r#"{
            "mcp": {
                "my-server": {
                    "type": "local",
                    "command": ["npx", "-y", "foo"],
                    "environment": {"TOKEN": "value"},
                    "enabled": true
                }
            }
        }"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
        assert_eq!(servers[0].args, vec!["-y", "foo"]);
        assert_eq!(servers[0].env[0].key, "TOKEN");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("value"));
    }

    #[test]
    fn parse_codex_toml_snippet() {
        let toml = r#"
[mcp_servers.open-design]
command = "/usr/bin/node"
args = ["server.mjs"]

[mcp_servers.open-design.env]
OD_DATA_DIR = "/tmp/data"
"#;
        let servers = parse_snippet(toml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "open-design");
        assert_eq!(servers[0].env[0].key, "OD_DATA_DIR");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("/tmp/data"));
    }

    #[test]
    fn parse_claude_cli_snippet() {
        let cli = r#"claude mcp add-json --scope user open-design '{"command":"/usr/bin/node","args":["server.mjs"],"env":{"KEY":"val"}}'"#;
        let servers = parse_snippet(cli).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "open-design");
        assert_eq!(servers[0].command.as_deref(), Some("/usr/bin/node"));
    }

    #[test]
    fn parse_bare_json_server() {
        let json = r#"{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem"]}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        // A package runner is named after the package it runs, not the runner
        // "npx" - otherwise every bare npx server collides on the id "npx" and its
        // tools are prefixed npx__ (issue #251).
        assert_eq!(servers[0].name, "filesystem");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn launcher_named_after_package_not_runner() {
        let vs = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The reporter's case and friends: name comes from the package, with the
        // scope, version, and MCP name affixes stripped (issue #251).
        assert_eq!(
            name_from_invocation("npx", &vs(&["-y", "@verygoodplugins/mcp-automem"])),
            "automem"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["-y", "@modelcontextprotocol/server-github"])),
            "github"
        );
        assert_eq!(
            name_from_invocation("uvx", &vs(&["mcp-server-fetch"])),
            "fetch"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["@upstash/context7-mcp"])),
            "context7"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["-y", "mcp-remote@latest"])),
            "remote"
        );
        assert_eq!(
            name_from_invocation("bunx", &vs(&["some-tool"])),
            "some-tool"
        );
        // A Windows npx.cmd path is still recognized as the npx launcher.
        assert_eq!(
            name_from_invocation(
                "C:\\Program Files\\nodejs\\npx.cmd",
                &vs(&["-y", "@scope/mcp-thing"])
            ),
            "thing"
        );
        // A packed "npx -y <pkg>" command with empty args is handled.
        assert_eq!(
            name_from_invocation("npx -y @verygoodplugins/mcp-automem", &[]),
            "automem"
        );
        // A non-runner keeps its own command file stem (unchanged behavior).
        assert_eq!(
            name_from_invocation("/usr/local/bin/my-server", &[]),
            "my-server"
        );
    }

    #[test]
    fn npx_bat_names_its_package_like_npx_cmd() {
        let vs = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = vs(&["-y", "@acme/mcp-weather"]);
        let b = vs(&["-y", "@other/mcp-weather"]);
        for runner in [
            r"C:\Program Files\nodejs\npx.cmd",
            r"C:\Program Files\nodejs\npx.bat",
        ] {
            assert_eq!(
                launcher_package_arg(runner, &a).as_deref(),
                Some("@acme/mcp-weather"),
                "{runner}"
            );
            assert_ne!(
                launcher_package_arg(runner, &a),
                launcher_package_arg(runner, &b),
                "{runner}"
            );
        }
        // Only runners lose the extension: a plain batch program is not a package runner.
        assert_eq!(
            launcher_package_arg(r"C:\tools\my-server.bat", &vs(&["--port", "1"])),
            None
        );
    }

    #[test]
    fn launcher_handles_package_flag_and_separator() {
        let vs = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // An explicit --package=/--package/-p names the package, not the command
        // after `--` (which is what to run inside the package env), issue #251 f/u.
        assert_eq!(
            name_from_invocation(
                "npm",
                &vs(&["exec", "--package=@scope/mcp-weather", "--", "server"])
            ),
            "weather"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["--package=@acme/mcp-thing", "--", "cmd"])),
            "thing"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["--package", "@scope/mcp-foo", "--", "cmd"])),
            "foo"
        );
        assert_eq!(
            name_from_invocation("npx", &vs(&["-p", "@scope/mcp-foo", "cmd"])),
            "foo"
        );
        // A positional package before `--` still wins, and `--` stops the search.
        assert_eq!(
            name_from_invocation("npx", &vs(&["-y", "@scope/mcp-a", "--", "not-a-package"])),
            "a"
        );
        // Cross-platform: a Windows path resolves to its stem even on a Unix host.
        assert_eq!(
            name_from_invocation("C:\\tools\\my-server.exe", &[]),
            "my-server"
        );
    }

    #[test]
    fn parse_zed_jsonc_snippet() {
        let json = r#"{
            "context_servers": {
                "my-server": {
                    "source": "custom",
                    "command": "npx",
                    "args": ["-y", "foo"]
                }
            }
        }"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn parse_hermes_yaml_snippet() {
        let yaml = r#"
mcp_servers:
  my-server:
    command: npx
    args:
      - "-y"
      - "foo"
    env:
      API_KEY: secret123
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
        assert_eq!(servers[0].env[0].key, "API_KEY");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("secret123"));
    }

    #[test]
    fn parse_goose_yaml_snippet() {
        let yaml = r#"
extensions:
  my-server:
    enabled: true
    type: stdio
    cmd: npx
    args:
      - "-y"
      - "foo"
    envs:
      KEY: val
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
        assert_eq!(servers[0].env[0].key, "KEY");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("val"));
    }

    #[test]
    fn parse_continue_yaml_snippet() {
        let yaml = r#"
mcpServers:
- name: fetch
  command: uvx
  args:
    - mcp-server-fetch
  env:
    TOKEN: abc123
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "fetch");
        assert_eq!(servers[0].command.as_deref(), Some("uvx"));
        assert_eq!(servers[0].args, vec!["mcp-server-fetch"]);
        assert_eq!(servers[0].env.len(), 1);
        assert_eq!(servers[0].env[0].key, "TOKEN");
        assert_eq!(servers[0].env[0].value.as_deref(), Some("abc123"));
    }

    #[test]
    fn parse_empty_snippet_errors() {
        assert!(parse_snippet("").is_err());
        assert!(parse_snippet("   ").is_err());
    }

    #[test]
    fn parse_garbage_errors() {
        assert!(parse_snippet("this is not a config").is_err());
    }

    #[test]
    fn parse_multi_server_json_snippet() {
        let json = r#"{"mcpServers":{"one":{"command":"npx","args":["a"]},"two":{"command":"node","args":["b"]}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 2);
    }

    #[test]
    fn single_remote_snippet_rejects_unsupported_environment() {
        let json =
            r#"{"mcpServers":{"remote":{"url":"https://example.com/mcp","env":{"REGION":"eu"}}}}"#;
        assert_eq!(
            parse_snippet(json).unwrap_err(),
            claude_add::PasteError::EnvOnRemote.message()
        );
        let json = r#"{"mcpServers":{"local":{"command":"npx","env":{"REGION":"eu"}}}}"#;
        assert_eq!(parse_snippet(json).unwrap()[0].env[0].key, "REGION");
    }

    #[test]
    fn parse_http_server_snippet() {
        // Windsurf/Antigravity use `serverUrl` for remote servers.
        let json = r#"{"mcpServers":{"supabase":{"serverUrl":"https://mcp.supabase.com/mcp"}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "supabase");
        assert_eq!(servers[0].transport, "http");
        assert_eq!(
            servers[0].url.as_deref(),
            Some("https://mcp.supabase.com/mcp")
        );
        assert!(servers[0].command.is_none());
    }

    #[test]
    fn parse_sse_server_snippet() {
        // VS Code `type: "sse"` classification.
        let json =
            r#"{"servers":{"remote":{"type":"sse","url":"https://events.example.com/sse"}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].transport, "sse");
    }

    #[test]
    fn parse_toml_sse_type_hint() {
        // TOML `type = "sse"` should classify as sse, not http.
        let toml = r#"
[mcp_servers.remote]
url = "https://events.example.com/sse"
type = "sse"
"#;
        let servers = parse_snippet(toml).unwrap();
        assert_eq!(servers[0].transport, "sse");
    }

    #[test]
    fn parse_json_malformed_entry_skipped() {
        // Non-object entries should be silently skipped, not produce "unknown" servers.
        let json =
            r#"{"mcpServers":{"good":{"command":"npx","args":["x"]},"bad":"not-an-object"}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "good");
    }

    #[test]
    fn parse_claude_cli_without_scope() {
        // Minimal form: `claude mcp add-json name '{...}'`
        let cli = r#"claude mcp add-json my-server '{"command":"npx","args":["-y","foo"]}'"#;
        let servers = parse_snippet(cli).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-server");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn parse_multiple_env_values() {
        let json = r#"{"mcpServers":{"srv":{"command":"npx","args":["x"],"env":{"KEY1":"val1","KEY2":"val2","KEY3":"val3"}}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers[0].env.len(), 3);
        let vals: std::collections::HashMap<&str, &str> = servers[0]
            .env
            .iter()
            .map(|e| (e.key.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(vals.get("KEY1"), Some(&"val1"));
        assert_eq!(vals.get("KEY2"), Some(&"val2"));
        assert_eq!(vals.get("KEY3"), Some(&"val3"));
    }

    #[test]
    fn parse_non_string_env_values() {
        let json = r#"{"mcpServers":{"srv":{"command":"npx","args":["x"],"env":{"PORT":3000,"DEBUG":true,"NAME":"string-val"}}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers[0].env.len(), 3);
        let vals: std::collections::HashMap<&str, &str> = servers[0]
            .env
            .iter()
            .map(|e| (e.key.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(vals.get("PORT"), Some(&"3000"));
        assert_eq!(vals.get("DEBUG"), Some(&"true"));
        assert_eq!(vals.get("NAME"), Some(&"string-val"));
    }

    #[test]
    fn parse_toml_non_string_env_values() {
        let toml = r#"
[mcp_servers.srv]
command = "npx"
args = ["x"]

[mcp_servers.srv.env]
PORT = 3000
DEBUG = true
"#;
        let servers = parse_snippet(toml).unwrap();
        assert_eq!(servers[0].env.len(), 2);
        let vals: std::collections::HashMap<&str, &str> = servers[0]
            .env
            .iter()
            .map(|e| (e.key.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(vals.get("PORT"), Some(&"3000"));
        assert_eq!(vals.get("DEBUG"), Some(&"true"));
    }

    #[test]
    fn parse_non_string_json_arg_values() {
        let json = r#"{"mcpServers":{"srv":{"command":"npx","args":["server.js",8080,true]}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers[0].args.len(), 3);
        assert_eq!(servers[0].args, vec!["server.js", "8080", "true"]);
    }

    #[test]
    fn parse_non_string_toml_arg_values() {
        let toml = r#"
        [mcp_servers.srv]
        command = "npx"
        args = ["server.js",8080,true]
        "#;
        let servers = parse_snippet(toml).unwrap();
        assert_eq!(servers[0].args.len(), 3);
        assert_eq!(servers[0].args, vec!["server.js", "8080", "true"]);
    }

    #[test]
    fn parse_non_string_goose_yaml_arg_values() {
        let yaml = r#"
        extensions:
        srv:
            enabled: true
            type: stdio
            cmd: npx
            args:
            - "server.js"
            - 8080
            - true
        "#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers[0].args.len(), 3);
        assert_eq!(servers[0].args, vec!["server.js", "8080", "true"]);
    }

    #[test]
    fn parse_non_string_continue_yaml_arg_values() {
        // Continue's list form is indentation-sensitive, so this fixture stays
        // flush against the left margin rather than matching the block above.
        let yaml = r#"
mcpServers:
  - name: fetch
    command: uvx
    args:
      - mcp-server-fetch
      - 8080
      - true
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].args.len(), 3);
        assert_eq!(servers[0].args, vec!["mcp-server-fetch", "8080", "true"]);
    }

    #[test]
    fn parse_non_string_hermes_yaml_arg_values() {
        let yaml = r#"
        mcp_servers:
         my-server:
            command: npx
            args:
              - "-y"
              - 8080
              - true
        "#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].args.len(), 3);
        assert_eq!(servers[0].args, vec!["-y", "8080", "true"]);
    }

    #[test]
    fn parse_claude_cli_with_braces_in_string() {
        let cli = r#"claude mcp add-json srv '{"command":"npx","args":["x"],"description":"use { for blocks"}'"#;
        let servers = parse_snippet(cli).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "srv");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn parse_json_server_with_extraneous_keys() {
        let json = r#"{"context_servers":{"srv":{"source":"custom","type":"stdio","command":"npx","args":["x"]}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers[0].name, "srv");
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
    }

    #[test]
    fn parse_json_server_url_only() {
        let json = r#"{"mcpServers":{"remote":{"url":"https://api.example.com/mcp"}}}"#;
        let servers = parse_snippet(json).unwrap();
        assert_eq!(servers[0].transport, "http");
        assert!(servers[0].command.is_none());
        assert!(servers[0].url.is_some());
    }

    #[test]
    fn parse_yaml_non_string_env_values() {
        let yaml = r#"
mcp_servers:
  srv:
    command: npx
    args:
      - "x"
    env:
      PORT: 3000
      DEBUG: true
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers[0].env.len(), 2);
        let vals: std::collections::HashMap<&str, &str> = servers[0]
            .env
            .iter()
            .map(|e| (e.key.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(vals.get("PORT"), Some(&"3000"));
        assert_eq!(vals.get("DEBUG"), Some(&"true"));
    }

    #[test]
    fn parse_goose_non_string_env_values() {
        let yaml = r#"
extensions:
  srv:
    enabled: true
    type: stdio
    cmd: npx
    args:
      - "x"
    envs:
      PORT: 3000
      DEBUG: true
"#;
        let servers = parse_snippet(yaml).unwrap();
        assert_eq!(servers[0].env.len(), 2);
        let vals: std::collections::HashMap<&str, &str> = servers[0]
            .env
            .iter()
            .map(|e| (e.key.as_str(), e.value.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(vals.get("PORT"), Some(&"3000"));
        assert_eq!(vals.get("DEBUG"), Some(&"true"));
    }

    #[test]
    fn stable_gateway_copy_replaces_same_size_different_bytes() {
        // AppImage updates often rebuild the gateway at the same length. Size-only
        // stale detection would leave clients on the previous copy.
        let _lock = crate::registry::data_dir_test_lock();
        let scratch = std::env::temp_dir().join(format!(
            "toolport-stable-gw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data_dir = crate::registry::DataDirOverride::set(&scratch);

        let fixture_a = b"gateway-binary-AAAA";
        let fixture_b = b"gateway-binary-BBBB";
        assert_eq!(
            fixture_a.len(),
            fixture_b.len(),
            "fixtures must be equal length so size-only detection would skip the copy"
        );

        let dest_dir = scratch.join("bin");
        std::fs::create_dir_all(&dest_dir).unwrap();
        let dest = dest_dir.join("toolport-gateway");
        std::fs::write(&dest, fixture_a).unwrap();

        let src_dir = scratch.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("toolport-gateway");
        std::fs::write(&src, fixture_b).unwrap();

        let copied = stable_gateway_copy(&src).expect("same-size newer src must recopy");
        assert_eq!(copied, dest);
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            fixture_b,
            "dest must match the newer src, not the equal-length previous copy"
        );

        // Same-content same-size is not a failure; dest still matches src.
        let again = stable_gateway_copy(&src).expect("identical src must still succeed");
        assert_eq!(again, dest);
        assert_eq!(std::fs::read(&dest).unwrap(), fixture_b);

        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// Scratch dir + src/dest fixture pair for the stable-copy tests.
    fn stable_gw_fixture(
        tag: &str,
        dest_bytes: &[u8],
        src_bytes: &[u8],
    ) -> (PathBuf, PathBuf, PathBuf) {
        let scratch = std::env::temp_dir().join(format!(
            "toolport-stable-gw-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let dest_dir = scratch.join("bin");
        let src_dir = scratch.join("src");
        std::fs::create_dir_all(&dest_dir).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        let dest = dest_dir.join("toolport-gateway");
        let src = src_dir.join("toolport-gateway");
        std::fs::write(&dest, dest_bytes).unwrap();
        std::fs::write(&src, src_bytes).unwrap();
        (scratch, src, dest)
    }

    #[test]
    fn stable_gateway_copy_keeps_existing_copy_when_refresh_fails() {
        // The refresh can legitimately fail: on Linux, overwriting the stable
        // gateway while a client keeps one running returns ETXTBSY. Giving up
        // here would make resolve_gateway_path fall through to the
        // AppImage-internal /tmp/.mount_XXXX path, and that path is written into
        // the client's config and dies with the mount. A stale-but-reachable
        // stable copy is the right answer instead.
        let (scratch, src, dest) =
            stable_gw_fixture("busy", b"gateway-binary-AAAA", b"gateway-binary-BBBB");

        let attempted = std::cell::Cell::new(false);
        let out = stable_gateway_copy_with(&src, dest.clone(), |_, _| {
            attempted.set(true);
            Err(std::io::Error::other("ETXTBSY"))
        });

        assert!(attempted.get(), "a stale copy must attempt a refresh");
        assert_eq!(
            out,
            Some(dest.clone()),
            "a failed refresh must still return the existing stable path, \
             never fall through to the ephemeral mount"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"gateway-binary-AAAA",
            "the previous copy must be left intact"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn stable_gateway_copy_gives_up_when_no_stable_copy_exists() {
        // With nothing usable at dest there is no stable path to hand back, so
        // the caller should be told to look elsewhere.
        let (scratch, src, dest) = stable_gw_fixture("nodest", b"", b"gateway-binary-BBBB");
        std::fs::remove_file(&dest).unwrap();

        let out = stable_gateway_copy_with(&src, dest.clone(), |_, _| {
            Err(std::io::Error::other("ETXTBSY"))
        });
        assert_eq!(out, None, "no stable copy at all must return None");

        // A zero-length leftover is not a usable gateway either.
        std::fs::write(&dest, b"").unwrap();
        let out = stable_gateway_copy_with(&src, dest.clone(), |_, _| {
            Err(std::io::Error::other("ETXTBSY"))
        });
        assert_eq!(
            out, None,
            "an empty leftover must not be handed to a client"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn stable_gateway_copy_skips_the_write_when_content_matches() {
        let (scratch, src, dest) =
            stable_gw_fixture("fresh", b"gateway-binary-AAAA", b"gateway-binary-AAAA");
        let attempted = std::cell::Cell::new(false);
        let out = stable_gateway_copy_with(&src, dest.clone(), |_, _| {
            attempted.set(true);
            Ok(())
        });
        assert_eq!(out, Some(dest));
        assert!(
            !attempted.get(),
            "an up-to-date copy must not be rewritten on every Connect"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[cfg(unix)]
    #[test]
    fn replace_gateway_copy_swaps_the_inode_and_sets_the_exec_bit() {
        // rename(2) over the destination is what makes the refresh survive a
        // running gateway (ETXTBSY). Prove we replaced the directory entry
        // rather than truncating the existing inode: a hard link taken before
        // the refresh must still read the OLD bytes afterwards, exactly as a
        // process executing the old binary would.
        use std::os::unix::fs::PermissionsExt;
        let (scratch, src, dest) =
            stable_gw_fixture("inode", b"gateway-binary-AAAA", b"gateway-binary-BBBB");
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
        let witness = scratch.join("bin").join("old-inode");
        std::fs::hard_link(&dest, &witness).unwrap();

        replace_gateway_copy(&src, &dest).expect("refresh must succeed");

        assert_eq!(std::fs::read(&dest).unwrap(), b"gateway-binary-BBBB");
        assert_eq!(
            std::fs::read(&witness).unwrap(),
            b"gateway-binary-AAAA",
            "the old inode must be left alone, not truncated in place"
        );
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o755,
            "the swapped-in binary must already be executable"
        );

        // No temp files left behind in ~/.toolport/bin.
        let leftovers: Vec<_> = std::fs::read_dir(scratch.join("bin"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[cfg(unix)]
    #[test]
    fn replace_gateway_copy_cleans_up_after_a_failed_write() {
        let (scratch, src, dest) =
            stable_gw_fixture("cleanup", b"gateway-binary-AAAA", b"gateway-binary-BBBB");
        std::fs::remove_file(&src).unwrap();

        assert!(
            replace_gateway_copy(&src, &dest).is_err(),
            "a missing source must fail loudly"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"gateway-binary-AAAA",
            "a failed refresh must not damage the existing copy"
        );
        let leftovers: Vec<_> = std::fs::read_dir(scratch.join("bin"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn gateway_copy_is_stale_streams_large_files() {
        // The compare must stay correct on files bigger than one read chunk,
        // and must short-circuit on the first differing chunk.
        let big = vec![7u8; 300 * 1024];
        let mut differs_late = big.clone();
        *differs_late.last_mut().unwrap() = 9;
        let mut differs_early = big.clone();
        differs_early[0] = 9;

        let (scratch, src, dest) = stable_gw_fixture("big", &big, &big);
        assert!(!gateway_copy_is_stale(&src, &dest), "identical big files");

        std::fs::write(&src, &differs_late).unwrap();
        assert!(
            gateway_copy_is_stale(&src, &dest),
            "a difference in the final chunk must be caught"
        );

        std::fs::write(&src, &differs_early).unwrap();
        assert!(gateway_copy_is_stale(&src, &dest), "first-chunk difference");

        // Different lengths never reach the byte compare.
        std::fs::write(&src, b"short").unwrap();
        assert!(gateway_copy_is_stale(&src, &dest));

        // A missing source is treated as stale rather than "up to date".
        std::fs::remove_file(&src).unwrap();
        assert!(gateway_copy_is_stale(&src, &dest));

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
