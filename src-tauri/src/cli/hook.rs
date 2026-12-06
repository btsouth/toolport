//! `toolport hook`: opt-in drift checks and shell protection for Claude Code and Codex.
//!
//! `check` prints nothing when the machine is healthy and one line when something broke,
//! so an agent session only hears about Toolport when it matters. It always exits 0: a
//! session start hook must never block or fail the agent.
//!
//! Toolport's entry is recognized by the words `toolport` and `hook check` in its command,
//! never by the retired `--toolport-hook` marker (`crate::hooks`), so the two can't be
//! confused. Install and uninstall edit the settings file through the JSONC syntax tree, so
//! comments, key order and the user's own hooks stay exactly as they were, and the previous
//! file is copied to Toolport's backups first.

use std::path::{Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstRootNode};
use jsonc_parser::ParseOptions;
use serde::Serialize;

use super::format::{self, Severity};
use super::scan::Snapshot;
use super::{Args, CliError, Ctx, EXIT_OK};

const EVENT: &str = "SessionStart";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Agent {
    ClaudeCode,
    Codex,
}

impl Agent {
    fn label(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "Claude Code",
            Agent::Codex => "Codex",
        }
    }
}

/// Settings files that hold the hook: one per Claude Code profile, and Codex's hooks.json.
pub fn targets(agent: Option<Agent>) -> Vec<(Agent, PathBuf)> {
    let mut out = Vec::new();
    let Some(env) = crate::skills::Env::current() else {
        return out;
    };
    if agent.is_none_or(|a| a == Agent::ClaudeCode) {
        let mut dirs = env.claude_profiles.clone();
        if dirs.is_empty() {
            dirs.push(env.claude.clone());
        }
        for dir in dirs.into_iter().filter(|d| d.is_dir()) {
            out.push((Agent::ClaudeCode, dir.join("settings.json")));
        }
    }
    if agent.is_none_or(|a| a == Agent::Codex) && env.codex.is_dir() {
        out.push((Agent::Codex, env.codex.join("hooks.json")));
    }
    out
}

/// True for a hook command Toolport's `hook install` wrote.
pub fn is_ours(command: &str) -> bool {
    command.contains("hook check") && command.to_ascii_lowercase().contains("toolport")
}

/// Whether `path` runs this CLI: the binary itself (the standalone one, or the Linux
/// desktop shell that `/usr/bin/toolport` points at, which runs `hook check` without
/// opening a window), or the `@toolport/cli` npm launcher. Any other `toolport`, such as
/// an older desktop package's, may open the app, and a session start hook must never
/// launch that.
fn runs_this_cli(path: &Path) -> bool {
    let real = std::fs::canonicalize(path).ok();
    if real.is_some()
        && std::env::current_exe()
            .ok()
            .and_then(|e| std::fs::canonicalize(e).ok())
            == real
    {
        return true;
    }
    let Some(real) = real else { return false };
    let mut head = vec![0u8; 4096];
    let n = std::fs::File::open(&real)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
        .unwrap_or(0);
    let head = String::from_utf8_lossy(&head[..n]);
    head.contains("@toolport/cli") || head.contains("@toolport\\cli")
}

/// The command a hook runs, always by absolute path: an agent can start with a different
/// PATH than this shell, where a bare `toolport` could be the desktop app. Prefers the
/// `toolport` on PATH when it runs this CLI (an npm global install keeps that path across
/// upgrades), else this binary. A copy npx unpacked into its cache can vanish, so that
/// case goes through npx.
pub fn hook_command() -> (String, Option<String>) {
    if let Some(path) = cli_path() {
        return (format!("\"{}\" hook check", path.display()), None);
    }
    (
        "npx --yes @toolport/cli hook check".into(),
        Some("The hook runs through npx, which adds a moment to each session start. Install it once with 'npm install -g @toolport/cli' to make it instant.".into()),
    )
}

fn cli_path() -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|path| cli_on_path(&path))
        .or_else(|| std::env::current_exe().ok().filter(|p| !is_ephemeral(p)))
}

pub(super) fn cli_launcher() -> (String, bool) {
    let path = cli_path().and_then(|path| std::path::absolute(path).ok());
    match path {
        Some(path) => {
            let text = path.to_string_lossy();
            #[cfg(unix)]
            let text: String = text
                .chars()
                .flat_map(|c| {
                    let escape = matches!(c, '\\' | '"' | '$' | '`');
                    escape.then_some('\\').into_iter().chain(Some(c))
                })
                .collect();
            (format!("\"{text}\""), false)
        }
        None => ("npx --yes @toolport/cli".into(), true),
    }
}

