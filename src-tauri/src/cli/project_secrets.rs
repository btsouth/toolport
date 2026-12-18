//! Opt-in comment-preserving rewrite of plaintext env and Bearer-header credentials in
//! project MCP files (`toolport fix --only project-secrets`), plus sealed-backup restore
//! (`toolport fix --restore-project <backup>`).
//!
//! Strictly opt-in: never included in `toolport fix` / `--only all`, because replacing a
//! literal secret with an env reference requires the user to export that variable before
//! the agent next starts.

use std::collections::{BTreeMap, BTreeSet};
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
    /// Informational hold (for example `.cursor/mcp.json` in v1); never treated as a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// Hard refusal (symlink, duplicate keys, JSON5-only syntax, unreadable); blocks editing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedProjectFile {
    pub path: String,
    pub edits: usize,
    pub backup_name: String,
    pub backup_path: String,
    pub env_vars: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRestorePlan {
    pub backup_name: String,
    #[serde(skip)]
    pub backup_path: PathBuf,
    pub target_path: String,
    #[serde(skip)]
    pub source_path: PathBuf,
    #[serde(skip)]
    pub published_hash: Option<String>,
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

/// Split an authenticated absolute project MCP path back into `(project_root, relative)` and
/// verify that neither `project_root` nor any component beneath it is a symlink.
fn check_restore_target_safe(source_path: &Path) -> Result<(), String> {
    if !source_path.is_absolute()
        || source_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("backup records an invalid target path; refusing to restore".into());
    }
    let file_name = source_path.file_name().and_then(|n| n.to_str());
    let parent = source_path
        .parent()
        .ok_or_else(|| "backup records an invalid target path; refusing to restore".to_string())?;
    let parent_name = parent.file_name().and_then(|n| n.to_str());
    let (project_root, segments): (&Path, Vec<&str>) = match (parent_name, file_name) {
        (_, Some(".mcp.json")) => (parent, vec![".mcp.json"]),
        (Some(sub @ (".vscode" | ".cursor")), Some("mcp.json")) => {
            let root = parent.parent().ok_or_else(|| {
                "backup records an invalid target path; refusing to restore".to_string()
            })?;
            (root, vec![sub, "mcp.json"])
        }
        _ => {
            return Err("backup points to an unsupported target path; refusing to restore".into());
        }
    };

    let root_meta = std::fs::symlink_metadata(project_root)
        .map_err(|e| format!("could not inspect destination project folder: {e}"))?;
    if crate::purge::is_link(&root_meta) || !root_meta.is_dir() {
        return Err(
            "destination project folder is a symlink or missing; refusing to restore".into(),
        );
    }

    let mut current = project_root.to_path_buf();
    for (idx, seg) in segments.iter().enumerate() {
        current.push(seg);
        let is_final = idx + 1 == segments.len();
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if crate::purge::is_link(&meta) {
                    return Err("destination traverses a symlink; refusing to restore".into());
                }
                if is_final && !meta.is_file() {
                    return Err(
                        "destination path is not a regular file; refusing to restore".into(),
                    );
                }
                if !is_final && !meta.is_dir() {
                    return Err(
                        "destination parent folder is not a directory; refusing to restore".into(),
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && is_final => {
                // Restoring a deleted project MCP file into an existing non-symlink directory is safe.
            }
            Err(e) => {
                return Err(format!("could not inspect destination path: {e}"));
            }
        }
    }
    Ok(())
}

fn has_duplicate_keys(obj: &CstObject) -> Option<String> {
    let mut seen = BTreeSet::new();
    for prop in obj.properties() {
        let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
            continue;
        };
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

/// Extract existing variable references (across `env`, `headers`, `http_headers`, `url`,
/// `command`, and `args`) and existing `env` keys so invented variable names never collide.
fn collect_file_var_names(
    obj: &CstObject,
    servers_key: &str,
    referenced: &mut BTreeSet<String>,
    env_keys: &mut BTreeSet<String>,
) {
    let Some(servers) = obj.object_value(servers_key) else {
        return;
    };
    for prop in servers.properties() {
        let Some(server_obj) = prop.object_value() else {
            continue;
        };
        if let Some(url) = server_obj.get("url").and_then(|p| string_of(p.value())) {
            extract_referenced_names(&url, referenced);
        }
        if let Some(cmd) = server_obj.get("command").and_then(|p| string_of(p.value())) {
            extract_referenced_names(&cmd, referenced);
        }
        if let Some(args) = server_obj.array_value("args") {
            for elem in args.elements() {
                if let Some(arg) = string_of(Some(elem)) {
                    extract_referenced_names(&arg, referenced);
                }
            }
        }
        if let Some(env_obj) = server_obj.object_value("env") {
            for p in env_obj.properties() {
                if let Some(k) = p.name().and_then(|n| n.decoded_value().ok()) {
                    env_keys.insert(k);
                }
                if let Some(v) = string_of(p.value()) {
                    extract_referenced_names(&v, referenced);
                }
            }
        }
        for section in ["headers", "http_headers"] {
            if let Some(map) = server_obj.object_value(section) {
                for p in map.properties() {
                    if let Some(v) = string_of(p.value()) {
                        extract_referenced_names(&v, referenced);
                    }
                }
            }
        }
    }
}

fn extract_referenced_names(value: &str, out: &mut BTreeSet<String>) {
    for prefix in ["${", "{env:"] {
        let mut rest = value;
        while let Some(start) = rest.find(prefix) {
            let after = &rest[start + prefix.len()..];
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
}

fn sanitize_env_stem(raw: &str) -> String {
    let mut stem = String::new();
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch.to_ascii_uppercase());
            prev_underscore = false;
        } else if !prev_underscore && !stem.is_empty() {
            stem.push('_');
            prev_underscore = true;
        }
    }
    stem.trim_matches('_').to_string()
}

fn allocate_unique_var(base: &str, reserved: &mut BTreeSet<String>) -> String {
    let stem = sanitize_env_stem(base);
    let candidate_base = if stem.is_empty() || stem.starts_with(|c: char| c.is_ascii_digit()) {
        format!("MCP_{stem}").trim_end_matches('_').to_string()
    } else {
        stem
    };
    let candidate_base = if candidate_base == "MCP" {
        "MCP_TOKEN".to_string()
    } else {
        candidate_base
    };
    if reserved.insert(candidate_base.clone()) {
        return candidate_base;
    }
    for n in 2.. {
        let candidate = format!("{candidate_base}_{n}");
        if reserved.insert(candidate.clone()) {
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
        "uses JSON5 or invalid JSONC syntax that cannot be rewritten while preserving comments; edit manually"
            .to_string()
    })
}

fn parse_jsonc_value(text: &str) -> Result<serde_json::Value, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Validate strict JSONC syntax first so JSON5-only constructs are never accepted.
    let _ = parse_jsonc_root(body)?;
    json5::from_str::<serde_json::Value>(body)
        .map_err(|_| "could not reparse JSONC during post-write verification".to_string())
}

