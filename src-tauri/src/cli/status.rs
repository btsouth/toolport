//! `toolport status`: read-only view of running Toolport gateway daemons and configured
//! servers. Never acquires registry locks, never deletes descriptors, never reads the OS
//! keychain, never wakes idle servers, and never prints secrets, command arguments, or
//! URL query strings.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use super::format::{self, Severity, Style};
use super::{Args, CliError, Ctx, EXIT_FINDINGS, EXIT_OK};
use crate::daemon::{self, DaemonServerStatus, DaemonStatusSnapshot, LiveDaemonProbe};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRow {
    /// `live`, `busy`, or `legacy`.
    pub state: &'static str,
    pub pid: u32,
    pub version: String,
    pub endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinary_launches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rooted_launches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<DaemonServerStatus>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OtherGatewayProcess {
    pub pid: u32,
    pub basename: String,
    pub role: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfiguredServerRow {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub target: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    pub data_dir: String,
    pub log_path: String,
    pub daemons: Vec<DaemonRow>,
    pub other_processes: Vec<OtherGatewayProcess>,
    pub configured_servers: Vec<ConfiguredServerRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_error: Option<String>,
    pub attention: bool,
}

fn read_registry_read_only(data_dir: &Path) -> (Vec<ConfiguredServerRow>, Option<String>) {
    let path = data_dir.join("registry.json");
    let contents = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("could not read registry.json: {e}")),
            )
        }
    };
    match crate::registry::parse_registry_contents(&contents) {
        Ok(reg) => {
            let rows = reg
                .servers
                .iter()
                .filter(|s| !crate::clients::is_gateway_server(s))
                .map(|s| ConfiguredServerRow {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    transport: s.transport.clone(),
                    target: daemon::safe_server_target(s.command.as_deref(), s.url.as_deref()),
                    enabled: reg.server_enabled(&s.id),
                })
                .collect();
            (rows, None)
        }
        Err(error) => {
            let safe = if error.contains("newer version") {
                error
            } else {
                "could not parse registry.json".to_string()
            };
            (Vec::new(), Some(safe))
        }
    }
}

fn daemon_row_from_probe(probe: LiveDaemonProbe) -> DaemonRow {
    match probe {
        LiveDaemonProbe::Live {
            endpoint, status, ..
        } => {
            let DaemonStatusSnapshot {
                version,
                pid,
                sessions,
                ordinary_launches,
                rooted_launches,
                discovery_mode,
                log_path,
                servers,
                ..
            } = status;
            DaemonRow {
                state: "live",
                pid,
                version,
                endpoint,
                sessions: Some(sessions),
                ordinary_launches: Some(ordinary_launches),
                rooted_launches: Some(rooted_launches),
                discovery_mode: Some(discovery_mode),
                log_path,
                servers,
            }
        }
        LiveDaemonProbe::Busy {
            pid,
            version,
            endpoint,
            ..
        } => DaemonRow {
            state: "busy",
            pid,
            version,
            endpoint,
            sessions: None,
            ordinary_launches: None,
            rooted_launches: None,
            discovery_mode: None,
            log_path: None,
            servers: Vec::new(),
        },
        LiveDaemonProbe::Legacy {
            pid,
            version,
            endpoint,
            sessions,
            ordinary_launches,
            rooted_launches,
            ..
        } => DaemonRow {
            state: "legacy",
            pid,
            version,
            endpoint,
            sessions,
            ordinary_launches,
            rooted_launches,
            discovery_mode: None,
            log_path: None,
            servers: Vec::new(),
        },
    }
}

fn server_needs_attention(server: &DaemonServerStatus) -> bool {
    matches!(server.state.as_str(), "retrying" | "needs_auth" | "stopped")
}

pub fn build_report(
    data_dir: &Path,
    probes: Vec<LiveDaemonProbe>,
    processes: Vec<crate::gateway_publish::GatewayProcess>,
) -> StatusReport {
    let daemons: Vec<DaemonRow> = probes.into_iter().map(daemon_row_from_probe).collect();
    let daemon_pids: BTreeSet<u32> = daemons.iter().map(|d| d.pid).collect();
    let other_processes: Vec<OtherGatewayProcess> = processes
        .into_iter()
        .filter(|p| !daemon_pids.contains(&p.pid))
        .map(|p| OtherGatewayProcess {
            pid: p.pid,
            basename: p.basename,
            role: match p.is_host_daemon {
                Some(true) => "daemon",
                Some(false) => "gateway",
                None => "unknown",
            },
        })
        .collect();
    let (configured_servers, registry_error) = read_registry_read_only(data_dir);
    let enabled_configured = configured_servers.iter().any(|s| s.enabled);

    let attention = registry_error.is_some()
        || daemons
            .iter()
            .any(|d| d.state == "busy" || d.servers.iter().any(server_needs_attention))
        || (daemons.is_empty() && other_processes.is_empty() && enabled_configured);

    StatusReport {
        data_dir: format::home_relative(data_dir),
        log_path: format::home_relative(&data_dir.join("gateway.log")),
        daemons,
        other_processes,
        configured_servers,
        registry_error,
        attention,
    }
}

