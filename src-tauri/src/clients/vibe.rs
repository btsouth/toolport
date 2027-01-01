//! Mistral Vibe keeps MCP servers as `[[mcp_servers]]` tables in its user
//! `config.toml`: `$VIBE_HOME/config.toml`, else `~/.vibe/config.toml`.
//!
//! Each table names its server with `name` and sets the `transport` Vibe
//! requires: `stdio` with `command`/`args`/`env`, or `http` or `streamable-http`
//! (both go through Vibe's one Streamable HTTP client) with `url` and an `auth`
//! table, `type = "static"` with `headers` or `type = "oauth"`. Vibe has no SSE
//! transport. The file holds the rest of Vibe's settings too and has the shape
//! of Reasonix's, so edits go through the `toml_edit` code in `reasonix`.
//!
//! Checked against mistralai/mistral-vibe 3.2.9 (`vibe/core/config/models.py`).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value as Json;

use super::reasonix::{self, Tables};
use super::{McpServer, ServerEntry};

const UNTOUCHED: &str = "leaving the Mistral Vibe config untouched";

/// The documented keys first, in the order of Vibe's own examples.
const ORDER: [&str; 6] = ["transport", "command", "args", "env", "url", "auth"];

const MCP_SERVERS: Tables = Tables {
    key: "mcp_servers",
    client: "Mistral Vibe",
    item: "MCP server",
    items: "MCP servers",
    order: &ORDER,
    // Vibe refuses a file with two servers of one name, so there is nothing to merge.
    merge: None,
};

/// `{"mcpServers": {name: fields}, "rest": everything else}`.
pub(super) fn normalized(text: &str) -> Result<Json, String> {
    reasonix::normalized_in(&MCP_SERVERS, text)
}

/// The servers in the file, for import and the client list.
pub(super) fn servers(text: &str) -> Result<Vec<McpServer>, String> {
    Ok(reasonix::entries_in(&MCP_SERVERS, text)?
        .into_iter()
        .map(|(name, config)| {
            let text = |key: &str| config.get(key).and_then(Json::as_str);
            let transport = match text("transport") {
                Some("stdio") => "stdio",
                Some("http") | Some("streamable-http") => "http",
                // Vibe requires one of the three and refuses the file otherwise.
                _ => "unknown",
            };
            let (command, args) = argv(&config);
            McpServer {
                name,
                transport: transport.into(),
                command,
                args,
                env_keys: env_keys(&config),
                url: text("url").map(str::to_string),
            }
        })
        .collect())
}

/// The program and its arguments. Vibe takes `command` as a list, or as a string
/// it splits like a shell; `args` follow either way.
pub(super) fn argv(config: &Json) -> (Option<String>, Vec<String>) {
    let mut words = match config.get("command") {
        Some(Json::String(command)) => split_command(command),
        Some(list @ Json::Array(_)) => reasonix::strings(Some(list)),
        _ => Vec::new(),
    };
    let args = reasonix::strings(config.get("args"));
    if words.is_empty() {
        return (None, args);
    }
    let command = words.remove(0);
    words.extend(args);
    (Some(command), words)
}

/// A `command` string split as Vibe's `_split_command` splits it: into shell
/// words, except that an unquoted absolute path with spaces stays whole when it
/// names a file. A line Vibe can't split stays whole here.
fn split_command(command: &str) -> Vec<String> {
    let Some(words) = shell_words(command) else {
        return at_existing_path(command).unwrap_or_else(|| vec![command.to_string()]);
    };
    let first = words.first().map(Path::new);
    if first.is_some_and(|first| first.is_absolute() && !first.is_file()) {
        return at_existing_path(command).unwrap_or(words);
    }
    words
}

/// The longest absolute file path the line starts with, then the rest as shell
/// words (Vibe's `_split_at_existing_path`).
fn at_existing_path(command: &str) -> Option<Vec<String>> {
    let command = command.trim();
    let mut ends: Vec<usize> = command
        .char_indices()
        .filter(|&(at, c)| c.is_whitespace() && !command[..at].ends_with(char::is_whitespace))
        .map(|(at, _)| at)
        .collect();
    ends.push(command.len());
    let end = ends.into_iter().rev().find(|&end| {
        let path = Path::new(&command[..end]);
        path.is_absolute() && path.is_file()
    })?;
    let mut words = vec![command[..end].to_string()];
    words.extend(shell_words(&command[end..])?);
    Some(words)
}