/// Write `contents` atomically to `path`, preserving existing Unix permission bits when
/// overwriting an existing file (unlike `registry::atomic_write`, which clamps to 0600).
fn write_preserving_mode(path: &Path, contents: &str) -> Result<(), String> {
    #[cfg(unix)]
    let prior_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.is_file() && !crate::purge::is_link(m))
            .map(|m| m.permissions().mode() & 0o7777)
    };
    crate::registry::atomic_write(path, contents)?;
    #[cfg(unix)]
    if let Some(mode) = prior_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    Ok(())
}

/// Plan opt-in rewrites for every project MCP file under `project`.
pub fn plan_project_rewrites(snapshot: &Snapshot, project: &Path) -> Vec<ProjectSecretPlan> {
    // Match `scan::project_secret_findings`: ignore marker-required generic home clients
    // (such as Visual Studio's `%USERPROFILE%\.mcp.json`) so they never hide project files.
    let agent_files: BTreeSet<_> = snapshot
        .clients
        .iter()
        .filter(|c| !crate::clients::requires_install_marker(&c.id))
        .filter_map(|c| std::fs::canonicalize(&c.config_path).ok())
        .collect();
    let all_project_findings = scan::project_secret_findings(snapshot, project);

    // Pre-scan every parseable project file so variable names referenced in url/args/command/env/headers
    // across ANY file in this project are known before allocating names.
    let mut referenced_vars = BTreeSet::new();
    let mut all_env_keys = BTreeSet::new();
    for rule in PROJECT_RULES {
        let Ok(checked) = check_no_symlinks_under(project, rule.relative) else {
            continue;
        };
        if std::fs::canonicalize(&checked)
            .ok()
            .is_some_and(|real| agent_files.contains(&real))
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&checked) else {
            continue;
        };
        if let Ok(root) = parse_jsonc_root(&text) {
            if let Some(obj) = root.object_value() {
                collect_file_var_names(
                    &obj,
                    rule.servers_key,
                    &mut referenced_vars,
                    &mut all_env_keys,
                );
            }
        }
    }

    // Track `var_name -> sha256(secret_value)` across ALL files so different secrets never
    // collapse into one env var (while identical secrets reused across servers can share one).
    let mut assigned_vars: BTreeMap<String, String> = BTreeMap::new();
    let mut reserved_vars: BTreeSet<String> = referenced_vars
        .iter()
        .chain(all_env_keys.iter())
        .cloned()
        .collect();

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
                    held: Some(
                        "Cursor project files are skipped in this version because some Cursor builds do not resolve ${env:...} names ending in _TOKEN or _KEY; edit manually and rotate committed keys"
                            .into(),
                    ),
                    refused: None,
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
                    held: None,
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
                    held: None,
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
                        held: None,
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
                held: None,
                refused: Some(reason),
            });
            continue;
        }
        let Some(servers_obj) = root_obj.object_value(rule.servers_key) else {
            continue;
        };

        // Drive edits strictly from `scan::project_secret_findings` (the shared value-aware
        // classifier) so non-secret settings like `NODE_TLS_REJECT_UNAUTHORIZED: "0"` or
        // `AUTH_ENABLED: "true"` are never rewritten.
        let finding_keys: BTreeSet<(&str, &str, &str)> = file_findings
            .iter()
            .map(|f| (f.server.as_str(), f.kind, f.setting.as_str()))
            .collect();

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

            // 1. Whole env string values classified as plaintext secrets by `scan`.
            if let Some(env_obj) = server_obj.object_value("env") {
                for prop in env_obj.properties() {
                    let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
                        continue;
                    };
                    if !finding_keys.contains(&(server_name.as_str(), "env", key.as_str())) {
                        continue;
                    }
                    let Some(val) = string_of(prop.value()) else {
                        continue;
                    };
                    if !crate::import_credentials::provided(&val) || scan::is_reference(&val) {
                        continue;
                    }
                    covered.insert((server_name.clone(), "env", key.clone()));
                    if !valid_env_ident(&key) {
                        skipped.push(format!(
                            "{server_name} env '{key}': not a valid environment variable name; edit manually"
                        ));
                        continue;
                    }
                    let val_hash = crate::registry::sha256_hex(&val);
                    let env_var = if assigned_vars.get(&key) == Some(&val_hash) {
                        key.clone()
                    } else if !assigned_vars.contains_key(&key) && !referenced_vars.contains(&key) {
                        assigned_vars.insert(key.clone(), val_hash);
                        reserved_vars.insert(key.clone());
                        key.clone()
                    } else {
                        let chosen = allocate_unique_var(
                            &format!("{server_name}_{key}"),
                            &mut reserved_vars,
                        );
                        assigned_vars.insert(chosen.clone(), val_hash);
                        chosen
                    };
                    let replacement = rule.dialect.format_ref(&env_var).expect("active dialect");
                    edits.push(ProjectSecretEdit {
                        server: server_name.clone(),
                        section: "env".into(),
                        key,
                        env_var,
                        replacement,
                        is_bearer: false,
                    });
                }
            }

            // 2. Exact `Authorization: Bearer <secret>` headers classified by `scan`.
            for section in ["headers", "http_headers"] {
                let Some(headers_obj) = server_obj.object_value(section) else {
                    continue;
                };
                for prop in headers_obj.properties() {
                    let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
                        continue;
                    };
                    let setting_name = if key.eq_ignore_ascii_case("authorization") {
                        "Authorization".to_string()
                    } else {
                        key.clone()
                    };
                    if !finding_keys.contains(&(
                        server_name.as_str(),
                        "header",
                        setting_name.as_str(),
                    )) {
                        continue;
                    }
                    let Some(val) = string_of(prop.value()) else {
                        continue;
                    };
                    let trimmed = val.trim();
                    let bearer_token = trimmed
                        .strip_prefix("Bearer ")
                        .or_else(|| trimmed.strip_prefix("bearer "));
                    let cred = bearer_token.unwrap_or(trimmed);
                    if !crate::import_credentials::provided(cred) || scan::is_reference(&val) {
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
                                let val_hash = crate::registry::sha256_hex(token);
                                let env_var = allocate_unique_var(
                                    &format!("{server_name}_TOKEN"),
                                    &mut reserved_vars,
                                );
                                assigned_vars.insert(env_var.clone(), val_hash);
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
                held: None,
                refused: None,
            });
        }
    }
    plans
}