/// A copy unpacked into an ephemeral package-runner cache (npx, pnpm dlx, bunx, yarn dlx),
/// which may be cleared at any time. Those runners also put their cache's `.bin` on PATH
/// while running, so both the path and its symlink target are checked.
fn is_ephemeral(path: &Path) -> bool {
    let cached = |p: &Path| {
        let text = p.to_string_lossy().replace('\\', "/");
        text.contains("_npx")
            || text.contains("npm-cache")
            || text.contains("/dlx/")
            || text.contains("pnpm-store")
            || text.contains("/bunx-")
            || text.contains("/.bun/install/cache/")
    };
    cached(path) || std::fs::canonicalize(path).is_ok_and(|real| cached(&real))
}

/// The first `toolport` on `path` that runs this CLI and won't vanish with npx's cache.
fn cli_on_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        vec!["toolport.exe".into(), "toolport.cmd".into()]
    } else {
        vec!["toolport".into()]
    };
    std::env::split_paths(path)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .filter(|p| p.is_file())
        .find(|p| !is_ephemeral(p) && runs_this_cli(p))
}

pub fn is_shell_guard_ours(command: &str) -> bool {
    command.contains("hook shell-guard") && command.to_ascii_lowercase().contains("toolport")
}

#[derive(Clone, Copy)]
enum Hook {
    SessionStart,
    ShellGuard,
}

impl Hook {
    fn event(self) -> &'static str {
        match self {
            Self::SessionStart => EVENT,
            Self::ShellGuard => "PreToolUse",
        }
    }

    fn owns(self, command: &str) -> bool {
        match self {
            Self::SessionStart => is_ours(command),
            Self::ShellGuard => is_shell_guard_ours(command),
        }
    }

    fn matcher(self, agent: Agent) -> Option<&'static str> {
        match (self, agent) {
            (Self::ShellGuard, _) => Some("Bash"),
            (Self::SessionStart, Agent::ClaudeCode) => Some("startup"),
            (Self::SessionStart, Agent::Codex) => None,
        }
    }
}

fn parse(text: &str) -> Result<CstRootNode, String> {
    let text = if text.trim().is_empty() { "{}" } else { text };
    CstRootNode::parse(text, &ParseOptions::default()).map_err(|e| format!("isn't valid JSON: {e}"))
}

fn string_of(node: Option<jsonc_parser::cst::CstNode>) -> Option<String> {
    node?.as_string_lit()?.decoded_value().ok()
}

/// Whether the settings text already runs Toolport's check at session start.
pub fn installed_in(text: &str) -> bool {
    has_hook(text, Hook::SessionStart)
}

fn has_hook(text: &str, hook: Hook) -> bool {
    let Ok(root) = parse(text) else { return false };
    let Some(groups) = root
        .object_value()
        .and_then(|o| o.object_value("hooks"))
        .and_then(|h| h.array_value(hook.event()))
    else {
        return false;
    };
    groups.elements().iter().any(|g| {
        g.as_object()
            .and_then(|g| g.array_value("hooks"))
            .is_some_and(|entries| {
                entries.elements().iter().any(|e| {
                    e.as_object()
                        .and_then(|e| e.get("command"))
                        .and_then(|p| string_of(p.value()))
                        .is_some_and(|c| hook.owns(&c))
                })
            })
    })
}

/// Add Toolport's entry. Leaves every other key, hook and comment as it was.
pub fn add_hook(text: &str, agent: Agent, command: &str) -> Result<String, String> {
    add(text, agent, command, Hook::SessionStart)
}

fn add(text: &str, agent: Agent, command: &str, hook: Hook) -> Result<String, String> {
    let root = parse(text)?;
    let obj = root
        .object_value()
        .ok_or("isn't a JSON object at the top level")?;
    let hooks = if matches!(hook, Hook::ShellGuard) {
        obj.object_value_or_create("hooks")
            .ok_or("has a non-object hooks setting")?
    } else {
        obj.object_value_or_set("hooks")
    };
    let groups = if matches!(hook, Hook::ShellGuard) {
        hooks
            .array_value_or_create(hook.event())
            .ok_or("has a non-array PreToolUse setting")?
    } else {
        hooks.array_value_or_set(hook.event())
    };
    let mut group = vec![(
        "hooks".to_string(),
        CstInputValue::Array(vec![CstInputValue::Object(vec![
            ("type".into(), CstInputValue::String("command".into())),
            ("command".into(), CstInputValue::String(command.into())),
            ("timeout".into(), CstInputValue::Number("10".into())),
        ])]),
    )];
    if let Some(matcher) = hook.matcher(agent) {
        group.insert(0, ("matcher".into(), CstInputValue::String(matcher.into())));
    }
    groups.append(CstInputValue::Object(group));
    Ok(root.to_string())
}

