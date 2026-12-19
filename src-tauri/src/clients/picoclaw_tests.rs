use super::*;
use std::ffi::OsString;

const FORMAT: Format = Format::JsonPicoClawMcp;

fn gateway() -> ServerEntry {
    serde_json::from_value(serde_json::json!({"name":"toolport","transport":"stdio","command":"/opt/toolport/toolport-gateway","args":["--stdio"],"env":[{"key":"TOOLPORT_CLIENT_ID","value":"picoclaw"}]})).unwrap()
}

fn entry(value: Value) -> ServerEntry {
    serde_json::from_value(value).unwrap()
}

/// A PicoClaw config with settings Toolport must never touch, and `mcp` as given.
fn config(mcp: Value) -> String {
    let mut root = serde_json::json!({
        "version": 3,
        "agents": {"defaults": {"model_name": "mine", "workspace": "~/.picoclaw/workspace"}},
        "tools": {
            "web": {"enabled": true},
            "exec": {"enabled": false}
        }
    });
    if !mcp.is_null() {
        root["tools"]["mcp"] = mcp;
    }
    serde_json::to_string_pretty(&root).unwrap() + "\n"
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn connect(path: &Path) -> Result<(), String> {
    edit_format(FORMAT, path, Some(&gateway()), true)
}

fn disconnect(path: &Path) -> Result<(), String> {
    edit_format(FORMAT, path, None, true)
}

/// Everything but `tools.mcp`, which is the only part Toolport may change.
fn unrelated(root: &Value) -> Value {
    let mut root = root.clone();
    root["tools"].as_object_mut().unwrap().remove("mcp");
    root
}

struct Dir(PathBuf);
impl Dir {
    fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "toolport-picoclaw-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn file(&self, text: &str) -> PathBuf {
        let path = self.0.join("config.json");
        std::fs::write(&path, text).unwrap();
        path
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn picoclaw_is_registered_as_whole_app_state() {
    let def = find_def("picoclaw").unwrap();
    assert_eq!(def.name, "PicoClaw");
    assert!(matches!(def.format, Format::JsonPicoClawMcp));
    assert!(config_is_whole_app_state("picoclaw"));
}

#[test]
fn picoclaw_path_follows_config_then_home_then_default() {
    let dir = Dir::new("paths");
    let home = dir.0.join("home");
    let file = dir.0.join("elsewhere").join("pico.json");
    let custom = dir.0.join("custom-home");
    fn env(config: Option<&Path>, picohome: Option<&Path>) -> impl Fn(&str) -> Option<OsString> {
        let config = config.map(|p| p.as_os_str().to_owned());
        let picohome = picohome.map(|p| p.as_os_str().to_owned());
        move |key: &str| match key {
            "PICOCLAW_CONFIG" => config.clone(),
            "PICOCLAW_HOME" => picohome.clone(),
            _ => None,
        }
    }
    let default = home.join(".picoclaw").join("config.json");
    assert_eq!(
        resolve_path(Some(&home), &env(None, None)),
        Some(default.clone())
    );
    // PICOCLAW_HOME moves the folder; PICOCLAW_CONFIG names the file and wins.
    assert_eq!(
        resolve_path(Some(&home), &env(None, Some(&custom))),
        Some(custom.join("config.json"))
    );
    assert_eq!(
        resolve_path(Some(&home), &env(Some(&file), Some(&custom))),
        Some(file.clone())
    );
    assert_eq!(
        resolve_path(Some(&home), &env(Some(&file), None)),
        Some(file)
    );
    // PicoClaw treats an empty variable as unset.
    let empty = |key: &str| -> Option<OsString> {
        matches!(key, "PICOCLAW_CONFIG" | "PICOCLAW_HOME").then(OsString::new)
    };
    assert_eq!(resolve_path(Some(&home), &empty), Some(default));
    // A relative value depends on PicoClaw's working directory: unresolved,
    // never a guess at another file.
    let relative = Path::new("relative");
    assert_eq!(
        resolve_path(Some(&home), &env(Some(relative), Some(&custom))),
        None
    );
    assert_eq!(resolve_path(Some(&home), &env(None, Some(relative))), None);
}

#[test]
fn picoclaw_detection_reads_the_file_its_variables_select() {
    let fixture = paths_tests::Fixture::new("picoclaw-env");
    let custom = fixture.data.dir.join("pico-home");
    let file = fixture.data.dir.join("pico-config").join("config.json");
    let _home = EnvRestore::set("PICOCLAW_HOME", &custom);
    assert_eq!(path(), Some(custom.join("config.json")));
    let _config = EnvRestore::set("PICOCLAW_CONFIG", &file);
    assert_eq!(path(), Some(file.clone()));
    paths_tests::write(
        &file,
        &serde_json::json!({"tools":{"mcp":{"enabled":true,"servers":{
            "native":{"enabled":true,"command":"node"}
        }}}}),
    );
    let client = detect_client("picoclaw").unwrap();
    assert_eq!(client.config_path, file.display().to_string());
    assert_eq!(client.servers.len(), 1);
    assert_eq!(client.servers[0].name, "native");
}

#[test]
fn picoclaw_reads_its_documented_examples() {
    // docs/reference/tools_configuration.md, "Configuration Examples" 1 and 2, and
    // the stored shape in docs/reference/mcp-cli.md.
    let content = r#"{
      "tools": {
        "mcp": {
          "enabled": true,
          "servers": {
            "filesystem": {
              "enabled": true,
              "command": "npx",
              "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
            },
            "remote-mcp": {
              "enabled": true,
              "type": "sse",
              "url": "https://example.com/mcp",
              "headers": {"Authorization": "Bearer YOUR_TOKEN"}
            },
            "sqlite": {
              "enabled": true,
              "type": "stdio",
              "command": "npx",
              "args": ["-y", "@modelcontextprotocol/server-sqlite", "--db", "./mydb.db"],
              "deferred": true
            },
            "context7": {"enabled": true, "type": "http", "url": "https://mcp.context7.com/mcp"},
            "streamable": {"enabled": true, "type": " Streamable-HTTP ", "url": "https://s.example.com/mcp"},
            "inferred": {"enabled": true, "url": "https://i.example.com/mcp", "command": "unused"},
            "off": {"enabled": false, "command": "node"},
            "unset": {"command": "node"}
          }
        }
      }
    }"#;
    let servers = parse_client_content(FORMAT, content).unwrap();
    let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
    // A server without `enabled: true` never starts, so it isn't listed.
    assert_eq!(
        names,
        [
            "context7",
            "filesystem",
            "inferred",
            "remote-mcp",
            "sqlite",
            "streamable"
        ]
    );
    let by_name = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
    let fs = by_name("filesystem");
    assert_eq!(fs.transport, "stdio");
    assert_eq!(fs.command.as_deref(), Some("npx"));
    assert_eq!(fs.args[1], "@modelcontextprotocol/server-filesystem");
    let remote = by_name("remote-mcp");
    assert_eq!(remote.transport, "sse");
    assert_eq!(remote.url.as_deref(), Some("https://example.com/mcp"));
    assert_eq!(remote.env_keys, ["Authorization"]);
    assert_eq!(by_name("sqlite").transport, "stdio");
    assert_eq!(by_name("context7").transport, "http");
    assert_eq!(by_name("streamable").transport, "http");
    // With no type, PicoClaw checks the URL before the command.
    assert_eq!(by_name("inferred").transport, "sse");
    assert!(by_name("inferred").command.is_none());
    assert!(!serde_json::to_string(&servers)
        .unwrap()
        .contains("YOUR_TOKEN"));
}

#[test]
fn picoclaw_write_servers_round_trips() {
    let dir = Dir::new("round-trip");
    let path = dir.file(&config(Value::Null));
    let before = read(&path);
    let local = entry(
        serde_json::json!({"name":"local","transport":"stdio","command":"npx","args":["-y","pkg"],"env":[{"key":"TOKEN","value":"plain"}]}),
    );
    let http = entry(
        serde_json::json!({"name":"http","transport":"http","url":"https://h.example.com/mcp","env":[{"key":"Authorization","value":"Bearer fixture"}]}),
    );
    let sse = entry(
        serde_json::json!({"name":"events","transport":"sse","url":"https://e.example.com/sse"}),
    );
    write_format(FORMAT, &path, &[local, http, sse], true).unwrap();
    let root = read(&path);
    assert_eq!(unrelated(&root), unrelated(&before));
    assert_eq!(root["tools"]["mcp"]["enabled"], true);
    let servers = &root["tools"]["mcp"]["servers"];
    assert_eq!(
        servers["local"],
        serde_json::json!({"enabled":true,"type":"stdio","command":"npx","args":["-y","pkg"],"env":{"TOKEN":"plain"}})
    );
    assert_eq!(
        servers["http"],
        serde_json::json!({"enabled":true,"type":"http","url":"https://h.example.com/mcp","headers":{"Authorization":"Bearer fixture"}})
    );
    assert_eq!(servers["events"]["type"], "sse");
    let read_back = parse_client_content(FORMAT, &std::fs::read_to_string(&path).unwrap()).unwrap();
    let summary: Vec<_> = read_back
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.transport.as_str(),
                s.command.clone(),
                s.url.clone(),
                s.env_keys.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (
                "events",
                "sse",
                None,
                Some("https://e.example.com/sse".into()),
                vec![]
            ),
            (
                "http",
                "http",
                None,
                Some("https://h.example.com/mcp".into()),
                vec!["Authorization".to_string()]
            ),
            (
                "local",
                "stdio",
                Some("npx".into()),
                None,
                vec!["TOKEN".to_string()]
            ),
        ]
    );
    // PicoClaw refuses unknown fields, so a working directory is refused, not dropped.
    let mut cwd = entry(serde_json::json!({"name":"cwd","transport":"stdio","command":"node"}));
    cwd.cwd = Some("/srv".into());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(write_format(FORMAT, &path, &[cwd], true)
        .unwrap_err()
        .contains("working directory"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn picoclaw_connect_and_disconnect_keep_other_servers_and_settings() {
    let dir = Dir::new("keep");
    let original = config(serde_json::json!({
        "enabled": true,
        "discovery": {"enabled": true, "ttl": 5},
        "max_inline_text_chars": 4096,
        "servers": {
            "github": {"enabled": true, "command": "npx", "args": ["-y", "gh"], "env": {"GITHUB_TOKEN": "secret"}},
            "later": {"enabled": false, "type": "http", "url": "https://later.example.com/mcp", "deferred": true}
        }
    }));
    let path = dir.file(&original);
    let before = read(&path);
    connect(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    // The shared JSON rewrite leaves every other top-level key's text as it was.
    assert!(text.contains("\"model_name\": \"mine\""));
    let root = read(&path);
    assert_eq!(unrelated(&root), unrelated(&before));
    let mcp = &root["tools"]["mcp"];
    assert_eq!(mcp["enabled"], true);
    assert_eq!(mcp["discovery"], before["tools"]["mcp"]["discovery"]);
    assert_eq!(mcp["max_inline_text_chars"], 4096);
    assert_eq!(
        mcp["servers"]["github"],
        before["tools"]["mcp"]["servers"]["github"]
    );
    assert_eq!(
        mcp["servers"]["later"],
        before["tools"]["mcp"]["servers"]["later"]
    );
    let gw = &mcp["servers"][GATEWAY_ENTRY_NAME];
    assert_eq!(gw["enabled"], true);
    assert_eq!(gw["type"], "stdio");
    assert_eq!(gw["command"], "/opt/toolport/toolport-gateway");
    assert_eq!(gw["env"]["TOOLPORT_CLIENT_ID"], "picoclaw");
    // Only PicoClaw's own server fields, since it refuses unknown ones.
    for key in gw.as_object().unwrap().keys() {
        assert!(
            ["enabled", "type", "command", "args", "env"].contains(&key.as_str()),
            "{key}"
        );
    }

    disconnect(&path).unwrap();
    // Other servers remain, so MCP stays on and the file is back to the original.
    assert_eq!(read(&path), before);
}

#[test]
fn picoclaw_connect_leaves_file_untouched_when_mcp_is_off_and_another_server_is_on() {
    let dir = Dir::new("refuse");
    for mcp in [
        serde_json::json!({"enabled": false, "servers": {"github": {"enabled": true, "command": "npx"}}}),
        // A missing flag is PicoClaw's default, off.
        serde_json::json!({"servers": {"github": {"enabled": true, "url": "https://g.example.com/mcp"}}}),
    ] {
        let original = config(mcp);
        let path = dir.file(&original);
        let error = connect(&path).unwrap_err();
        assert!(error.contains("Turn on MCP in PicoClaw"), "{error}");
        assert!(error.contains("'github'"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Moving servers into the gateway would turn MCP on too.
        let migrate = validate_import(&path, &["github".to_string()], true).unwrap_err();
        assert!(migrate.contains("Turn on MCP in PicoClaw"), "{migrate}");
        let gw = gateway();
        assert!(write_format(FORMAT, &path, &[gw], true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // A plain import doesn't change PicoClaw's config, so it isn't refused.
        validate_import(&path, &["github".to_string()], false).unwrap();
    }
}

#[test]
fn picoclaw_production_connect_refusal_leaves_exact_bytes() {
    let fixture = paths_tests::Fixture::new("picoclaw-refuse");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Odd spacing and key order, so any rewrite would show.
    let original = "{\"tools\":{\"mcp\":{\"servers\":{\"a\":{\"command\":\"node\",\"enabled\":true}},\"enabled\":false}},  \"agents\":{}}\n";
    std::fs::write(&path, original).unwrap();
    let error = install_gateway("picoclaw", None).unwrap_err();
    assert!(error.contains("Turn on MCP in PicoClaw"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
}

#[test]
fn picoclaw_connect_turns_mcp_on_when_nothing_else_would_start() {
    let dir = Dir::new("turn-on");
    // Edge cases: no `tools`, no `mcp`, no `servers`, an empty map, and
    // only turned-off servers. None of these starts another server.
    let cases = [
        "{}".to_string(),
        "{\"agents\": {\"defaults\": {}}}".to_string(),
        config(Value::Null),
        config(serde_json::json!({"enabled": false})),
        config(serde_json::json!({"enabled": false, "servers": {}})),
        config(
            serde_json::json!({"enabled": false, "servers": {"a": {"enabled": false, "command": "node"}, "b": {"command": "node"}}}),
        ),
    ];
    for original in cases {
        let path = dir.file(&original);
        let before = read(&path);
        connect(&path).unwrap();
        let root = read(&path);
        assert_eq!(root["tools"]["mcp"]["enabled"], true, "{original}");
        assert_eq!(
            root["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME]["enabled"],
            true
        );
        let mut others = root["tools"]["mcp"]["servers"].clone();
        others.as_object_mut().unwrap().remove(GATEWAY_ENTRY_NAME);
        let before_servers = before
            .pointer("/tools/mcp/servers")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        assert_eq!(others, before_servers, "{original}");
        if before.get("tools").is_some() {
            let mut kept = root.clone();
            let mut was = before.clone();
            for value in [&mut kept, &mut was] {
                if let Some(tools) = value["tools"].as_object_mut() {
                    tools.remove("mcp");
                }
            }
            assert_eq!(kept, was);
        } else {
            let mut kept = root.clone();
            kept.as_object_mut().unwrap().remove("tools");
            assert_eq!(kept, before);
        }
    }
}

#[test]
fn picoclaw_reconnect_is_idempotent() {
    let dir = Dir::new("twice");
    let path = dir.file(&config(serde_json::json!({
        "enabled": false,
        "servers": {"a": {"enabled": false, "command": "node"}}
    })));
    connect(&path).unwrap();
    let once = std::fs::read_to_string(&path).unwrap();
    // Our own enabled entry doesn't count as another server that MCP would start.
    connect(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), once);
    let root = read(&path);
    assert_eq!(
        root["tools"]["mcp"]["servers"].as_object().unwrap().len(),
        2
    );
}

#[test]
fn picoclaw_disconnect_turns_mcp_off_only_with_the_last_server() {
    let dir = Dir::new("last");
    // No other server: MCP goes off and the empty map goes, as `picoclaw mcp remove` does.
    let path = dir.file(&config(Value::Null));
    connect(&path).unwrap();
    disconnect(&path).unwrap();
    let root = read(&path);
    assert_eq!(root["tools"]["mcp"], serde_json::json!({"enabled": false}));
    assert_eq!(
        unrelated(&root),
        unrelated(&read(&dir.file(&config(Value::Null))))
    );

    // A server added after Connect keeps MCP on.
    let path = dir.file(&config(Value::Null));
    connect(&path).unwrap();
    let mut root = read(&path);
    root["tools"]["mcp"]["servers"]["added"] =
        serde_json::json!({"enabled": true, "command": "node"});
    std::fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    disconnect(&path).unwrap();
    let root = read(&path);
    assert_eq!(root["tools"]["mcp"]["enabled"], true);
    assert_eq!(
        root["tools"]["mcp"]["servers"],
        serde_json::json!({"added": {"enabled": true, "command": "node"}})
    );

    // Turned-off servers still count as servers: MCP is left as it is.
    let path = dir.file(&config(serde_json::json!({
        "enabled": false,
        "servers": {"a": {"enabled": false, "command": "node"}}
    })));
    connect(&path).unwrap();
    disconnect(&path).unwrap();
    let root = read(&path);
    assert_eq!(root["tools"]["mcp"]["enabled"], true);
    assert_eq!(
        root["tools"]["mcp"]["servers"],
        serde_json::json!({"a": {"enabled": false, "command": "node"}})
    );

    // Nothing of ours to remove: no write at all.
    let original = config(serde_json::json!({"enabled": true, "servers": {}}));
    let path = dir.file(&original);
    disconnect(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn picoclaw_repair_keeps_a_turned_off_gateway_and_its_settings() {
    let dir = Dir::new("repair");
    let path = dir.file(&config(serde_json::json!({
        "enabled": true,
        "servers": {"toolport": {"enabled": false, "deferred": true, "type": "stdio", "command": "/old/toolport-gateway", "args": []}}
    })));
    connect(&path).unwrap();
    let gw = read(&path)["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME].clone();
    assert_eq!(gw["enabled"], false);
    assert_eq!(gw["deferred"], true);
    assert_eq!(gw["command"], "/opt/toolport/toolport-gateway");
}

#[test]
fn picoclaw_refuses_malformed_mcp_sections_without_writing() {
    let dir = Dir::new("malformed");
    for original in [
        "[]",
        r#"{"tools": []}"#,
        r#"{"tools": {"mcp": []}}"#,
        r#"{"tools": {"mcp": {"enabled": "yes"}}}"#,
        r#"{"tools": {"mcp": {"servers": []}}}"#,
        r#"{"tools": {"mcp": {"enabled": true}}, "tools": {}}"#,
        "{\"tools\": {}, // comment\n}",
    ] {
        let path = dir.file(original);
        assert!(connect(&path).is_err(), "{original}");
        assert!(disconnect(&path).is_err(), "{original}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn picoclaw_import_keeps_only_the_active_transport_and_refuses_env_files() {
    let remote = normalized_server(
        "r",
        &serde_json::json!({"enabled": true, "deferred": true, "url": "https://r.example.com/mcp", "headers": {"X": "1"}, "command": "unused", "env": {"IGNORED": "v"}}),
    )
    .unwrap();
    assert_eq!(
        remote,
        serde_json::json!({"type": "sse", "url": "https://r.example.com/mcp", "headers": {"X": "1"}})
    );
    let local = normalized_server(
        "l",
        &serde_json::json!({"enabled": true, "type": "stdio", "command": "node", "args": ["s.js"], "env": {"K": "v"}, "url": "https://unused.example.com"}),
    )
    .unwrap();
    assert_eq!(
        local,
        serde_json::json!({"type": "stdio", "command": "node", "args": ["s.js"], "env": {"K": "v"}})
    );
    let dir = Dir::new("import");
    let path = dir.file(&config(serde_json::json!({"enabled": true, "servers": {
        "file": {"enabled": true, "command": "node", "env_file": ".env"},
        "off": {"enabled": false, "command": "node"},
        "ok": {"enabled": true, "command": "node"}
    }})));
    let error = validate_import(&path, &["file".to_string()], false).unwrap_err();
    assert!(error.contains("env_file"), "{error}");
    validate_import(&path, &["ok".to_string()], true).unwrap();
    let error = validate_import(&path, &["off".to_string()], true).unwrap_err();
    assert!(error.contains("turned-off"), "{error}");
}

#[test]
fn picoclaw_production_connect_and_disconnect_restore_the_original_bytes() {
    let fixture = paths_tests::Fixture::new("picoclaw-connect");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = config(serde_json::json!({
        "enabled": false,
        "servers": {"a": {"enabled": false, "command": "node"}}
    }));
    std::fs::write(&path, &original).unwrap();
    install_gateway("picoclaw", None).unwrap();
    let connected = read(&path);
    assert_eq!(connected["tools"]["mcp"]["enabled"], true);
    assert!(detect_client("picoclaw").unwrap().gateway_installed);
    let outcome = uninstall_gateway("picoclaw").unwrap();
    finish_uninstall("picoclaw", &outcome).unwrap();
    // Unchanged since Connect: Disconnect puts the original bytes back.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn picoclaw_production_disconnect_after_user_edits_keeps_mcp_on_for_their_servers() {
    let fixture = paths_tests::Fixture::new("picoclaw-edited");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, config(Value::Null)).unwrap();
    install_gateway("picoclaw", None).unwrap();
    // The user adds a server and changes a setting while connected.
    let mut root = read(&path);
    root["tools"]["mcp"]["servers"]["added"] =
        serde_json::json!({"enabled": true, "type": "stdio", "command": "node"});
    root["agents"]["defaults"]["model_name"] = serde_json::json!("changed");
    paths_tests::write(&path, &root);
    let outcome = uninstall_gateway("picoclaw").unwrap();
    finish_uninstall("picoclaw", &outcome).unwrap();
    let after = read(&path);
    assert_eq!(after["agents"]["defaults"]["model_name"], "changed");
    assert_eq!(after["tools"]["mcp"]["enabled"], true);
    assert_eq!(
        after["tools"]["mcp"]["servers"],
        serde_json::json!({"added": {"enabled": true, "type": "stdio", "command": "node"}})
    );
    assert_eq!(after["tools"]["web"], serde_json::json!({"enabled": true}));
}

#[test]
fn picoclaw_production_disconnect_after_user_edits_turns_mcp_off_with_no_server_left() {
    let fixture = paths_tests::Fixture::new("picoclaw-edited-empty");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, config(Value::Null)).unwrap();
    install_gateway("picoclaw", None).unwrap();
    let mut root = read(&path);
    root["agents"]["defaults"]["model_name"] = serde_json::json!("changed");
    paths_tests::write(&path, &root);
    let outcome = uninstall_gateway("picoclaw").unwrap();
    finish_uninstall("picoclaw", &outcome).unwrap();
    let after = read(&path);
    assert_eq!(after["agents"]["defaults"]["model_name"], "changed");
    assert_eq!(after["tools"]["mcp"], serde_json::json!({"enabled": false}));
}

/// Toolport's gateway as a launch repair rewrites it: same entry, new binary.
fn repaired_gateway(command: &str) -> ServerEntry {
    let mut gateway = gateway();
    gateway.command = Some(command.into());
    gateway
}

#[test]
fn picoclaw_repair_keeps_mcp_off_after_the_user_turned_it_off() {
    let dir = Dir::new("mcp-off");
    // Connect, then the user turns MCP off in PicoClaw.
    let path = dir.file(&config(Value::Null));
    connect(&path).unwrap();
    let mut root = read(&path);
    root["tools"]["mcp"]["enabled"] = Value::Bool(false);
    std::fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    // The launch repair points the entry at the new binary and leaves MCP off.
    edit_format(
        FORMAT,
        &path,
        Some(&repaired_gateway("/new/toolport-gateway")),
        true,
    )
    .unwrap();
    let root = read(&path);
    assert_eq!(root["tools"]["mcp"]["enabled"], false);
    let gw = &root["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME];
    assert_eq!(gw["command"], "/new/toolport-gateway");
    assert_eq!(gw["enabled"], true);

    // Another enabled server: the repair still goes through, since nothing new
    // starts, rather than failing on every launch. MCP stays off.
    let mut root = read(&path);
    root["tools"]["mcp"]["servers"]["git"] =
        serde_json::json!({"enabled": true, "type": "stdio", "command": "git-mcp"});
    std::fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    edit_format(
        FORMAT,
        &path,
        Some(&repaired_gateway("/newer/toolport-gateway")),
        true,
    )
    .unwrap();
    let after = read(&path);
    assert_eq!(after["tools"]["mcp"]["enabled"], false);
    assert_eq!(
        after["tools"]["mcp"]["servers"]["git"],
        root["tools"]["mcp"]["servers"]["git"]
    );
    assert_eq!(
        after["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME]["command"],
        "/newer/toolport-gateway"
    );
    assert_eq!(unrelated(&after), unrelated(&root));

    // write_servers follows the same rule.
    write_servers(&path, &[repaired_gateway("/newest/toolport-gateway")]).unwrap();
    assert_eq!(read(&path)["tools"]["mcp"]["enabled"], false);

    // Without Toolport's entry, MCP off with another server on is still refused.
    let original = config(serde_json::json!({
        "enabled": false,
        "servers": {"git": {"enabled": true, "command": "git-mcp"}}
    }));
    let path = dir.file(&original);
    assert!(connect(&path)
        .unwrap_err()
        .contains("Turn on MCP in PicoClaw"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn picoclaw_production_launch_repair_keeps_mcp_off_and_does_not_fail() {
    let fixture = paths_tests::Fixture::new("picoclaw-repair-off");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, config(Value::Null)).unwrap();
    install_gateway("picoclaw", None).unwrap();
    // The user turns MCP off and adds a server of their own.
    let mut root = read(&path);
    root["tools"]["mcp"]["enabled"] = Value::Bool(false);
    root["tools"]["mcp"]["servers"]["git"] =
        serde_json::json!({"enabled": true, "type": "stdio", "command": "git-mcp"});
    paths_tests::write(&path, &root);
    // A newer gateway binary: the launch repair rewrites the entry.
    let current = fixture.data.dir.join("bin").join("toolport-gateway-10.0.0");
    std::fs::write(&current, "fixture").unwrap();
    let current = current.to_str().unwrap();
    let mut rows = vec![read_client(&find_def("picoclaw").unwrap())];
    apply_entry_states(&mut rows, &HashMap::new());
    let outcome = repoint_stale_gateways_in(current, rows, &HashMap::new());
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
    assert!(
        outcome.repointed.iter().any(|(id, _)| id == "picoclaw"),
        "{:?}",
        outcome
            .repointed
            .iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    );
    let after = read(&path);
    assert_eq!(after["tools"]["mcp"]["enabled"], false);
    assert_eq!(
        after["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME]["command"],
        current
    );
    assert_eq!(
        after["tools"]["mcp"]["servers"]["git"],
        root["tools"]["mcp"]["servers"]["git"]
    );
}

#[test]
fn picoclaw_new_config_gets_the_current_schema_version() {
    let dir = Dir::new("version");
    // No file, and an empty one: PicoClaw's current version is written, so it
    // doesn't migrate the file as version 0.
    let path = dir.0.join("config.json");
    connect(&path).unwrap();
    assert_eq!(read(&path)["version"], 3);
    let path = dir.file("  \n");
    connect(&path).unwrap();
    assert_eq!(read(&path)["version"], 3);
    // An existing file keeps whatever version it has, or none.
    let path = dir.file("{\"agents\": {\"defaults\": {}}}");
    connect(&path).unwrap();
    assert!(read(&path).get("version").is_none());
    let path = dir.file(&config(Value::Null).replace("\"version\": 3", "\"version\": 2"));
    connect(&path).unwrap();
    assert_eq!(read(&path)["version"], 2);
}

#[test]
fn picoclaw_move_restore_names_the_level_that_is_not_an_object() {
    let fixture = paths_tests::Fixture::new("picoclaw-restore-shape");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        config(serde_json::json!({"enabled": true, "servers": {"git": {"enabled": true, "command": "git-mcp"}}})),
    )
    .unwrap();
    moved::record("picoclaw", FORMAT, &path).unwrap();
    let broken = "{\"tools\": {\"mcp\": []}}\n";
    std::fs::write(&path, broken).unwrap();
    let error = match moved::restore("picoclaw", FORMAT, &path) {
        Err(error) => error,
        Ok(_) => panic!("a non-object tools.mcp must be refused"),
    };
    assert!(error.contains("'tools.mcp' must be an object"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
}

#[test]
fn picoclaw_path_honors_its_variables_without_a_home() {
    let file = std::env::temp_dir().join("pico.json");
    let dir = std::env::temp_dir().join("pico-home");
    let set = |key: &str| match key {
        "PICOCLAW_CONFIG" => Some(file.clone().into_os_string()),
        _ => None,
    };
    assert_eq!(resolve_path(None, &set), Some(file.clone()));
    let home = |key: &str| (key == "PICOCLAW_HOME").then(|| dir.clone().into_os_string());
    assert_eq!(resolve_path(None, &home), Some(dir.join("config.json")));
    assert_eq!(resolve_path(None, &|_: &str| None), None);
}

#[test]
fn picoclaw_lists_entries_in_toolport_slot_even_when_turned_off() {
    let content = config(serde_json::json!({"enabled": true, "servers": {
        "toolport": {"enabled": false, "type": "stdio", "command": "/old/toolport-gateway", "args": []},
        "off": {"enabled": false, "command": "node"},
        "on": {"enabled": true, "command": "node"}
    }}));
    let names: Vec<_> = parse(&content)
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["on", "toolport"]);
    // A turned-off entry of the user's own in Toolport's slot, local or remote, is
    // listed too, so Connect sees the slot taken and asks before replacing it.
    for custom in [
        serde_json::json!({"enabled": false, "command": "node", "args": ["mine.js"]}),
        serde_json::json!({"enabled": false, "type": "http", "url": "https://mine.example.com/mcp"}),
    ] {
        let content = config(serde_json::json!({"enabled": true, "servers": {"toolport": custom}}));
        let rows = parse(&content).unwrap();
        assert_eq!(rows.len(), 1, "{custom}");
        assert!(owned_gateway_entry(&rows).is_some(), "{custom}");
    }
}

#[test]
fn picoclaw_production_turned_off_gateway_stays_connected() {
    let fixture = paths_tests::Fixture::new("picoclaw-gateway-off");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, config(Value::Null)).unwrap();
    install_gateway("picoclaw", None).unwrap();
    let mut root = read(&path);
    root["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME]["enabled"] = Value::Bool(false);
    paths_tests::write(&path, &root);
    assert!(detect_client("picoclaw").unwrap().gateway_installed);
    // Disconnect still removes it, even though the file changed since Connect.
    let outcome = uninstall_gateway("picoclaw").unwrap();
    finish_uninstall("picoclaw", &outcome).unwrap();
    assert_eq!(
        read(&path)["tools"]["mcp"],
        serde_json::json!({"enabled": false})
    );
}

#[test]
fn picoclaw_production_turned_off_custom_entry_in_toolport_slot_is_customized() {
    let fixture = paths_tests::Fixture::new("picoclaw-custom-off");
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        config(serde_json::json!({"enabled": true, "servers": {
            "toolport": {"enabled": false, "command": "node", "args": ["mine.js"]}
        }})),
    )
    .unwrap();
    let row = detect_client("picoclaw").unwrap();
    assert!(row.gateway_installed);
    assert_eq!(
        resolve_entry_state(&row.servers, None),
        GatewayEntryState::Customized
    );
}

/// Connect, then let `edit` change the file, then Disconnect; returns the servers left.
fn disconnect_after(label: &str, servers: Value, edit: impl Fn(&mut Value)) -> Value {
    let fixture = paths_tests::Fixture::new(label);
    let path = fixture.home.join(".picoclaw/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        config(serde_json::json!({"enabled": true, "servers": servers})),
    )
    .unwrap();
    install_gateway("picoclaw", None).unwrap();
    let mut root = read(&path);
    root["agents"]["defaults"]["model_name"] = serde_json::json!("changed");
    edit(&mut root);
    paths_tests::write(&path, &root);
    let outcome = uninstall_gateway("picoclaw").unwrap();
    finish_uninstall("picoclaw", &outcome).unwrap();
    let after = read(&path);
    assert_eq!(after["agents"]["defaults"]["model_name"], "changed");
    after["tools"]["mcp"]["servers"].clone()
}

#[test]
fn picoclaw_production_disconnect_after_edits_restores_the_entry_connect_replaced() {
    let custom = serde_json::json!({"enabled": true, "command": "node", "args": ["mine.js"]});
    let git = serde_json::json!({"enabled": true, "command": "git-mcp"});
    let left = disconnect_after(
        "picoclaw-reset",
        serde_json::json!({"toolport": custom, "git": git}),
        |_| {},
    );
    assert_eq!(left, serde_json::json!({"toolport": custom, "git": git}));
    // The same under a name that differs from Toolport's only in case.
    let left = disconnect_after(
        "picoclaw-reset-case",
        serde_json::json!({"Toolport": custom, "git": git}),
        |_| {},
    );
    assert_eq!(left, serde_json::json!({"Toolport": custom, "git": git}));
}

#[test]
fn picoclaw_production_disconnect_after_edits_keeps_what_the_user_changed() {
    let git = serde_json::json!({"enabled": true, "command": "git-mcp"});
    // The user's own `conduit`, added after Connect, stays.
    let conduit = serde_json::json!({"enabled": true, "type": "stdio", "command": "my-conduit"});
    let left = disconnect_after(
        "picoclaw-conduit",
        serde_json::json!({"git": git}),
        |root| {
            root["tools"]["mcp"]["servers"]["conduit"] = conduit.clone();
        },
    );
    assert_eq!(left, serde_json::json!({"git": git, "conduit": conduit}));
    // A gateway entry the user pointed at their own wrapper stays too.
    let left = disconnect_after(
        "picoclaw-wrapper",
        serde_json::json!({"git": git}),
        |root| {
            root["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME]["command"] =
                serde_json::json!("custom-wrapper");
        },
    );
    assert_eq!(left[GATEWAY_ENTRY_NAME]["command"], "custom-wrapper");
    assert_eq!(left["git"], git);
    // Turning the gateway off or deferring it is not a change of its own: it leaves.
    let left = disconnect_after(
        "picoclaw-deferred",
        serde_json::json!({"git": git}),
        |root| {
            let gateway = &mut root["tools"]["mcp"]["servers"][GATEWAY_ENTRY_NAME];
            gateway["enabled"] = Value::Bool(false);
            gateway["deferred"] = Value::Bool(true);
        },
    );
    assert_eq!(left, serde_json::json!({"git": git}));
}

#[test]
fn picoclaw_production_disconnect_after_edits_removes_an_older_gateway() {
    let git = serde_json::json!({"enabled": true, "command": "git-mcp"});
    let left = disconnect_after(
        "picoclaw-legacy",
        serde_json::json!({
            "git": git,
            "conduit": {"enabled": true, "type": "stdio", "command": "/old/conduit-gateway"}
        }),
        |_| {},
    );
    assert_eq!(left, serde_json::json!({"git": git}));
}

#[test]
fn picoclaw_import_refuses_deferred_servers() {
    let dir = Dir::new("deferred");
    let path = dir.file(&config(serde_json::json!({"enabled": true, "servers": {
        "hidden": {"enabled": true, "deferred": true, "command": "node"},
        "shown": {"enabled": true, "deferred": false, "command": "node"},
        "default": {"enabled": true, "deferred": null, "command": "node"}
    }})));
    for name in ["hidden", "shown"] {
        let error = validate_import(&path, &[name.to_string()], true).unwrap_err();
        assert!(error.contains("deferred"), "{error}");
    }
    validate_import(&path, &["default".to_string()], true).unwrap();
}