/// Apply planned string replacements while preserving comments and verify that ONLY the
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
///
/// Returns `(applied, notes, failed)`. Held files (such as `.cursor/mcp.json` in v1) are
/// returned in `notes`, not `failed`, so they do not trigger a non-zero exit code.
pub fn apply_project_rewrites(
    plans: &[ProjectSecretPlan],
    data_dir: &Path,
    interactive: bool,
) -> (Vec<AppliedProjectFile>, Vec<String>, Vec<String>) {
    let run = || {
        let mut applied = Vec::new();
        let mut notes = Vec::new();
        let mut failed = Vec::new();
        for plan in plans {
            if let Some(reason) = &plan.held {
                notes.push(format!("{}: {reason}", plan.display_path));
                continue;
            }
            if let Some(reason) = &plan.refused {
                failed.push(format!("{}: {reason}", plan.display_path));
                continue;
            }
            if plan.edits.is_empty() {
                continue;
            }
            match apply_one_plan_with_hook(plan, data_dir, || {}) {
                Ok(done) => applied.push(done),
                Err(error) => failed.push(format!("{}: {error}", plan.display_path)),
            }
        }
        (applied, notes, failed)
    };
    if interactive {
        crate::secrets::asking_once(run).0
    } else {
        crate::secrets::without_prompts(run)
    }
}