/// Remove only Toolport's entries, then any group, event list or `hooks` object that this
/// removal emptied. Returns the new text and how many entries went.
pub fn remove_hook(text: &str) -> Result<(String, usize), String> {
    remove(text, Hook::SessionStart)
}

fn remove(text: &str, hook: Hook) -> Result<(String, usize), String> {
    let root = parse(text)?;
    let Some(obj) = root.object_value() else {
        return Ok((text.to_string(), 0));
    };
    let Some(hooks) = obj.object_value("hooks") else {
        return Ok((text.to_string(), 0));
    };
    let mut removed = 0;
    for prop in hooks.properties() {
        if matches!(hook, Hook::ShellGuard)
            && !prop
                .name()
                .and_then(|n| n.decoded_value().ok())
                .is_some_and(|n| n == hook.event())
        {
            continue;
        }
        let Some(groups) = prop.value().and_then(|v| v.as_array()) else {
            continue;
        };
        let before_groups = groups.elements().len();
        let mut emptied_groups = 0;
        for group in groups.elements() {
            let Some(entries) = group.as_object().and_then(|g| g.array_value("hooks")) else {
                continue;
            };
            let before = entries.elements().len();
            for entry in entries.elements() {
                let ours = entry
                    .as_object()
                    .and_then(|e| e.get("command"))
                    .and_then(|p| string_of(p.value()))
                    .is_some_and(|c| hook.owns(&c));
                if ours {
                    entry.remove();
                    removed += 1;
                }
            }
            if before > 0 && entries.elements().is_empty() {
                group.remove();
                emptied_groups += 1;
            }
        }
        if emptied_groups > 0 && emptied_groups == before_groups {
            prop.remove();
        }
    }
    if removed > 0 && hooks.properties().is_empty() {
        if let Some(prop) = obj.get("hooks") {
            prop.remove();
        }
    }
    Ok((root.to_string(), removed))
}

/// Keep the file as it was before an edit, in the same sealed, owner-only and
/// pruned store every other client config backup uses. An agent's settings can
/// hold credentials (`[mcp_servers.*.env]`, an `env` block), so a plain copy
/// would outlive the secret `toolport fix` later moves into the vault.
fn backup(agent: Agent, path: &Path) -> Result<(), String> {
    let client = match agent {
        Agent::ClaudeCode => "claude-code",
        Agent::Codex => "codex",
    };
    crate::clients::backup_config(client, path).map(|_| ())
}

/// Earlier versions copied the settings file, unsealed, into `backups/hooks`
/// and never removed a copy. Nothing reads them back, so every applied install
/// or uninstall removes them, whether or not it edits a file. Best effort:
/// purge owns what is left.
fn remove_plain_backups() {
    let Ok(dir) = super::data_dir().map(|data| data.join("backups").join("hooks")) else {
        return;
    };
    // Never follow a link out of the data folder to delete someone else's files.
    if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let plain_copy = name.to_str().is_some_and(crate::purge::plain_hook_backup);
        if plain_copy && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    // Only when empty: anything else in the folder is not ours.
    let _ = std::fs::remove_dir(&dir);
}

/// A settings file's text: empty when it doesn't exist yet, an error when it exists but
/// can't be read, so an unreadable file is never replaced.
fn read_settings(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("couldn't be read ({e}); left unchanged")),
    }
}

fn read_codex_config(config: &Path) -> Result<toml_edit::DocumentMut, String> {
    let text = read_settings(config).map_err(|e| format!("{} {e}", config.display()))?;
    text.parse()
        .map_err(|e| format!("{} isn't valid TOML: {e}", config.display()))
}

fn codex_hooks_on(doc: &toml_edit::DocumentMut) -> bool {
    doc.get("features")
        .and_then(|f| f.get("hooks"))
        .and_then(|h| h.as_bool())
        == Some(true)
}

/// Codex only runs hooks with `[features] hooks = true`. Set it, keeping the file's layout.
fn enable_codex_hooks(config: &Path) -> Result<bool, String> {
    let mut doc = read_codex_config(config)?;
    if codex_hooks_on(&doc) {
        return Ok(false);
    }
    backup(Agent::Codex, config)?;
    if !doc.contains_key("features") {
        doc["features"] = toml_edit::table();
    }
    doc["features"]["hooks"] = toml_edit::value(true);
    crate::registry::atomic_write(config, &doc.to_string())?;
    Ok(true)
}

