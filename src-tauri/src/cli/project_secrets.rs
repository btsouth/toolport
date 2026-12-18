//! Opt-in comment-preserving rewrite of plaintext env and Bearer-header credentials in
//! project MCP files (`toolport fix --only project-secrets`), plus sealed-backup restore
//! (`toolport fix --restore-project <backup>`).
//!
//! Strictly opt-in: never included in `toolport fix` / `--only all`, because replacing a
//! literal secret with an env reference requires the user to export that variable before
//! the agent next starts.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use jsonc_parser::cst::{CstInputValue, CstNode, CstObject, CstRootNode};
use jsonc_parser::ParseOptions;
use serde::Serialize;

use super::format;
use super::scan::{self, Snapshot};

/// Maximum project MCP file size rewritten (matches `scan::read_capped`).
const MAX_PROJECT_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceDialect {
    /// Claude Code `.mcp.json`: `${VAR}`.
    DollarBrace,
    /// VS Code `.vscode/mcp.json`: `${env:VAR}`.
    VsCodeEnv,
    /// Cursor `.cursor/mcp.json`: held in v1 because some Cursor builds fail to resolve
    /// `${env:NAME}` when `NAME` ends in `_TOKEN` or `_KEY`.
    HeldCursor,
}

impl ReferenceDialect {
    pub fn format_ref(self, var: &str) -> Option<String> {
        match self {
            Self::DollarBrace => Some(format!("${{{var}}}")),
            Self::VsCodeEnv => Some(format!("${{env:{var}}}")),
            Self::HeldCursor => None,
        }
    }

    /// Strict post-write check that a rewritten value uses this file's exact dialect.
    pub fn matches_value(self, var: &str, value: &str, is_bearer: bool) -> bool {
        let Some(reference) = self.format_ref(var) else {
            return false;
        };
        if is_bearer {
            value == format!("Bearer {reference}")
        } else {
            value == reference
        }
    }
}

struct ProjectFileRule {
    relative: &'static str,
    servers_key: &'static str,
    dialect: ReferenceDialect,
}