fn apply_one_plan_with_hook(
    plan: &ProjectSecretPlan,
    data_dir: &Path,
    after_seal: impl FnOnce(),
) -> Result<AppliedProjectFile, String> {
    let checked_path = check_no_symlinks_under(&plan.project_root, &plan.relative_path)?;
    let current = std::fs::read_to_string(&checked_path)
        .map_err(|e| format!("could not re-read file: {e}"))?;
    if crate::registry::sha256_hex(&current) != plan.original_sha256 {
        return Err("file changed since preview; leaving it untouched".into());
    }

    let rewritten = rewrite_and_verify(&current, plan)?;
    let published_hash = crate::registry::sha256_hex(&rewritten);

    // Record the canonical absolute path so restore checks never trip on system symlinks
    // (such as `/var` -> `/private/var` on macOS) while still catching project-root symlinks.
    let canonical_source = std::fs::canonicalize(&checked_path)
        .map_err(|e| format!("could not resolve project file path: {e}"))?;

    let backup_dir = project_backup_dir(data_dir);
    let stamp = super::now_ms();
    let short_hash = &plan.original_sha256[..16];
    let backup_name = format!("{stamp}-{short_hash}.json");
    let backup_path = backup_dir.join(&backup_name);
    crate::clients::backup_storage::write_sealed_opaque_backup(
        &backup_path,
        &canonical_source,
        &current,
        Some(published_hash),
    )?;

    after_seal();

    // Immediately before replacing the project file (AFTER any keyring unlock prompt during
    // sealing), repeat both the symlink check and the content-hash check. If anything changed
    // in the meantime, discard the just-created backup and leave the file untouched.
    let final_path = match check_no_symlinks_under(&plan.project_root, &plan.relative_path) {
        Ok(p) => p,
        Err(err) => {
            crate::clients::backup_storage::delete_sealed_opaque_backup(&backup_path);
            return Err(err);
        }
    };
    let rechecked = match std::fs::read_to_string(&final_path) {
        Ok(text) => text,
        Err(e) => {
            crate::clients::backup_storage::delete_sealed_opaque_backup(&backup_path);
            return Err(format!("could not re-read file before write: {e}"));
        }
    };
    if crate::registry::sha256_hex(&rechecked) != plan.original_sha256 {
        crate::clients::backup_storage::delete_sealed_opaque_backup(&backup_path);
        return Err("file changed concurrently while sealing backup; leaving it untouched".into());
    }

    if let Err(err) = write_preserving_mode(&final_path, &rewritten) {
        crate::clients::backup_storage::delete_sealed_opaque_backup(&backup_path);
        return Err(err);
    }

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
        backup_name,
        backup_path: backup_path.display().to_string(),
        env_vars,
    })
}