/// One settings file's planned change, worked out before anything is written.
struct Planned {
    agent: Agent,
    path: PathBuf,
    shown: String,
    /// The settings file's new text, `None` when it needs no change.
    change: Result<Option<String>, String>,
    /// Codex's config.toml, when installing and it doesn't turn hooks on yet. Checked even
    /// when hooks.json already has the entry, so a retry finishes an earlier partial install.
    codex_config: Option<PathBuf>,
}

impl Planned {
    fn pending(&self) -> bool {
        matches!(self.change, Ok(Some(_))) || (self.change.is_ok() && self.codex_config.is_some())
    }
}

fn plan_target(agent: Agent, path: PathBuf, install: bool, cmd: &str, hook: Hook) -> Planned {
    let shown = format::home_relative(&path);
    let change = read_settings(&path).and_then(|text| {
        if install {
            if has_hook(&text, hook) {
                Ok(None)
            } else {
                add(&text, agent, cmd, hook).map(Some)
            }
        } else {
            remove(&text, hook).map(|(new, n)| (n > 0).then_some(new))
        }
    });
    let codex_config = (install && agent == Agent::Codex)
        .then(|| path.parent().map(|p| p.join("config.toml")))
        .flatten()
        // An unreadable or invalid config is planned too, so applying reports why.
        .filter(|config| !read_codex_config(config).is_ok_and(|doc| codex_hooks_on(&doc)));
    Planned {
        agent,
        path,
        shown,
        change,
        codex_config,
    }
}

/// Apply (or, on a dry run, describe) one planned change. Returns what happened.
fn apply_target(
    p: Planned,
    install: bool,
    dry_run: bool,
    notes: &mut Vec<String>,
) -> Result<String, String> {
    let Planned {
        agent: a,
        path,
        shown,
        change,
        codex_config,
    } = p;
    let config_shown = codex_config.as_deref().map(format::home_relative);
    let outcome = match change {
        Err(e) => Err(e),
        Ok(None) if !install => Ok(format!("{}: not installed in {shown}", a.label())),
        // The entry is there, but an earlier install may have stopped before Codex's
        // config.toml turned hooks on: finish that now.
        Ok(None) => {
            let enabled = match &codex_config {
                Some(_) if dry_run => Ok(true),
                Some(config) => enable_codex_hooks(config),
                None => Ok(false),
            };
            enabled.map(|enabled| match &config_shown {
                Some(c) if enabled => format!(
                    "{}: already installed in {shown}; {} [features] hooks in {c}",
                    a.label(),
                    if dry_run {
                        "would turn on"
                    } else {
                        "turned on"
                    }
                ),
                _ => format!("{}: already installed in {shown}", a.label()),
            })
        }
        Ok(Some(_)) if dry_run => Ok(format!(
            "{}: would {} {shown}{}",
            a.label(),
            if install { "install in" } else { "remove from" },
            match &config_shown {
                Some(c) => format!(", and turn on [features] hooks in {c}"),
                None => String::new(),
            }
        )),
        Ok(Some(new)) => (|| {
            backup(a, &path)?;
            crate::registry::atomic_write(&path, &new)?;
            if let Some(config) = &codex_config {
                if enable_codex_hooks(config)? {
                    notes.push(format!(
                        "Turned on [features] hooks in {}.",
                        format::home_relative(config)
                    ));
                }
            }
            if install && a == Agent::Codex {
                notes.push("Codex asks you to trust the new hook the next time it starts.".into());
            }
            Ok(format!(
                "{}: {} {shown}",
                a.label(),
                if install {
                    "installed in"
                } else {
                    "removed from"
                }
            ))
        })(),
    };
    outcome.map_err(|e: String| format!("{}: {shown} {e}", a.label()))
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub plaintext_secrets: usize,
    pub broken_skill_links: usize,
    pub unreadable_configs: usize,
    pub conflicting_servers: usize,
}

impl Health {
    pub fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.plaintext_secrets > 0 {
            parts.push(format!(
                "{} on disk",
                format::plural(
                    self.plaintext_secrets,
                    "plaintext secret",
                    "plaintext secrets"
                )
            ));
        }
        if self.broken_skill_links > 0 {
            parts.push(format::plural(
                self.broken_skill_links,
                "broken skill link",
                "broken skill links",
            ));
        }
        if self.unreadable_configs > 0 {
            parts.push(format::plural(
                self.unreadable_configs,
                "unreadable agent config",
                "unreadable agent configs",
            ));
        }
        if self.conflicting_servers > 0 {
            parts.push(format::plural(
                self.conflicting_servers,
                "conflicting MCP server",
                "conflicting MCP servers",
            ));
        }
        (!parts.is_empty()).then(|| format!("toolport: {} (run 'toolport scan')", parts.join(", ")))
    }
}

