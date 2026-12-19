//! PicoClaw (sipeed/picoclaw) keeps MCP servers under `tools.mcp.servers` in its
//! whole-app `config.json`: `$PICOCLAW_CONFIG`, else `$PICOCLAW_HOME/config.json`,
//! else `~/.picoclaw/config.json` on every platform. The file is strict JSON, and
//! PicoClaw refuses to load one with a field it doesn't know, so Toolport writes
//! only PicoClaw's own server fields.
//!
//! PicoClaw starts a server only when `tools.mcp.enabled` and the server's own
//! `enabled` are both true. Connect writes Toolport's entry with `enabled: true`
//! and turns `tools.mcp.enabled` on, as `picoclaw mcp add` does. If MCP is off
//! while another server is already enabled, turning it on would also start that
//! server, so Toolport leaves the file untouched and asks the user to turn MCP on
//! in PicoClaw. Disconnect turns MCP off only when no server is left, as
//! `picoclaw mcp remove` does. If the user turns MCP off while Toolport's entry
//! is there, a reconnect or the launch repair leaves it off.
//!
//! Each server is `command`/`args`/`env`/`env_file` (stdio) or `url`/`headers`
//! with a `type` of `sse`, `http` or `streamable-http`. Without a type a URL means
//! SSE and a command stdio, so Toolport always writes it. Edits go through the
//! shared JSON rewrite, so the rest of the file keeps its text.

use super::*;
use serde_json::{Map, Value};

const CLIENT: &str = "PicoClaw";

/// What Disconnect and refused edits leave behind.
const UNTOUCHED: &str = "leaving the PicoClaw config untouched";

/// PicoClaw's config schema version (`CurrentVersion` in its pkg/config/config.go),
/// written only into a file Toolport creates.
const CONFIG_VERSION: u64 = 3;

/// PicoClaw settings a Toolport server can't carry, so importing a server that
/// sets one would change how it runs. `deferred` hides a server's tools behind
/// PicoClaw's tool discovery; moved behind the gateway they would follow the
/// gateway's setting instead.
const NOT_IMPORTED: &[&str] = &["env_file", "deferred"];

/// PicoClaw settings a user may add to the Toolport entry, kept when Toolport
/// rewrites it.
const GATEWAY_SETTINGS: &[&str] = &["deferred"];

/// The config file PicoClaw reads: `PICOCLAW_CONFIG` as written, else
/// `config.json` in `PICOCLAW_HOME`, else in `~/.picoclaw`. PicoClaw treats an
/// empty variable as unset and uses a relative one from its working directory,
/// which Toolport can't know, so a relative value leaves the client unresolved.
pub(super) fn resolve_path(
    home: Option<&Path>,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let set = |key: &str| env(key).filter(|value| !value.is_empty());
    if let Some(file) = set("PICOCLAW_CONFIG") {
        return absolute_env_dir(Some(file));
    }
    if let Some(dir) = set("PICOCLAW_HOME") {
        return absolute_env_dir(Some(dir)).map(|dir| dir.join("config.json"));
    }
    Some(home?.join(".picoclaw").join("config.json"))
}

pub(super) fn path() -> Option<PathBuf> {
    resolve_path(home().as_deref(), &client_path_env)
}

/// Parse PicoClaw's strict JSON object. Repeated keys are refused for every
/// write, since PicoClaw keeps the last one and a rewrite would keep one copy.
pub(crate) fn root_from_content(content: &str) -> Result<Value, String> {
    if content.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let root: Value =
        serde_json::from_str(content).map_err(|error| super::diagnostics::json(&error))?;
    if !root.is_object() {
        return Err(format!(
            "The PicoClaw config root must be an object; {UNTOUCHED}."
        ));
    }
    let cst =
        jsonc_parser::cst::CstRootNode::parse(content, &jsonc_parser::ParseOptions::default())
            .map_err(|error| super::diagnostics::jsonc(&error))?;
    if let Some(object) = cst.object_value() {
        zcode::duplicate_keys(&object, "", CLIENT)?;
    }
    mcp_object(&root)?;
    Ok(root)
}