fn resolve_backup_in_store(backup_arg: &str, data_dir: &Path) -> Result<(PathBuf, String), String> {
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
    let backup_name = canon_backup
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(backup_arg)
        .to_string();
    Ok((canon_backup, backup_name))
}

fn check_destination_unmodified(
    source_path: &Path,
    published_hash: Option<&str>,
) -> Result<(), String> {
    let current = match std::fs::read_to_string(source_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("could not read destination file: {e}")),
    };
    match published_hash {
        Some(expected) if crate::registry::sha256_hex(&current) == expected => Ok(()),
        Some(_) => Err(
            "destination file has been modified since Toolport rewrote it; refusing to overwrite newer edits"
                .into(),
        ),
        None => Err(
            "backup does not record the expected rewritten file hash; refusing to overwrite existing destination"
                .into(),
        ),
    }
}

/// Inspect a sealed project backup and verify that restoring it is safe (without reading
/// vaulted secret bytes or writing to disk). Used for preview and `--dry-run`.
pub fn plan_project_restore(
    backup_arg: &str,
    data_dir: &Path,
) -> Result<ProjectRestorePlan, String> {
    let (canon_backup, backup_name) = resolve_backup_in_store(backup_arg, data_dir)?;
    let (source_path, published_hash) =
        crate::clients::backup_storage::inspect_sealed_opaque_backup(&canon_backup)?;
    check_restore_target_safe(&source_path)?;
    check_destination_unmodified(&source_path, published_hash.as_deref())?;
    Ok(ProjectRestorePlan {
        backup_name,
        backup_path: canon_backup,
        target_path: format::home_relative(&source_path),
        source_path,
        published_hash,
    })
}

