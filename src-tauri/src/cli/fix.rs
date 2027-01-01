//! `toolport fix`: preview, then apply, the repairs Toolport already knows are safe.
//!
//! Skills and rules repairs are `skills::fix_issue`, the checked fixes behind the Skills
//! page: each one is re-planned from disk and refused if the problem changed since it was
//! shown. Secrets go through the reviewed import (`registry_controller`), which vaults
//! values in the OS keychain before anything else is written; with `--connect` the agent's
//! config is rewired to the gateway by the same reviewed migrate the Clients page runs, so
//! the plaintext copy leaves the file (a backup is kept in Toolport's private backups).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use super::format::{self, Severity, Style};
use super::project_secrets::{self, AppliedProjectFile, ProjectSecretPlan};
use super::scan::Snapshot;
use super::{Args, CliError, Ctx, EXIT_OK};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Only {
    All,
    Skills,
    Rules,
    Secrets,
    ProjectSecrets,
}

fn parse_only(value: Option<&str>) -> Result<Only, CliError> {
    match value.unwrap_or("all") {
        "all" => Ok(Only::All),
        "skills" => Ok(Only::Skills),
        "rules" => Ok(Only::Rules),
        "secrets" => Ok(Only::Secrets),
        "project-secrets" => Ok(Only::ProjectSecrets),
        other => Err(CliError::new(format!("unknown fix kind '{other}'"))
            .hint("use skills, rules, secrets, project-secrets or all")),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedFix {
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    pub action: String,
    pub detail: String,
    /// Files or links the fix creates, changes or removes.
    pub paths: Vec<String>,
    #[serde(skip)]
    fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultPlan {
    pub client_id: String,
    pub client_name: String,
    pub config_path: String,
    pub servers: Vec<String>,
    pub settings: usize,
    /// Reviewed import keys for servers Toolport doesn't have yet.
    #[serde(skip)]
    keys: Vec<String>,
    /// Servers already in Toolport: vaulted earlier, only the agent still has a copy.
    pub already_in_toolport: Vec<String>,
    pub unsupported: Vec<String>,
    /// Server names that `fix` skips (either refused by scan or by import review).
    #[serde(skip)]
    unsupported_servers: BTreeSet<String>,
    /// Whether scan found each of `servers` in Toolport already.
    #[serde(skip)]
    held: Vec<bool>,
}

impl VaultPlan {
    /// Servers in this client that `fix` can actually import or migrate.
    fn migratable_names(&self) -> Vec<String> {
        self.servers
            .iter()
            .filter(|n| !self.unsupported_servers.contains(n.as_str()))
            .cloned()
            .collect()
    }

    fn has_migratable(&self) -> bool {
        self.servers
            .iter()
            .any(|n| !self.unsupported_servers.contains(n.as_str()))
    }
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FixReport {
    pub dry_run: bool,
    pub planned: Vec<PlannedFix>,
    #[serde(rename = "secrets")]
    pub vault_plans: Vec<VaultPlan>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_secrets: Vec<ProjectSecretPlan>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_applied: Vec<AppliedProjectFile>,
    pub gateway_available: bool,
    pub applied: Vec<String>,
    pub failed: Vec<String>,
    pub notes: Vec<String>,
}

fn plan_skills(snapshot: &Snapshot, only: Only) -> Vec<PlannedFix> {
    let Some(inv) = &snapshot.inventory else {
        return Vec::new();
    };
    inv.issues
        .iter()
        .filter(|i| i.fix_label.is_some() && !i.dismissed)
        .filter(|i| {
            let rules = i.id.starts_with("rules-");
            match only {
                Only::All => true,
                Only::Rules => rules,
                Only::Skills => !rules,
                Only::Secrets | Only::ProjectSecrets => false,
            }
        })
        .map(|i| {
            let mut paths = i.fix_paths.clone();
            if i.id == "broken-links" {
                paths.extend(i.skills.iter().map(|k| format::home_relative(k.as_ref())));
            }
            let agents: Vec<String> = i
                .agents
                .iter()
                .map(|a| super::scan::agent_name(inv, a))
                .collect();
            let mut detail = i.fix_note.clone().unwrap_or_else(|| i.detail.clone());
            if !i.skill_names.is_empty() {
                detail = format!("{detail} Skills: {}.", i.skill_names.join(", "));
            }
            if !agents.is_empty() {
                detail = format!("{detail} Agents: {}.", agents.join(", "));
            }
            PlannedFix {
                kind: if i.id.starts_with("rules-") {
                    "rules"
                } else {
                    "skills"
                },
                id: i.id.clone(),
                title: i.title.clone(),
                action: i.fix_label.clone().unwrap_or_default(),
                detail,
                paths,
                fingerprint: i.fingerprint.clone(),
            }
        })
        .collect()
}

/// Reviewed import keys for `servers` in one client, read fresh from its config and
/// Toolport's registry: servers Toolport already has, and ones it can't import, apart.
/// A review may read the keychain to confirm identity, but never asks to unlock it.
/// Import keys for `servers` (name, whether Toolport already holds it), plus the ones
/// Toolport already holds and the ones it can't import here. A server the review can't
/// see is only "already in Toolport" when Toolport holds it; a plugin's server or a
/// failed preview is reported as not importable instead.
fn review(
    client_id: &str,
    servers: &[(String, bool)],
) -> (Vec<String>, Vec<String>, Vec<(String, String)>) {
    let (mut keys, mut already, mut unsupported) = (Vec::new(), Vec::new(), Vec::new());
    if servers.is_empty() {
        return (keys, already, unsupported);
    }
    let candidates = match crate::registry_controller::preview_client_imports_for(client_id) {
        Ok(c) => c,
        Err(e) => {
            for (server, _) in servers {
                unsupported.push((
                    server.clone(),
                    format!("{server}: couldn't review its config ({e})"),
                ));
            }
            return (keys, already, unsupported);
        }
    };
    for (server, held) in servers {
        let found = candidates.iter().find(|c| {
            c.source_name.as_deref().unwrap_or(&c.name) == server.as_str() || c.name == *server
        });
        match found {
            Some(c) if c.unsupported.is_none() => keys.push(c.key.clone()),
            Some(c) => unsupported.push((
                server.clone(),
                format!("{server}: {}", c.unsupported.clone().unwrap_or_default()),
            )),
            None if *held => already.push(server.clone()),
            None => unsupported.push((
                server.clone(),
                format!("{server}: Toolport can't import this one from here; add it in the app"),
            )),
        }
    }
    (keys, already, unsupported)
}

fn unfixable_reason(
    client: &crate::clients::DetectedClient,
    server: &crate::clients::McpServer,
) -> String {
    let entry = crate::registry_controller::server_from_detected(server, &client.id);
    let prepared =
        crate::clients::movable_definition(client, &server.name).and_then(|definition| {
            crate::import_credentials::Import::prepare(entry, definition.as_ref())
        });
    match prepared {
        Err(reason) => format!("{}: {reason}", server.name),
        Ok(_) => format!(
            "{}: Toolport can't import this server; replace the literal value with an env var reference",
            server.name
        ),
    }
}

fn plan_vault_plans(snapshot: &Snapshot) -> Vec<VaultPlan> {
    let findings = super::scan::secret_findings(snapshot);
    let mut by_client: BTreeMap<String, &crate::clients::DetectedClient> = BTreeMap::new();
    for client in snapshot.present() {
        if findings.iter().any(|f| f.client_id == client.id) {
            by_client.entry(client.id.clone()).or_insert(client);
        }
    }
    let mut plans = Vec::new();
    for (client_id, client) in by_client {
        let mut settings = 0usize;
        let mut servers = Vec::new();
        let mut held = Vec::new();
        let mut review_pairs = Vec::new();
        let mut unsupported_servers = BTreeSet::new();
        let mut unsupported = Vec::new();
        for server in client.servers.iter().chain(&client.plugin_servers) {
            let server_findings: Vec<_> = findings
                .iter()
                .filter(|f| f.client_id == client_id && f.server == server.name)
                .collect();
            if server_findings.is_empty() || servers.contains(&server.name) {
                continue;
            }
            settings += server_findings.len();
            servers.push(server.name.clone());
            let is_fixable = server_findings.iter().all(|f| f.fixable);
            let is_held = is_fixable && server_findings.iter().any(|f| f.in_toolport);
            held.push(is_held);
            if is_fixable {
                review_pairs.push((server.name.clone(), is_held));
            } else {
                unsupported_servers.insert(server.name.clone());
                unsupported.push(unfixable_reason(client, server));
            }
        }
        if servers.is_empty() {
            continue;
        }
        let mut plan = VaultPlan {
            client_name: super::scan::display_name(client),
            config_path: format::home_relative(Path::new(&client.config_path)),
            settings,
            servers: servers.clone(),
            keys: Vec::new(),
            already_in_toolport: Vec::new(),
            unsupported,
            unsupported_servers,
            client_id: client_id.clone(),
            held: held.clone(),
        };
        let (keys, already, review_unsupported) = review(&client_id, &review_pairs);
        plan.keys = keys;
        plan.already_in_toolport = already;
        for (name, reason) in review_unsupported {
            plan.unsupported_servers.insert(name);
            plan.unsupported.push(reason);
        }
        plans.push(plan);
    }
    plans
}

pub fn plan(snapshot: &Snapshot, only: Only, dry_run: bool) -> FixReport {
    plan_with_project(snapshot, None, only, dry_run)
}

pub fn plan_with_project(
    snapshot: &Snapshot,
    project: Option<&Path>,
    only: Only,
    dry_run: bool,
) -> FixReport {
    let planned = plan_skills(snapshot, only);
    let vault_plans = if matches!(only, Only::All | Only::Secrets) {
        plan_vault_plans(snapshot)
    } else {
        Vec::new()
    };
    let project_secrets = if matches!(only, Only::ProjectSecrets) {
        project
            .map(|dir| project_secrets::plan_project_rewrites(snapshot, dir))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    FixReport {
        dry_run,
        planned,
        vault_plans,
        project_secrets,
        gateway_available: crate::clients::resolve_gateway_path_readonly().is_some(),
        ..Default::default()
    }
}

fn render_plan(r: &FixReport, style: &Style, connect: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} {}\n",
        style.bold("toolport fix"),
        style.dim(if r.dry_run {
            "· dry run, nothing will change"
        } else {
            "· plan"
        })
    ));
    if r.planned.is_empty() && r.vault_plans.is_empty() && r.project_secrets.is_empty() {
        out.push_str(&format!(
            "\n  {} Nothing to fix.\n",
            style.mark(Severity::Ok)
        ));
        return out;
    }
    if !r.planned.is_empty() {
        out.push_str(&style.heading("Skills and rules"));
        for p in &r.planned {
            out.push_str(&format!(
                "  {} {}  {}\n",
                style.cyan(if style.unicode { "◆" } else { "*" }),
                style.bold(&p.action),
                style.dim(&p.title)
            ));
            out.push_str(&format!(
                "      {}\n",
                style.dim(&format::truncate(&p.detail, 110))
            ));
            for path in &p.paths {
                out.push_str(&format!("      {} {}\n", style.dim("·"), path));
            }
        }
    }
    if !r.vault_plans.is_empty() {
        out.push_str(&style.heading("Plaintext secrets"));
        for s in &r.vault_plans {
            out.push_str(&format!(
                "  {} {}  {}\n",
                style.cyan(if style.unicode { "◆" } else { "*" }),
                style.bold(&s.client_name),
                style.dim(&s.config_path)
            ));
            let migratable = s.migratable_names();
            if !s.keys.is_empty() {
                let names: Vec<&String> = migratable
                    .iter()
                    .filter(|n| !s.already_in_toolport.contains(n))
                    .collect();
                out.push_str(&format!(
                    "      move {} into Toolport, credentials into your OS keychain\n",
                    names
                        .iter()
                        .map(|n| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            for n in &s.already_in_toolport {
                out.push_str(&format!(
                    "      {} is already in Toolport; only this agent's copy is left\n",
                    n
                ));
            }
            for u in &s.unsupported {
                out.push_str(&format!(
                    "      {} {}\n",
                    style.yellow("skip"),
                    style.dim(u)
                ));
            }
            if connect && r.gateway_available && !migratable.is_empty() {
                if s.unsupported_servers.is_empty() {
                    out.push_str(&format!(
                        "      then connect {} to the Toolport gateway and remove the plaintext copies (backup kept)\n",
                        s.client_name
                    ));
                } else {
                    out.push_str(&format!(
                        "      then connect {} to the Toolport gateway and remove the moved plaintext copies (backup kept; skipped servers keep their copies)\n",
                        s.client_name
                    ));
                }
            }
        }
        let any_migratable = r.vault_plans.iter().any(VaultPlan::has_migratable);
        if any_migratable && !connect {
            out.push_str(&format!(
                "  {}\n",
                style.dim("Agent configs are left as they are, so the plaintext copies stay until the agent is connected.")
            ));
            out.push_str(&format!(
                "  {}\n",
                style.hint(&if r.gateway_available {
                    format!("add {} to also rewire the agents and remove the copies", style.cmd("--connect"))
                } else {
                    "install the Toolport app or toolport-gateway, then add --connect to rewire the agents".into()
                })
            ));
        } else if any_migratable && !r.gateway_available {
            out.push_str(&format!(
                "  {} {}\n",
                style.mark(Severity::Warn),
                "No Toolport gateway is installed, so agents can't be connected yet. Install the Toolport app or toolport-gateway first."
            ));
        } else if !any_migratable {
            out.push_str(&format!(
                "  {}\n",
                style.hint(
                    "Replace literal credentials in skipped servers with env var references in the agent config."
                )
            ));
        }
    }
    if !r.project_secrets.is_empty() {
        out.push_str(&style.heading("Project MCP secrets (opt-in)"));
        for p in &r.project_secrets {
            out.push_str(&format!(
                "  {} {}  {}\n",
                style.cyan(if style.unicode { "◆" } else { "*" }),
                style.bold(&p.relative_path),
                style.dim(&p.display_path)
            ));
            if let Some(reason) = &p.held {
                out.push_str(&format!(
                    "      {} {}\n",
                    style.dim("held"),
                    style.dim(reason)
                ));
                continue;
            }
            if let Some(reason) = &p.refused {
                out.push_str(&format!(
                    "      {} {}\n",
                    style.yellow("refused"),
                    style.dim(reason)
                ));
                continue;
            }
            for e in &p.edits {
                out.push_str(&format!(
                    "      replace {}.{} ({}) -> {}\n",
                    e.server, e.key, e.section, e.replacement
                ));
            }
            for s in &p.skipped {
                out.push_str(&format!(
                    "      {} {}\n",
                    style.yellow("skip"),
                    style.dim(s)
                ));
            }
        }
        if r.project_secrets.iter().any(|p| !p.edits.is_empty()) {
            out.push_str(&format!(
                "  {}\n",
                style.dim("A sealed full-file backup is saved under Toolport's private backups before any edit.")
            ));
            out.push_str(&format!(
                "  {}\n",
                style.dim("After applying, export the listed variables before starting your agent (GUI apps launched from a dock or Start menu do not inherit shell exports). Rewriting does not remove secrets from git history; rotate any committed keys.")
            ));
        }
    }
    out
}

pub fn command(ctx: &Ctx, args: &Args) -> Result<i32, CliError> {
    if let Some(backup_arg) = args.value("restore-project") {
        let data_dir = super::data_dir()?;
        let dry_run = args.has("dry-run");
        let plan =
            project_secrets::plan_project_restore(backup_arg, &data_dir).map_err(CliError::new)?;
        if dry_run {
            if ctx.json {
                ctx.emit_json(&serde_json::json!({
                    "dryRun": true,
                    "backup": plan.backup_name,
                    "targetPath": plan.target_path,
                }))?;
            } else {
                super::out(&format!(
                    "  {} Would restore {} from sealed backup {}.\n\n  {}\n",
                    ctx.style.mark(Severity::Info),
                    plan.target_path,
                    plan.backup_name,
                    ctx.style.hint(&format!(
                        "run {} to apply",
                        ctx.style.cmd(&format!(
                            "toolport fix --restore-project {} --yes",
                            plan.backup_name
                        ))
                    ))
                ));
            }
            return Ok(EXIT_OK);
        }
        if !args.has("yes") {
            if !ctx.interactive {
                return Err(CliError::new("not restoring without confirmation")
                    .hint("run with --yes to restore, or --dry-run to preview"));
            }
            super::out(&format!(
                "  {} Restore {} from sealed backup {}.\n",
                ctx.style.mark(Severity::Info),
                plan.target_path,
                plan.backup_name
            ));
            if !ctx.confirm("\nRestore this file?") {
                super::out("Nothing changed.");
                return Ok(EXIT_OK);
            }
        }
        let interactive = ctx.interactive && !args.has("yes");
        let restored = project_secrets::restore_project_backup(backup_arg, &data_dir, interactive)
            .map_err(CliError::new)?;
        if ctx.json {
            ctx.emit_json(&serde_json::json!({
                "restored": restored.display().to_string(),
                "backup": plan.backup_name,
            }))?;
        } else {
            super::out(&format!(
                "  {} Restored {} from sealed backup.\n",
                ctx.style.mark(Severity::Ok),
                format::home_relative(&restored)
            ));
        }
        return Ok(EXIT_OK);
    }

    let only = parse_only(args.value("only"))?;
    let dry_run = args.has("dry-run");
    let connect = args.has("connect");
    let project = ctx.project_str();
    let snapshot = Snapshot::read(project.as_deref());
    if let Some(e) = &snapshot.inventory_error {
        return Err(CliError::new(format!("couldn't read skills: {e}")));
    }
    let mut report = plan_with_project(&snapshot, ctx.project.as_deref(), only, dry_run);
    let actionable = !report.planned.is_empty()
        || report.vault_plans.iter().any(VaultPlan::has_migratable)
        || report
            .project_secrets
            .iter()
            .any(|p| p.refused.is_none() && !p.edits.is_empty());
    if dry_run || !actionable {
        if ctx.json {
            ctx.emit_json(&report)?;
        } else {
            let mut text = render_plan(&report, &ctx.style, connect);
            if dry_run && actionable {
                text.push_str(&format!(
                    "\n  {}\n",
                    ctx.style.hint(&format!(
                        "run {} to apply",
                        ctx.style.cmd(&format!(
                            "toolport fix{}{} --yes",
                            match only {
                                Only::All => "",
                                Only::Skills => " --only skills",
                                Only::Rules => " --only rules",
                                Only::Secrets => " --only secrets",
                                Only::ProjectSecrets => " --only project-secrets",
                            },
                            if connect { " --connect" } else { "" }
                        ))
                    ))
                ));
            }
            super::out(&text);
        }
        return Ok(EXIT_OK);
    }
    if !ctx.json {
        super::out(&render_plan(&report, &ctx.style, connect));
    }
    if !args.has("yes") {
        if !ctx.interactive {
            return Err(CliError::new("not applying without confirmation")
                .hint("run with --yes to apply, or --dry-run to preview"));
        }
        if !ctx.confirm("\nApply these fixes?") {
            super::out("Nothing changed.");
            return Ok(EXIT_OK);
        }
    }
    let interactive_keyring = ctx.interactive && !args.has("yes");
    apply(
        &mut report,
        project.as_deref(),
        connect,
        interactive_keyring,
    );
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let s = &ctx.style;
        let mut text = String::from("\n");
        for a in &report.applied {
            text.push_str(&format!("  {} {}\n", s.mark(Severity::Ok), a));
        }
        for f in &report.failed {
            text.push_str(&format!("  {} {}\n", s.mark(Severity::Error), f));
        }
        for n in &report.notes {
            text.push_str(&format!("  {} {}\n", s.mark(Severity::Info), s.dim(n)));
        }
        text.push_str(&format!(
            "\n  {}\n",
            s.hint("run 'toolport scan' to check the result")
        ));
        super::out(&text);
    }
    Ok(if report.failed.is_empty() {
        EXIT_OK
    } else {
        super::EXIT_ERROR
    })
}

fn apply(report: &mut FixReport, project: Option<&str>, connect: bool, interactive_keyring: bool) {
    apply_skills(
        report,
        |id| {
            crate::skills::inventory(project).map(|inv| {
                inv.issues
                    .into_iter()
                    .find(|i| i.id == id)
                    .map(|i| i.fingerprint)
            })
        },
        |id, fingerprint| crate::skills::fix_issue(id, fingerprint, project).map(|_| ()),
    );
    apply_vault_plans(report, connect);
    if !report.project_secrets.is_empty() {
        match super::data_dir() {
            Ok(data_dir) => {
                let (done, project_notes, errs) = project_secrets::apply_project_rewrites(
                    &report.project_secrets,
                    &data_dir,
                    interactive_keyring,
                );
                let mut all_vars = BTreeSet::new();
                for item in &done {
                    report.applied.push(format!(
                        "{}: rewrote {} credential(s) to env references (backup: {})",
                        item.path, item.edits, item.backup_name
                    ));
                    report.notes.push(format!(
                        "Restore {}: toolport fix --restore-project {}",
                        item.path, item.backup_name
                    ));
                    all_vars.extend(item.env_vars.iter().cloned());
                }
                report.notes.extend(project_notes);
                if !all_vars.is_empty() {
                    let exports: Vec<String> = all_vars
                        .iter()
                        .map(|v| {
                            if cfg!(windows) {
                                format!("$env:{v}=\"<value>\"")
                            } else {
                                format!("export {v}=<value>")
                            }
                        })
                        .collect();
                    report.notes.push(format!(
                        "Set before next agent start: {}",
                        exports.join("; ")
                    ));
                    report.notes.push(
                        "GUI apps started from a dock or Start menu do not inherit shell exports; Claude Code may drop or fail servers when an env var is unset.".into()
                    );
                    report.notes.push(
                        "Rewriting the file does not remove secrets from git history; rotate any credential that was ever committed.".into()
                    );
                }
                report.project_applied = done;
                report.failed.extend(errs);
            }
            Err(e) => report.failed.push(e.message),
        }
    }
}

/// Skills and rules repairs, each with the fingerprint the user saw in the preview. An
/// issue that changed since (on disk, or through an earlier repair in this run) is left
/// alone: `fix_issue` would refuse it anyway, and a fresh fingerprint would approve a
/// repair nobody reviewed. `current` reads an issue's fingerprint now (`None`: it's gone).
fn apply_skills(
    report: &mut FixReport,
    current: impl Fn(&str) -> Result<Option<String>, String>,
    fix: impl Fn(&str, &str) -> Result<(), String>,
) {
    // Snapshot which items already matched before any repair ran so we can tell an
    // external edit apart from a change caused by an earlier repair in this same run.
    let matched_at_start: std::collections::BTreeSet<String> = report
        .planned
        .iter()
        .filter(|p| matches!(current(&p.id), Ok(Some(ref fp)) if fp == &p.fingerprint))
        .map(|p| p.id.clone())
        .collect();
    let mut applied_any = false;
    for p in report.planned.clone() {
        match current(&p.id) {
            Ok(None) => report
                .notes
                .push(format!("{}: already gone, nothing to do.", p.title)),
            Ok(Some(now)) if now != p.fingerprint => {
                let reason = if applied_any && matched_at_start.contains(&p.id) {
                    "changed after an earlier repair in this run, so it was left alone. Run 'toolport fix --dry-run' to review the remaining items."
                } else {
                    "changed since the preview, so it was left alone. Run 'toolport fix --dry-run' to review it again."
                };
                report.failed.push(format!("{}: {reason}", p.title));
            }
            // An unreadable inventory falls through: `fix_issue` reports why.
            _ => match fix(&p.id, &p.fingerprint) {
                Ok(()) => {
                    applied_any = true;
                    report.applied.push(format!("{}: {}", p.action, p.title));
                }
                Err(e) => report.failed.push(format!("{}: {e}", p.title)),
            },
        }
    }
}

fn apply_vault_plans(report: &mut FixReport, connect: bool) {
    let mut imported: BTreeSet<String> = BTreeSet::new();
    for s in report.vault_plans.clone() {
        let names = s.migratable_names();
        if names.is_empty() {
            if !s.unsupported.is_empty() {
                report.notes.push(format!(
                    "{}: skipped unsupported servers; replace literal values with env var references in {}",
                    s.client_name, s.config_path
                ));
            }
            continue;
        }
        if connect && report.gateway_available {
            let outcome =
                crate::registry_controller::preview_client_setup(&s.client_id).and_then(|review| {
                    crate::registry_controller::migrate_client_reviewed(
                        &s.client_id,
                        None,
                        false,
                        &names,
                        &review.revision,
                    )
                });
            match outcome {
                Ok(o) => {
                    for warning in o.result.outcome.warnings {
                        report.notes.push(format!("{}: {warning}", s.client_name));
                    }
                    if o.moved.is_empty() {
                        report
                            .applied
                            .push(format!("{}: connected the gateway", s.client_name));
                    } else {
                        report.applied.push(format!(
                            "{}: moved {} into Toolport and connected the gateway",
                            s.client_name,
                            o.moved.join(", ")
                        ));
                    }
                }
                Err(e) => report.failed.push(format!("{}: {e}", s.client_name)),
            }
            continue;
        }
        // An earlier client's import may have added the same server: review again now.
        let pairs: Vec<(String, bool)> = s
            .servers
            .iter()
            .zip(&s.held)
            .filter(|(n, _)| !s.unsupported_servers.contains(n.as_str()))
            .map(|(n, held)| (n.clone(), *held || imported.contains(&n.to_lowercase())))
            .collect();
        let (keys, already, _) = review(&s.client_id, &pairs);
        if keys.is_empty() {
            if !already.is_empty() {
                report.notes.push(format!(
                    "{}: {} already in Toolport. Connect the agent to remove its plaintext copy.",
                    s.client_name,
                    already.join(", ")
                ));
            }
            continue;
        }
        match crate::registry_controller::import_client_servers(keys) {
            Ok((_, added)) => {
                imported.extend(
                    pairs
                        .iter()
                        .filter(|(n, _)| !already.contains(n))
                        .map(|(n, _)| n.to_lowercase()),
                );
                report.applied.push(format!(
                    "{}: {} into Toolport, credentials in your OS keychain",
                    s.client_name,
                    format::plural(added, "server moved", "servers moved")
                ));
                report.notes.push(format!(
                    "{} still has its own copy in {}. Connect it to the gateway to remove it: toolport fix --only secrets --connect",
                    s.client_name, s.config_path
                ));
            }
            Err(e) => report.failed.push(format!("{}: {e}", s.client_name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn planned(id: &str, fingerprint: &str) -> PlannedFix {
        PlannedFix {
            kind: "skills",
            id: id.into(),
            title: format!("{id} title"),
            action: format!("Fix {id}"),
            detail: String::new(),
            paths: Vec::new(),
            fingerprint: fingerprint.into(),
        }
    }

    #[test]
    fn a_repair_that_changed_since_the_preview_is_refused_not_re_approved() {
        // The machine as previewed: three issues, each with the fingerprint the user saw.
        let state = RefCell::new(BTreeMap::from([
            ("broken-links".to_string(), "broken-links:aaaa".to_string()),
            (
                "rules-missing".to_string(),
                "rules-missing:bbbb".to_string(),
            ),
            ("gone".to_string(), "gone:cccc".to_string()),
        ]));
        let mut report = FixReport {
            planned: vec![
                planned("broken-links", "broken-links:aaaa"),
                planned("rules-missing", "rules-missing:bbbb"),
                planned("gone", "gone:cccc"),
            ],
            ..Default::default()
        };
        // Between the preview and the confirmation, one more link broke and another
        // problem went away on its own.
        state
            .borrow_mut()
            .insert("broken-links".into(), "broken-links:dddd".into());
        state.borrow_mut().remove("gone");

        let calls = RefCell::new(Vec::new());
        apply_skills(
            &mut report,
            |id| Ok(state.borrow().get(id).cloned()),
            |id, fingerprint| {
                calls
                    .borrow_mut()
                    .push((id.to_string(), fingerprint.to_string()));
                // Same check as `skills::fix_issue`: only the fingerprint as it is now.
                if state.borrow().get(id).map(String::as_str) != Some(fingerprint) {
                    return Err("That problem changed since you looked.".into());
                }
                state.borrow_mut().remove(id);
                Ok(())
            },
        );

        assert_eq!(
            *calls.borrow(),
            vec![(
                "rules-missing".to_string(),
                "rules-missing:bbbb".to_string()
            )],
            "only the unchanged repair runs, with the fingerprint from the preview"
        );
        assert_eq!(
            report.applied,
            vec!["Fix rules-missing: rules-missing title"]
        );
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(report.failed[0].starts_with("broken-links title: changed since the preview"));
        assert!(report.failed[0].contains("toolport fix --dry-run"));
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("gone title: already gone")));
        // The changed issue was left exactly as it is now.
        assert_eq!(
            state.borrow().get("broken-links").map(String::as_str),
            Some("broken-links:dddd")
        );
    }

    #[test]
    fn an_unreadable_inventory_still_goes_through_the_checked_fix() {
        let mut report = FixReport {
            planned: vec![planned("broken-links", "broken-links:aaaa")],
            ..Default::default()
        };
        let calls = RefCell::new(Vec::new());
        apply_skills(
            &mut report,
            |_| Err("no home".into()),
            |id, fingerprint| {
                calls
                    .borrow_mut()
                    .push((id.to_string(), fingerprint.to_string()));
                Err("Couldn't find your home folder".into())
            },
        );
        assert_eq!(
            *calls.borrow(),
            vec![("broken-links".to_string(), "broken-links:aaaa".to_string())]
        );
        assert_eq!(
            report.failed,
            vec!["broken-links title: Couldn't find your home folder"]
        );
    }

    #[test]
    fn unfixable_servers_are_skipped_without_connecting_or_name_prefix_collisions() {
        let dir = std::env::temp_dir().join(format!("toolport-fix-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("mcp.json");
        std::fs::write(
            &config_path,
            r#"{
              "mcpServers": {
                "api": {
                  "url": "https://a.example/mcp",
                  "headers": {
                    "Authorization": "Bearer lin_api_fixtestsecret0987654321",
                    "X-Team": "eng"
                  }
                }
              }
            }"#,
        )
        .unwrap();

        let mut client = crate::cli::scan::tests::client(
            "cursor",
            vec![crate::clients::McpServer {
                name: "api".into(),
                transport: "http".into(),
                command: None,
                args: Vec::new(),
                env_keys: vec!["Authorization".into(), "X-Team".into()],
                url: Some("https://a.example/mcp".into()),
            }],
        );
        client.config_path = config_path.to_string_lossy().into_owned();
        // Even if Toolport already holds a server with the same name and host,
        // an unfixable custom-header server must stay in unsupported, never migratable.
        let snapshot = Snapshot {
            clients: vec![client],
            toolport: vec![("api".into(), "https://a.example".into(), Vec::new())],
            inventory: None,
            inventory_error: None,
        };
        let plans = plan_vault_plans(&snapshot);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].keys.is_empty());
        assert!(plans[0].already_in_toolport.is_empty());
        assert_eq!(plans[0].unsupported.len(), 1);
        assert!(plans[0].migratable_names().is_empty());
        assert!(!plans[0].has_migratable());

        let report = FixReport {
            dry_run: true,
            vault_plans: plans,
            gateway_available: true,
            ..Default::default()
        };
        let text = render_plan(&report, &Style::plain(), true);
        assert!(text.contains("skip"), "{text}");
        assert!(
            !text.contains("then connect"),
            "must not promise connecting when every server is skipped: {text}"
        );
        assert!(text.contains("env var references"), "{text}");

        // Server `a` must not collide with an unsupported server named `a:b`, and a
        // mixed client with `--connect` must note that skipped servers keep their copies.
        let mixed = VaultPlan {
            client_id: "cursor".into(),
            client_name: "Cursor".into(),
            config_path: "~/.cursor/mcp.json".into(),
            servers: vec!["a".into(), "a:b".into()],
            settings: 2,
            keys: vec!["key-a".into()],
            already_in_toolport: Vec::new(),
            unsupported: vec!["a:b: custom headers not supported".into()],
            unsupported_servers: BTreeSet::from(["a:b".into()]),
            held: vec![false, false],
        };
        assert_eq!(mixed.migratable_names(), vec!["a".to_string()]);
        let mixed_report = FixReport {
            dry_run: true,
            vault_plans: vec![mixed],
            gateway_available: true,
            ..Default::default()
        };
        let mixed_text = render_plan(&mixed_report, &Style::plain(), true);
        assert!(mixed_text.contains("move a into Toolport"), "{mixed_text}");
        assert!(
            mixed_text.contains("skipped servers keep their copies"),
            "{mixed_text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_project_respects_dry_run_and_requires_confirmation_when_non_interactive() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();
            let dir = std::env::temp_dir().join(format!(
                "toolport-fix-restore-cli-{}-{}",
                std::process::id(),
                super::super::now_ms()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mcp = dir.join(".mcp.json");
            let original = r#"{"mcpServers":{"a":{"command":"npx","env":{"API_KEY":"lin_api_restorecli1234567890"}}}}"#;
            std::fs::write(&mcp, original).unwrap();

            let plans = project_secrets::plan_project_rewrites(
                &Snapshot {
                    clients: Vec::new(),
                    inventory: None,
                    inventory_error: None,
                    toolport: Vec::new(),
                },
                &dir,
            );
            let (applied, _, failed) =
                project_secrets::apply_project_rewrites(&plans, &data_dir, false);
            assert!(failed.is_empty());
            let backup_name = applied[0].backup_name.clone();
            let rewritten = std::fs::read_to_string(&mcp).unwrap();
            assert_ne!(rewritten, original);

            let ctx = Ctx {
                style: Style::plain(),
                json: false,
                interactive: false,
                project: Some(dir.clone()),
            };

            // 1. `--restore-project <name> --dry-run` succeeds without changing the file.
            let mut dry_args = Args::default();
            dry_args
                .values
                .insert("restore-project".into(), backup_name.clone());
            dry_args.switches.insert("dry-run".into());
            assert_eq!(command(&ctx, &dry_args).unwrap(), EXIT_OK);
            assert_eq!(std::fs::read_to_string(&mcp).unwrap(), rewritten);

            // 2. Non-interactive without `--yes` fails without changing the file.
            let mut no_yes_args = Args::default();
            no_yes_args
                .values
                .insert("restore-project".into(), backup_name.clone());
            let err = command(&ctx, &no_yes_args).unwrap_err();
            assert!(err.message.contains("confirmation"), "{}", err.message);
            assert_eq!(std::fs::read_to_string(&mcp).unwrap(), rewritten);

            // 3. With `--yes`, restores exact original bytes.
            let mut yes_args = Args::default();
            yes_args
                .values
                .insert("restore-project".into(), backup_name);
            yes_args.switches.insert("yes".into());
            assert_eq!(command(&ctx, &yes_args).unwrap(), EXIT_OK);
            assert_eq!(std::fs::read_to_string(&mcp).unwrap(), original);

            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