/// Python's `shlex.split`, which Vibe uses, or `None` where it raises. On Windows
/// Vibe turns escapes off, so a backslash is literal and only quotes group.
fn shell_words(line: &str) -> Option<Vec<String>> {
    let escapes = !cfg!(windows);
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => words.extend(word.take()),
            '\\' if escapes => word.get_or_insert_with(String::new).push(chars.next()?),
            '\'' | '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        close if close == c => break,
                        // Inside double quotes only `\"` and `\\` are escapes.
                        '\\' if escapes && c == '"' => {
                            let next = chars.next()?;
                            if next != '"' && next != '\\' {
                                word.push('\\');
                            }
                            word.push(next);
                        }
                        other => word.push(other),
                    }
                }
            }
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(word);
    Some(words)
}

/// The header `api_key_env` fills from Vibe's environment and the variable it
/// names, unless a header of that name is set outright, which wins in Vibe.
/// `true` when that is a plain `Authorization: Bearer` token.
fn api_key(auth: &Json) -> Option<(String, String, bool)> {
    let text = |key: &str| auth.get(key).and_then(Json::as_str);
    let var = text("api_key_env").filter(|var| !var.is_empty())?;
    let header = text("api_key_header").unwrap_or("Authorization");
    let set = auth
        .get("headers")
        .and_then(Json::as_object)
        .is_some_and(|headers| headers.keys().any(|key| key.eq_ignore_ascii_case(header)));
    if set {
        return None;
    }
    let bearer = header.eq_ignore_ascii_case("authorization")
        && text("api_key_format").unwrap_or("Bearer {token}") == "Bearer {token}";
    Some((header.to_string(), var.to_string(), bearer))
}