pub fn health(snapshot: &Snapshot) -> Health {
    Health {
        plaintext_secrets: super::scan::secret_findings(snapshot).len(),
        broken_skill_links: snapshot
            .inventory
            .as_ref()
            .map(|inv| {
                inv.issues
                    .iter()
                    .filter(|i| i.id == "broken-links" && !i.dismissed)
                    .map(|i| i.skills.len().max(1))
                    .sum()
            })
            .unwrap_or(0),
        unreadable_configs: snapshot.present().filter(|c| c.error.is_some()).count(),
        conflicting_servers: super::scan::drift(snapshot)
            .iter()
            .filter(|d| d.kind == "conflict")
            .count(),
    }
}

fn parse_agent(value: Option<&str>) -> Result<Option<Agent>, CliError> {
    match value {
        None => Ok(None),
        Some("claude-code" | "claude") => Ok(Some(Agent::ClaudeCode)),
        Some("codex") => Ok(Some(Agent::Codex)),
        Some(other) => {
            Err(CliError::new(format!("unknown agent '{other}'")).hint("use claude-code or codex"))
        }
    }
}

fn install_notes(hook: Hook, install: bool, launcher_note: Option<String>) -> Vec<String> {
    let shell_note = (install && matches!(hook, Hook::ShellGuard)).then_some(
        "Secret-egress blocking applies across permission modes in Claude Code and Codex. Output spilling applies only to allowlisted read, lint, and test commands in Claude Code's bypassPermissions mode on Linux and macOS. Output spilling is skipped when Claude Code settings files contain Bash deny or ask rules or a settings file cannot be read or parsed. Rules passed with --settings or delivered as server-managed policy are not visible to the hook, so put Bash rules in a settings file if you use them.",
    );
    launcher_note
        .into_iter()
        .chain(shell_note.map(str::to_owned))
        .collect()
}