fn read_root(path: &Path) -> Result<(Value, Option<String>), String> {
    if let Some(staged) = mutation::read(path) {
        return match staged {
            Some(content) => Ok((root_from_content(&content)?, Some(content))),
            None => Ok((serde_json::json!({}), None)),
        };
    }
    match std::fs::metadata(path) {
        Ok(_) => {
            let content = read_config_file(path)?;
            Ok((root_from_content(&content)?, Some(content)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok((serde_json::json!({}), None))
        }
        Err(error) => Err(format!("Could not read the PicoClaw config: {error}")),
    }
}

/// `tools.mcp`, when the file has one. Every level must be an object, and
/// `enabled` a boolean, as PicoClaw's loader requires.
fn mcp_object(root: &Value) -> Result<Option<&Map<String, Value>>, String> {
    let Some(tools) = root.get("tools") else {
        return Ok(None);
    };
    let tools = tools
        .as_object()
        .ok_or_else(|| format!("PicoClaw 'tools' must be an object; {UNTOUCHED}."))?;
    let Some(mcp) = tools.get("mcp") else {
        return Ok(None);
    };
    let mcp = mcp
        .as_object()
        .ok_or_else(|| format!("PicoClaw 'tools.mcp' must be an object; {UNTOUCHED}."))?;
    if mcp.get("enabled").is_some_and(|on| !on.is_boolean()) {
        return Err(format!(
            "PicoClaw 'tools.mcp.enabled' must be true or false; {UNTOUCHED}."
        ));
    }
    if mcp
        .get("servers")
        .is_some_and(|servers| !servers.is_object())
    {
        return Err(format!(
            "PicoClaw 'tools.mcp.servers' must be an object; {UNTOUCHED}."
        ));
    }
    Ok(Some(mcp))
}

/// `tools.mcp.servers`, empty when any level is missing.
pub(super) fn server_map(root: &Value) -> Result<Map<String, Value>, String> {
    Ok(mcp_object(root)?
        .and_then(|mcp| mcp.get("servers"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default())
}

/// Whether `tools.mcp.enabled` is true. A missing value is PicoClaw's default, off.
fn mcp_enabled(root: &Value) -> Result<bool, String> {
    Ok(mcp_object(root)?
        .and_then(|mcp| mcp.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

/// PicoClaw starts a server only when its `enabled` is true.
fn enabled(definition: &Value) -> bool {
    definition.get("enabled") == Some(&Value::Bool(true))
}

/// The transport PicoClaw uses for a server: its `type` (case and surrounding
/// spaces ignored, `streamable-http` meaning `http`), else SSE for a URL and
/// stdio for a command.
fn transport(definition: &Value) -> Option<&'static str> {
    let text = |key: &str| {
        definition
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let kind = text("type").map(|kind| kind.trim().to_ascii_lowercase());
    match kind.as_deref() {
        Some("stdio") => Some("stdio"),
        Some("sse") => Some("sse"),
        Some("http" | "streamable-http" | "streamable_http" | "streamablehttp") => Some("http"),
        Some("") | None if text("url").is_some() => Some("sse"),
        Some("") | None if text("command").is_some() => Some("stdio"),
        _ => None,
    }
}

/// The definition in the shape the shared parsers read: `type` set, and only
/// the active transport's fields and PicoClaw's own server settings.
pub(super) fn normalized_server(name: &str, definition: &Value) -> Result<Value, String> {
    let object = definition
        .as_object()
        .ok_or_else(|| format!("Malformed PicoClaw server '{name}': expected an object"))?;
    let kind = transport(definition).ok_or_else(|| {
        format!(
            "Malformed PicoClaw server '{name}': it needs a command or a URL with a supported type"
        )
    })?;
    let active: &[&str] = if kind == "stdio" {
        &["command", "args", "env"]
    } else {
        &["url", "headers"]
    };
    if !definition
        .get(active[0])
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
    {
        return Err(format!(
            "Malformed PicoClaw server '{name}': its '{kind}' transport needs '{}'",
            active[0]
        ));
    }
    let mut value: Map<String, Value> = active
        .iter()
        .filter_map(|key| Some(((*key).to_string(), object.get(*key)?.clone())))
        .collect();
    value.insert("type".into(), Value::String(kind.into()));
    Ok(Value::Object(value))
}

/// The servers PicoClaw starts once MCP is on, for import and the client list,
/// plus any entry in Toolport's slot the user turned off: it still counts as
/// connected (so Disconnect, launch repair and binary cleanup see it), and a
/// customized one there goes through Connect's confirmation like any other.
fn inventory(servers: &Map<String, Value>) -> Vec<McpServer> {
    let mut inventory: Vec<McpServer> = servers
        .iter()
        .filter(|(name, definition)| enabled(definition) || in_gateway_slot(name, definition))
        // PicoClaw reports an incomplete entry and still starts the others.
        .filter_map(|(name, definition)| {
            normalized_server(name, definition)
                .ok()
                .map(|value| json_server(name, &value))
        })
        .collect();
    inventory.sort_by_key(|server| server.name.to_lowercase());
    inventory
}

pub(super) fn parse(content: &str) -> Result<Vec<McpServer>, String> {
    Ok(inventory(&server_map(&root_from_content(content)?)?))
}

fn is_gateway(name: &str, definition: &Value) -> bool {
    transport(definition) == Some("stdio") && in_gateway_slot(name, definition)
}

/// An entry under a name Toolport reserves for its gateway, whatever its transport.
fn in_gateway_slot(name: &str, definition: &Value) -> bool {
    gateway_edit_matches(name, definition.get("command").and_then(Value::as_str))
}

/// Turning MCP on starts every enabled server. When MCP is off and a server
/// other than Toolport's is enabled, refuse instead of starting it behind the
/// user's back.
fn check_activation(root: &Value, servers: &Map<String, Value>) -> Result<(), String> {
    if mcp_enabled(root)? {
        return Ok(());
    }
    if let Some(name) = servers
        .iter()
        .find(|(name, definition)| enabled(definition) && !is_gateway(name, definition))
        .map(|(name, _)| name)
    {
        return Err(format!(
            "MCP is turned off in PicoClaw, and turning it on would also start '{name}'. Turn on MCP in PicoClaw yourself (set tools.mcp.enabled to true in its config.json), then connect again; {UNTOUCHED}."
        ));
    }
    Ok(())
}

/// Whether a write that keeps servers turns `tools.mcp.enabled` on. Toolport's
/// entry with MCP explicitly off means the user turned MCP off after Connect, so
/// a reconnect or the launch repair leaves the switch as it is; nothing new
/// starts then, so another enabled server is no reason to refuse. Otherwise
/// MCP is turned on, unless that would also start another server.
fn turns_mcp_on(root: &Value, servers: &Map<String, Value>) -> Result<bool, String> {
    let turned_off =
        mcp_object(root)?.and_then(|mcp| mcp.get("enabled")) == Some(&Value::Bool(false));
    if turned_off
        && servers
            .iter()
            .any(|(name, definition)| is_gateway(name, definition))
    {
        return Ok(false);
    }
    check_activation(root, servers)?;
    Ok(true)
}

fn importable(name: &str, definition: &Value, migration: bool) -> Result<(), String> {
    normalized_server(name, definition)?;
    if let Some(field) = NOT_IMPORTED.iter().find(|field| {
        definition
            .get(**field)
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    }) {
        return Err(format!(
            "Cannot import PicoClaw server '{name}': Toolport can't keep its '{field}' setting. Keep this server in PicoClaw, or set up the same behavior in Toolport by hand first."
        ));
    }
    if migration && !enabled(definition) {
        return Err(format!(
            "Cannot move turned-off PicoClaw server '{name}': this path can't keep it turned off. Turn it on in PicoClaw first, or keep it there."
        ));
    }
    Ok(())
}

pub(super) fn validate_import(
    path: &Path,
    names: &[String],
    migration: bool,
) -> Result<(), String> {
    let (root, _) = read_root(path)?;
    let servers = server_map(&root)?;
    if migration && !names.is_empty() {
        turns_mcp_on(&root, &servers)?;
    }
    for name in names {
        let definition = servers.get(name).ok_or_else(|| {
            format!("PicoClaw server '{name}' changed since detection; refresh the client list and retry.")
        })?;
        importable(name, definition, migration)?;
    }
    Ok(())
}

/// A Toolport server as a PicoClaw entry: `enabled`, an explicit `type`, and
/// the shared JSON fields. PicoClaw has no working directory setting.
pub(super) fn entry_value(entry: &ServerEntry) -> Result<Value, String> {
    if entry.command.is_none() && entry.url.is_none() {
        return Err(format!(
            "'{}' has no command or URL; {UNTOUCHED}.",
            entry.name
        ));
    }
    if entry.command.is_some() && entry.cwd.is_some() {
        return Err(format!(
            "PicoClaw can't set a working directory for '{}'; {UNTOUCHED}.",
            entry.name
        ));
    }
    let mut value = entry_to_json(entry);
    let map = value
        .as_object_mut()
        .expect("entry_to_json builds an object");
    let kind = if entry.command.is_some() {
        "stdio"
    } else if entry.transport.eq_ignore_ascii_case("sse") {
        "sse"
    } else {
        "http"
    };
    map.insert("enabled".into(), Value::Bool(true));
    map.insert("type".into(), Value::String(kind.into()));
    Ok(value)
}

/// A gateway the user turned off stays off when Toolport repairs it, and keeps
/// the settings they gave it.
fn retain_gateway_state(servers: &Map<String, Value>, value: &mut Value) {
    for (name, definition) in servers {
        if !is_gateway(name, definition) {
            continue;
        }
        if definition.get("enabled") == Some(&Value::Bool(false)) {
            value["enabled"] = Value::Bool(false);
        }
        for key in GATEWAY_SETTINGS {
            if let (Some(setting), Some(map)) = (definition.get(*key), value.as_object_mut()) {
                map.entry(*key).or_insert_with(|| setting.clone());
            }
        }
    }
}

/// Write `servers` back to `tools.mcp.servers`. `turn_on` sets
/// `tools.mcp.enabled`; with no server left, MCP is turned off and the empty map
/// dropped, as `picoclaw mcp remove` leaves it. Every other key keeps its value.
fn write_map(
    path: &Path,
    mut root: Value,
    original: Option<&str>,
    servers: Map<String, Value>,
    turn_on: bool,
) -> Result<(), String> {
    let object = root
        .as_object_mut()
        .ok_or_else(|| format!("The PicoClaw config root must be an object; {UNTOUCHED}."))?;
    // A new file gets PicoClaw's current schema version. Without one PicoClaw
    // reads it as version 0, migrates it, and rewrites it beside a backup.
    if original.is_none_or(|text| text.trim().is_empty()) {
        object
            .entry("version")
            .or_insert(Value::from(CONFIG_VERSION));
    }
    let tools = object
        .entry("tools")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("PicoClaw 'tools' must be an object; {UNTOUCHED}."))?;
    let mcp = tools
        .entry("mcp")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("PicoClaw 'tools.mcp' must be an object; {UNTOUCHED}."))?;
    if servers.is_empty() {
        mcp.remove("servers");
        mcp.insert("enabled".into(), Value::Bool(false));
    } else {
        mcp.insert("servers".into(), Value::Object(servers));
        if turn_on {
            mcp.insert("enabled".into(), Value::Bool(true));
        }
    }
    atomic_write_json_config(path, original, &root, "tools")
}

pub(super) fn edit_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    let (root, original) = read_root(path)?;
    let mut servers = server_map(&root)?;
    let mut value = entry.map(entry_value).transpose()?;
    let mut turn_on = false;
    if let Some(value) = &mut value {
        turn_on = turns_mcp_on(&root, &servers)?;
        retain_gateway_state(&servers, value);
    }
    let count = servers.len();
    servers.retain(|name, definition| !is_gateway(name, definition));
    if let Some(value) = value {
        servers.insert(GATEWAY_ENTRY_NAME.into(), value);
    } else if servers.len() == count {
        return Ok(());
    }
    write_map(path, root, original.as_deref(), servers, turn_on)
}

pub(super) fn write_servers(path: &Path, entries: &[ServerEntry]) -> Result<(), String> {
    let (root, original) = read_root(path)?;
    let previous = server_map(&root)?;
    let turn_on = !entries.is_empty() && turns_mcp_on(&root, &previous)?;
    // Turned-off servers aren't listed, so they can't be in `entries`; keep them.
    let mut servers: Map<String, Value> = previous
        .iter()
        .filter(|(name, definition)| {
            !enabled(definition)
                && !entries.iter().any(|entry| &entry.name == *name)
                && !is_gateway(name, definition)
        })
        .map(|(name, definition)| (name.clone(), definition.clone()))
        .collect();
    for entry in entries {
        let mut value = entry_value(entry)?;
        if is_gateway_server(entry) {
            retain_gateway_state(&previous, &mut value);
        }
        servers.insert(entry.name.clone(), value);
    }
    write_map(path, root, original.as_deref(), servers, turn_on)
}

/// `server` without the settings PicoClaw users change on Toolport's entry
/// (`enabled` and [`GATEWAY_SETTINGS`]), for entries in Toolport's slot, so
/// turning the gateway off is not taken as a customization.
fn without_gateway_settings(name: &str, server: Option<&Value>) -> Option<Value> {
    let mut server = server?.clone();
    if in_gateway_slot(name, &server) {
        if let Some(map) = server.as_object_mut() {
            map.remove("enabled");
            for key in GATEWAY_SETTINGS {
                map.remove(*key);
            }
        }
    }
    Some(server)
}

/// Disconnect after the file changed since Connect: undo Toolport's own edits to
/// `tools.mcp.servers` one entry at a time, from `baseline` (the servers before
/// Connect) and `written` (what Toolport last wrote). An entry that still
/// matches Toolport's write goes back to what it was, so a definition Connect
/// replaced in Toolport's slot is restored and the gateway removed; an entry the
/// user added or changed since stays, even under a name Toolport reserves.
/// `owned` names gateway entries already in `baseline` from an older Toolport,
/// which leave with ours. `tools.mcp.enabled` keeps its current value unless no
/// server is left, as `picoclaw mcp remove` leaves it.
pub(super) fn undo_servers(
    path: &Path,
    baseline: &Value,
    written: Option<&str>,
    owned: &[String],
) -> Result<(), String> {
    let mut before = server_map(baseline)?;
    for name in owned {
        before.remove(name);
    }
    let written = match written {
        Some(text) => server_map(&root_from_content(text)?)?,
        None => Map::new(),
    };
    let (root, original) = read_root(path)?;
    let latest = server_map(&root)?;
    let mut servers = latest.clone();
    let names: std::collections::BTreeSet<&String> = before.keys().chain(written.keys()).collect();
    for name in names {
        let (was, ours) = (before.get(name), written.get(name));
        if was == ours {
            continue;
        }
        // The same server under a name with different case is the user's, unless
        // Toolport wrote that name (its gateway replacing a `Toolport` entry).
        if !latest.contains_key(name)
            && latest
                .keys()
                .any(|key| key.eq_ignore_ascii_case(name) && !written.contains_key(key))
        {
            continue;
        }
        if without_gateway_settings(name, latest.get(name)) != without_gateway_settings(name, ours)
        {
            continue;
        }
        match was {
            Some(server) => servers.insert(name.clone(), server.clone()),
            None => servers.remove(name),
        };
    }
    if servers == latest {
        return Ok(());
    }
    write_map(path, root, original.as_deref(), servers, false)
}

#[cfg(test)]
#[path = "picoclaw_tests.rs"]
mod tests;