/// Restore a project MCP file from a sealed backup written by `fix --only project-secrets`.
pub fn restore_project_backup(
    backup_arg: &str,
    data_dir: &Path,
    interactive: bool,
) -> Result<PathBuf, String> {
    let (canon_backup, _) = resolve_backup_in_store(backup_arg, data_dir)?;

    let read = || crate::clients::backup_storage::read_sealed_opaque_backup(&canon_backup);
    let sealed = if interactive {
        crate::secrets::asking_once(read).0?
    } else {
        crate::secrets::without_prompts(read)?
    };

    check_restore_target_safe(&sealed.source_path)?;
    check_destination_unmodified(&sealed.source_path, sealed.published_hash.as_deref())?;

    write_preserving_mode(&sealed.source_path, &sealed.payload)?;
    Ok(sealed.source_path)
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
    fn rewrites_claude_and_vscode_files_preserving_comments_mode_and_restores_exact_bytes() {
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
                "        \"NODE_TLS_REJECT_UNAUTHORIZED\": \"0\",\n",
                "        \"AUTH_ENABLED\": \"true\",\n",
                "        \"GIT_AUTHOR_NAME\": \"Tyler\",\n",
                "        \"KEY_FILE\": \"/path/sa.json\",\n",
                "        \"TOKEN_TYPE\": \"bearer\",\n",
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
            let claude_path = project.join(".mcp.json");
            std::fs::write(&claude_path, claude_original).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&claude_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
            }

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

            // Cursor file is held in v1 (informational note, not a failure).
            let cursor_dir = project.join(".cursor");
            std::fs::create_dir_all(&cursor_dir).unwrap();
            let cursor_original = r#"{"mcpServers":{"c":{"command":"npx","env":{"API_TOKEN":"lin_api_cursorheld1234567890"}}}}"#;
            std::fs::write(cursor_dir.join("mcp.json"), cursor_original).unwrap();

            let plans = plan_project_rewrites(&empty_snapshot(), &project);
            assert_eq!(plans.len(), 3);

            let claude_plan = plans
                .iter()
                .find(|p| p.relative_path == ".mcp.json")
                .unwrap();
            assert!(claude_plan.refused.is_none());
            assert!(claude_plan.held.is_none());
            // ONLY LINEAR_API_KEY and Authorization: Bearer are rewritten — none of the
            // non-secret settings (NODE_TLS_REJECT_UNAUTHORIZED, AUTH_ENABLED, GIT_AUTHOR_NAME,
            // KEY_FILE, TOKEN_TYPE, MODE) are touched.
            assert_eq!(claude_plan.edits.len(), 2, "{:?}", claude_plan.edits);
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
            assert!(cursor_plan.held.is_some());
            assert!(cursor_plan.refused.is_none());

            let (applied, notes, failed) = apply_project_rewrites(&plans, &data_dir, false);
            assert_eq!(applied.len(), 2);
            assert_eq!(notes.len(), 1); // Cursor held note
            assert!(failed.is_empty(), "held Cursor must not fail: {failed:?}");

            // Comments preserved, exact dialect written, zero plaintext secrets left for targeted keys.
            let claude_after = std::fs::read_to_string(&claude_path).unwrap();
            assert!(claude_after.contains("// team MCP config"));
            assert!(claude_after.contains("\"${LINEAR_API_KEY}\""));
            assert!(claude_after.contains("\"Bearer ${LINEAR_TOKEN_2}\""));
            assert!(!claude_after.contains("lin_api_projsecret1234567890"));
            assert!(!claude_after.contains("ghp_projbearer1234567890abcdef12345678"));
            // Non-secret settings stay intact.
            assert!(claude_after.contains("\"NODE_TLS_REJECT_UNAUTHORIZED\": \"0\""));
            assert!(claude_after.contains("\"AUTH_ENABLED\": \"true\""));
            assert!(claude_after.contains("\"GIT_AUTHOR_NAME\": \"Tyler\""));
            assert!(claude_after.contains("\"KEY_FILE\": \"/path/sa.json\""));
            assert!(claude_after.contains("\"TOKEN_TYPE\": \"bearer\""));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&claude_path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o644,
                    "apply must preserve file permissions"
                );
            }

            let vscode_after = std::fs::read_to_string(vscode_dir.join("mcp.json")).unwrap();
            assert!(vscode_after.contains("// vscode comment"));
            assert!(vscode_after.contains("\"${env:GITHUB_TOKEN}\""));
            assert!(!vscode_after.contains("ghp_vscodeproj1234567890abcdef12345678"));

            // Cursor file was not modified.
            assert_eq!(
                std::fs::read_to_string(cursor_dir.join("mcp.json")).unwrap(),
                cursor_original
            );

            // Sealed backup wrapper contains zero plaintext secrets, is tracked by live_names
            // (non-vacuous check of exact key), is ignored by Clients recovery UI, and is owned by purge.
            let claude_applied = applied
                .iter()
                .find(|a| a.path.ends_with(".mcp.json"))
                .unwrap();
            let wrapper_raw = std::fs::read_to_string(&claude_applied.backup_path).unwrap();
            assert!(!wrapper_raw.contains("lin_api_projsecret1234567890"));
            assert!(!wrapper_raw.contains("lin_api_customhdr1234567890"));
            let wrapper_json: serde_json::Value = serde_json::from_str(&wrapper_raw).unwrap();
            let key = wrapper_json["key"].as_str().unwrap();
            assert!(key.starts_with("project-"));
            let live = crate::clients::backup_storage::live_names()
                .unwrap()
                .expect("live_names should find backups folder");
            assert!(
                live.keychain.contains(key) || !live.records.is_empty(),
                "exact sealed backup key must be tracked by live_names"
            );
            assert!(crate::clients::recovery::list().unwrap().is_empty());

            // plan_project_restore works by bare filename and succeeds before any user edit.
            let plan_res = plan_project_restore(&claude_applied.backup_name, &data_dir).unwrap();
            assert_eq!(
                plan_res.source_path,
                std::fs::canonicalize(&claude_path).unwrap()
            );

            // Restore by bare backup filename brings back the exact original bytes and keeps 0644.
            let restored =
                restore_project_backup(&claude_applied.backup_name, &data_dir, false).unwrap();
            assert_eq!(restored, std::fs::canonicalize(&claude_path).unwrap());
            assert_eq!(
                std::fs::read_to_string(&claude_path).unwrap(),
                claude_original
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&claude_path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o644,
                    "restore must preserve file permissions"
                );
            }

            let _ = std::fs::remove_dir_all(&project);
        });
    }

    #[test]
    fn distinct_secrets_never_collapse_across_servers_files_or_url_references() {
        let project = temp_project("collisions");
        std::fs::write(
            project.join(".mcp.json"),
            r#"{
  "mcpServers": {
    "alpha": {
      "command": "npx",
      "url": "https://api.example.com?ref=${LINEAR_TOKEN}",
      "env": { "API_KEY": "lin_api_secret_alpha_1234567890" },
      "headers": { "Authorization": "Bearer ghp_alpha_bearer_1234567890abcdef12345" }
    },
    "beta": {
      "command": "npx",
      "env": { "API_KEY": "lin_api_secret_beta_9876543210" }
    },
    "gamma": {
      "command": "npx",
      "env": { "API_KEY": "lin_api_secret_alpha_1234567890" }
    },
    "linear": {
      "url": "https://linear.example.com",
      "headers": { "Authorization": "Bearer ghp_linear_claude_1234567890abcdef1234" }
    }
  }
}"#,
        )
        .unwrap();
        std::fs::create_dir_all(project.join(".vscode")).unwrap();
        std::fs::write(
            project.join(".vscode/mcp.json"),
            r#"{
  "servers": {
    "linear": {
      "url": "https://linear.example.com",
      "headers": { "Authorization": "Bearer ghp_linear_vscode_9876543210fedcba9876" }
    }
  }
}"#,
        )
        .unwrap();

        let plans = plan_project_rewrites(&empty_snapshot(), &project);
        let claude = plans
            .iter()
            .find(|p| p.relative_path == ".mcp.json")
            .unwrap();
        let vscode = plans
            .iter()
            .find(|p| p.relative_path == ".vscode/mcp.json")
            .unwrap();

        let alpha_env = claude
            .edits
            .iter()
            .find(|e| e.server == "alpha" && e.section == "env")
            .unwrap();
        let beta_env = claude
            .edits
            .iter()
            .find(|e| e.server == "beta" && e.section == "env")
            .unwrap();
        let gamma_env = claude
            .edits
            .iter()
            .find(|e| e.server == "gamma" && e.section == "env")
            .unwrap();
        assert_eq!(alpha_env.env_var, "API_KEY");
        assert_eq!(beta_env.env_var, "BETA_API_KEY");
        assert_eq!(
            gamma_env.env_var, "API_KEY",
            "identical secret value may share the same env var"
        );

        let claude_linear = claude
            .edits
            .iter()
            .find(|e| e.server == "linear" && e.is_bearer)
            .unwrap();
        let vscode_linear = vscode
            .edits
            .iter()
            .find(|e| e.server == "linear" && e.is_bearer)
            .unwrap();
        // LINEAR_TOKEN is already referenced in alpha's URL, so claude gets LINEAR_TOKEN_2
        // and vscode gets LINEAR_TOKEN_3 — zero collisions across files!
        assert_eq!(claude_linear.env_var, "LINEAR_TOKEN_2");
        assert_eq!(vscode_linear.env_var, "LINEAR_TOKEN_3");

        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn refuses_duplicate_keys_json5_concurrent_edits_post_seal_and_symlinks() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();

            // 1. Duplicate keys refused.
            let dup_proj = temp_project("dup");
            std::fs::write(
                dup_proj.join(".mcp.json"),
                r#"{"mcpServers":{"a":{"command":"x","env":{"API_KEY":"lin_api_dup12345678901234","API_KEY":"lin_api_dup22345678901234"}}}}"#,
            )
            .unwrap();
            let plans = plan_project_rewrites(&empty_snapshot(), &dup_proj);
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
            let plans = plan_project_rewrites(&empty_snapshot(), &j5_proj);
            assert!(plans[0]
                .refused
                .as_deref()
                .is_some_and(|r| r.contains("JSON5")));
            let _ = std::fs::remove_dir_all(&j5_proj);

            // 3. Concurrent modification AFTER sealing backup (e.g. during keyring prompt)
            // is caught before write and cleans up the unused backup.
            let race_proj = temp_project("race-post-seal");
            let mcp = race_proj.join(".mcp.json");
            let original = r#"{"mcpServers":{"a":{"command":"x","env":{"API_KEY":"lin_api_racesecret1234567890"}}}}"#;
            let concurrent_edit = r#"{"mcpServers":{"a":{"command":"y","env":{"API_KEY":"lin_api_racesecret1234567890"}}}}"#;
            std::fs::write(&mcp, original).unwrap();
            let plans = plan_project_rewrites(&empty_snapshot(), &race_proj);
            assert_eq!(plans[0].edits.len(), 1);
            let err = apply_one_plan_with_hook(&plans[0], &data_dir, || {
                std::fs::write(&mcp, concurrent_edit).unwrap();
            })
            .unwrap_err();
            assert!(err.contains("changed concurrently"), "{err}");
            assert_eq!(std::fs::read_to_string(&mcp).unwrap(), concurrent_edit);
            let backups_left: Vec<_> = std::fs::read_dir(project_backup_dir(&data_dir))
                .map(|rd| rd.flatten().collect())
                .unwrap_or_default();
            assert!(
                backups_left.is_empty(),
                "aborted post-seal backup must be cleaned up"
            );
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
                let plans = plan_project_rewrites(&empty_snapshot(), &link_proj);
                assert!(plans[0]
                    .refused
                    .as_deref()
                    .is_some_and(|r| r.contains("symlink")));
                let _ = std::fs::remove_dir_all(&link_proj);
            }
        });
    }

    #[test]
    fn restore_refuses_tampered_wrapper_modified_destination_and_symlinked_project_root() {
        crate::secrets::tests::with_isolated_vault(|| {
            let data_dir = crate::registry::conduit_dir().unwrap();
            let project = temp_project("restore-guards");
            let vscode_dir = project.join(".vscode");
            std::fs::create_dir_all(&vscode_dir).unwrap();
            let vscode_path = vscode_dir.join("mcp.json");
            let original = r#"{"servers":{"gh":{"command":"npx","env":{"GITHUB_TOKEN":"ghp_guardtest1234567890abcdef123456789"}}}}"#;
            std::fs::write(&vscode_path, original).unwrap();

            let plans = plan_project_rewrites(&empty_snapshot(), &project);
            let (applied, _, failed) = apply_project_rewrites(&plans, &data_dir, false);
            assert!(failed.is_empty());
            let backup_name = applied[0].backup_name.clone();
            let backup_path = PathBuf::from(&applied[0].backup_path);
            let rewritten = std::fs::read_to_string(&vscode_path).unwrap();

            // 1. Tampering with sourceConfigPath in the plaintext wrapper is rejected by key binding.
            let saved_wrapper = std::fs::read_to_string(&backup_path).unwrap();
            let mut tampered: serde_json::Value = serde_json::from_str(&saved_wrapper).unwrap();
            let evil_path = std::env::temp_dir().join("evil").join(".mcp.json");
            tampered["sourceConfigPath"] =
                serde_json::Value::String(evil_path.to_string_lossy().into_owned());
            std::fs::write(&backup_path, serde_json::to_string(&tampered).unwrap()).unwrap();
            let err = restore_project_backup(&backup_name, &data_dir, false).unwrap_err();
            assert!(err.contains("key binding"), "{err}");
            std::fs::write(&backup_path, &saved_wrapper).unwrap();

            // 2. Modified destination file (user added a server after fix) is refused.
            let user_edited = rewritten.replace("\"gh\"", "\"gh_edited\"");
            std::fs::write(&vscode_path, &user_edited).unwrap();
            let err = plan_project_restore(&backup_name, &data_dir).unwrap_err();
            assert!(err.contains("modified since Toolport rewrote it"), "{err}");
            let err = restore_project_backup(&backup_name, &data_dir, false).unwrap_err();
            assert!(err.contains("modified since Toolport rewrote it"), "{err}");
            assert_eq!(std::fs::read_to_string(&vscode_path).unwrap(), user_edited);
            std::fs::write(&vscode_path, &rewritten).unwrap();

            // 3. Project root replaced by a symlink (for `.vscode/mcp.json`) is refused.
            #[cfg(unix)]
            {
                let other = temp_project("other-checkout");
                std::fs::create_dir_all(other.join(".vscode")).unwrap();
                std::fs::write(other.join(".vscode/mcp.json"), &rewritten).unwrap();
                std::fs::remove_dir_all(&project).unwrap();
                std::os::unix::fs::symlink(&other, &project).unwrap();
                let err = restore_project_backup(&backup_name, &data_dir, false).unwrap_err();
                assert!(err.contains("symlink"), "{err}");
                assert_eq!(
                    std::fs::read_to_string(other.join(".vscode/mcp.json")).unwrap(),
                    rewritten
                );
                let _ = std::fs::remove_file(&project);
                let _ = std::fs::remove_dir_all(&other);
            }
            #[cfg(not(unix))]
            let _ = std::fs::remove_dir_all(&project);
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

            let plans = plan_project_rewrites(&empty_snapshot(), &project);
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].edits.len(), 1);

            let mut applied_count = 0;
            let mut failed_count = 0;
            let prompts = crate::secrets::locked_store::write_prompts_during(|| {
                let (applied, _, failed) = apply_project_rewrites(&plans, &data_dir, false);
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