pub fn collect(data_dir: &Path) -> StatusReport {
    let probes = daemon::probe_live_daemons(data_dir);
    let processes = crate::gateway_publish::list_gateway_processes_for_status();
    build_report(data_dir, probes, processes)
}

fn server_severity(server: &DaemonServerStatus) -> Severity {
    match server.state.as_str() {
        "ready" => Severity::Ok,
        "idle" | "starting" | "per_project" => Severity::Info,
        "retrying" => Severity::Warn,
        "needs_auth" | "stopped" => Severity::Error,
        _ => Severity::Info,
    }
}

pub fn render(style: &Style, report: &StatusReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("{}\n", style.bold("Toolport Gateway Status")));
    out.push_str(&format!(
        "  {} {}\n",
        style.dim("Data folder:"),
        report.data_dir
    ));
    out.push_str(&format!(
        "  {} {}\n",
        style.dim("Gateway log:"),
        report.log_path
    ));

    if let Some(error) = &report.registry_error {
        out.push_str(&format!(
            "\n{} Registry: {error}\n",
            style.mark(Severity::Error)
        ));
    }

    if report.daemons.is_empty() {
        out.push_str(&format!(
            "\n{} No shared gateway daemon for {}\n",
            style.mark(Severity::Info),
            report.data_dir
        ));
        if !report.other_processes.is_empty() {
            out.push_str(
                "  Other gateway process(es) running (HTTP bridge, private gateway, or another data folder):\n",
            );
            for proc in &report.other_processes {
                out.push_str(&format!(
                    "  - PID {} ({}, {})\n",
                    proc.pid, proc.basename, proc.role
                ));
            }
        }
        render_offline_servers(style, report, &mut out);
        return out;
    }

    for daemon in &report.daemons {
        match daemon.state {
            "live" => {
                let sessions = daemon.sessions.unwrap_or(0);
                let ordinary = daemon.ordinary_launches.unwrap_or(0);
                let rooted = daemon.rooted_launches.unwrap_or(0);
                let mode = daemon.discovery_mode.as_deref().unwrap_or("unknown");
                out.push_str(&format!(
                    "\n{} Shared daemon v{} (PID {}, {sessions} session(s), {} launch(es), discovery: {mode})\n",
                    style.mark(Severity::Ok),
                    daemon.version,
                    daemon.pid,
                    ordinary + rooted
                ));
                if daemon.servers.is_empty() {
                    out.push_str(&format!("  {}\n", style.dim("No enabled servers.")));
                } else {
                    for server in &daemon.servers {
                        render_live_server(style, server, &mut out);
                    }
                }
            }
            "busy" => {
                out.push_str(&format!(
                    "\n{} Shared daemon running v{} (PID {}), busy\n",
                    style.mark(Severity::Warn),
                    daemon.version,
                    daemon.pid
                ));
            }
            _ => {
                let detail = match (
                    daemon.sessions,
                    daemon.ordinary_launches,
                    daemon.rooted_launches,
                ) {
                    (Some(s), Some(o), Some(r)) => {
                        format!(", {s} session(s), {} launch(es)", o + r)
                    }
                    _ => String::new(),
                };
                out.push_str(&format!(
                    "\n{} Shared daemon running v{} (PID {}{detail}), too old for live status\n",
                    style.mark(Severity::Info),
                    daemon.version,
                    daemon.pid
                ));
            }
        }
    }

    if !report.other_processes.is_empty() {
        out.push_str(&style.heading("Other gateway processes"));
        for proc in &report.other_processes {
            out.push_str(&format!(
                "  {} PID {} ({}, {})\n",
                style.mark(Severity::Info),
                proc.pid,
                proc.basename,
                proc.role
            ));
        }
    }

    out
}

fn render_live_server(style: &Style, server: &DaemonServerStatus, out: &mut String) {
    let sev = server_severity(server);
    let tools = if server.state == "per_project" {
        let launches = server.root_launches.unwrap_or(0);
        if server.tool_count > 0 {
            format!(
                "per project, {launches} launch(es), {} cached tool(s)",
                server.tool_count
            )
        } else {
            format!("per project, {launches} launch(es)")
        }
    } else if server.tool_count > 0 {
        let kind = if server.tool_count_live {
            "tool(s)"
        } else {
            "cached tool(s)"
        };
        format!("{} {kind}", server.tool_count)
    } else {
        "0 tools".to_string()
    };

    let retry = server
        .retry_in_secs
        .map(|s| format!(", retry in {s}s"))
        .unwrap_or_default();

    out.push_str(&format!(
        "  {} {} [{}] {} - {} ({}{retry})\n",
        style.mark(sev),
        style.bold(&server.name),
        server.transport,
        style.dim(&server.target),
        server.label,
        tools
    ));
    if let Some(summary) = &server.error_summary {
        out.push_str(&format!("      {}\n", style.dim(summary)));
    }
}