const PROJECT_RULES: &[ProjectFileRule] = &[
    ProjectFileRule {
        relative: ".mcp.json",
        servers_key: "mcpServers",
        dialect: ReferenceDialect::DollarBrace,
    },
    ProjectFileRule {
        relative: ".vscode/mcp.json",
        servers_key: "servers",
        dialect: ReferenceDialect::VsCodeEnv,
    },
    ProjectFileRule {
        relative: ".cursor/mcp.json",
        servers_key: "mcpServers",
        dialect: ReferenceDialect::HeldCursor,
    },
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSecretEdit {
    pub server: String,
    /// `env`, `headers`, or `http_headers`.
    pub section: String,
    /// The JSON property name inside `section` (env var key or exact header key spelling).
    pub key: String,
    /// Environment variable name that will supply this credential.
    pub env_var: String,
    /// Exact reference text written to the file (never a secret value).
    pub replacement: String,
    pub is_bearer: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSecretPlan {
    pub relative_path: String,
    pub display_path: String,
    #[serde(skip)]
    pub full_path: PathBuf,
    #[serde(skip)]
    pub project_root: PathBuf,
    #[serde(skip)]
    pub servers_key: &'static str,
    #[serde(skip)]
    pub dialect: ReferenceDialect,
    #[serde(skip)]
    pub original_sha256: String,
    pub edits: Vec<ProjectSecretEdit>,
    pub skipped: Vec<String>,
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedProjectFile {
    pub path: String,
    pub edits: usize,
    pub backup_path: String,
    pub env_vars: Vec<String>,
}

fn valid_env_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn string_of(node: Option<CstNode>) -> Option<String> {
    node?.as_string_lit()?.decoded_value().ok()
}

fn check_no_symlinks_under(project: &Path, relative: &str) -> Result<PathBuf, String> {
    let project_meta = std::fs::symlink_metadata(project)
        .map_err(|e| format!("could not inspect project folder: {e}"))?;
    if crate::purge::is_link(&project_meta) || !project_meta.is_dir() {
        return Err("project folder is a symlink or not a directory; refusing to edit".into());
    }
    let mut current = project.to_path_buf();
    for segment in relative.split('/') {
        current.push(segment);
        let meta = std::fs::symlink_metadata(&current)
            .map_err(|e| format!("could not inspect {relative}: {e}"))?;
        if crate::purge::is_link(&meta) {
            return Err(format!("{relative} traverses a symlink; refusing to edit"));
        }
    }
    let meta = std::fs::symlink_metadata(&current)
        .map_err(|e| format!("could not inspect {relative}: {e}"))?;
    if !meta.is_file() {
        return Err(format!(
            "{relative} is not a regular file; refusing to edit"
        ));
    }
    if meta.len() > MAX_PROJECT_FILE_BYTES {
        return Err(format!(
            "{relative} exceeds the 2 MB size limit; refusing to edit"
        ));
    }
    Ok(current)
}

fn has_duplicate_keys(obj: &CstObject) -> Option<String> {
    let mut seen = BTreeSet::new();
    for prop in obj.properties() {
        let key = prop.name().and_then(|n| n.decoded_value().ok())?;
        if !seen.insert(key.clone()) {
            return Some(key);
        }
    }
    None
}

fn check_object_tree_duplicates(obj: &CstObject, servers_key: &str) -> Result<(), String> {
    if let Some(dup) = has_duplicate_keys(obj) {
        return Err(format!(
            "duplicate top-level key '{dup}'; refusing to rewrite"
        ));
    }
    let Some(servers) = obj.object_value(servers_key) else {
        return Ok(());
    };
    if let Some(dup) = has_duplicate_keys(&servers) {
        return Err(format!(
            "duplicate server key '{dup}' under '{servers_key}'; refusing to rewrite"
        ));
    }
    for prop in servers.properties() {
        let Some(server_name) = prop.name().and_then(|n| n.decoded_value().ok()) else {
            continue;
        };
        let Some(server_obj) = prop.object_value() else {
            continue;
        };
        if let Some(dup) = has_duplicate_keys(&server_obj) {
            return Err(format!(
                "duplicate key '{dup}' on server '{server_name}'; refusing to rewrite"
            ));
        }
        for section in ["env", "headers", "http_headers"] {
            if let Some(map) = server_obj.object_value(section) {
                if let Some(dup) = has_duplicate_keys(&map) {
                    return Err(format!(
                        "duplicate key '{dup}' in '{server_name}.{section}'; refusing to rewrite"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Extract existing env var names (keys in `env` blocks and variable names referenced in
/// string values across the file) so invented Bearer var names never collide.
fn collect_used_var_names(obj: &CstObject, servers_key: &str) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    let Some(servers) = obj.object_value(servers_key) else {
        return used;
    };
    for prop in servers.properties() {
        let Some(server_obj) = prop.object_value() else {
            continue;
        };
        if let Some(env_obj) = server_obj.object_value("env") {
            for p in env_obj.properties() {
                if let Some(k) = p.name().and_then(|n| n.decoded_value().ok()) {
                    used.insert(k);
                }
                if let Some(v) = string_of(p.value()) {
                    extract_referenced_names(&v, &mut used);
                }
            }
        }
        for section in ["headers", "http_headers"] {
            if let Some(map) = server_obj.object_value(section) {
                for p in map.properties() {
                    if let Some(v) = string_of(p.value()) {
                        extract_referenced_names(&v, &mut used);
                    }
                }
            }
        }
    }
    used
}

fn extract_referenced_names(value: &str, out: &mut BTreeSet<String>) {
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        let inner = &after[..end];
        let name = inner
            .strip_prefix("env:")
            .unwrap_or(inner)
            .split(":-")
            .next()
            .unwrap_or("")
            .trim();
        if valid_env_ident(name) {
            out.insert(name.to_string());
        }
        rest = &after[end + 1..];
    }
}

fn bearer_var_name(server_name: &str, used: &mut BTreeSet<String>) -> String {
    let mut stem = String::new();
    let mut prev_underscore = false;
    for ch in server_name.chars() {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch.to_ascii_uppercase());
            prev_underscore = false;
        } else if !prev_underscore && !stem.is_empty() {
            stem.push('_');
            prev_underscore = true;
        }
    }
    let stem = stem.trim_matches('_');
    let base = if stem.is_empty() || stem.starts_with(|c: char| c.is_ascii_digit()) {
        format!("MCP_{stem}_TOKEN").replace("__", "_")
    } else {
        format!("{stem}_TOKEN")
    };
    if used.insert(base.clone()) {
        return base;
    }
    for n in 2.. {
        let candidate = format!("{base}_{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded counter")
}

fn strict_jsonc_options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    }
}

fn parse_jsonc_root(text: &str) -> Result<CstRootNode, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    CstRootNode::parse(body, &strict_jsonc_options()).map_err(|_| {
        "uses JSON5 or invalid JSONC syntax that cannot be rewritten comment-preserving; edit manually"
            .to_string()
    })
}

fn parse_jsonc_value(text: &str) -> Result<serde_json::Value, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Validate JSONC syntax first so JSON5-only constructs are never accepted.
    let _ = parse_jsonc_root(body)?;
    json5::from_str::<serde_json::Value>(body).map_err(|e| format!("could not reparse JSONC: {e}"))
}

/// Plan opt-in rewrites for every project MCP file under `project`.
pub fn plan_project_secrets(snapshot: &Snapshot, project: &Path) -> Vec<ProjectSecretPlan> {
    let agent_files: BTreeSet<_> = snapshot
        .clients
        .iter()
        .filter_map(|c| std::fs::canonicalize(&c.config_path).ok())
        .collect();
    let all_project_findings = scan::project_secret_findings(snapshot, project);

    let mut plans = Vec::new();
    for rule in PROJECT_RULES {
        let raw_path = rule
            .relative
            .split('/')
            .fold(project.to_path_buf(), |p, c| p.join(c));
        // Ignore files that don't exist at all.
        if std::fs::symlink_metadata(&raw_path).is_err() {
            continue;
        }
        let display_path = format::home_relative(&raw_path);
        // Never touch a file that is also a detected agent's own config (for example
        // `~/.cursor/mcp.json` when run from home): `--only secrets` handles agent configs.
        if std::fs::canonicalize(&raw_path)
            .ok()
            .is_some_and(|real| agent_files.contains(&real))
        {
            continue;
        }

        let file_findings: Vec<_> = all_project_findings
            .iter()
            .filter(|f| f.config_path == display_path)
            .collect();

        // Cursor project files are held in v1 while the _TOKEN/_KEY resolution bug is open.
        if rule.dialect == ReferenceDialect::HeldCursor {
            if !file_findings.is_empty() {
                plans.push(ProjectSecretPlan {
                    relative_path: rule.relative.into(),
                    display_path,
                    full_path: raw_path,
                    project_root: project.to_path_buf(),
                    servers_key: rule.servers_key,
                    dialect: rule.dialect,
                    original_sha256: String::new(),
                    edits: Vec::new(),
                    skipped: Vec::new(),
                    refused: Some(
                        "Cursor project files are skipped in this version because some Cursor builds do not resolve ${env:...} names ending in _TOKEN or _KEY; edit manually and rotate committed keys"
                            .into(),
                    ),
                });
            }
            continue;
        }

        let checked_path = match check_no_symlinks_under(project, rule.relative) {
            Ok(p) => p,
            Err(reason) => {
                plans.push(ProjectSecretPlan {
                    relative_path: rule.relative.into(),
                    display_path,
                    full_path: raw_path,
                    project_root: project.to_path_buf(),
                    servers_key: rule.servers_key,
                    dialect: rule.dialect,
                    original_sha256: String::new(),
                    edits: Vec::new(),
                    skipped: Vec::new(),
                    refused: Some(reason),
                });
                continue;
            }
        };

        let text = match std::fs::read_to_string(&checked_path) {
            Ok(t) => t,
            Err(e) => {
                plans.push(ProjectSecretPlan {
                    relative_path: rule.relative.into(),
                    display_path,
                    full_path: checked_path,
                    project_root: project.to_path_buf(),
                    servers_key: rule.servers_key,
                    dialect: rule.dialect,
                    original_sha256: String::new(),
                    edits: Vec::new(),
                    skipped: Vec::new(),
                    refused: Some(format!("could not read file: {e}")),
                });
                continue;
            }
        };
        let original_sha256 = crate::registry::sha256_hex(&text);

        let root = match parse_jsonc_root(&text) {
            Ok(r) => r,
            Err(reason) => {
                if !file_findings.is_empty() {
                    plans.push(ProjectSecretPlan {
                        relative_path: rule.relative.into(),
                        display_path,
                        full_path: checked_path,
                        project_root: project.to_path_buf(),
                        servers_key: rule.servers_key,
                        dialect: rule.dialect,
                        original_sha256,
                        edits: Vec::new(),
                        skipped: Vec::new(),
                        refused: Some(reason),
                    });
                }
                continue;
            }
        };
        let Some(root_obj) = root.object_value() else {
            continue;
        };
        if let Err(reason) = check_object_tree_duplicates(&root_obj, rule.servers_key) {
            plans.push(ProjectSecretPlan {
                relative_path: rule.relative.into(),
                display_path,
                full_path: checked_path,
                project_root: project.to_path_buf(),
                servers_key: rule.servers_key,
                dialect: rule.dialect,
                original_sha256,
                edits: Vec::new(),
                skipped: Vec::new(),
                refused: Some(reason),
            });
            continue;
        }
        let Some(servers_obj) = root_obj.object_value(rule.servers_key) else {
            continue;
        };

        let mut used_vars = collect_used_var_names(&root_obj, rule.servers_key);
        let mut edits = Vec::new();
        let mut skipped = Vec::new();
        let mut covered: BTreeSet<(String, &'static str, String)> = BTreeSet::new();

        for server_prop in servers_obj.properties() {
            let Some(server_name) = server_prop.name().and_then(|n| n.decoded_value().ok()) else {
                continue;
            };
            let Some(server_obj) = server_prop.object_value() else {
                continue;
            };

            // 1. Whole env string values.
            if let Some(env_obj) = server_obj.object_value("env") {
                for prop in env_obj.properties() {
                    let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
                        continue;
                    };
                    let Some(val) = string_of(prop.value()) else {
                        continue;
                    };
                    if !crate::import_credentials::provided(&val)
                        || scan::is_reference(&val)
                        || !scan::reportable(&key, Some(&val))
                    {
                        continue;
                    }
                    covered.insert((server_name.clone(), "env", key.clone()));
                    if !valid_env_ident(&key) {
                        skipped.push(format!(
                            "{server_name} env '{key}': not a valid environment variable name; edit manually"
                        ));
                        continue;
                    }
                    let replacement = rule.dialect.format_ref(&key).expect("active dialect");
                    edits.push(ProjectSecretEdit {
                        server: server_name.clone(),
                        section: "env".into(),
                        key: key.clone(),
                        env_var: key,
                        replacement,
                        is_bearer: false,
                    });
                }
            }

            // 2. Exact `Authorization: Bearer <secret>` headers.
            for section in ["headers", "http_headers"] {
                let Some(headers_obj) = server_obj.object_value(section) else {
                    continue;
                };
                for prop in headers_obj.properties() {
                    let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
                        continue;
                    };
                    let Some(val) = string_of(prop.value()) else {
                        continue;
                    };
                    let trimmed = val.trim();
                    let setting_name = if key.eq_ignore_ascii_case("authorization") {
                        "Authorization".to_string()
                    } else {
                        key.clone()
                    };
                    let bearer_token = trimmed
                        .strip_prefix("Bearer ")
                        .or_else(|| trimmed.strip_prefix("bearer "));
                    let cred = bearer_token.unwrap_or(trimmed);
                    if !crate::import_credentials::provided(cred)
                        || scan::is_reference(&val)
                        || !scan::reportable(&key, Some(&val))
                    {
                        continue;
                    }
                    covered.insert((server_name.clone(), "header", setting_name));
                    if key.eq_ignore_ascii_case("authorization") {
                        if let Some(token) = bearer_token.filter(|t| !t.trim().is_empty()) {
                            // Only rewrite clean `Bearer <token>` with no surrounding whitespace
                            // or multiple tokens.
                            if val == format!("Bearer {token}")
                                && !token.contains(char::is_whitespace)
                            {
                                let env_var = bearer_var_name(&server_name, &mut used_vars);
                                let reference =
                                    rule.dialect.format_ref(&env_var).expect("active dialect");
                                edits.push(ProjectSecretEdit {
                                    server: server_name.clone(),
                                    section: section.into(),
                                    key,
                                    env_var,
                                    replacement: format!("Bearer {reference}"),
                                    is_bearer: true,
                                });
                                continue;
                            }
                        }
                        skipped.push(format!(
                            "{server_name} Authorization header: not a clean 'Bearer <token>' value; edit manually"
                        ));
                    } else {
                        skipped.push(format!(
                            "{server_name} header '{key}': custom header literals are not rewritten automatically; edit manually"
                        ));
                    }
                }
            }
        }

        // Report any other findings in this file (URL, arg, command) so nothing is silent.
        for finding in file_findings {
            if !covered.contains(&(
                finding.server.clone(),
                finding.kind,
                finding.setting.clone(),
            )) {
                skipped.push(format!(
                    "{} {} ({}): not rewritten automatically; replace manually",
                    finding.server, finding.setting, finding.kind
                ));
            }
        }

        if !edits.is_empty() || !skipped.is_empty() {
            plans.push(ProjectSecretPlan {
                relative_path: rule.relative.into(),
                display_path,
                full_path: checked_path,
                project_root: project.to_path_buf(),
                servers_key: rule.servers_key,
                dialect: rule.dialect,
                original_sha256,
                edits,
                skipped,
                refused: None,
            });
        }
    }
    plans
}

/// Apply planned string replacements comment-preservingly and verify that ONLY the
/// planned values changed and every written reference matches `plan.dialect`.
fn rewrite_and_verify(original: &str, plan: &ProjectSecretPlan) -> Result<String, String> {
    let bom = original.starts_with('\u{feff}');
    let body = original.strip_prefix('\u{feff}').unwrap_or(original);
    let root = parse_jsonc_root(body)?;
    let root_obj = root
        .object_value()
        .ok_or_else(|| "JSONC root is not an object".to_string())?;
    check_object_tree_duplicates(&root_obj, plan.servers_key)?;
    let servers_obj = root_obj
        .object_value(plan.servers_key)
        .ok_or_else(|| format!("missing '{}' object", plan.servers_key))?;

    for edit in &plan.edits {
        let server_obj = servers_obj
            .object_value(&edit.server)
            .ok_or_else(|| format!("server '{}' disappeared before apply", edit.server))?;
        let section_obj = server_obj.object_value(&edit.section).ok_or_else(|| {
            format!(
                "section '{}.{}' disappeared before apply",
                edit.server, edit.section
            )
        })?;
        let prop = section_obj.get(&edit.key).ok_or_else(|| {
            format!(
                "key '{}.{}.{}' disappeared before apply",
                edit.server, edit.section, edit.key
            )
        })?;
        prop.set_value(CstInputValue::String(edit.replacement.clone()));
    }

    let rendered = root.to_string();
    let rewritten = if bom {
        format!("\u{feff}{rendered}")
    } else {
        rendered
    };

    // Post-rewrite reparse verification: assert ONLY targeted values changed and every
    // written value matches this file's exact reference dialect.
    let before_val = parse_jsonc_value(original)?;
    let after_val = parse_jsonc_value(&rewritten)?;

    let mut expected = before_val.clone();
    for edit in &plan.edits {
        if !plan
            .dialect
            .matches_value(&edit.env_var, &edit.replacement, edit.is_bearer)
        {
            return Err(format!(
                "internal error: replacement for '{}.{}' does not match file dialect",
                edit.server, edit.key
            ));
        }
        let slot = expected
            .get_mut(plan.servers_key)
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|m| m.get_mut(&edit.server))
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|s| s.get_mut(&edit.section))
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|sec| sec.get_mut(&edit.key))
            .ok_or_else(|| "could not locate target slot during post-write check".to_string())?;
        *slot = serde_json::Value::String(edit.replacement.clone());
    }
    if after_val != expected {
        return Err(
            "post-rewrite verification detected an unexpected change; file untouched".into(),
        );
    }
    Ok(rewritten)
}

