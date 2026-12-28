use super::*;

/// Settings first, then the four examples from Vibe's MCP servers page, each
/// transport and both `auth` types, with a comment Vibe's users keep.
const CONFIG: &str = r#"# Mistral Vibe configuration.
active_model = "devstral"   # the default model
default_approval_policy = "ask"

[[models]]
name = "devstral-2"
provider = "mistral"
alias = "devstral"

# Local and remote MCP servers.
[[mcp_servers]]
name = "fetch_server"
transport = "stdio"
command = "uvx"   # keep this note
args = ["mcp-server-fetch"]
env = { "DEBUG" = "1", "LOG_LEVEL" = "info" }

[[mcp_servers]]
name = "linear"
transport = "streamable-http"
url = "https://mcp.linear.app/mcp"

[mcp_servers.auth]
type = "oauth"
scopes = []

[[mcp_servers]]
name = "my_streamable_server"
transport = "streamable-http"
url = "http://localhost:8001"

[mcp_servers.auth]
type = "static"
api_key_env = "MY_API_KEY_ENV_VAR"
api_key_header = "X-API-Key"
api_key_format = "{token}"

[[mcp_servers]]
name = "my_http_server"
transport = "http"
url = "http://localhost:8000"

[mcp_servers.auth]
type = "static"
headers = { "X-Client" = "vibe" }
api_key_env = "MY_API_KEY_ENV_VAR"
api_key_header = "Authorization"
api_key_format = "Bearer {token}"
"#;

fn stdio(name: &str) -> ServerEntry {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "transport": "stdio",
        "command": "/opt/toolport/toolport-gateway",
        "args": ["--stdio"],
        "env": [{"key": "TOOLPORT_CLIENT_ID", "value": "mistral-vibe"}],
    }))
    .unwrap()
}

fn remote(transport: &str) -> ServerEntry {
    serde_json::from_value(serde_json::json!({
        "name": "remote", "transport": transport, "url": "https://example.test/mcp",
        "env": [{"key": "Authorization", "value": "Bearer x"}],
    }))
    .unwrap()
}

fn desired(text: &str) -> serde_json::Map<String, Json> {
    normalized(text).unwrap()[reasonix::KEY]
        .as_object()
        .cloned()
        .unwrap_or_default()
}

fn with(text: &str, entry: &ServerEntry) -> String {
    let mut want = desired(text);
    want.insert(entry.name.clone(), config_of(entry).unwrap());
    sync(Some(text), &want, &Default::default()).unwrap()
}

fn without(text: &str, name: &str) -> String {
    let mut want = desired(text);
    want.remove(name);
    sync(Some(text), &want, &Default::default()).unwrap()
}

fn texts(raw: &[(String, String, Json)]) -> Vec<String> {
    raw.iter().map(|(_, text, _)| text.clone()).collect()
}

fn find<'a>(servers: &'a [McpServer], name: &str) -> &'a McpServer {
    servers.iter().find(|s| s.name == name).unwrap()
}

#[test]
fn reads_the_documented_examples() {
    let listed = servers(CONFIG).unwrap();
    assert_eq!(listed.len(), 4);
    let fetch = find(&listed, "fetch_server");
    assert_eq!(fetch.transport, "stdio");
    assert_eq!(fetch.command.as_deref(), Some("uvx"));
    assert_eq!(fetch.args, ["mcp-server-fetch"]);
    assert_eq!(fetch.env_keys, ["DEBUG", "LOG_LEVEL"]);
    let linear = find(&listed, "linear");
    assert_eq!(linear.transport, "http");
    assert_eq!(linear.url.as_deref(), Some("https://mcp.linear.app/mcp"));
    assert!(linear.env_keys.is_empty());
    assert!(linear.command.is_none());
    // `http` and `streamable-http` are one Streamable HTTP client in Vibe.
    let http = find(&listed, "my_http_server");
    assert_eq!(http.transport, "http");
    assert_eq!(http.url.as_deref(), Some("http://localhost:8000"));
    // The static header, and the bearer token `api_key_env` names.
    assert_eq!(http.env_keys, ["MY_API_KEY_ENV_VAR", "X-Client"]);
    assert_eq!(
        find(&listed, "my_streamable_server").env_keys,
        ["X-API-Key"]
    );
}