/// The env vars a local server gets, or the headers a remote one sends: its
/// `auth` table's `headers` (top-level `headers` in Vibe's older layout, which it
/// still reads), plus the one `api_key_env` fills. A bearer token is listed by
/// its variable, as Kimi Code's `bearerTokenEnvVar` is.
fn env_keys(config: &Json) -> Vec<String> {
    let auth = config.get("auth").unwrap_or(config);
    let mut keys: Vec<String> = [config.get("env"), auth.get("headers")]
        .into_iter()
        .flatten()
        .filter_map(Json::as_object)
        .flat_map(|map| map.keys().cloned())
        .collect();
    if let Some((header, var, bearer)) = api_key(auth) {
        keys.push(if bearer { var } else { header });
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Imports consume top-level headers. A bearer token `api_key_env` names
/// becomes the server's bearer variable; OAuth and any other header from the
/// environment stay in Vibe. Each refusal is that server's alone.
pub(super) fn import_definition(mut definition: Json) -> Result<Json, String> {
    if definition
        .pointer("/auth/type")
        .is_some_and(|kind| kind != "static")
    {
        return Err(
            "Keep this server in Mistral Vibe. Toolport cannot import Vibe OAuth settings.".into(),
        );
    }
    let bearer = match api_key(definition.get("auth").unwrap_or(&definition)) {
        None => None,
        Some((_, var, true)) => Some(var),
        Some((_, _, false)) => {
            return Err("Keep this server in Mistral Vibe. Toolport cannot import Vibe environment-backed headers.".into());
        }
    };
    if let Some(headers) = definition.pointer("/auth/headers").cloned() {
        definition["headers"] = headers;
    }
    if let Some(var) = bearer {
        definition["bearerTokenEnvVar"] = Json::String(var);
    }
    Ok(definition)
}

/// Why a server has to stay in Vibe: it is turned off there, or it has a setting
/// Toolport would drop, which could bring back a tool the user blocked or start
/// the server in another folder. Values equal to Vibe's defaults are fine. Vibe
/// also reads `1` or `"true"` as true, so only a plain `false` counts as off.
pub(super) fn keep_native(name: &str, config: &Json) -> Result<(), String> {
    let on = |key: &str| config.get(key).is_some_and(|value| *value != false);
    if on("disabled") {
        return Err(format!(
            "Cannot move turned-off Mistral Vibe server '{name}': keep it in Mistral Vibe or turn it on first."
        ));
    }
    let number = |key: &str, default: f64| {
        config
            .get(key)
            .is_some_and(|value| value.as_f64() != Some(default))
    };
    let dropped = [
        (
            "disabled_tools",
            config
                .get("disabled_tools")
                .is_some_and(|tools| tools.as_array().is_none_or(|tools| !tools.is_empty())),
        ),
        ("cwd", config.get("cwd").is_some()),
        ("startup_timeout_sec", number("startup_timeout_sec", 10.0)),
        ("tool_timeout_sec", number("tool_timeout_sec", 60.0)),
        ("sampling_enabled", on("sampling_enabled")),
    ];
    match dropped.into_iter().find(|(_, set)| *set) {
        Some((field, _)) => Err(format!(
            "Keep '{name}' in Mistral Vibe. Toolport can't keep its '{field}' setting."
        )),
        None => Ok(()),
    }
}

/// Vibe's normalize_mcp_server_name replaces each non-identifier character,
/// trims separators and keeps the first 256 characters. Keep the original
/// spelling on disk, but reject names Vibe would consider identical.
fn checked(before: Option<&str>, text: String) -> Result<String, String> {
    // Unrelated edits preserve existing duplicate tables. A restore must not
    // introduce any more, even when one raw record contains several tables.
    let counts = reasonix::table_name_counts(&MCP_SERVERS, &text)?;
    if counts.values().any(|&count| count > 1) {
        let previous = reasonix::table_name_counts(&MCP_SERVERS, before.unwrap_or(""))?;
        for (name, &count) in &counts {
            if count > 1 && count > previous.get(name).copied().unwrap_or(0) {
                return Err(format!(
                    "Mistral Vibe needs distinct MCP server names; {UNTOUCHED}."
                ));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for name in counts.keys() {
        let clean: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mut normalized = clean.trim_matches(['_', '-']).to_owned();
        normalized.truncate(256);
        if normalized.is_empty() || !seen.insert(normalized) {
            return Err(format!("Mistral Vibe needs distinct, non-empty MCP server names after normalization; {UNTOUCHED}."));
        }
    }
    Ok(text)
}

/// A Toolport server as a Vibe table's fields (without `name`).
pub(super) fn config_of(entry: &ServerEntry) -> Result<Json, String> {
    // Vibe turns every other character into `_` and refuses a name left empty,
    // which would stop it loading the whole file.
    if !entry.name.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "Mistral Vibe needs letters or numbers in an MCP server name, not '{}'; {UNTOUCHED}.",
            entry.name
        ));
    }
    let values: serde_json::Map<String, Json> = entry
        .env
        .iter()
        .filter_map(|e| {
            e.value
                .as_ref()
                .map(|v| (e.key.clone(), Json::String(v.clone())))
        })
        .collect();
    let mut config = serde_json::Map::new();
    if let Some(command) = &entry.command {
        config.insert("transport".into(), "stdio".into());
        // Vibe splits a `command` string like a shell line, which would break a
        // path with spaces. Its app server writes a program it already has apart
        // from its args as a one-item list, and so does Toolport.
        config.insert("command".into(), serde_json::json!([command]));
        if !entry.args.is_empty() {
            config.insert(
                "args".into(),
                Json::Array(entry.args.iter().cloned().map(Json::String).collect()),
            );
        }
        if !values.is_empty() {
            config.insert("env".into(), Json::Object(values));
        }
    } else if let Some(url) = &entry.url {
        if entry.transport.eq_ignore_ascii_case("sse") {
            return Err(format!(
                "Mistral Vibe has no SSE transport for '{}'; {UNTOUCHED}.",
                entry.name
            ));
        }
        // The transport `vibe mcp add` uses unless told otherwise.
        config.insert("transport".into(), "streamable-http".into());
        config.insert("url".into(), Json::String(url.clone()));
        if !values.is_empty() {
            config.insert(
                "auth".into(),
                serde_json::json!({"type": "static", "headers": values}),
            );
        }
    } else {
        return Err(format!(
            "'{}' has no command or URL; {UNTOUCHED}.",
            entry.name
        ));
    }
    Ok(Json::Object(config))
}

/// Make the file's servers exactly `desired` (name -> fields), keeping every
/// table already matching byte for byte.
pub(super) fn sync(
    text: Option<&str>,
    desired: &serde_json::Map<String, Json>,
    raw: &BTreeMap<String, String>,
) -> Result<String, String> {
    reasonix::sync_in(&MCP_SERVERS, text, desired, raw).and_then(|out| checked(text, out))
}

/// Each server's table as a small document, for the move record.
pub(super) fn raw_entries(text: &str) -> Result<Vec<(String, String, Json)>, String> {
    reasonix::raw_entries_in(&MCP_SERVERS, text)
}

/// The fields of one recorded table.
pub(super) fn definition(raw: &str) -> Result<Json, String> {
    reasonix::definition_in(&MCP_SERVERS, raw)
}

/// Put recorded tables back into the file. Names already there stay as they are.
pub(super) fn append_raw(text: Option<&str>, entries: &[String]) -> Result<String, String> {
    reasonix::append_raw_in(&MCP_SERVERS, text, entries).and_then(|out| checked(text, out))
}

#[cfg(test)]
#[path = "vibe_tests.rs"]
mod tests;
