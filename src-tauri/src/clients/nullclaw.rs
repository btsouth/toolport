//! NullClaw reads the top-level mcp_servers object in its main config.json.
//! See nullclaw/nullclaw src/config_parse.zig and McpServerConfig in config_types.zig.
use super::*;
use serde_json::Value;

const KEY: &str = "mcp_servers";

pub(super) fn path() -> Option<PathBuf> {
    absolute_env_dir(client_path_env("NULLCLAW_HOME"))
        .map(|dir| dir.join("config.json"))
        .or_else(|| client_config_path("nullclaw"))
}

pub(super) fn root(content: &str) -> Result<Value, String> {
    if content.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let root: Value = serde_json::from_str(content).map_err(|e| diagnostics::json(&e))?;
    let cst = jsonc_parser::cst::CstRootNode::parse(content, &Default::default())
        .map_err(|e| diagnostics::jsonc(&e))?;
    let object = cst
        .object_value()
        .ok_or("NullClaw config must be an object")?;
    zcode::duplicate_keys(&object, "", "NullClaw")?;
    if let Some(map) = root.get(KEY) {
        let servers = map
            .as_object()
            .ok_or("NullClaw mcp_servers must be an object")?;
        for (name, def) in servers {
            active_fields(name, def)?;
        }
    }
    Ok(root)
}

// An explicit transport takes precedence. Without one, NullClaw uses HTTP
// when a URL is present and stdio otherwise (src/config_parse.zig).
fn active_fields(name: &str, def: &Value) -> Result<&'static [&'static str], String> {
    let transport = match def.get("transport") {
        Some(t) => t.as_str().unwrap_or_default().trim(),
        None if def.get("url").is_some() => "http",
        None => "stdio",
    };
    match transport {
        "stdio" if def["command"].as_str().is_some_and(|s| !s.is_empty()) => {
            Ok(&["command", "args", "env", "timeout_ms"])
        }
        "http" if def["url"].as_str().is_some_and(|s| !s.is_empty()) => {
            Ok(&["url", "headers", "timeout_ms"])
        }
        _ => Err(format!("Invalid or unsupported NullClaw server '{name}'")),
    }
}

/// Keep detection and credential import on the same transport, even if a
/// remote entry has a leftover command or a field from another client.
pub(super) fn normalized_server(name: &str, def: &Value) -> Result<Value, String> {
    let mut fields = serde_json::Map::new();
    for &key in active_fields(name, def)? {
        if let Some(value) = def.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    Ok(Value::Object(fields))
}

pub(super) fn parse(content: &str) -> Result<Vec<McpServer>, String> {
    let root = root(content)?;
    let mut result = Vec::new();
    if let Some(servers) = root[KEY].as_object() {
        for (name, def) in servers {
            result.push(json_server(name, &normalized_server(name, def)?));
        }
    }
    result.sort_by_key(|s| s.name.to_lowercase());
    Ok(result)
}

fn existing(path: &Path) -> Result<(Value, Option<String>), String> {
    if !mutation::exists(path) {
        return Ok((serde_json::json!({}), None));
    }
    let original = read_config_file(path)?;
    Ok((root(&original)?, Some(original)))
}

fn validate(entry: &ServerEntry) -> Result<(), String> {
    if let Some(ms) = entry.request_timeout_ms {
        crate::registry::validate_request_timeout_ms(ms)?;
    }
    match entry.transport.as_str() {
        "stdio"
            if entry.command.as_deref().is_some_and(|s| !s.is_empty()) && entry.url.is_none() =>
        {
            Ok(())
        }
        "http"
            if entry.url.as_deref().is_some_and(|s| !s.is_empty()) && entry.command.is_none() =>
        {
            Ok(())
        }
        _ => Err("NullClaw supports only stdio commands and HTTP URLs".into()),
    }
}

fn encode(entry: &ServerEntry) -> Value {
    let mut value = entry_to_json(entry);
    if let Some(ms) = entry.request_timeout_ms {
        value["timeout_ms"] = Value::from(ms);
    }
    if let Some(kind) = value.as_object_mut().and_then(|map| map.remove("type")) {
        value["transport"] = kind;
    }
    value
}

pub(super) fn write_servers(path: &Path, entries: &[ServerEntry]) -> Result<(), String> {
    entries.iter().try_for_each(validate)?;
    let (mut root, source) = existing(path)?;
    write_json_with_body(
        path,
        source.as_deref(),
        KEY,
        &mut root,
        entries,
        encode,
        false,
    )
}

pub(super) fn edit_gateway(path: &Path, entry: Option<&ServerEntry>) -> Result<(), String> {
    if let Some(entry) = entry {
        validate(entry)?;
    }
    let (mut root, source) = existing(path)?;
    edit_json_gateway_body(
        path,
        source.as_deref(),
        KEY,
        &mut root,
        entry,
        Some(encode),
        false,
    )
}
