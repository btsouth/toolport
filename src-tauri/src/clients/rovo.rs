//! The standalone Rovo CLI and `acli rovodev` have separate homes. Each uses
//! a JSON server map and keeps the file location and disabled servers in YAML.
//! https://support.atlassian.com/rovo/docs/connect-to-an-mcp-server-in-rovo-dev-cli/
use super::*;
use serde_json::Value;

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Mcp {
    mcp_config_path: Option<String>,
    disabled_mcp_servers: Option<Vec<String>>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Config {
    mcp: Option<Mcp>,
}

// Never fall back to editing the default file when an existing config can't
// be read, or when the path depends on the CLI's working directory.
fn settings(id: &str) -> Result<(PathBuf, Mcp), String> {
    let default = client_config_path(id).ok_or("Missing Rovo home directory")?;
    let yaml = default.with_file_name("config.yml");
    let mcp = if yaml.try_exists().map_err(|e| e.to_string())? {
        let text = read_config_file(&yaml)?;
        serde_yaml::from_str::<Option<Config>>(&text)
            .map_err(|_| "Could not read the MCP settings in Rovo's config.yml")?
            .and_then(|config| config.mcp)
            .unwrap_or_default()
    } else {
        Mcp::default()
    };
    let path = match &mcp.mcp_config_path {
        None => default,
        Some(raw) => absolute_env_dir(expand_leading_tilde(Some(raw.into())))
            .filter(|p| !locations::same_path(p, &yaml))
            .ok_or("Rovo's mcp.mcpConfigPath must be an absolute path or start with ~/ and point to a file other than config.yml")?,
    };
    Ok((path, mcp))
}

pub(super) fn path(id: &str) -> Result<PathBuf, String> {
    settings(id).map(|(path, _)| path)
}

impl Mcp {
    // The Rovo Dev docs show names. The standalone CLI uses the same signatures
    // it prints when asking the user to review a server. Keep both forms safe.
    fn disabled_list(&self) -> &[String] {
        self.disabled_mcp_servers.as_deref().unwrap_or(&[])
    }

    fn disabled(&self, server: &McpServer) -> bool {
        let disabled = self.disabled_list();
        if disabled.is_empty() {
            return false;
        }
        if disabled.contains(&server.name) {
            return true;
        }
        let signature = if let Some(command) = &server.command {
            format!("stdio:{command}:{}", server.args.join(" "))
        } else if let Some(url) = &server.url {
            format!("url:{url}")
        } else {
            return false;
        };
        disabled.contains(&signature)
    }
}

pub(super) fn active(id: &str, mut servers: Vec<McpServer>) -> Result<Vec<McpServer>, String> {
    let (_, mcp) = settings(id)?;
    servers.retain(|server| !mcp.disabled(server));
    Ok(servers)
}

/// A move or a rewrite must not silently remove a server hidden from the
/// inventory, or install a gateway that Rovo would ignore.
pub(super) fn check_edit(
    id: &str,
    path: &Path,
    before: Option<&str>,
    after: Option<&str>,
    restoring_receipt: bool,
) -> Result<(), String> {
    let (current, mcp) = settings(id)?;
    // A previous file can still need a Disconnect. The current disabled
    // list applies only to the selected file, including aliases of it.
    if restoring_receipt && !locations::same_path(path, &current) {
        return Ok(());
    }
    if !restoring_receipt && path != current {
        return Err("Rovo's MCP path changed during the edit. Scan again.".into());
    }
    if mcp.disabled_list().is_empty() {
        return Ok(());
    }
    let read = |text: Option<&str>| match text.filter(|s| !s.trim().is_empty()) {
        Some(text) => read_existing_json(text, false),
        None => Ok(Value::Null),
    };
    let old = read(before)?;
    let new = read(after)?;
    for (left, right) in [(&old, &new), (&new, &old)] {
        if let Some(entries) = left["mcpServers"].as_object() {
            for (name, value) in entries {
                if right["mcpServers"].get(name) != Some(value)
                    && mcp.disabled(&json_server(name, value))
                {
                    return Err(
                        "This edit would change a server disabled in Rovo's config.yml.".into(),
                    );
                }
            }
        }
    }
    Ok(())
}

pub(super) fn entry(server: &ServerEntry) -> Value {
    let mut value = entry_to_json(server);
    // Generic remote entries use `type`. Rovo calls it `transport` and
    // documents it on local servers too.
    let transport = value
        .as_object_mut()
        .unwrap()
        .remove("type")
        .unwrap_or_else(|| Value::String("stdio".into()));
    value["transport"] = transport;
    value
}