#[test]
fn reads_the_older_top_level_auth_fields() {
    let text = "[[mcp_servers]]\nname = 'old'\ntransport = 'http'\nurl = 'https://example.test'\nheaders = { Authorization = 'Bearer x' }\napi_key_env = 'TOKEN'\n\n[[mcp_servers]]\nname = 'untyped'\ncommand = 'server'\n";
    let listed = servers(text).unwrap();
    // An explicit header named like `api_key_header` wins, as in Vibe.
    assert_eq!(find(&listed, "old").env_keys, ["Authorization"]);
    // Vibe refuses a table without a transport, so Toolport doesn't guess one.
    assert_eq!(find(&listed, "untyped").transport, "unknown");
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| word.to_string()).collect()
}

#[test]
fn command_lists_and_strings_become_argv_as_vibe_splits_them() {
    let run = |config: Json| {
        let (command, args) = argv(&config);
        command.into_iter().chain(args).collect::<Vec<_>>()
    };
    let list = serde_json::json!({"command": ["npx", "-y", "pkg"], "args": ["--x"]});
    assert_eq!(run(list), words(&["npx", "-y", "pkg", "--x"]));
    let line = serde_json::json!({"command": "npx -y  pkg", "args": ["--x"]});
    assert_eq!(run(line), words(&["npx", "-y", "pkg", "--x"]));
    assert!(run(serde_json::json!({"url": "https://x"})).is_empty());
    // What Python's `shlex.split` returns, and on Windows Vibe's lexer without
    // escapes. A line either one refuses stays whole.
    let program = r#""C:\Program Files\x.exe" --y"#;
    let cases: [(&str, &[&str], &[&str]); 9] = [
        (
            "node 'my server.js'",
            &["node", "my server.js"],
            &["node", "my server.js"],
        ),
        (
            r#"node "my server.js""#,
            &["node", "my server.js"],
            &["node", "my server.js"],
        ),
        (
            r"node my\ server.js",
            &["node", "my server.js"],
            &["node", r"my\", "server.js"],
        ),
        (
            r#"say "a\"b\\c\d""#,
            &["say", r#"a"b\c\d"#],
            &[r#"say "a\"b\\c\d""#],
        ),
        (
            r"C:\tools\server.exe --flag",
            &["C:toolsserver.exe", "--flag"],
            &[r"C:\tools\server.exe", "--flag"],
        ),
        (
            program,
            &[r"C:\Program Files\x.exe", "--y"],
            &[r"C:\Program Files\x.exe", "--y"],
        ),
        ("a''b ''", &["ab", ""], &["ab", ""]),
        ("node 'oops", &["node 'oops"], &["node 'oops"]),
        (r"x \", &[r"x \"], &["x", r"\"]),
    ];
    for (line, posix, windows) in cases {
        let want = if cfg!(windows) { windows } else { posix };
        assert_eq!(
            run(serde_json::json!({ "command": line })),
            words(want),
            "{line}"
        );
    }
    // An unquoted path with spaces stays whole when the file is there.
    let dir = std::env::temp_dir().join(format!("toolport vibe split {}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("server");
    std::fs::write(&file, "").unwrap();
    let program = file.to_str().unwrap().to_string();
    let found = run(serde_json::json!({
        "command": format!("{program} --flag 'two words'"),
        "args": ["--x"],
    }));
    let missing = run(serde_json::json!({ "command": format!("{program}-gone --flag") }));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(found, [program.as_str(), "--flag", "two words", "--x"]);
    // Without the file it splits at every space, as in Vibe.
    assert_eq!(missing[0], program.split(' ').next().unwrap());
    assert_eq!(missing.last().map(String::as_str), Some("--flag"));
}

#[test]
fn connect_appends_one_table_and_disconnect_restores_the_bytes() {
    let added = with(CONFIG, &stdio("toolport"));
    assert!(added.starts_with(CONFIG), "{added}");
    assert!(added.ends_with(
        "\n[[mcp_servers]]\nname = \"toolport\"\ntransport = \"stdio\"\ncommand = [\"/opt/toolport/toolport-gateway\"]\nargs = [\"--stdio\"]\nenv = { TOOLPORT_CLIENT_ID = \"mistral-vibe\" }\n"
    ), "{added}");
    // The new table did not take over the `[mcp_servers.auth]` above it.
    let listed = servers(&added).unwrap();
    assert_eq!(find(&listed, "toolport").env_keys, ["TOOLPORT_CLIENT_ID"]);
    assert_eq!(
        find(&listed, "my_http_server").env_keys,
        ["MY_API_KEY_ENV_VAR", "X-Client"]
    );
    assert_eq!(without(&added, "toolport"), CONFIG);
}

#[test]
fn the_program_is_written_as_a_list_vibe_never_splits() {
    let mut entry = stdio("toolport");
    let program = if cfg!(windows) {
        r"C:\Program Files\Toolport\toolport-gateway.exe"
    } else {
        "/opt/Tool Port/toolport-gateway"
    };
    entry.command = Some(program.into());
    assert_eq!(
        config_of(&entry).unwrap()["command"],
        serde_json::json!([program])
    );
    // Nothing needs to exist at that path for Vibe to run it whole.
    let listed = servers(&with("", &entry)).unwrap();
    assert_eq!(listed[0].command.as_deref(), Some(program));
    assert_eq!(listed[0].args, ["--stdio"]);
}

#[test]
fn a_missing_or_empty_config_starts_with_the_one_table() {
    for start in [None, Some(""), Some("mcp_servers = []\n")] {
        let mut want = serde_json::Map::new();
        want.insert("toolport".into(), config_of(&stdio("toolport")).unwrap());
        let out = sync(start, &want, &Default::default()).unwrap();
        assert_eq!(servers(&out).unwrap().len(), 1, "{out}");
        assert!(
            out.contains("[[mcp_servers]]\nname = \"toolport\"\ntransport = \"stdio\""),
            "{out}"
        );
    }
}

#[test]
fn a_changed_table_keeps_its_place_comments_and_auth_table() {
    let mut want = desired(CONFIG);
    want["my_streamable_server"]["url"] = "http://localhost:9001".into();
    want["fetch_server"]["args"] = serde_json::json!(["mcp-server-fetch", "--verbose"]);
    let out = sync(Some(CONFIG), &want, &Default::default()).unwrap();
    assert!(
        out.contains("command = \"uvx\"   # keep this note"),
        "{out}"
    );
    assert!(out.contains("api_key_header = \"X-API-Key\""), "{out}");
    assert_eq!(out.matches("[mcp_servers.auth]").count(), 3, "{out}");
    assert!(out.find("http://localhost:9001").unwrap() < out.find("my_http_server").unwrap());
    assert_eq!(desired(&out), want);
    assert_eq!(
        normalized(&out).unwrap()["rest"],
        normalized(CONFIG).unwrap()["rest"]
    );
}

#[test]
fn removing_a_server_leaves_the_others_and_every_setting() {
    let out = without(CONFIG, "linear");
    assert!(!out.contains("mcp.linear.app"), "{out}");
    assert_eq!(out.matches("[mcp_servers.auth]").count(), 2, "{out}");
    assert!(out.contains("active_model = \"devstral\"   # the default model"));
    assert_eq!(
        normalized(&out).unwrap()["rest"],
        normalized(CONFIG).unwrap()["rest"]
    );
    let empty = ["fetch_server", "my_streamable_server", "my_http_server"]
        .into_iter()
        .fold(out, |text, name| without(&text, name));
    assert!(!empty.contains("[[mcp_servers]]"), "{empty}");
    assert!(empty.contains("[[models]]"), "{empty}");
}

#[test]
fn every_transport_moves_out_and_back_with_its_auth_table() {
    let raw = raw_entries(CONFIG).unwrap();
    assert_eq!(raw.len(), 4);
    for (name, text, config) in &raw {
        assert_eq!(definition(text).unwrap(), *config, "{name}");
        assert_eq!(desired(CONFIG)[name], *config, "{name}");
    }
    let http = raw
        .iter()
        .find(|(name, _, _)| name == "my_http_server")
        .unwrap();
    assert!(http.1.contains("[mcp_servers.auth]"), "{}", http.1);
    let emptied = raw.iter().fold(CONFIG.to_string(), |text, (name, _, _)| {
        without(&text, name)
    });
    assert_eq!(append_raw(Some(&emptied), &texts(&raw)).unwrap(), CONFIG);
    // One server put back through a sync uses its recorded table too.
    let recorded = raw
        .iter()
        .map(|(name, text, _)| (name.clone(), text.clone()))
        .collect();
    let moved = without(CONFIG, "my_streamable_server");
    assert_eq!(
        sync(Some(&moved), &desired(CONFIG), &recorded).unwrap(),
        CONFIG
    );
}

#[test]
fn remote_servers_are_written_as_streamable_http_with_static_auth() {
    let config = config_of(&remote("http")).unwrap();
    assert_eq!(config["transport"], "streamable-http");
    assert_eq!(config["url"], "https://example.test/mcp");
    assert_eq!(config["auth"]["type"], "static");
    assert_eq!(config["auth"]["headers"]["Authorization"], "Bearer x");
    assert!(config.get("env").is_none() && config.get("headers").is_none());
    let out = with("", &remote("http"));
    let listed = servers(&out).unwrap();
    assert_eq!(listed[0].transport, "http");
    assert_eq!(listed[0].env_keys, ["Authorization"]);
    let read: toml::Value = toml::from_str(&out).unwrap();
    assert!(read["mcp_servers"][0]["auth"].is_table(), "{out}");
    // Vibe has no SSE client, so there is nothing faithful to write.
    assert!(config_of(&remote("sse")).unwrap_err().contains("SSE"));
}

#[test]
fn a_name_vibe_would_empty_is_refused() {
    let mut entry = stdio("toolport");
    for name in ["", "---", "__", "日本"] {
        entry.name = name.into();
        assert!(
            config_of(&entry)
                .unwrap_err()
                .contains("letters or numbers"),
            "{name:?}"
        );
    }
    entry.name = "my server".into();
    assert!(config_of(&entry).is_ok());
}

#[test]
fn codex_style_and_inline_server_lists_are_refused() {
    // Vibe itself rejects `[mcp_servers.<name>]` and asks for `[[mcp_servers]]`.
    let codex = "[mcp_servers.fetch]\ncommand = 'uvx'\n";
    assert!(normalized(codex)
        .unwrap_err()
        .contains("[[mcp_servers]] tables"));
    let inline = "mcp_servers = [{ name = 'a', transport = 'stdio', command = 'a' }]\n";
    let mut want = serde_json::Map::new();
    want.insert("toolport".into(), config_of(&stdio("toolport")).unwrap());
    assert!(sync(Some(inline), &want, &Default::default())
        .unwrap_err()
        .contains("edit it by hand"));
}

#[test]
fn duplicate_names_block_only_edits_to_that_name() {
    let text = "[[mcp_servers]]\nname = 'dup'\ntransport = 'stdio'\ncommand = '/first'\n[[mcp_servers]]\nname = 'dup'\ntransport = 'stdio'\ncommand = '/last'\n";
    assert_eq!(servers(text).unwrap()[0].command.as_deref(), Some("/last"));
    let connected = with(text, &stdio("toolport"));
    assert!(connected.starts_with(text), "{connected}");
    assert_eq!(without(&connected, "toolport"), text);
    let mut want = desired(text);
    want.remove("dup");
    assert!(sync(Some(text), &want, &Default::default())
        .unwrap_err()
        .contains("duplicate MCP servers named 'dup'"));
}

#[test]
fn crlf_configs_keep_their_line_endings() {
    let text = "active_model = 'devstral'\r\n\r\n[[mcp_servers]]\r\nname = 'a'\r\ntransport = 'stdio'\r\ncommand = 'a'\r\n";
    let connected = with(text, &stdio("toolport"));
    assert!(connected.starts_with(text), "{connected:?}");
    let edited = connected.replace("'devstral'", "'other'");
    assert_eq!(
        without(&edited, "toolport"),
        text.replace("'devstral'", "'other'")
    );
}

#[test]
fn changing_child_tables_preserves_boundary_comments_and_updates_name() {
    let text = r#"[[mcp_servers]]
name = "local"
transport = "stdio"
command = "run"
# settings
[mcp_servers.env] # keep this
name = "old" # changed value
stable = "yes" # leave alone
"#;
    let mut want = desired(text);
    want["local"]["env"]["name"] = "new".into();
    let out = sync(Some(text), &want, &Default::default()).unwrap();
    assert!(
        out.contains("# settings\n[mcp_servers.env] # keep this"),
        "{out}"
    );
    assert!(out.contains("# changed value"));
    assert!(out.contains("stable = \"yes\" # leave alone"));
    assert_eq!(desired(&out), want);
    want["local"]["env"].as_object_mut().unwrap().remove("name");
    let edited = out.replace("# keep this", "# edited");
    let out = sync(Some(&edited), &want, &Default::default()).unwrap();
    assert_eq!(desired(&out), want);
    assert!(out.contains("[mcp_servers.env] # edited"));
}

#[test]
fn restore_rejects_identical_names_in_one_record() {
    let server = with("", &stdio("toolport"));
    let records = raw_entries(&server.repeat(2)).unwrap();
    assert_eq!(records.len(), 1);
    let recorded = records
        .iter()
        .map(|(name, raw, _)| (name.clone(), raw.clone()))
        .collect();
    assert!(sync(None, &desired(&server), &recorded).is_err());
    let error = append_raw(None, &texts(&records)).unwrap_err();
    assert!(error.contains("distinct"), "{error}");
}

#[test]
fn normalized_name_collisions_block_sync_and_restore() {
    let gateway = with("", &stdio("toolport"));
    let other = with("", &stdio("toolport-"));
    let raw = raw_entries(&other).unwrap().remove(0).1;
    assert!(append_raw(Some(&gateway), &[raw]).is_err());
    for (a, b) in [("toolport", "toolport-"), ("a b", "a_b"), ("-foo", "foo_")] {
        let mut want = desired(&with("", &stdio(a)));
        want.insert(b.into(), config_of(&stdio(b)).unwrap());
        assert!(sync(None, &want, &Default::default()).is_err());
    }
    let prefix = "x".repeat(256);
    let mut want = desired(&with("", &stdio(&prefix)));
    want.insert(format!("{prefix}y"), config_of(&stdio("other")).unwrap());
    assert!(sync(None, &want, &Default::default()).is_err());
}

#[test]
fn connecting_does_not_write_a_normalized_name_collision() {
    use super::super::{edit_synced_gateway, paths_tests, Format};
    let fixture = paths_tests::Fixture::new("vibe-collision");
    let path = fixture.home.join("config.toml");
    let text = "[[mcp_servers]]\nname = 'toolport-'\ntransport = 'stdio'\ncommand = 'other'\n";
    std::fs::write(&path, text).unwrap();
    let result = edit_synced_gateway(Format::TomlVibeMcpServers, &path, Some(&stdio("toolport")));
    assert!(result.unwrap_err().contains("normalization"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
}

#[test]
fn renamed_gateway_is_neither_moved_nor_duplicated_on_reconnect() {
    use super::super::{edit_synced_gateway, moved, mutation, Format};
    let fixture = super::super::paths_tests::Fixture::new("vibe-renamed");
    let dir = fixture.home.join(".vibe");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let format = Format::TomlVibeMcpServers;
    let entry = stdio("toolport");
    std::fs::write(&path, with("", &stdio("my-toolport"))).unwrap();
    let moved = moved::definition(format, &path, "my-toolport").unwrap();
    mutation::without_receipt(|| {
        mutation::run("mistral-vibe", &path, format, || {
            edit_synced_gateway(format, &path, Some(&entry))
        })
    })
    .unwrap();
    let result = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(desired(&result).len(), 1, "{result}");
    assert!(desired(&result).contains_key("toolport"));
    assert!(moved.is_none());
}

#[test]
fn import_preserves_static_bearer_and_refuses_unrepresentable_auth() {
    use super::super::{detect_client, import_definition, paths_tests};
    let fixture = paths_tests::Fixture::new("vibe-import");
    let dir = fixture.home.join(".vibe");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let prepare = |auth: &str| {
        std::fs::write(&path, format!("[[mcp_servers]]\nname = 'remote'\ntransport = 'http'\nurl = 'https://example.test/mcp'\n{auth}\n")).unwrap();
        let client = detect_client("mistral-vibe").unwrap();
        let definition = import_definition(&client, "remote")?;
        crate::import_credentials::Import::prepare(
            crate::registry_controller::server_from_detected(&client.servers[0], "mistral-vibe"),
            definition.as_ref(),
        )
    };
    let saved = prepare(
        "[mcp_servers.auth]\ntype = 'static'\nheaders = { Authorization = 'Bearer sample' }",
    )
    .unwrap();
    assert_eq!(saved.value(crate::secrets::HTTP_AUTH_KEY), Some("sample"));
    let legacy = prepare("headers = { Authorization = 'Bearer legacy' }").unwrap();
    assert_eq!(legacy.value(crate::secrets::HTTP_AUTH_KEY), Some("legacy"));
    let explicit = prepare("[mcp_servers.auth]\ntype = 'static'\napi_key_env = 'KEY'\nheaders = { authorization = 'Bearer saved' }").unwrap();
    assert_eq!(explicit.value(crate::secrets::HTTP_AUTH_KEY), Some("saved"));
    let custom = prepare("[mcp_servers.auth]\ntype = 'static'\nheaders = { X-API-Key = 'sample' }");
    assert!(custom.err().unwrap().contains("custom HTTP headers"));
    assert!(prepare("[mcp_servers.auth]\ntype = 'oauth'").is_err());
    assert!(prepare("api_key_env = 'KEY'\napi_key_header = 'X-API-Key'").is_err());
    // A bearer token `api_key_env` names is imported as the bearer variable.
    for auth in [
        "[mcp_servers.auth]\ntype = 'static'\napi_key_env = 'VIBE_TOKEN'",
        "api_key_env = 'VIBE_TOKEN'\napi_key_format = 'Bearer {token}'",
    ] {
        let bearer = prepare(auth).unwrap();
        let rows: Vec<_> = bearer.entry.env.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(rows, ["VIBE_TOKEN"], "{auth}");
    }
    let other = prepare("[mcp_servers.auth]\ntype = 'static'\napi_key_env = 'KEY'\napi_key_format = 'Token {token}'");
    assert!(other.err().unwrap().contains("environment-backed"));
}