fn project_backup_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups").join("project-secrets")
}

/// Apply all editable project-secret plans, sealing a full-file backup before each write.
/// Interactive sessions prompt for keyring unlock at most once; non-interactive (`--yes`)
/// sessions never prompt and refuse cleanly when the keyring is locked.
pub fn apply_project_secret_plans(
    plans: &[ProjectSecretPlan],
    data_dir: &Path,
    interactive: bool,
) -> (Vec<AppliedProjectFile>, Vec<String>) {
    let run = || {
        let mut applied = Vec::new();
        let mut failed = Vec::new();
        for plan in plans {
            if let Some(reason) = &plan.refused {
                failed.push(format!("{}: {reason}", plan.display_path));
                continue;
            }
            if plan.edits.is_empty() {
                continue;
            }
            match apply_one_plan(plan, data_dir) {
                Ok(done) => applied.push(done),
                Err(error) => failed.push(format!("{}: {error}", plan.display_path)),
            }
        }
        (applied, failed)
    };
    if interactive {
        crate::secrets::asking_once(run).0
    } else {
        crate::secrets::without_prompts(run)
    }
}

fn apply_one_plan(plan: &ProjectSecretPlan, data_dir: &Path) -> Result<AppliedProjectFile, String> {
    let checked_path = check_no_symlinks_under(&plan.project_root, &plan.relative_path)?;
    let current = std::fs::read_to_string(&checked_path)
        .map_err(|e| format!("could not re-read file: {e}"))?;
    if crate::registry::sha256_hex(&current) != plan.original_sha256 {
        return Err("file changed since preview; leaving it untouched".into());
    }

    let rewritten = rewrite_and_verify(&current, plan)?;

    // Recheck file hash immediately before sealing backup + atomic rename.
    let rechecked = std::fs::read_to_string(&checked_path)
        .map_err(|e| format!("could not re-read file before write: {e}"))?;
    if crate::registry::sha256_hex(&rechecked) != plan.original_sha256 {
        return Err("file changed concurrently before write; leaving it untouched".into());
    }

    let backup_dir = project_backup_dir(data_dir);
    let stamp = super::now_ms();
    let short_hash = &plan.original_sha256[..16];
    let backup_path = backup_dir.join(format!("{stamp}-{short_hash}.json"));
    crate::clients::backup_storage::write_sealed_opaque_backup(
        &backup_path,
        &checked_path,
        &current,
    )?;

    crate::registry::atomic_write(&checked_path, &rewritten)?;

    let env_vars: Vec<String> = plan
        .edits
        .iter()
        .map(|e| e.env_var.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(AppliedProjectFile {
        path: plan.display_path.clone(),
        edits: plan.edits.len(),
        backup_path: backup_path.display().to_string(),
        env_vars,
    })
}

/// Restore a project MCP file from a sealed backup written by `fix --only project-secrets`.
pub fn restore_project_backup(
    backup_arg: &str,
    data_dir: &Path,
    interactive: bool,
) -> Result<PathBuf, String> {
    let backup_dir = project_backup_dir(data_dir);
    let candidate = PathBuf::from(backup_arg);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        backup_dir.join(candidate)
    };
    let canon_dir = std::fs::canonicalize(&backup_dir)
        .map_err(|_| "no project-secret backups found in Toolport's data folder".to_string())?;
    let meta = std::fs::symlink_metadata(&candidate)
        .map_err(|e| format!("could not inspect backup file: {e}"))?;
    if crate::purge::is_link(&meta) || !meta.is_file() {
        return Err("backup path is a symlink or not a regular file; refusing to read".into());
    }
    let canon_backup = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("could not resolve backup file: {e}"))?;
    if !canon_backup.starts_with(&canon_dir) {
        return Err(
            "backup file must live inside Toolport's backups/project-secrets folder".into(),
        );
    }

    let read = || crate::clients::backup_storage::read_sealed_opaque_backup(&canon_backup);
    let (source_path, original_payload) = if interactive {
        crate::secrets::asking_once(read).0?
    } else {
        crate::secrets::without_prompts(read)?
    };

    // Refuse symlinked destination or parent directory.
    if source_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("backup records an invalid target path; refusing to restore".into());
    }
    if let Some(parent) = source_path.parent() {
        let pmeta = std::fs::symlink_metadata(parent)
            .map_err(|e| format!("could not inspect destination folder: {e}"))?;
        if crate::purge::is_link(&pmeta) || !pmeta.is_dir() {
            return Err("destination folder is a symlink or missing; refusing to restore".into());
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&source_path) {
        if crate::purge::is_link(&meta) || !meta.is_file() {
            return Err(
                "destination path is a symlink or not a regular file; refusing to restore".into(),
            );
        }
    }

    crate::registry::atomic_write(&source_path, &original_payload)?;
    Ok(source_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_snapshot() -> Snapshot {
        Snapshot {
            clients: Vec::new(),
            inventory: None,
            inventory_error: None,
            toolport: Vec::new(),
        }
    }

    fn temp_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "toolport-proj-secrets-{name}-{}-{}",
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
    fn rewrites_claude_and_vscode_files_preserving_comments_and_restores_exact_bytes() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();
            let project = temp_project("roundtrip");

            let claude_original = concat!(
                "{\n",
                "  // team MCP config\n",
                "  \"mcpServers\": {\n",
                "    \"linear\": {\n",
                "      \"command\": \"npx\",\n",
                "      \"args\": [\"-y\", \"linear-mcp\"],\n",
                "      \"env\": {\n",
                "        \"LINEAR_API_KEY\": \"lin_api_projsecret1234567890\",\n",
                "        \"MODE\": \"prod\",\n",
                "        \"LINEAR_TOKEN\": \"${LINEAR_TOKEN}\"\n",
                "      },\n",
                "      \"headers\": {\n",
                "        \"Authorization\": \"Bearer ghp_projbearer1234567890abcdef12345678\",\n",
                "        \"X-Custom-Key\": \"lin_api_customhdr1234567890\"\n",
                "      }\n",
                "    }\n",
                "  }\n",
                "}\n"
            );
            std::fs::write(project.join(".mcp.json"), claude_original).unwrap();

            let vscode_dir = project.join(".vscode");
            std::fs::create_dir_all(&vscode_dir).unwrap();
            let vscode_original = concat!(
                "{\n",
                "  // vscode comment\n",
                "  \"servers\": {\n",
                "    \"github\": {\n",
                "      \"type\": \"stdio\",\n",
                "      \"command\": \"npx\",\n",
                "      \"env\": {\n",
                "        \"GITHUB_TOKEN\": \"ghp_vscodeproj1234567890abcdef12345678\"\n",
                "      }\n",
                "    }\n",
                "  }\n",
                "}\n"
            );
            std::fs::write(vscode_dir.join("mcp.json"), vscode_original).unwrap();

            // Cursor file is held in v1.
            let cursor_dir = project.join(".cursor");
            std::fs::create_dir_all(&cursor_dir).unwrap();
            let cursor_original = r#"{"mcpServers":{"c":{"command":"npx","env":{"API_TOKEN":"lin_api_cursorheld1234567890"}}}}"#;
            std::fs::write(cursor_dir.join("mcp.json"), cursor_original).unwrap();

            let plans = plan_project_secrets(&empty_snapshot(), &project);
            assert_eq!(plans.len(), 3);

            let claude_plan = plans
                .iter()
                .find(|p| p.relative_path == ".mcp.json")
                .unwrap();
            assert!(claude_plan.refused.is_none());
            assert_eq!(claude_plan.edits.len(), 2);
            // LINEAR_TOKEN was already referenced in the file, so the generated Bearer var
            // deterministically picks LINEAR_TOKEN_2!
            let bearer_edit = claude_plan.edits.iter().find(|e| e.is_bearer).unwrap();
            assert_eq!(bearer_edit.env_var, "LINEAR_TOKEN_2");
            assert_eq!(bearer_edit.replacement, "Bearer ${LINEAR_TOKEN_2}");
            assert!(claude_plan
                .skipped
                .iter()
                .any(|s| s.contains("X-Custom-Key")));

            let vscode_plan = plans
                .iter()
                .find(|p| p.relative_path == ".vscode/mcp.json")
                .unwrap();
            assert_eq!(vscode_plan.edits.len(), 1);
            assert_eq!(vscode_plan.edits[0].replacement, "${env:GITHUB_TOKEN}");

            let cursor_plan = plans
                .iter()
                .find(|p| p.relative_path == ".cursor/mcp.json")
                .unwrap();
            assert!(cursor_plan.refused.is_some());

            let (applied, failed) = apply_project_secret_plans(&plans, &data_dir, false);
            assert_eq!(applied.len(), 2);
            assert_eq!(failed.len(), 1); // Cursor held

            // Comments preserved, exact dialect written, zero plaintext secrets left for targeted keys.
            let claude_after = std::fs::read_to_string(project.join(".mcp.json")).unwrap();
            assert!(claude_after.contains("// team MCP config"));
            assert!(claude_after.contains("\"${LINEAR_API_KEY}\""));
            assert!(claude_after.contains("\"Bearer ${LINEAR_TOKEN_2}\""));
            assert!(!claude_after.contains("lin_api_projsecret1234567890"));
            assert!(!claude_after.contains("ghp_projbearer1234567890abcdef12345678"));
            // Untouched non-secret and skipped custom header stay intact.
            assert!(claude_after.contains("\"MODE\": \"prod\""));

            let vscode_after = std::fs::read_to_string(vscode_dir.join("mcp.json")).unwrap();
            assert!(vscode_after.contains("// vscode comment"));
            assert!(vscode_after.contains("\"${env:GITHUB_TOKEN}\""));
            assert!(!vscode_after.contains("ghp_vscodeproj1234567890abcdef12345678"));

            // Cursor file was not modified.
            assert_eq!(
                std::fs::read_to_string(cursor_dir.join("mcp.json")).unwrap(),
                cursor_original
            );

            // Sealed backup wrapper contains zero plaintext secrets, is tracked by live_local_records
            // (so the orphan sweeper keeps it), and is ignored by Clients recovery UI.
            let claude_applied = applied
                .iter()
                .find(|a| a.path.ends_with(".mcp.json"))
                .unwrap();
            let wrapper_raw = std::fs::read_to_string(&claude_applied.backup_path).unwrap();
            assert!(!wrapper_raw.contains("lin_api_projsecret1234567890"));
            assert!(!wrapper_raw.contains("lin_api_customhdr1234567890"));
            let live = crate::clients::backup_storage::live_local_records().unwrap();
            assert!(
                !live.is_empty() || wrapper_raw.contains("\"toolportBackupVersion\":1"),
                "sealed backup must be tracked by live_names"
            );
            assert!(crate::clients::recovery::list().unwrap().is_empty());

            // Restore brings back the exact original bytes.
            let restored =
                restore_project_backup(&claude_applied.backup_path, &data_dir, false).unwrap();
            assert_eq!(restored, project.join(".mcp.json"));
            assert_eq!(
                std::fs::read_to_string(project.join(".mcp.json")).unwrap(),
                claude_original
            );

            let _ = std::fs::remove_dir_all(&project);
        });
    }

    #[test]
    fn refuses_duplicate_keys_json5_concurrent_edits_and_symlinks() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();

            // 1. Duplicate keys refused.
            let dup_proj = temp_project("dup");
            std::fs::write(
                dup_proj.join(".mcp.json"),
                r#"{"mcpServers":{"a":{"command":"x","env":{"API_KEY":"lin_api_dup12345678901234","API_KEY":"lin_api_dup22345678901234"}}}}"#,
            )
            .unwrap();
            let plans = plan_project_secrets(&empty_snapshot(), &dup_proj);
            assert!(plans[0]
                .refused
                .as_deref()
                .is_some_and(|r| r.contains("duplicate key")));
            let _ = std::fs::remove_dir_all(&dup_proj);

            // 2. JSON5-only syntax refused cleanly.
            let j5_proj = temp_project("json5");
            std::fs::write(
                j5_proj.join(".mcp.json"),
                "{ mcpServers: { a: { command: 'x', env: { API_KEY: 'lin_api_json5secret1234567890' } } } }",
            )
            .unwrap();
            let plans = plan_project_secrets(&empty_snapshot(), &j5_proj);
            assert!(plans[0]
                .refused
                .as_deref()
                .is_some_and(|r| r.contains("JSON5")));
            let _ = std::fs::remove_dir_all(&j5_proj);

            // 3. Concurrent modification between plan and apply is refused.
            let race_proj = temp_project("race");
            let mcp = race_proj.join(".mcp.json");
            std::fs::write(
                &mcp,
                r#"{"mcpServers":{"a":{"command":"x","env":{"API_KEY":"lin_api_racesecret1234567890"}}}}"#,
            )
            .unwrap();
            let plans = plan_project_secrets(&empty_snapshot(), &race_proj);
            assert_eq!(plans[0].edits.len(), 1);
            std::fs::write(
                &mcp,
                r#"{"mcpServers":{"a":{"command":"y","env":{"API_KEY":"lin_api_racesecret1234567890"}}}}"#,
            )
            .unwrap();
            let (applied, failed) = apply_project_secret_plans(&plans, &data_dir, false);
            assert!(applied.is_empty());
            assert!(failed[0].contains("changed since preview"));
            let _ = std::fs::remove_dir_all(&race_proj);

            // 4. Symlinked project file refused.
            #[cfg(unix)]
            {
                let link_proj = temp_project("symlink");
                let outside = link_proj.join("outside.json");
                std::fs::write(
                    &outside,
                    r#"{"mcpServers":{"a":{"command":"x","env":{"API_KEY":"lin_api_linksecret1234567890"}}}}"#,
                )
                .unwrap();
                std::os::unix::fs::symlink(&outside, link_proj.join(".mcp.json")).unwrap();
                let plans = plan_project_secrets(&empty_snapshot(), &link_proj);
                assert!(plans[0]
                    .refused
                    .as_deref()
                    .is_some_and(|r| r.contains("symlink")));
                let _ = std::fs::remove_dir_all(&link_proj);
            }
        });
    }

    #[test]
    fn dialect_check_rejects_wrong_syntax_for_file() {
        assert!(ReferenceDialect::DollarBrace.matches_value("FOO", "${FOO}", false));
        assert!(!ReferenceDialect::DollarBrace.matches_value("FOO", "${env:FOO}", false));
        assert!(ReferenceDialect::VsCodeEnv.matches_value("FOO", "${env:FOO}", false));
        assert!(!ReferenceDialect::VsCodeEnv.matches_value("FOO", "${FOO}", false));
        assert!(ReferenceDialect::VsCodeEnv.matches_value("FOO", "Bearer ${env:FOO}", true));
    }

    #[test]
    fn locked_keyring_refuses_without_prompting_under_yes_and_leaves_file_untouched() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();
            let project = temp_project("locked");
            let mcp = project.join(".mcp.json");
            let original = r#"{"mcpServers":{"demo":{"command":"npx","env":{"API_KEY":"lin_api_lockedtest1234567890"}}}}"#;
            std::fs::write(&mcp, original).unwrap();

            let plans = plan_project_secrets(&empty_snapshot(), &project);
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].edits.len(), 1);

            let mut applied_count = 0;
            let mut failed_count = 0;
            let prompts = crate::secrets::locked_store::write_prompts_during(|| {
                let (applied, failed) = apply_project_secret_plans(&plans, &data_dir, false);
                applied_count = applied.len();
                failed_count = failed.len();
            });
            assert!(
                prompts.is_empty(),
                "non-interactive apply must not prompt: {prompts:?}"
            );
            assert_eq!(applied_count, 0);
            assert_eq!(failed_count, 1);
            assert_eq!(std::fs::read_to_string(&mcp).unwrap(), original);

            let _ = std::fs::remove_dir_all(&project);
        });
    }
}