pub fn command(ctx: &Ctx, args: &Args) -> Result<i32, CliError> {
    let action = args.positionals[0].as_str();
    let agent = parse_agent(args.value("agent"))?;
    let shell_guard = args.has("shell-guard");
    match action {
        "shell-guard" => Ok(super::shell_guard::hook(agent)),
        "shell-run" => super::shell_guard::shell_run(args.value("cmd-b64")),
        "stats" => super::shell_guard::stats(ctx, args.value("days")),
        "check" => {
            // Never fail or block the session that runs this.
            let project = ctx.project_str();
            let snapshot = Snapshot::read(project.as_deref());
            let h = health(&snapshot);
            if ctx.json {
                let _ = ctx.emit_json(&h);
            } else if let Some(line) = h.line() {
                super::out(&line);
            }
            Ok(EXIT_OK)
        }
        "install" | "uninstall" => {
            let targets = targets(agent);
            if targets.is_empty() {
                return Err(CliError::new(match agent {
                    Some(a) => format!("{} isn't set up on this machine", a.label()),
                    None => "neither Claude Code nor Codex is set up on this machine".into(),
                }));
            }
            let install = action == "install";
            let hook = if shell_guard {
                Hook::ShellGuard
            } else {
                Hook::SessionStart
            };
            let (cmd, cmd_note) = if shell_guard {
                let (launcher, npx) = cli_launcher();
                (
                    format!("{launcher} hook shell-guard"),
                    npx.then(|| "The hook runs through npx. Install it once with 'npm install -g @toolport/cli' to avoid the extra startup time.".into()),
                )
            } else {
                hook_command()
            };
            let mut notes = install_notes(hook, install, cmd_note);

            // Plan every file first, so nothing is written before the whole change is shown.
            let planned: Vec<Planned> = targets
                .into_iter()
                .map(|(a, path)| {
                    let cmd = if shell_guard {
                        let flag = match a {
                            Agent::ClaudeCode => "claude-code",
                            Agent::Codex => "codex",
                        };
                        format!("{cmd} --agent {flag}")
                    } else {
                        cmd.clone()
                    };
                    plan_target(a, path, install, &cmd, hook)
                })
                .collect();
            let pending = planned.iter().filter(|p| p.pending()).count();
            let dry_run = args.has("dry-run");
            if pending > 0 && !dry_run && !args.has("yes") {
                let s = &ctx.style;
                if !ctx.interactive || ctx.json {
                    return Err(CliError::new(format!(
                        "this {} {}",
                        if install && shell_guard {
                            "adds a shell guard hook to"
                        } else if install {
                            "adds a session start hook to"
                        } else {
                            "removes the hook from"
                        },
                        format::plural(pending, "settings file", "settings files")
                    ))
                    .hint("run with --yes to apply, or --dry-run to preview"));
                }
                let mut text = String::new();
                for p in planned.iter().filter(|p| p.pending()) {
                    let hooks_on = s.dim(", and [features] hooks = true in config.toml");
                    text.push_str(&format!(
                        "  {} {} {}{}\n",
                        s.cyan(if install { "+" } else { "-" }),
                        p.agent.label(),
                        s.dim(&p.shown),
                        match (&p.change, &p.codex_config) {
                            (Ok(None), Some(_)) => s.dim(
                                " already has the hook; turn on [features] hooks = true in config.toml"
                            ),
                            (_, Some(_)) => hooks_on,
                            _ => String::new(),
                        }
                    ));
                }
                if install {
                    text.push_str(&format!(
                        "  {}\n",
                        s.dim(&format!(
                            "runs '{cmd}' {}",
                            if shell_guard {
                                "before Bash calls"
                            } else {
                                "at session start"
                            }
                        ))
                    ));
                }
                eprint!("{text}");
                let question = if install {
                    "Install the hook?"
                } else {
                    "Remove the hook?"
                };
                if !ctx.confirm(question) {
                    super::out("Nothing changed.\n");
                    return Ok(EXIT_OK);
                }
            }

            let mut results = Vec::new();
            for p in planned {
                let a = p.agent;
                results.push((a, apply_target(p, install, dry_run, &mut notes)));
            }
            if !dry_run && !shell_guard {
                remove_plain_backups();
            }
            let failed = results.iter().any(|(_, r)| r.is_err());
            if ctx.json {
                ctx.emit_json(&serde_json::json!({
                    "action": action,
                    "dryRun": dry_run,
                    "command": cmd,
                    "results": results.iter().map(|(a, r)| serde_json::json!({
                        "agent": a,
                        "ok": r.is_ok(),
                        "message": match r { Ok(m) | Err(m) => m },
                    })).collect::<Vec<_>>(),
                    "notes": notes,
                }))?;
            } else {
                let s = &ctx.style;
                let mut text = String::new();
                for (_, r) in &results {
                    match r {
                        Ok(m) => text.push_str(&format!(
                            "{} {m}\n",
                            if dry_run {
                                s.mark(Severity::Info)
                            } else {
                                s.mark(Severity::Ok)
                            }
                        )),
                        Err(m) => text.push_str(&format!("{} {m}\n", s.mark(Severity::Error))),
                    }
                }
                for n in &notes {
                    text.push_str(&format!("  {}\n", s.dim(n)));
                }
                if install && !failed && !shell_guard {
                    text.push_str(&format!(
                        "  {}\n",
                        s.dim(&format!(
                            "{} '{cmd}' at session start: silent when healthy, one line when not.",
                            if dry_run { "Would run" } else { "Runs" }
                        ))
                    ));
                }
                if dry_run && pending > 0 {
                    text.push_str(&format!(
                        "  {}\n",
                        s.hint(&format!(
                            "run {} to apply",
                            s.cmd(&format!(
                                "toolport hook {action}{} --yes",
                                if shell_guard { " --shell-guard" } else { "" }
                            ))
                        ))
                    ));
                }
                super::out(&text);
            }
            Ok(if failed { super::EXIT_ERROR } else { EXIT_OK })
        }
        other => Err(CliError::new(format!("unknown hook action '{other}'"))
            .hint("use install, uninstall, check, shell-guard, shell-run or stats")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_preserves_comments_and_other_hooks_and_uninstall_restores() {
        let original = r#"{
  // my settings
  "model": "opus",
  "hooks": {
    "SessionStart": [
      { "hooks": [ { "type": "command", "command": "echo mine" } ] }
    ],
    "PostToolUse": [
      { "hooks": [ { "type": "command", "command": "conduit --toolport-hook post" } ] }
    ]
  }
}"#;
        assert!(!installed_in(original));
        let added = add_hook(original, Agent::ClaudeCode, "toolport hook check").unwrap();
        assert!(added.contains("// my settings"));
        assert!(added.contains("echo mine"));
        assert!(installed_in(&added));
        let v: serde_json::Value = json5::from_str(&added).unwrap();
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["SessionStart"][1]["matcher"], "startup");
        let (removed, n) = remove_hook(&added).unwrap();
        assert_eq!(n, 1);
        assert!(!installed_in(&removed));
        assert!(removed.contains("echo mine"), "{removed}");
        // The retired marker is not ours: it is left for crate::hooks to clean up.
        assert!(removed.contains("--toolport-hook"));
        let v: serde_json::Value = json5::from_str(&removed).unwrap();
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn shell_guard_install_and_remove_only_touch_pre_tool_use() {
        let original = r#"{
  // preserve this settings comment
  "hooks": {
    "SessionStart": [{"hooks": [{"command": "toolport hook check"}]}],
    "PreToolUse": [
      // preserve this policy
      {"matcher": "Edit", "hooks": [{"type": "command", "command": "echo keep"}]}
    ],
    "PostToolUse": [{"hooks": [{"command": "toolport hook shell-guard"}]}]
  }
}"#;
        assert!(installed_in(original));
        assert!(!has_hook(original, Hook::ShellGuard));
        for agent in [Agent::ClaudeCode, Agent::Codex] {
            let cmd = "\"/opt/toolport\" hook shell-guard --agent claude-code";
            let added = add(original, agent, cmd, Hook::ShellGuard).unwrap();
            assert!(added.contains("// preserve this settings comment"));
            assert!(added.contains("// preserve this policy"));
            assert!(has_hook(&added, Hook::ShellGuard));
            assert!(installed_in(&added));
            let parsed: serde_json::Value = json5::from_str(&added).unwrap();
            assert_eq!(parsed["hooks"]["PreToolUse"][1]["matcher"], "Bash");
            assert_eq!(parsed["hooks"]["PreToolUse"][1]["hooks"][0]["timeout"], 10);
            assert_eq!(parsed["hooks"]["PreToolUse"][1]["hooks"][0]["command"], cmd);
            assert_eq!(remove_hook(&added).unwrap().1, 1);
            assert!(has_hook(&remove_hook(&added).unwrap().0, Hook::ShellGuard));

            let (removed, n) = remove(&added, Hook::ShellGuard).unwrap();
            assert_eq!(n, 1);
            assert_eq!(removed, original);
            let (same, n) = remove(&removed, Hook::ShellGuard).unwrap();
            assert_eq!((same.as_str(), n), (original, 0));
        }

        let guard = add(
            "{}",
            Agent::Codex,
            "toolport hook shell-guard",
            Hook::ShellGuard,
        )
        .unwrap();
        assert!(!installed_in(&guard));
        let (removed, count) = remove(&guard, Hook::ShellGuard).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            json5::from_str::<serde_json::Value>(&removed).unwrap(),
            serde_json::json!({})
        );
        for invalid in [r#"{"hooks":true}"#, r#"{"hooks":{"PreToolUse":true}}"#] {
            assert!(add(
                invalid,
                Agent::Codex,
                "toolport hook shell-guard",
                Hook::ShellGuard
            )
            .is_err());
        }
    }

    #[test]
    fn uninstall_prunes_only_what_it_emptied() {
        let added = add_hook("{}", Agent::Codex, "\"/opt/toolport\" hook check").unwrap();
        let v: serde_json::Value = json5::from_str(&added).unwrap();
        assert!(v["hooks"]["SessionStart"][0].get("matcher").is_none());
        let (removed, n) = remove_hook(&added).unwrap();
        assert_eq!(n, 1);
        let v: serde_json::Value = json5::from_str(&removed).unwrap();
        assert!(v.get("hooks").is_none(), "{removed}");
        let user_empty = r#"{"hooks": {"SessionStart": []}}"#;
        let (same, n) = remove_hook(user_empty).unwrap();
        assert_eq!(n, 0);
        assert_eq!(same, user_empty);
    }

    fn scratch(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "toolport-hook-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn shell_guard_install_notes_explain_both_agents_and_the_permission_gate() {
        let notes = install_notes(Hook::ShellGuard, true, Some("npx notice".into()));
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0], "npx notice");
        assert!(notes[1].contains("across permission modes in Claude Code and Codex"));
        assert!(notes[1].contains("allowlisted read, lint, and test commands"));
        assert!(notes[1].contains("Claude Code's bypassPermissions mode on Linux and macOS"));
        assert!(notes[1].contains("Bash deny or ask rules"));
        assert!(install_notes(Hook::ShellGuard, false, None).is_empty());
        assert!(install_notes(Hook::SessionStart, true, None).is_empty());
    }

    #[test]
    fn session_check_keeps_the_resolved_cli_launcher() {
        let path = cli_path().unwrap();
        let (command, note) = hook_command();
        assert_eq!(command, format!("\"{}\" hook check", path.display()));
        assert!(note.is_none());
    }

    #[test]
    fn a_launcher_in_the_npx_cache_on_path_is_never_saved() {
        let root = scratch("npx-path");
        let launcher = |dir: PathBuf| {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(if cfg!(windows) {
                "toolport.cmd"
            } else {
                "toolport"
            });
            std::fs::write(&file, "#!/usr/bin/env node\n// @toolport/cli launcher\n").unwrap();
            file
        };
        let cached = launcher(root.join(".npm/_npx/4f1c/node_modules/.bin"));
        let cache_dir = launcher(root.join("npm-cache/bin"));
        let global = launcher(root.join("global/bin"));
        assert!(is_ephemeral(&cached) && is_ephemeral(&cache_dir));
        assert!(!is_ephemeral(&global));
        let path = |dirs: &[&PathBuf]| {
            std::env::join_paths(dirs.iter().map(|f| f.parent().unwrap())).unwrap()
        };
        // npx puts its cache first on PATH while it runs; the global install behind it wins.
        assert_eq!(
            cli_on_path(&path(&[&cached, &cache_dir, &global])),
            Some(global.clone())
        );
        assert_eq!(cli_on_path(&path(&[&cached, &cache_dir])), None);
        // A PATH entry that only links into the cache is the cache too.
        #[cfg(unix)]
        {
            let linked = root.join("linked/bin");
            std::fs::create_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(&cached, linked.join("toolport")).unwrap();
            assert!(is_ephemeral(&linked.join("toolport")));
            assert_eq!(cli_on_path(linked.as_os_str()), None);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_retry_turns_hooks_on_when_the_entry_is_already_there() {
        let _data = crate::registry::DataDirTestEnv::new("hook-codex-retry");
        let codex = scratch("codex-home");
        let hooks = codex.join("hooks.json");
        let config = codex.join("config.toml");
        let cmd = "\"/opt/toolport\" hook check";
        // An earlier install wrote hooks.json, then stopped before config.toml.
        let entry = add_hook("{}", Agent::Codex, cmd).unwrap();
        std::fs::write(&hooks, &entry).unwrap();
        std::fs::write(
            &config,
            "# mine\nmodel = \"o3\"\n\n[features]\nhooks = false\n",
        )
        .unwrap();

        let plan = plan_target(Agent::Codex, hooks.clone(), true, cmd, Hook::SessionStart);
        assert!(matches!(plan.change, Ok(None)));
        assert!(plan.pending(), "hooks are still off, so there is work left");
        let mut notes = Vec::new();
        let dry = apply_target(plan, true, true, &mut notes).unwrap();
        assert!(dry.contains("would turn on [features] hooks"), "{dry}");
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("hooks = false"));

        let plan = plan_target(Agent::Codex, hooks.clone(), true, cmd, Hook::SessionStart);
        let done = apply_target(plan, true, false, &mut notes).unwrap();
        assert!(
            done.contains("already installed") && done.contains("turned on [features] hooks"),
            "{done}"
        );
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.contains("# mine") && text.contains("model = \"o3\""),
            "{text}"
        );
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert!(codex_hooks_on(&doc), "{text}");
        assert_eq!(
            std::fs::read_to_string(&hooks).unwrap(),
            entry,
            "hooks.json untouched"
        );

        // Now everything is in place: nothing left to do, and it says so.
        let plan = plan_target(Agent::Codex, hooks.clone(), true, cmd, Hook::SessionStart);
        assert!(!plan.pending());
        let again = apply_target(plan, true, false, &mut notes).unwrap();
        assert!(
            again.contains("already installed") && !again.contains("turned on"),
            "{again}"
        );
        let _ = std::fs::remove_dir_all(&codex);
    }

    #[test]
    fn markers_never_collide() {
        assert!(is_ours("toolport hook check"));
        assert!(is_ours("\"C:\\Tools\\toolport.exe\" hook check"));
        assert!(is_ours("npx --yes @toolport/cli hook check"));
        assert!(!is_ours("conduit --toolport-hook session-start"));
        assert!(!is_ours("my-tool hook check"));
        assert!(is_shell_guard_ours("\"/opt/toolport\" hook shell-guard"));
        assert!(!is_shell_guard_ours("echo toolport"));
        assert!(!is_shell_guard_ours("other hook shell-guard"));

        let custom = r#"{
  "hooks": {
    "PreToolUse": [
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "echo toolport"}]},
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "other hook shell-guard"}]},
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "\"/opt/toolport\" hook shell-guard"}]}
    ]
  }
}"#;
        let (after, removed) = remove(custom, Hook::ShellGuard).unwrap();
        assert_eq!(removed, 1);
        assert!(after.contains("echo toolport"));
        assert!(after.contains("other hook shell-guard"));
        assert!(!after.contains("\"/opt/toolport\" hook shell-guard"));
        assert!(!has_hook(&after, Hook::ShellGuard));

        assert_eq!(
            Health::default().line(),
            None,
            "a healthy machine prints nothing"
        );
        let h = Health {
            plaintext_secrets: 2,
            broken_skill_links: 1,
            ..Default::default()
        };
        assert_eq!(
            h.line().unwrap(),
            "toolport: 2 plaintext secrets on disk, 1 broken skill link (run 'toolport scan')"
        );
    }
}