fn render_offline_servers(style: &Style, report: &StatusReport, out: &mut String) {
    let enabled: Vec<_> = report
        .configured_servers
        .iter()
        .filter(|s| s.enabled)
        .collect();
    let disabled_count = report
        .configured_servers
        .len()
        .saturating_sub(enabled.len());
    let heading = if report.other_processes.is_empty() {
        "Configured servers (offline)"
    } else {
        "Configured servers"
    };
    out.push_str(&style.heading(heading));
    if report.configured_servers.is_empty() {
        out.push_str(&format!("  {}\n", style.dim("No servers configured.")));
        return;
    }
    if enabled.is_empty() {
        out.push_str(&format!(
            "  {}\n",
            style.dim(&format!(
                "0 enabled ({disabled_count} disabled in registry)."
            ))
        ));
        return;
    }
    for server in &enabled {
        out.push_str(&format!(
            "  {} {} [{}] {}\n",
            style.mark(Severity::Info),
            style.bold(&server.name),
            server.transport,
            style.dim(&server.target)
        ));
    }
    if disabled_count > 0 {
        out.push_str(&format!(
            "  {}\n",
            style.dim(&format!("(+ {disabled_count} disabled)"))
        ));
    }
}

pub fn command(ctx: &Ctx, args: &Args) -> Result<i32, CliError> {
    let data_dir = super::data_dir()?;
    let report = collect(&data_dir);
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        super::out(&render(&ctx.style, &report));
    }
    if args.has("check") && report.attention {
        Ok(EXIT_FINDINGS)
    } else {
        Ok(EXIT_OK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "toolport-cli-status-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn offline_report_reads_registry_read_only_without_leaking_args_or_url_secrets() {
        let dir = temp_dir("offline");
        let mut reg = crate::registry::Registry::default();
        reg.servers.push(crate::registry::ServerEntry {
            id: "local".into(),
            name: "Local Tool".into(),
            enabled: true,
            inherit_env: false,
            transport: "stdio".into(),
            command: Some("/usr/bin/local-mcp".into()),
            args: vec!["--token".into(), "secret_arg_123".into()],
            env: Vec::new(),
            url: None,
            source: None,
            disabled_tools: Vec::new(),
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        reg.servers.push(crate::registry::ServerEntry {
            id: "remote".into(),
            name: "Remote API".into(),
            enabled: true,
            inherit_env: false,
            transport: "http".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some("https://user:pw_secret@mcp.example.com/v1?key=qs_secret".into()),
            source: None,
            disabled_tools: Vec::new(),
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        reg.set_server_enabled("default", "local", true).unwrap();
        reg.set_server_enabled("default", "remote", true).unwrap();
        std::fs::write(
            dir.join("registry.json"),
            serde_json::to_string(&reg).unwrap(),
        )
        .unwrap();

        let report = build_report(&dir, Vec::new(), Vec::new());
        assert_eq!(report.registry_error, None);
        assert!(
            report.attention,
            "enabled servers with no gateway should trigger --check"
        );
        assert_eq!(report.configured_servers.len(), 2);
        assert_eq!(report.configured_servers[0].target, "local-mcp");
        assert_eq!(
            report.configured_servers[1].target,
            "https://mcp.example.com"
        );

        let rendered = render(&Style::plain(), &report);
        assert!(rendered.contains("No shared gateway daemon for"));
        assert!(!rendered.contains("secret_arg_123"), "{rendered}");
        assert!(!rendered.contains("pw_secret"), "{rendered}");
        assert!(!rendered.contains("qs_secret"), "{rendered}");

        // Another running gateway process (e.g. Docker --http or private gateway) is listed
        // and does not falsely mark the check unhealthy when no shared daemon is running.
        let other = vec![crate::gateway_publish::GatewayProcess {
            pid: 9999,
            start_time: None,
            is_host_daemon: Some(false),
            path: None,
            basename: "toolport-gateway".into(),
            parent: None,
        }];
        let with_other = build_report(&dir, Vec::new(), other);
        assert!(!with_other.attention);
        let rendered_other = render(&Style::plain(), &with_other);
        assert!(rendered_other.contains("PID 9999"), "{rendered_other}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_busy_and_legacy_daemons_render_and_set_attention() {
        let dir = temp_dir("live");
        let snapshot = DaemonStatusSnapshot {
            version: "2.4.8".into(),
            pid: 4242,
            compat: "abc".into(),
            protocol: daemon::PROTOCOL_GENERATION,
            sessions: 1,
            ordinary_launches: 2,
            rooted_launches: 1,
            discovery_mode: "lazy".into(),
            log_path: Some(dir.join("gateway.log").display().to_string()),
            servers: vec![
                DaemonServerStatus {
                    id: "ok".into(),
                    name: "OK Server".into(),
                    transport: "stdio".into(),
                    target: "ok-mcp".into(),
                    state: "ready".into(),
                    label: "Ready".into(),
                    tool_count: 5,
                    tool_count_live: true,
                    failures: 0,
                    retry_in_secs: None,
                    root_launches: None,
                    cause: None,
                    error_summary: None,
                },
                DaemonServerStatus {
                    id: "rooted".into(),
                    name: "Rooted".into(),
                    transport: "stdio".into(),
                    target: "fs-mcp".into(),
                    state: "per_project".into(),
                    label: "Per project".into(),
                    tool_count: 3,
                    tool_count_live: false,
                    failures: 0,
                    retry_in_secs: None,
                    root_launches: Some(2),
                    cause: None,
                    error_summary: None,
                },
            ],
        };
        let healthy = build_report(
            &dir,
            vec![LiveDaemonProbe::Live {
                descriptor_path: dir.join("daemon-abc.json"),
                endpoint: "127.0.0.1:4567".into(),
                status: snapshot.clone(),
            }],
            Vec::new(),
        );
        assert!(!healthy.attention);
        let text = render(&Style::plain(), &healthy);
        assert!(text.contains("Shared daemon v2.4.8"), "{text}");
        assert!(text.contains("5 tool(s)"), "{text}");
        assert!(text.contains("per project, 2 launch(es)"), "{text}");

        // Busy daemon triggers --check attention.
        let busy = build_report(
            &dir,
            vec![LiveDaemonProbe::Busy {
                descriptor_path: dir.join("daemon-busy.json"),
                pid: 4243,
                version: "2.4.8".into(),
                endpoint: "127.0.0.1:4568".into(),
            }],
            Vec::new(),
        );
        assert!(busy.attention);
        assert!(render(&Style::plain(), &busy).contains("running v2.4.8 (PID 4243), busy"));

        // Legacy daemon renders topology fallback cleanly.
        let legacy = build_report(
            &dir,
            vec![LiveDaemonProbe::Legacy {
                descriptor_path: dir.join("daemon-old.json"),
                pid: 4244,
                version: "2.4.7".into(),
                endpoint: "127.0.0.1:4569".into(),
                sessions: Some(2),
                ordinary_launches: Some(1),
                rooted_launches: Some(0),
            }],
            Vec::new(),
        );
        assert!(!legacy.attention);
        assert!(render(&Style::plain(), &legacy).contains("too old for live status"));

        // Failing server triggers --check attention.
        let mut unhealthy_snap = snapshot;
        unhealthy_snap.servers.push(DaemonServerStatus {
            id: "broken".into(),
            name: "Broken".into(),
            transport: "http".into(),
            target: "https://broken.example".into(),
            state: "needs_auth".into(),
            label: "Needs sign-in".into(),
            tool_count: 0,
            tool_count_live: false,
            failures: 1,
            retry_in_secs: None,
            root_launches: None,
            cause: Some("auth_required".into()),
            error_summary: Some("the server answered HTTP 401".into()),
        });
        let unhealthy = build_report(
            &dir,
            vec![LiveDaemonProbe::Live {
                descriptor_path: dir.join("daemon-abc.json"),
                endpoint: "127.0.0.1:4567".into(),
                status: unhealthy_snap,
            }],
            Vec::new(),
        );
        assert!(unhealthy.attention);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_flag_maps_attention_to_exit_code_and_sanitizes_corrupt_registry() {
        let dir = temp_dir("check");
        // Corrupt registry containing a secret-like string must never echo it in registry_error.
        std::fs::write(
            dir.join("registry.json"),
            r#"{"version": 1, "servers": "sk_live_never_echo_this"}"#,
        )
        .unwrap();
        let report = build_report(&dir, Vec::new(), Vec::new());
        assert!(report.attention);
        let err = report.registry_error.as_deref().unwrap_or("");
        assert_eq!(err, "could not parse registry.json");
        assert!(!err.contains("sk_live_never_echo_this"));

        let exit_with_check = if report.attention {
            EXIT_FINDINGS
        } else {
            EXIT_OK
        };
        assert_eq!(exit_with_check, EXIT_FINDINGS);

        // Empty data dir with no enabled servers has attention == false -> EXIT_OK.
        let clean_dir = temp_dir("check-clean");
        let clean = build_report(&clean_dir, Vec::new(), Vec::new());
        assert!(!clean.attention);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&clean_dir);
    }
}
