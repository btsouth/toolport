//! Tauri desktop shell: tray, webview IPC commands, approval broker, HTTP bridge.

use crate::i18n::{tr, trf};
use std::io::ErrorKind;
use std::sync::Mutex;
#[cfg(test)]
use std::time::UNIX_EPOCH;
use std::time::{Duration, SystemTime};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Listener, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

use crate::approval;
use crate::approval_broker;
use crate::audit;
use crate::catalog;
use crate::clients;
use crate::downstream::{resolve_root_token, DownstreamServer, StdioTransport};
use crate::guard_cleanup;
use crate::hooks;
use crate::http_bridge::{HttpBridge, HttpBridgeState, HttpBridgeStatus};
use crate::inspect;
use crate::integrity;
use crate::oauth;
#[cfg(test)]
use crate::oauth_controller::*;
#[cfg(test)]
use crate::registry::Profile;
use crate::registry::{self, FolderProfile, Registry, ServerEntry};
use crate::remote;
use crate::savings;
use crate::searchtrace;
use crate::secrets;
use crate::server_runtime::ProbeResult;
use crate::teams;
use crate::vendors;

#[tauri::command]
async fn get_ui_language() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(crate::ui_settings::language)
        .await
        .map_err(|error| format!("language settings worker failed: {error}"))?
}

#[tauri::command]
async fn get_ui_language_suggestion() -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(crate::ui_settings::language_suggestion_pending)
        .await
        .map_err(|error| format!("language settings worker failed: {error}"))?
}

#[tauri::command]
async fn set_ui_language(app: AppHandle, language: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || crate::i18n::set_language(&language))
        .await
        .map_err(|error| format!("language settings worker failed: {error}"))??;
    update_tray_tooltip(&app);
    Ok(())
}

type RegistryState = Mutex<Registry>;

/// Run a command's registry work on the blocking pool instead of the Tauri main
/// thread, so a registry write, file lock or slow disk never freezes the window.
async fn on_registry<T, F>(app: AppHandle, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&RegistryState) -> Result<T, String> + Send + 'static,
{
    off_main_thread(move || {
        let state = app.state::<RegistryState>();
        f(state.inner())
    })
    .await
}

/// Run blocking work for a command on the blocking pool, in the order the commands
/// arrived. These commands used to run one at a time on the main thread; the ticket
/// keeps that order, so two quick toggles of one setting can never land reversed
/// while a third write holds the registry lock.
async fn off_main_thread<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    // Taken before the task is spawned, with no await in between, so every ticket is
    // always served and the queue cannot stall on a dropped future.
    let ticket = COMMAND_ORDER.take_ticket();
    tauri::async_runtime::spawn_blocking(move || {
        let _turn = COMMAND_ORDER.wait_for(ticket);
        f()
    })
    .await
    .map_err(|e| format!("background task join failed: {e}"))?
}

/// A FIFO ticket gate for [`off_main_thread`].
struct CommandOrder {
    next: std::sync::atomic::AtomicU64,
    serving: Mutex<u64>,
    turn: std::sync::Condvar,
}

static COMMAND_ORDER: CommandOrder = CommandOrder {
    next: std::sync::atomic::AtomicU64::new(0),
    serving: Mutex::new(0),
    turn: std::sync::Condvar::new(),
};

/// Holds a command's turn; dropping it, even on a panic, lets the next one run.
struct CommandTurn(&'static CommandOrder);

impl Drop for CommandTurn {
    fn drop(&mut self) {
        let mut serving = self
            .0
            .serving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *serving += 1;
        self.0.turn.notify_all();
    }
}

impl CommandOrder {
    fn take_ticket(&'static self) -> u64 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    fn wait_for(&'static self, ticket: u64) -> CommandTurn {
        let mut serving = self
            .serving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *serving != ticket {
            serving = self
                .turn
                .wait(serving)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        CommandTurn(self)
    }
}

struct TrayMenuState {
    pending_approvals: MenuItem<tauri::Wry>,
    open: MenuItem<tauri::Wry>,
    check_updates: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
}

static HTTP_BRIDGE_LIFECYCLE: Mutex<()> = Mutex::new(());

const HTTP_BRIDGE_VAULT_SERVER: &str = "__toolport_http_bridge__";
const HTTP_BRIDGE_VAULT_KEY: &str = "bearer";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateHttpBridgeIntent {
    port: u16,
    token: String,
}

fn update_http_bridge_intent_path() -> Option<std::path::PathBuf> {
    registry::resolved_path()?
        .parent()
        .map(|dir| dir.join("http-bridge-update-resume.json"))
}

fn save_update_http_bridge_intent(intent: &UpdateHttpBridgeIntent) -> Result<(), String> {
    let path = update_http_bridge_intent_path()
        .ok_or_else(|| "could not resolve the HTTP bridge update state path".to_string())?;
    save_update_http_bridge_intent_to(&path, intent)
}

fn save_update_http_bridge_intent_to(
    path: &std::path::Path,
    intent: &UpdateHttpBridgeIntent,
) -> Result<(), String> {
    let json = serde_json::to_string(intent).map_err(|error| error.to_string())?;
    registry::atomic_write(path, &json)
}

fn load_update_http_bridge_intent() -> Result<Option<UpdateHttpBridgeIntent>, String> {
    let Some(path) = update_http_bridge_intent_path() else {
        return Ok(None);
    };
    load_update_http_bridge_intent_from(&path)
}

fn load_update_http_bridge_intent_from(
    path: &std::path::Path,
) -> Result<Option<UpdateHttpBridgeIntent>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(|error| format!("could not read the HTTP bridge update state: {error}")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "could not read the HTTP bridge update state: {error}"
        )),
    }
}

fn clear_update_http_bridge_intent() -> Result<(), String> {
    let Some(path) = update_http_bridge_intent_path() else {
        return Ok(());
    };
    clear_update_http_bridge_intent_at(&path)
}

fn clear_update_http_bridge_intent_at(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not clear the HTTP bridge update state: {error}"
        )),
    }
}

/// Test a saved server, as the GTK row menu does: reload its saved definition
/// and give up after the probe timeout, so a stalled credential provider ends
/// the test instead of leaving it spinning.
#[tauri::command]
async fn probe_registered(server_id: String) -> Result<ProbeResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::server_runtime::probe_registered(&server_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Connect to a possibly-unsaved server entry and report whether it came up and
/// how many tools it exposes. Backs the "Test connection" button in the add/edit
/// dialog, so the user learns a server is broken before saving it. Never
/// persists anything; secret values the user typed ride in on `entry.env`, and
/// for an edit the entry keeps its id so already-vaulted secrets resolve.
#[tauri::command]
async fn test_server(
    mut entry: ServerEntry,
    snapshot: Option<crate::registry_controller::EditorSnapshot>,
) -> Result<ProbeResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let saved = crate::registry_controller::read_registry_exact_or_default()?;
        let before = saved.servers.iter().find(|server| server.id == entry.id);
        let cleared = match (before, snapshot.as_ref()) {
            (Some(before), Some(snapshot)) => crate::registry_controller::apply_probe_renames(
                &saved, before, &mut entry, snapshot,
            )?,
            _ => Default::default(),
        };
        crate::registry_controller::validate_editor_probe(before, &mut entry)?;
        Ok(crate::server_runtime::probe_one_with_mode(
            &entry,
            Some(&cleared),
        ))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Probe every supported MCP client and return its current server configuration.
#[tauri::command]
async fn detect_clients(
    state: State<'_, RegistryState>,
    inspect_configs: Option<bool>,
) -> Result<Vec<serde_json::Value>, String> {
    // Reads several config files and scans plugin dirs - off the UI thread.
    let mut list = tauri::async_runtime::spawn_blocking(move || {
        clients::detect_clients_with_inspection(inspect_configs.unwrap_or(true))
    })
    .await
    .map_err(|e| e.to_string())??;
    // Adoption may have updated ownership on disk.
    if inspect_configs.unwrap_or(true) {
        let fresh = crate::registry::load()?;
        *state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh;
    }
    // Ownership record lives on the registry (SOU-406).
    let managed = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .client_managed_entries
        .clone();
    clients::apply_entry_states(&mut list, &managed);
    let registry = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // Import candidates and managed names come from the one identity rule both
    // shells share, so the client list never matches servers by name.
    tauri::async_runtime::spawn_blocking(move || {
        list.iter()
            .map(|client| detected_client_value(client, &registry))
            .collect()
    })
    .await
    .map_err(|e| e.to_string())?
}

fn detected_client_value(
    client: &clients::DetectedClient,
    registry: &Registry,
) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(client).map_err(|e| e.to_string())?;
    let (candidates, keys): (Vec<_>, Vec<_>) = clients::importable_server_slots(client, registry)
        .into_iter()
        .map(|(_, server, key)| (server, key))
        .unzip();
    // Opaque ids, parallel to `importableServers`, that import review items carry too.
    value["importableKeys"] = serde_json::json!(keys);
    value["importableServers"] = serde_json::to_value(&candidates).map_err(|e| e.to_string())?;
    value["managedServerNames"] =
        serde_json::json!(clients::managed_server_names(client, registry));
    // Servers only the keychain could match: listed for review, never imported blind.
    let (unconfirmed, keys): (Vec<_>, Vec<_>) = clients::unconfirmed_server_slots(client, registry)
        .into_iter()
        .map(|(_, server, key)| (server, key))
        .unzip();
    value["unconfirmedKeys"] = serde_json::json!(keys);
    value["unconfirmedServers"] = serde_json::to_value(&unconfirmed).map_err(|e| e.to_string())?;
    Ok(value)
}

/// A token that changes when T3 Code's provider instances may have changed, so an open
/// Clients page can scan again. `None` without T3 Code settings. One `stat`.
#[tauri::command]
fn t3_code_revision() -> Option<String> {
    clients::t3_code_revision()
}

/// T3 Code instances Toolport cannot connect, for the T3 Code card. Parsed only when the
/// settings file changed.
#[tauri::command]
async fn t3_code_other_instances() -> Result<Vec<clients::T3CodeOther>, String> {
    tauri::async_runtime::spawn_blocking(clients::t3_code_other_instances)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn client_location_types() -> Result<Vec<clients::ClientLocationType>, String> {
    tauri::async_runtime::spawn_blocking(clients::client_location_types)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn remove_client_location(client_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || clients::remove_client_location(&client_id))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn add_client_location(client_type: String, folder: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        clients::add_client_location(&client_type, &folder)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_registry(state: State<RegistryState>) -> Registry {
    let mut reg = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    crate::personal_sync::attach_status(&mut reg);
    reg
}

/// Servers to add to the registry from a set of detected clients: both a
/// client's main config servers and its plugin-detected ones (e.g. Cursor/Roo
/// project-level scans), skipping the gateway's own entry and anything with the
/// same import key (checked against `existing` plus whatever this same call has
/// already picked). Package runners use their full package spec as that key, so
/// distinct scoped packages that share a friendly display name are retained and
/// given unique registry ids by `Registry::add_server`.
/// The onboarding banner promises a count across both server sources (see
/// `importableServers` in `src/lib/types.ts`), so this must actually cover
/// both or it silently under-imports relative to what was promised.
#[cfg(test)]
fn servers_to_import(
    detected: &[clients::DetectedClient],
    existing: &Registry,
) -> Vec<ServerEntry> {
    crate::registry_controller::servers_to_import(detected, existing)
}

#[cfg(test)]
fn selected_servers_to_import(
    detected: &[clients::DetectedClient],
    existing: &Registry,
    selected: Option<&std::collections::HashSet<String>>,
) -> Result<Vec<(ServerEntry, String)>, String> {
    crate::registry_controller::selected_servers_to_import(detected, existing, selected)
}

/// Pull selected servers from every detected client into the registry. Omitting
/// `selected` preserves the legacy import-all behavior; callers that preview
/// first pass the opaque import keys they explicitly confirmed.
#[tauri::command]
async fn import_servers(
    state: State<'_, RegistryState>,
    selected: Option<Vec<String>>,
    secret_choices: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, bool>>,
    >,
    credential_inputs: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    >,
) -> Result<Registry, String> {
    let selected = match selected {
        Some(selected) => selected,
        None => crate::registry_controller::preview_client_imports()?
            .into_iter()
            .map(|item| item.key)
            .collect(),
    };
    tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::import_client_servers_inputs(
            selected,
            &secret_choices.unwrap_or_default(),
            &credential_inputs.unwrap_or_default(),
        )
    })
    .await
    .map_err(|_| "Import stopped".to_string())??;
    reload_into_state(state.inner())
}

#[tauri::command]
async fn add_snippet_servers(
    state: State<'_, RegistryState>,
    text: String,
    selected: Vec<String>,
    secret_choices: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, bool>>,
    >,
    credential_inputs: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    >,
) -> Result<serde_json::Value, String> {
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::add_snippet_servers_inputs(
            &text,
            &selected,
            &secret_choices.unwrap_or_default(),
            &credential_inputs.unwrap_or_default(),
        )
    })
    .await
    .map_err(|_| "Paste import stopped".to_string())??;
    let registry = reload_into_state(state.inner())?;
    Ok(serde_json::json!({"registry":registry,"servers":outcome.servers}))
}

/// Parse a pasted config snippet and return the detected server(s) with
/// env-var values included. Used by the Add Server dialog's "paste config" feature.
#[tauri::command]
fn parse_server_snippet(text: String) -> Result<Vec<clients::ParsedSnippetServer>, String> {
    const MAX_SNIPPET_BYTES: usize = 256 * 1024;
    if text.len() > MAX_SNIPPET_BYTES {
        return Err(trf(
            "Snippet is {value0} KB; limit is {value1} KB. Paste a single server config, not an entire file.",
            &[
                ("value0", &format!("{}", text.len() / 1024)),
                ("value1", &format!("{}", MAX_SNIPPET_BYTES / 1024)),
            ],
        ));
    }
    clients::parse_snippet_for_user(&text).map_err(clients::SnippetError::message)
}

#[tauri::command]
async fn add_server(app: AppHandle, mut entry: ServerEntry) -> Result<Registry, String> {
    on_registry(app, move |state| {
        entry.enabled = false;
        let (_, id) = crate::registry_controller::add_reviewed_entry(entry)?;
        let reg = reload_into_state(state)?;
        if let Some(saved) = reg.servers.iter().find(|s| s.id == id) {
            prewarm_launcher(saved);
        }
        Ok(reg)
    })
    .await
}

/// Add a server from the Add server dialog in one step: the entry, its values
/// and references, and its launch inputs' secrets are saved together or not at
/// all. Nothing is saved on an error, so the dialog keeps what was typed.
#[tauri::command]
async fn add_server_with_rows(
    state: State<'_, RegistryState>,
    entry: ServerEntry,
) -> Result<serde_json::Value, String> {
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::add_server_from_dialog(entry)
    })
    .await
    .map_err(|_| "Saving the server stopped".to_string())??;
    let reg = reload_into_state(state.inner())?;
    if let Some(saved) = reg.servers.iter().find(|s| s.id == outcome.id) {
        prewarm_launcher(saved);
    }
    Ok(serde_json::json!({
        "registry": reg,
        "declaredWithoutValue": outcome.declared_without_value,
    }))
}

/// Fire-and-forget spawn of a just-added download-then-run server (npx, uvx, ...)
/// so the launcher fetches its package now, in the background, instead of on the
/// first health probe or gateway connect. Lenient about env: missing secrets are
/// skipped rather than fatal - the child may exit complaining about them, but by
/// then the package is already in the launcher's cache, which is the whole point.
/// The connect result is deliberately ignored; the real probe reports health.
fn prewarm_launcher(server: &ServerEntry) {
    if server.needs_team_enable_review() {
        return;
    }
    let Some(command) = server.command.clone() else {
        return;
    };
    if !crate::downstream::is_download_launcher(&command, &server.args) {
        return;
    }
    let server = server.clone();
    std::thread::spawn(move || {
        // Same registration as every other launch, before the child starts.
        crate::secret_refs::register_inline_secrets(&server);
        let Ok(resolved) = crate::launch_inputs::resolve_args_for_prewarm(&server) else {
            return;
        };
        let mut env: Vec<(String, String)> = Vec::new();
        for e in &server.env {
            match e.value.clone() {
                Some(v) => env.push((e.key.clone(), v)),
                // Only secret entries have vaulted values; a plain unset var
                // must not pick up a same-named secret from the vault.
                None if !e.secret => {}
                None => match secrets::get_secret_result(&server.id, &e.key) {
                    Ok(Some(v)) => env.push((e.key.clone(), v)),
                    // Unset stays lenient (the point is warming the download
                    // cache), but a failed vault read aborts (SBS-789): don't
                    // hand the child a half-real environment while the keychain
                    // is locked — the real probe will retry with the truth.
                    Ok(None) => {}
                    Err(_) => return,
                },
            }
        }
        let cwd = server
            .cwd
            .as_deref()
            .and_then(|c| resolve_root_token(c, None));
        if let Ok(t) = StdioTransport::spawn(
            &command,
            &resolved.args,
            &env,
            cwd.as_deref(),
            server.inherit_env,
        ) {
            // Attempting the handshake keeps the child alive until the download
            // finishes (dropping the transport kills it), and warms it end-to-end
            // when the server actually comes up.
            let _ = DownstreamServer::connect_with(
                server.id.clone(),
                Box::new(t),
                crate::downstream::ConnectOptions::for_server(&server),
            );
        }
    });
}

#[tauri::command]
async fn update_server(
    app: AppHandle,
    entry: ServerEntry,
    snapshot: crate::registry_controller::EditorSnapshot,
) -> Result<Registry, serde_json::Value> {
    if snapshot.secrets_generation.is_none() {
        return Err(crate::i18n::lookup(crate::registry_controller::EDITOR_SAVE_RACE).into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        let id = entry.id.clone();
        let save = crate::registry_controller::commit_server_edit_outcome(
            &id,
            &snapshot,
            |_| Ok(entry),
            |edit| Ok(write_registry(state.inner(), edit)?.0),
        )
        .map_err(serde_json::Value::String)?;
        match save.approval_error {
            Some(error) => Err(serde_json::json!({
                "registry": save.registry,
                "approvalError": error,
            })),
            None => Ok(save.registry),
        }
    })
    .await
    .map_err(|_| serde_json::Value::from("Server editor task stopped"))?
}

#[tauri::command]
async fn remove_server(app: AppHandle, id: String) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            crate::registry_controller::apply_remove_server(reg, &id)
        })?;
        Ok(reg)
    })
    .await
}

/// `reviewed` is the caller asserting the member saw the Teams review dialog for
/// THIS definition. It defaults to false, which is the point: `set_all_enabled`
/// already filters these out (`Registry::set_all_enabled`), but this single-server
/// path had no gate at all, so the renderer's `needsTeamEnableReview` was the only
/// thing standing between a team-pushed local command and a running process. That
/// check cannot resolve DNS, so it missed a LAN URL written as a hostname, and any
/// future caller of this command would have inherited the same hole. Deciding it
/// here means the frontend heuristic is now an affordance rather than the boundary.
#[tauri::command]
async fn set_server_enabled(
    app: AppHandle,
    profile_id: String,
    server_id: String,
    enabled: bool,
    reviewed: Option<bool>,
    reviewed_definition: Option<ServerEntry>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let reviewed = reviewed.unwrap_or(false);
        let (reg, _) = write_registry(state, |reg| {
            // Checked inside the write closure so it sees the registry that will be
            // persisted: a team_sync_wait replace landing between a pre-lock check and
            // this write could swap the entry for one that needs review.
            if enabled && reviewed {
                if let Some(server) = reg.servers.iter().find(|s| s.id == server_id) {
                    crate::personal_sync::check_review(reg, server, reviewed_definition.as_ref())?;
                }
            }
            crate::registry_controller::apply_server_enabled(
                reg,
                &profile_id,
                &server_id,
                enabled,
                reviewed,
            )
        })?;
        Ok(reg)
    })
    .await
}

#[tauri::command]
async fn set_all_enabled(
    app: AppHandle,
    profile_id: String,
    enabled: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| reg.set_all_enabled(&profile_id, enabled))?;
        Ok(reg)
    })
    .await
}

#[tauri::command]
async fn set_default_access(app: AppHandle, profile: Option<String>) -> Result<Registry, String> {
    on_registry(app, move |state| {
        write_registry(state, |r| r.set_default_access(profile.as_deref())).map(|(r, ())| r)
    })
    .await
}

#[tauri::command]
async fn set_access_server(
    app: AppHandle,
    profile_id: String,
    server_id: String,
    included: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        write_registry(state, |r| {
            r.set_access_server(&profile_id, &server_id, included)
        })
        .map(|(r, ())| r)
    })
    .await
}

#[tauri::command]
async fn create_profile(app: AppHandle, name: String) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            crate::registry_controller::apply_create_profile(reg, &name)
        })?;
        Ok(reg)
    })
    .await
}

#[tauri::command]
async fn delete_profile(app: AppHandle, id: String) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            crate::registry_controller::apply_delete_profile(reg, &id)
        })?;
        crate::registry_controller::cleanup_deleted_profile_reviews(&id, &reg);
        Ok(reg)
    })
    .await
}

#[tauri::command]
async fn dismiss_access_upgrade_notice(app: AppHandle) -> Result<Registry, String> {
    on_registry(app, move |state| {
        write_registry(state, |reg| {
            reg.dismiss_access_upgrade_notice();
            Ok(())
        })
        .map(|(reg, ())| reg)
    })
    .await
}

/// Replace the folder -> profile auto-routing mappings (SOU-188). A gateway serving a client
/// whose reported project root is under a mapped path auto-scopes to that profile. Returns
/// the saved registry so the UI reflects the persisted list.
#[tauri::command]
async fn set_folder_profiles(
    app: AppHandle,
    mappings: Vec<FolderProfile>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_folder_profiles(mappings);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Set (or clear) a profile's tool-granular scope for one server (SOU-189). `tools = Some(list)`
/// narrows that server to exactly those original tool names within the profile; `None` (or an
/// empty list) clears it, restoring all tools on that server. Returns the saved registry.
#[tauri::command]
async fn set_profile_server_tools(
    app: AppHandle,
    profile_id: String,
    server_id: String,
    tools: Option<Vec<String>>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_profile_server_tools(&profile_id, &server_id, tools)
        })?;
        Ok(reg)
    })
    .await
}

/// Connect a client through the stdio adapter, optionally scoped to a profile.
/// Pass force only after confirming replacement of a customized entry.
#[tauri::command]
async fn install_gateway(
    app: AppHandle,
    client_id: String,
    profile: Option<String>,
    force: Option<bool>,
) -> Result<clients::WriteOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        let managed = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .client_managed_entries
            .clone();
        let update = |change: &dyn Fn(&mut Registry)| {
            write_registry(state.inner(), |registry| {
                change(registry);
                Ok(())
            })
            .map(|(registry, ())| registry)
        };
        crate::registry_controller::connect_client_stdio_with(
            &client_id,
            profile.as_deref(),
            force.unwrap_or(false),
            &managed,
            &update,
            |managed_entry| {
                write_registry(state.inner(), |registry| {
                    Ok(crate::registry_controller::apply_client_stdio_update(
                        registry,
                        &client_id,
                        profile.as_deref(),
                        managed_entry,
                    ))
                })
            },
        )
        .map(|result| result.outcome)
    })
    .await
    .map_err(|e| format!("install task join failed: {e}"))?
}

#[tauri::command]
async fn list_client_recoveries() -> Result<Vec<clients::recovery::ClientRecovery>, String> {
    tauri::async_runtime::spawn_blocking(clients::recovery::list)
        .await
        .map_err(|_| clients::recovery::worker_error())?
}
#[tauri::command]
async fn retry_client_recovery(id: String) -> Result<clients::recovery::RecoveryAttempt, String> {
    tauri::async_runtime::spawn_blocking(move || {
        clients::recovery::retry_with_report(&id)
            .map_err(|error| clients::recovery::safe_action_error(&id, &error))
    })
    .await
    .map_err(|_| clients::recovery::worker_error())?
}
#[tauri::command]
async fn prepare_client_recovery_discard(
    id: String,
) -> Result<clients::recovery::DiscardConfirmation, String> {
    let worker_id = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        clients::recovery::prepare_discard(&id)
            .map_err(|error| clients::recovery::safe_discard_error(&id, &error))
    })
    .await
    .map_err(|_| clients::recovery::discard_worker_error(&worker_id))?
}
#[tauri::command]
async fn discard_client_recovery(id: String, manifest: String) -> Result<String, String> {
    let worker_id = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        clients::recovery::discard_confirmed(&id, &manifest)
            .map_err(|error| clients::recovery::safe_discard_error(&id, &error))
    })
    .await
    .map_err(|_| clients::recovery::discard_worker_error(&worker_id))?
}
#[tauri::command]
async fn refresh_client_recovery_notice(
    previous_id: String,
    client_id: String,
    backup_path: String,
) -> Result<clients::recovery::RecoveryListingUpdate, String> {
    tauri::async_runtime::spawn_blocking(move || {
        clients::recovery::refresh_notice(&previous_id, &client_id, &backup_path)
    })
    .await
    .map_err(|_| clients::recovery::worker_error())?
}
#[tauri::command]
async fn refresh_client_recovery_status() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(clients::recovery::refresh_status)
        .await
        .map_err(|_| clients::recovery::worker_error())?
}
#[tauri::command]
async fn dismiss_client_recovery(id: String, dismissed: bool) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        clients::recovery::dismiss(&id, dismissed)
            .map_err(|error| clients::recovery::safe_action_error(&id, &error))
    })
    .await
    .map_err(|_| clients::recovery::worker_error())?
}

/// Remove the Toolport gateway from a client.
///
/// Runs on the blocking pool for the same reason as [`install_gateway`]
/// (SBS-818): revoking a Shared HTTP bearer deletes it from the vault, which is
/// a synchronous Secret Service round trip on Linux.
#[tauri::command]
async fn uninstall_gateway(
    app: AppHandle,
    client_id: String,
) -> Result<clients::WriteOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        disconnect_client_in_app(state.inner(), &client_id, crate::secrets::delete_secret)
    })
    .await
    .map_err(|e| format!("uninstall task join failed: {e}"))?
}

/// The body of [`uninstall_gateway`]: the GTK shell's Disconnect
/// ([`crate::registry_controller::disconnect_client_asking_to_unlock`]) with this app's registry
/// writer, so the in-memory registry follows the write and a failed write rolls
/// the client config back. The vault delete is injected for tests.
fn disconnect_client_in_app(
    state: &RegistryState,
    client_id: &str,
    delete_vaulted_token: impl FnOnce(&str, &str) -> Result<(), String>,
) -> Result<clients::WriteOutcome, String> {
    crate::registry_controller::disconnect_client_with_unlock(
        client_id,
        |apply| {
            let (registry, ()) = write_registry(state, |registry| {
                apply(registry);
                Ok(())
            })?;
            Ok(registry)
        },
        || {
            delete_vaulted_token(
                crate::registry_controller::CLIENT_HTTP_VAULT_SERVER,
                client_id,
            )
        },
    )
    .map(|result| result.outcome)
}

#[tauri::command]
async fn data_removal_plan() -> Result<crate::purge::Plan, String> {
    off_main_thread(crate::purge::plan).await
}

#[tauri::command]
fn remove_toolport_data(
    app: AppHandle,
    report_path: String,
    confirmed: bool,
) -> Result<(), String> {
    if !confirmed {
        return Err("Data removal requires explicit confirmation".into());
    }
    crate::purge::launch_after_exit(std::path::Path::new(&report_path))?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn disconnect_all_clients() -> Result<Vec<clients::DisconnectResult>, String> {
    tauri::async_runtime::spawn_blocking(|| clients::disconnect_all(false))
        .await
        .map_err(|e| format!("disconnect task join failed: {e}"))?
}

/// 24 random bytes (192 bits) as hex, for a bearer token or a unique id.
fn random_hex() -> Result<String, String> {
    let mut buf = [0u8; 24];
    getrandom::getrandom(&mut buf).map_err(|e| format!("could not generate randomness: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AddedHttpClient {
    registry: Registry,
    /// The plaintext bearer token. Shown once; only its SHA-256 is stored.
    token: String,
}

/// Register an HTTP-bridge client: generate a bearer token, store its hash plus
/// the chosen scope, and return the plaintext token once. The client pastes the
/// token as its API key; the multi-tenant bridge resolves it to this profile per
/// request, so several HTTP clients on one bridge get different server sets.
#[tauri::command]
async fn add_http_client(
    app: AppHandle,
    label: String,
    profile: Option<String>,
) -> Result<AddedHttpClient, String> {
    on_registry(app, move |state| {
        let token = random_hex()?;
        let id = random_hex()?;
        let (reg, _) = write_registry(state, |reg| {
            reg.http_clients.push(registry::HttpClient {
                id,
                label: label.trim().to_string(),
                token_sha256: registry::sha256_hex(&token),
                profile: profile.unwrap_or_default().trim().to_string(),
                unknown_fields: Default::default(),
            });
            Ok(())
        })?;
        Ok(AddedHttpClient {
            registry: reg,
            token,
        })
    })
    .await
}

/// Remove a registered HTTP-bridge client (revokes its token). A managed
/// `client:` entry is refused, as in GTK: Disconnect on the Clients page removes
/// it together with that client's config.
#[tauri::command]
async fn remove_http_client(app: AppHandle, id: String) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            crate::registry_controller::apply_remove_http_client(reg, &id)
        })?;
        Ok(reg)
    })
    .await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MigrateResult {
    registry: Registry,
    /// How many of the client's servers were newly imported into Toolport.
    imported: usize,
    /// Names of the servers moved out of the client's config.
    moved: Vec<String>,
    tools: Vec<serde_json::Value>,
    outcome: clients::WriteOutcome,
    servers: Vec<crate::registry_controller::SetupServerResult>,
    backup_date: Option<u64>,
}

#[tauri::command]
async fn preview_client_setup(
    client_id: String,
    quiet: Option<bool>,
    profile: Option<String>,
) -> Result<crate::registry_controller::ClientSetupReview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // `quiet`: a Connect all step after the keyring stayed locked (see `connect_step`).
        crate::registry_controller::preview_step(
            &client_id,
            profile.as_deref(),
            quiet.unwrap_or(false),
        )
    })
    .await
    .map_err(|_| "Client review stopped".to_string())?
}

/// Whether a failed Connect all step left the keyring locked, so the rest of the run is
/// quiet. Never asks to unlock.
#[tauri::command]
async fn keyring_locked_after(error: String) -> bool {
    tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::keyring_locked_after(&error)
    })
    .await
    .unwrap_or(true)
}

/// The client settings a connect or reset adds to Toolport's entry, as the TOML
/// lines the confirmation lists. Empty when it adds none.
#[tauri::command]
async fn preview_gateway_settings(client_id: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        clients::codex_gateway_settings_for_connect(&client_id)
    })
    .await
    .map_err(|_| "Client review stopped".to_string())
}

/// Migrate a client to Toolport: import its directly-configured servers into the
/// registry, then rewrite the client's config to contain only the Toolport
/// gateway (optionally scoped to `profile`). The client is left managing nothing
/// directly - everything routes through Toolport. Backs the config up first.
///
/// Import directly configured servers and connect through the stdio adapter.
// Preserve the full reviewed import and connection request at the IPC boundary.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn migrate_client(
    state: State<'_, RegistryState>,
    client_id: String,
    profile: Option<String>,
    force: Option<bool>,
    selected: Vec<String>,
    revision: String,
    secret_choices: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, bool>>,
    >,
    credential_inputs: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    >,
    quiet: Option<bool>,
) -> Result<MigrateResult, String> {
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::connect_step(quiet.unwrap_or(false), || {
            crate::registry_controller::migrate_client_reviewed_inputs(
                &client_id,
                profile.as_deref(),
                force.unwrap_or(false),
                &selected,
                &revision,
                &secret_choices.unwrap_or_default(),
                &credential_inputs.unwrap_or_default(),
            )
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    let registry = reload_into_state(state.inner())?;
    let backup_date = outcome
        .result
        .outcome
        .backup
        .as_ref()
        .and_then(|path| {
            std::fs::metadata(path)
                .ok()?
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
        })
        .map(|duration| duration.as_secs());
    Ok(MigrateResult {
        registry,
        imported: outcome.imported,
        moved: outcome.moved,
        tools: outcome.tools,
        servers: outcome.servers,
        backup_date,
        outcome: outcome.result.outcome,
    })
}

#[tauri::command]
async fn set_secret_reference(
    app: AppHandle,
    server_id: String,
    key: String,
    reference: String,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        let (reg, ()) = write_registry(state.inner(), |reg| {
            crate::registry_controller::apply_secret_reference(reg, &server_id, &key, &reference)
        })?;
        crate::registry_controller::approve_own_reference(&reg, &server_id)?;
        Ok(reg)
    })
    .await
    .map_err(|_| "Reference task stopped".to_string())?
}
#[tauri::command]
async fn test_secret_reference(
    server_id: String,
    reference: String,
) -> Result<(), crate::secret_refs::ResolveError> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::test_secret_reference(&server_id, &reference)
    })
    .await
    .map_err(|_| crate::secret_refs::ResolveError {
        state: crate::secret_refs::ErrorState::Failed,
        message: "Reference test stopped".into(),
    })?
}
#[tauri::command]
fn secret_reference_providers() -> Vec<crate::secret_refs::Provider> {
    crate::secret_refs::PROVIDERS.to_vec()
}

/// Store a secret env value in the OS keychain and mark it on the server entry
/// (the value itself never enters the registry file).
#[tauri::command]
async fn set_secret(
    app: AppHandle,
    server_id: String,
    key: String,
    value: String,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        crate::registry_controller::set_server_secret_with(
            &server_id,
            &key,
            &value,
            |server_id, key| {
                let (registry, ()) = write_registry(state.inner(), |registry| {
                    crate::registry_controller::apply_secret_declaration(registry, server_id, key)
                })?;
                Ok(registry)
            },
        )
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

#[tauri::command]
async fn set_launch_secret(
    app: AppHandle,
    server_id: String,
    key: String,
    value: String,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        crate::registry_controller::set_launch_secret_with(
            &server_id,
            &key,
            &value,
            |server_id, key| {
                let (registry, ()) = write_registry(state.inner(), |registry| {
                    crate::registry_controller::apply_launch_secret_generation(
                        registry, server_id, key,
                    )
                })?;
                Ok(registry)
            },
        )
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

#[tauri::command]
async fn set_launch_input_value(
    app: AppHandle,
    server_id: String,
    key: String,
    value: Option<String>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (registry, ()) = write_registry(state, |registry| {
            crate::registry_controller::apply_launch_input_value(registry, &server_id, &key, value)
        })?;
        Ok(registry)
    })
    .await
}

/// Remove a secret from the keychain and drop the env var from the server entry.
#[tauri::command]
async fn delete_secret(app: AppHandle, server_id: String, key: String) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        crate::registry_controller::delete_server_secret_with(&server_id, &key, |server_id, key| {
            let (registry, ()) = write_registry(state.inner(), |registry| {
                crate::registry_controller::apply_secret_removal(registry, server_id, key)
            })?;
            Ok(registry)
        })
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

/// Did the user supply a new client secret, and what exactly should be stored?
///
/// Whitespace decides only whether the field was left blank ("keep the stored
/// one"). The value itself is stored VERBATIM: generated secrets are opaque, and
/// one that legitimately begins or ends with whitespace would otherwise be
/// silently altered, rejected by the token endpoint as `invalid_client`, and
/// impossible to correct through the UI since the field cannot be read back.
fn supplied_secret(input: Option<String>) -> Option<String> {
    input.filter(|s| !s.trim().is_empty())
}

/// Configure the headless OAuth client-credentials flow for an HTTP server
/// (SBS-524).
///
/// The secret goes to the keychain; only the non-secret client id, auth method
/// and scopes are written to the registry. Deliberately not routed through
/// [`set_secret`], which records an env var: this credential is not an env var,
/// and surfacing it as one would put it in the server's environment listing.
#[tauri::command]
async fn set_client_credentials(
    app: AppHandle,
    server_id: String,
    client_id: String,
    client_secret: Option<String>,
    token_endpoint_auth_method: Option<String>,
    scope: Option<String>,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        set_client_credentials_blocking(
            &state,
            server_id,
            client_id,
            client_secret,
            token_endpoint_auth_method,
            scope,
        )
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

fn set_client_credentials_blocking(
    state: &RegistryState,
    server_id: String,
    client_id: String,
    client_secret: Option<String>,
    token_endpoint_auth_method: Option<String>,
    scope: Option<String>,
) -> Result<Registry, String> {
    // The reset/registry/keychain ordering below is deliberate, and on the
    // blocking pool a concurrent `clear_client_credentials` can interleave with
    // it -- clearing the registry entry before this call's final keychain write,
    // which would strand a client secret with nothing pointing at it. Taken here
    // rather than in the command so a direct caller cannot skip it.
    let _mutation = crate::registry_controller::acquire_auth_lock(&server_id)?;
    let client_id = client_id.trim().to_string();
    if client_id.is_empty() {
        return Err("a client id is required for client-credentials auth".into());
    }
    // Trim at the boundary, not just in the UI. `ClientAuthMethod::parse` trims
    // before matching, so an untrimmed method would validate here and then be
    // persisted with the whitespace still on it; scope is sent to the token
    // endpoint verbatim, where padding can be rejected.
    let blank_to_none =
        |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let token_endpoint_auth_method = blank_to_none(token_endpoint_auth_method);
    let scope = blank_to_none(scope);
    // Reject an unknown method here rather than at connect time, so a typo is a
    // dialog error instead of a failed connection later.
    if let Some(method) = token_endpoint_auth_method.as_deref() {
        // Unusable as well as unrecognised. `private_key_jwt` parses but is not
        // implemented, so persisting it produces a server that fails closed at
        // every connect. Team import already refuses it; this is the same rule at
        // the other entry point.
        if !oauth::ClientAuthMethod::parse(method).is_some_and(|m| m.is_implemented()) {
            return Err(format!(
                "unsupported token endpoint auth method {method:?}; expected                  client_secret_basic or client_secret_post (private_key_jwt is                  not implemented yet, see SBS-599)"
            ));
        }
    }
    // Validate the id BEFORE touching the keychain. Writing first and erroring
    // afterwards would leave an orphaned secret with nothing referencing it and
    // no path to clean it up. The closure below re-checks under the lock, which
    // is what actually guarantees consistency; this is purely so the common
    // typo case cannot leave a credential behind.
    {
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !reg.servers.iter().any(|s| s.id == server_id) {
            return Err(format!("no server with id {server_id:?}"));
        }
    }
    // An empty secret means "keep the vaulted one", so editing scopes does not
    // require re-entering the credential. Resolve it here but do not write yet.
    let secret_to_store = supplied_secret(client_secret);
    if secret_to_store.is_none()
        && secrets::get_secret_result(&server_id, secrets::CLIENT_SECRET_KEY)?.is_none()
    {
        return Err("no client secret is stored for this server yet; enter one".into());
    }
    // Any config change invalidates a token minted under the old settings.
    remote::reset_client_credentials(&server_id)?;

    let (reg, _) = write_registry(state, |reg| {
        // Fail loudly on an unknown id. The keychain write above already happened,
        // so silently skipping the registry half would leave a stored secret with
        // no configuration pointing at it, and report success.
        let Some(server) = reg.servers.iter_mut().find(|s| s.id == server_id) else {
            return Err(format!("no server with id {server_id:?}"));
        };
        let mut existing = server.client_credentials.take().unwrap_or_default();
        // Preserve a newer build's fields, but never a credential smuggled in
        // through them -- e.g. a `clientSecret` hand-written into registry.json,
        // which saving here would otherwise re-persist and hand to team export.
        existing.strip_secret_fields();
        server.client_credentials = Some(registry::ClientCredentials {
            client_id: client_id.clone(),
            token_endpoint_auth_method: token_endpoint_auth_method.clone(),
            scope: scope.clone(),
            unknown_fields: existing.unknown_fields,
        });
        reg.secrets_generation = reg.secrets_generation.wrapping_add(1);
        Ok(())
    })?;
    // Secret LAST, so no earlier failure can leave one vaulted with nothing
    // referencing it and no way to reach it from the UI. If this write is the
    // thing that fails, the config exists without a secret, which surfaces at
    // connect as "no client secret is vaulted" and can simply be retried -- a
    // visible, recoverable state rather than an invisible orphan.
    if let Some(secret) = secret_to_store {
        secrets::set_secret(&server_id, secrets::CLIENT_SECRET_KEY, &secret)?;
    }
    Ok(reg)
}

/// Remove client-credentials auth from a server: the vaulted secret, the minted
/// access token, and the registry config.
#[tauri::command]
async fn clear_client_credentials(app: AppHandle, server_id: String) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        clear_client_credentials_blocking(&state, server_id)
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

fn clear_client_credentials_blocking(
    state: &RegistryState,
    server_id: String,
) -> Result<Registry, String> {
    // Paired with `set_client_credentials_blocking`: see the note there.
    let _mutation = crate::registry_controller::acquire_auth_lock(&server_id)?;
    // Reset first, so a failure here preserves the credential and the removal can
    // be retried.
    remote::reset_client_credentials(&server_id)?;
    // Then the config, and only then the secret. This is the OPPOSITE order to
    // `set_client_credentials`, deliberately: there, a stranded secret is one the
    // user still has in hand, so failing visibly is the better trade. Here the
    // secret may be unrecoverable -- it is never shown again and may have to be
    // re-issued by the authorization server -- so it must not be destroyed until
    // the config is durably gone. If the delete is what fails, the result is a
    // stale keychain entry with nothing pointing at it, and Remove can be run
    // again; that is strictly better than losing a credential the user cannot get
    // back.
    let (reg, _) = write_registry(state, |reg| {
        let Some(server) = reg.servers.iter_mut().find(|s| s.id == server_id) else {
            return Err(format!("no server with id {server_id:?}"));
        };
        server.client_credentials = None;
        reg.secrets_generation = reg.secrets_generation.wrapping_add(1);
        Ok(())
    })?;
    secrets::delete_secret(&server_id, secrets::CLIENT_SECRET_KEY)?;
    Ok(reg)
}

/// Whether a client secret is vaulted for this server, so the UI can show
/// "configured" without ever reading the value back.
#[tauri::command]
async fn has_client_secret(server_id: String) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        Ok(secrets::get_secret_result(&server_id, secrets::CLIENT_SECRET_KEY)?.is_some())
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

#[tauri::command]
fn release_activity_revision() {
    crate::observability_controller::release_activity_revision();
}

#[tauri::command]
async fn activity_health() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(crate::observability_controller::activity_health)
        .await
        .map_err(|error| format!("Activity health task failed: {error}"))
}

/// The most recent tool-call audit entries (newest first).
#[tauri::command]
async fn get_audit_log(limit: usize) -> Result<Vec<serde_json::Value>, String> {
    // Async, like every polled reader here: Activity invokes these every few
    // seconds, and as sync commands the file reads ran on the GTK main loop,
    // where a large log made window controls intermittently dead on Linux
    // (SBS-813). An unreadable log or a join failure must reject so Activity
    // can show error/retry instead of "No tool calls yet" (SBS-873).
    tauri::async_runtime::spawn_blocking(move || {
        audit::read_activity(limit).map_err(|e| format!("Couldn't read the activity log: {e}"))
    })
    .await
    .map_err(|e| format!("activity log task join failed: {e}"))?
}

/// Bounded lifecycle summaries for the Clients page, with no request content.
#[tauri::command]
async fn get_client_sessions(since_ms: Option<u64>) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        audit::recent_client_activity(64, since_ms)
            .map_err(|e| format!("Couldn't read client sessions: {e}"))
    })
    .await
    .map_err(|e| format!("client session task join failed: {e}"))?
}

/// Aggregate the full retained audit log into per-server call/error/latency stats for
/// the observability dashboard. Bounded by the log's byte cap, so totals are real.
#[tauri::command]
async fn audit_stats() -> Result<serde_json::Value, String> {
    // Rejects on the same unreadable log that makes `get_audit_log` reject. A
    // `null` here only hides the dashboard, which reads as "no data" rather
    // than "the read failed" (SBS-873).
    tauri::async_runtime::spawn_blocking(|| {
        audit::stats().map_err(|e| format!("Couldn't read the activity log: {e}"))
    })
    .await
    .map_err(|e| format!("activity stats task join failed: {e}"))?
}

/// Recent tool-definition integrity events (newest first): a previously-approved
/// tool whose definition changed (rug-pull signal) or a known server that added a
/// tool. Powers the in-app security notices.
#[tauri::command]
async fn get_security_events(limit: usize) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        integrity::review_events(limit).map_err(|e| format!("Couldn't read security events: {e}"))
    })
    .await
    .map_err(|e| format!("security events task join failed: {e}"))?
}

/// Whether Activity asks for tool-change reviews and whether Safety Off holds
/// nothing (`integrity::activity_safety`), the same answer GTK reads.
#[tauri::command]
async fn activity_safety() -> Result<integrity::ActivitySafety, String> {
    tauri::async_runtime::spawn_blocking(integrity::activity_safety)
        .await
        .map_err(|e| format!("activity safety task join failed: {e}"))
}

/// Most recent unresolved baseline warning for the current profile and policy.
#[tauri::command]
async fn get_baseline_notice() -> Result<Option<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(|| integrity::baseline_notice(&registry::load_resolved()?))
        .await
        .map_err(|error| format!("baseline notice task join failed: {error}"))?
}

/// Catalog exposure measurements plus legacy estimated token equivalents from
/// the local savings log. Byte fields are exact MCP payload measurements.
#[tauri::command]
async fn savings_summary() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        savings::try_summary().map_err(|error| format!("Couldn't read catalog telemetry: {error}"))
    })
    .await
    .map_err(|error| format!("catalog telemetry task join failed: {error}"))?
}

/// A shareable diagnostics blob for bug reports: Toolport version + OS, a
/// secrets-stripped registry summary, and the tail of the always-on gateway log.
/// Safe to paste into a public issue, secret values live in the OS keychain and
/// are never included; env vars are listed by key name only.
#[tauri::command]
async fn gather_diagnostics() -> String {
    tauri::async_runtime::spawn_blocking(gather_diagnostics_blocking)
        .await
        .unwrap_or_else(|e| format!("diagnostics task join failed: {e}"))
}

fn gather_diagnostics_blocking() -> String {
    crate::diagnostics_controller::gather()
}

/// Format the registry for a diagnostics bundle: settings, servers (on/off plus
/// launch target), and profiles. Secret-safe: env vars are listed by key name
/// only (with a `(secret)` marker), never their values.
#[cfg(test)]
fn registry_summary(reg: &Registry) -> String {
    crate::diagnostics_controller::registry_summary(reg)
}

#[cfg(test)]
fn safe_command_target(cmd: &str, args: &[String]) -> String {
    crate::diagnostics_controller::safe_command_target(cmd, args)
}

/// The last `n` lines of `text`, newline-terminated. Returns everything when the
/// text has fewer than `n` lines.
#[cfg(test)]
fn last_lines(text: &str, n: usize) -> String {
    crate::diagnostics_controller::last_lines(text, n)
}

/// Connect to each enabled server in the active profile and report health + tool
/// count. Emits a `server-probed` event per server the moment it finishes, so the
/// UI resolves each row independently instead of waiting for the slowest - a cold
/// `npx` install used to leave the whole grid "checking" for 30-60s. Still returns
/// the full batch for callers that want it. Issue #252.
///
/// The window's own checks (on load, after a change) never ask to unlock the
/// keyring: a server that keeps values in a locked one reports it locked.
/// `interactive` is a Refresh or Retry the user chose, which may ask.
#[tauri::command]
async fn probe_servers(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    interactive: Option<bool>,
) -> Result<Vec<ProbeResult>, String> {
    let interactive = interactive.unwrap_or(false);
    // Snapshot which servers to probe, then drop the lock before any I/O.
    let servers = {
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::server_runtime::enabled_servers(&reg)
    };
    // One worker thread per server. Each emits its result as soon as it's ready
    // (the UI listens for `server-probed`), then contributes to the returned batch.
    tauri::async_runtime::spawn_blocking(move || {
        let check = crate::server_runtime::KeyringCheck::default();
        let handles: Vec<_> = servers
            .iter()
            .cloned()
            .map(|s| {
                let app = app.clone();
                let check = check.clone();
                std::thread::spawn(move || {
                    let result = if interactive {
                        crate::server_runtime::probe_one_bounded(&s)
                    } else {
                        crate::server_runtime::probe_health_checked(&s, &check)
                    };
                    let _ = app.emit("server-probed", &result);
                    result
                })
            })
            .collect();
        let results: Vec<ProbeResult> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
        recheck_locked_servers(&app, &servers, &results);
        results
    })
    .await
    .map_err(|e| e.to_string())
}

/// Servers whose last check found the keyring locked, for
/// [`crate::server_runtime::recheck_locked_once_open`].
static LOCKED_SERVERS: Mutex<crate::server_runtime::LockedRecheck> =
    Mutex::new(crate::server_runtime::LockedRecheck::new());

/// A row shows "Keyring locked" until something checks it again, and the
/// keyring may only have been busy: check those rows again (never asking) on
/// the first poll that finds it open.
fn recheck_locked_servers(
    app: &tauri::AppHandle,
    servers: &[crate::registry::ServerEntry],
    results: &[ProbeResult],
) {
    let locked = servers
        .iter()
        .filter(|server| {
            results
                .iter()
                .any(|result| result.server_id == server.id && result.keyring_locked)
        })
        .cloned()
        .collect();
    let start = LOCKED_SERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(locked);
    if !start {
        return;
    }
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("toolport-locked-recheck".into())
        .spawn(move || {
            crate::server_runtime::recheck_locked_once_open(
                &LOCKED_SERVERS,
                crate::http_bridge::KEYRING_POLL,
                |result| {
                    let _ = app.emit("server-probed", result);
                },
            )
        });
    if spawned.is_err() {
        LOCKED_SERVERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopped();
    }
}

/// List the tools one server exposes (raw MCP tool objects: name, description,
/// inputSchema). Connects on demand and disconnects when the connection drops.
/// Powers the server detail Tools tab.
#[tauri::command]
async fn list_server_tools(
    _state: State<'_, RegistryState>,
    server_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || crate::playground::list_tools(&server_id))
        .await
        .map_err(|e| e.to_string())?
}

/// Invoke one tool on a server with the given arguments and return its raw MCP
/// result (`{ content, isError }`). Connects on demand and records the call in
/// the audit log, just like a call routed through the gateway.
#[tauri::command]
async fn call_tool(
    app: tauri::AppHandle,
    _state: State<'_, RegistryState>,
    server_id: String,
    tool: String,
    arguments: serde_json::Value,
    run_id: Option<String>,
) -> Result<serde_json::Value, String> {
    let run = crate::playground::ToolRun::new();
    if let Some(id) = &run_id {
        tool_runs().insert(id.clone(), run.clone());
    }
    let result = tauri::async_runtime::spawn_blocking({
        let run = run.clone();
        let run_id = run_id.clone();
        move || {
            crate::playground::call_tool_run(&server_id, &tool, arguments, &run, move |phase| {
                let Some(run_id) = &run_id else { return };
                let phase = match phase {
                    crate::playground::RunPhase::Starting => "starting",
                    crate::playground::RunPhase::Started => "started",
                };
                let _ = app.emit(
                    "tool-run-progress",
                    serde_json::json!({"runId": run_id, "phase": phase}),
                );
            })
        }
    })
    .await
    .map_err(|e| e.to_string());
    if let Some(id) = &run_id {
        tool_runs().remove(id);
    }
    result?
}

/// Runs the Tools tab can still cancel, by the id the frontend gave each one.
fn tool_runs(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<String, crate::playground::ToolRun>> {
    static RUNS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<String, crate::playground::ToolRun>>,
    > = std::sync::OnceLock::new();
    RUNS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Cancel a Tools tab Run, including one still waiting for its server to start.
#[tauri::command]
fn cancel_tool_call(run_id: String) {
    if let Some(run) = tool_runs().remove(&run_id) {
        run.cancel();
    }
}

/// List the resources a server advertises (uri, name, mimeType). Connects on
/// demand; empty if the server declares no resources capability. Powers the
/// server detail Resources panel.
#[tauri::command]
async fn list_server_resources(
    _state: State<'_, RegistryState>,
    server_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || crate::playground::list_resources(&server_id))
        .await
        .map_err(|e| e.to_string())?
}

/// List the prompts a server advertises (name, description, arguments). Connects
/// on demand; empty if the server declares no prompts capability. Powers the
/// server detail Prompts panel.
#[tauri::command]
async fn list_server_prompts(
    _state: State<'_, RegistryState>,
    server_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || crate::playground::list_prompts(&server_id))
        .await
        .map_err(|e| e.to_string())?
}

/// Read one resource by its uri and return the raw MCP result (`{ contents }`).
/// Connects on demand from server detail.
#[tauri::command]
async fn read_resource(
    _state: State<'_, RegistryState>,
    server_id: String,
    uri: String,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || crate::playground::read_resource(&server_id, &uri))
        .await
        .map_err(|e| e.to_string())?
}

/// Get one prompt by name with arguments, returning the raw MCP result
/// (`{ messages }`). Connects on demand from server detail.
#[tauri::command]
async fn get_prompt(
    _state: State<'_, RegistryState>,
    server_id: String,
    name: String,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::playground::get_prompt(&server_id, &name, arguments)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Enable or disable a single tool on a server. The gateway hides disabled
/// tools from `tools/list` and rejects calls to them; the change propagates live
/// via the registry watcher. Returns the updated registry.
#[tauri::command]
async fn set_tool_enabled(
    app: AppHandle,
    server_id: String,
    tool: String,
    enabled: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_tool_enabled(&server_id, &tool, enabled)
        })?;
        Ok(reg)
    })
    .await
}

/// Pin (or unpin) a tool as a lazy-discovery prerequisite: search always surfaces a
/// pinned tool with its full schema, regardless of the query's match score, so a
/// load-bearing tool is never hidden. Propagates live via the registry watcher.
#[tauri::command]
async fn set_tool_pinned(
    app: AppHandle,
    server_id: String,
    tool: String,
    pinned: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_tool_pinned(&server_id, &tool, pinned);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Set the member's safety level while preserving team policy.
#[tauri::command]
async fn set_safety_level(
    app: AppHandle,
    level: registry::SafetyLevel,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.validate_safety_level(level)?;
            reg.set_safety_level(level);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// The tool calls currently held awaiting a human decision (for the Pending Approvals UI).
/// Polled by the frontend; the `approval-pending` / `approval-resolved` events prompt a refresh.
#[tauri::command]
fn list_pending_approvals(
    broker: State<approval_broker::ApprovalBroker>,
) -> Vec<approval_broker::PendingView> {
    broker.list()
}

/// Approve or deny a held tool call by id. The parked gateway call then runs (approve) or is
/// refused (deny). `scope` (on approve) controls whether future calls to the same tool skip
/// the prompt: `once` (default, remember nothing), `session` (until the app restarts), or
/// `always` (persisted). `Err` if the id is unknown (already resolved or timed out).
#[tauri::command]
async fn decide_approval(
    app: AppHandle,
    id: String,
    approved: bool,
    scope: String,
) -> Result<(), String> {
    on_registry(app.clone(), move |state| {
        let broker = app.state::<approval_broker::ApprovalBroker>();
        let view = broker.decide(&id, approved)?;
        if approved && scope != "once" && view.url_elicitation.is_none() {
            // Persist only when we can bind the allow to the current definition
            // fingerprint. If it's unavailable (the tool is no longer resolvable),
            // the call itself already went through via `decide` above; we simply
            // can't remember it, so degrade to a one-time approval rather than
            // returning an error for a decision that already succeeded.
            if let Some(fp) = view.tool_fingerprint.as_deref() {
                let key = approval::fingerprint_allow_key(&view.server, &view.tool, fp);
                broker.add_session_allow(key.clone());
                if scope == "always" {
                    write_registry(state, |reg| {
                        reg.allow_tool(key);
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    })
    .await
}

/// A tool allowed to skip human approval, for the Settings "Allowed tools" list.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AllowedTool {
    key: String,
    server: String,
    tool: String,
    /// true = persisted ("always"); false = only for this app session.
    persistent: bool,
}

/// Tools currently allowed to skip human approval: persistent ("always allow") from the
/// registry, plus this session's temporary allows from the broker.
#[tauri::command]
fn list_allowed_tools(
    state: State<RegistryState>,
    broker: State<approval_broker::ApprovalBroker>,
) -> Vec<AllowedTool> {
    let persistent = {
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.human_approval_allow.clone()
    };
    // Only fingerprint-bound `server/tool/<fingerprint>` keys still auto-approve;
    // the broker ignores legacy broad `server/tool` entries, so they must not be
    // surfaced here as active allows (that would misreport an inert entry as live).
    let parse = |key: &str| -> Option<(String, String)> {
        let mut parts = key.splitn(3, '/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(s), Some(t), Some(_fp)) => Some((s.to_string(), t.to_string())),
            _ => None,
        }
    };
    let mut out: Vec<AllowedTool> = persistent
        .iter()
        .filter_map(|k| {
            let (server, tool) = parse(k)?;
            Some(AllowedTool {
                key: k.clone(),
                server,
                tool,
                persistent: true,
            })
        })
        .collect();
    for k in broker.session_allowed() {
        if !persistent.contains(&k) {
            if let Some((server, tool)) = parse(&k) {
                out.push(AllowedTool {
                    key: k,
                    server,
                    tool,
                    persistent: false,
                });
            }
        }
    }
    out
}

/// Revoke an allowed tool (re-require approval): drop it from both the persistent registry
/// list and this session's allowlist.
#[tauri::command]
async fn revoke_allowed_tool(app: AppHandle, key: String) -> Result<(), String> {
    on_registry(app.clone(), move |state| {
        write_registry(state, |reg| {
            reg.revoke_tool(&key);
            Ok(())
        })?;
        app.state::<approval_broker::ApprovalBroker>()
            .remove_session_allow(&key);
        Ok(())
    })
    .await
}

/// Set (or clear) a per-tool exposure override, keyed by `(server, original tool)`: rename
/// the tool and/or replace its description as clients see it (the latter locally neutralizes
/// a poisoned description). Empty/blank name and description clears the override. The call
/// still routes to the original downstream tool; gateways pick up the change via the registry
/// watcher.
#[tauri::command]
async fn set_tool_override(
    app: AppHandle,
    server: String,
    tool: String,
    name: Option<String>,
    description: Option<String>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let norm = |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (reg, _) = write_registry(state, |reg| {
            reg.set_tool_override(
                server,
                tool,
                registry::ToolOverride {
                    name: norm(name),
                    description: norm(description),
                    unknown_fields: Default::default(),
                },
            );
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Remove a tool's exposure override, restoring the server's own name and description.
#[tauri::command]
async fn clear_tool_override(
    app: AppHandle,
    server: String,
    tool: String,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.clear_tool_override(&server, &tool);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Toggle live request/response inspection. When enabled, the gateway captures each
/// tool call's args + result into a small, separate, ephemeral local ring
/// (`inspect.jsonl`, last 50 calls, each body size-capped) that the Activity view can
/// show. Off by default; the governance audit log is never touched by this. Turning
/// it off in the UI should also clear the ring (see `clear_inspect_log`).
#[tauri::command]
async fn set_live_inspect(app: AppHandle, enabled: bool) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_live_inspect(enabled);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// The most recent live-inspection captures (newest first): each tool call's args and
/// result, only present while live inspection has been on. Empty when off/unused.
#[tauri::command]
async fn get_inspect_log(limit: usize) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        inspect::read_recent(limit).map_err(|e| format!("Couldn't read the inspector log: {e}"))
    })
    .await
    .map_err(|e| format!("inspector log task join failed: {e}"))?
}

/// Clear the live-inspection ring (delete `inspect.jsonl`), so no captured args/results
/// linger. Called when the user turns live inspection off. Surfaces a real removal
/// failure so the UI never confirms a delete that did not happen.
#[tauri::command]
async fn clear_inspect_log() -> Result<(), String> {
    off_main_thread(move || {
        inspect::try_clear().map_err(|e| format!("Couldn't clear the inspector log: {e}"))
    })
    .await
}

/// Recent lazy-discovery search traces (newest first): what the model searched for,
/// which tools matched, and exact UTF-8 response content bytes when measured.
/// Older token fields are schema-only estimates. Empty when
/// nothing has searched yet.
#[tauri::command]
async fn get_search_traces(limit: usize) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        searchtrace::read_recent(limit).map_err(|e| format!("Couldn't read search traces: {e}"))
    })
    .await
    .map_err(|e| format!("search traces task join failed: {e}"))?
}

/// Clear all retained local activity in one confirmed action: the audit log, discovery
/// search traces, live-inspection captures, and the savings tally (including its
/// carry-forward total). Each is a local, irreversible delete; the logs re-create
/// themselves on the next event. Backs the Activity view's "Clear retained activity".
///
/// Attempts every log even if one fails (so a single locked file doesn't leave the
/// rest un-cleared), then reports exactly which could not be removed. Never confirms a
/// delete that did not happen: a leftover sensitive log must not read as "cleared".
#[tauri::command]
async fn clear_activity_logs() -> Result<(), String> {
    off_main_thread(crate::observability_controller::clear_activity_logs).await
}

use crate::integrity::ToolIdentity;

/// The capability-provenance table: every pinned tool's identity for the active
/// newest-changed first. Aggregates pins across all profiles, because the gateway keys
/// pins by the CONDUIT_PROFILE it ran under (often None -> tool-pins.json), which need
/// not equal the app's active profile. Empty until the gateway has pinned a baseline.
#[tauri::command]
async fn list_tool_identities(app: AppHandle) -> Result<Vec<ToolIdentity>, String> {
    on_registry(app, move |state| {
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        integrity::tool_identities(&reg.servers, &reg.profiles)
    })
    .await
}

/// Toggle PII pseudonymization of tool results (SBS-346).
#[tauri::command]
async fn set_pii_redaction(app: AppHandle, on: bool) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.pii_redaction = on;
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Tools currently quarantined (blocked after a high-risk drift), across all profiles.
///
/// Also fires an OS notification when a **new** entry appears after the first baseline
/// poll (SOU-305 option 1). Quarantine is decided in the gateway process; the app only
/// learns by polling, so this is the cheapest "notify when it happens while the app is
/// running" path. First call only seeds the seen-set so restarting the app with an
/// already-quarantined tool does not re-notify.
#[tauri::command]
async fn list_quarantined(app: AppHandle) -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let list = integrity::all_quarantined_summaries()?;
        notify_new_quarantines(&app, &list);
        Ok(list)
    })
    .await
    .map_err(|e| format!("quarantine read task join failed: {e}"))?
}

#[tauri::command]
async fn get_quarantine_definition(
    profile: String,
    tool: String,
    expected_record_id: String,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        integrity::quarantine_definition(
            (!profile.is_empty()).then_some(profile.as_str()),
            &tool,
            &expected_record_id,
        )
    })
    .await
    .map_err(|e| format!("definition read task join failed: {e}"))?
}

/// Keys of quarantine entries we have already observed this process. `None` = not
/// baselined yet (first poll seeds without notifying).
static QUARANTINE_SEEN: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn notify_new_quarantines(app: &AppHandle, list: &[serde_json::Value]) {
    let keys: std::collections::HashSet<String> =
        list.iter().map(integrity::quarantine_entry_key).collect();
    let mut guard = QUARANTINE_SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_mut() {
        None => {
            // First poll: baseline only.
            *guard = Some(keys);
        }
        Some(seen) => {
            let newcomers: Vec<&serde_json::Value> = list
                .iter()
                .filter(|rec| !seen.contains(&integrity::quarantine_entry_key(rec)))
                .collect();
            if !newcomers.is_empty() {
                let (title, body) = integrity::quarantine_notification(&newcomers);
                let _ = app.notification().builder().title(title).body(body).show();
                if let Some(win) = app.get_webview_window("main") {
                    let _ =
                        win.request_user_attention(Some(tauri::UserAttentionType::Informational));
                }
            }
            *seen = keys;
        }
    }
}

/// Re-approve a quarantined tool so the gateway re-exposes it. Re-saving the registry
/// nudges the gateway (which watches it) to rebuild and re-read the smaller set.
#[tauri::command]
async fn release_quarantine(
    app: AppHandle,
    profile: String,
    tool: String,
    expected_fingerprint: Option<String>,
    expected_record_id: Option<String>,
) -> Result<(), String> {
    on_registry(app, move |state| {
        let prof = if profile.is_empty() {
            None
        } else {
            Some(profile.as_str())
        };
        if let Some(expected) = expected_record_id {
            integrity::release_record(prof, &tool, &expected)?;
        } else if let Some(expected) = expected_fingerprint {
            integrity::release_definition(prof, &tool, &expected)?;
        } else {
            crate::registry_controller::release_quarantine(prof, &tool)?;
        }
        // The quarantine release lives in the separate tool-pins file; the former blind re-save
        // here was only a gateway mtime-nudge (which the no-op guard usually swallowed anyway)
        // and it could revert a concurrent gateway/team write (SOU-23). Refresh the cache
        // instead of blind-writing the possibly-stale snapshot.
        reload_into_state(state)?;
        Ok(())
    })
    .await
}

/// Re-approve every quarantined tool for a profile in one action.
///
/// A lost integrity baseline blocks the whole catalog at once, which on a real
/// install is thousands of tools. Recovering through `release_quarantine` means one
/// IPC round trip, one cross-process lock and two store writes per tool, so the
/// only recovery the UI offered did not finish in practice. `integrity::release_all`
/// does the same repair with a single pass. Tools whose captured definition could
/// not be read stay blocked and come back in `skipped`, so this can never expose a
/// tool without re-establishing its baseline.
#[tauri::command]
async fn release_all_quarantine(
    app: AppHandle,
    profile: String,
    expected_records: Option<std::collections::BTreeMap<String, String>>,
) -> Result<integrity::ReleaseAllOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RegistryState>();
        let prof = if profile.is_empty() {
            None
        } else {
            Some(profile.as_str())
        };
        let outcome = match expected_records {
            Some(expected) => integrity::release_all_records(prof, &expected),
            None => integrity::release_all(prof),
        }
        .map_err(|e| format!("Could not re-approve the blocked tools: {e}"))?;
        // Same reasoning as `release_quarantine`: refresh the cache rather than
        // blind-writing a possibly stale snapshot over a concurrent gateway write.
        reload_into_state(state.inner())?;
        Ok(outcome)
    })
    .await
    .map_err(|e| format!("re-approval task join failed: {e}"))?
}

/// Set lazy discovery globally. The gateway reads this from the registry, so it
/// takes effect for every client (including ones that don't forward env vars).
/// Clients pick it up the next time they (re)spawn the gateway.
#[tauri::command]
async fn set_lazy_discovery(app: AppHandle, lazy: bool) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_lazy_discovery(lazy);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Enable or disable server-side "code mode" (the `toolport_run_script` meta-tool). The
/// gateway reads this from the registry and refreshes it live on the next watcher tick, so
/// it applies to every client without forwarding an env var. On by default (SOU-397);
/// pass `enabled: false` as the kill switch.
#[tauri::command]
async fn set_code_mode(app: AppHandle, enabled: bool) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_code_mode(enabled);
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Set (or clear) a client's discovery-mode override. `mode` is `"full" | "lazy" |
/// "grouped"`; `None` (or "inherit"/unknown) clears it so the client inherits the global
/// mode. The gateway resolves this live via `CONDUIT_CLIENT_ID`, so the change applies
/// without reinstalling the client.
#[tauri::command]
async fn set_client_discovery(
    app: AppHandle,
    client_id: String,
    mode: Option<String>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.set_client_discovery(&client_id, mode.as_deref());
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Flush the in-memory registry to disk so the teams module (which reads the registry
/// file) operates on the current state, then refresh the in-memory state from disk
/// after the team operation merged into it.
/// Load-modify-save the registry under the cross-process lock (mutating a FRESH on-disk
/// copy), then sync the in-memory cache to the persisted result. The in-process mutex is
/// held across the whole op so app threads serialize on it before the file lock; together
/// with `registry::update` this stops any app command from reverting a concurrent gateway
/// or team-sync write (SOU-23). Returns the new registry and `f`'s value.
fn write_registry<T>(
    state: &RegistryState,
    f: impl FnOnce(&mut Registry) -> Result<T, String>,
) -> Result<(Registry, T), String> {
    #[cfg(test)]
    if FAIL_NEXT_REGISTRY_WRITE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return Err("injected registry write failure".into());
    }
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (reg, out) = registry::update(f)?;
    *guard = reg.clone();
    bump_registry_generation();
    Ok((reg, out))
}

/// Process-global test hook that fails the next [`write_registry`]. Tests that
/// set it must hold [`REVOKE_HOOK_LOCK`] so a leftover flag cannot leak into
/// another case. The vault delete needs no hook: it is injected instead, via
/// [`disconnect_client_in_app`].
#[cfg(test)]
static FAIL_NEXT_REGISTRY_WRITE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static REVOKE_HOOK_LOCK: Mutex<()> = Mutex::new(());

/// Bumped every time the in-memory registry cache is replaced, while the
/// `RegistryState` mutex is held.
///
/// Exists so the disk watcher can tell "nothing changed the cache while I was
/// reading the file" from "something did" (SOU-329). A module-level counter rather
/// than another piece of managed state because the registry is already a
/// process-wide singleton and threading a second handle through ~70 command call
/// sites would be a lot of churn for one comparison.
///
/// Every *write* happens under the `RegistryState` mutex, which is what makes the
/// comparison meaningful. Reads are not all locked: the pre-load sample is taken
/// deliberately outside it, since taking the lock there would reintroduce the very
/// hold-across-IO this design avoids. Only the comparison at publish time is locked,
/// and that is the one that has to be exact.
///
/// `SeqCst` is stronger than this strictly needs - a stale unlocked sample can only
/// cause a false mismatch, which drops a load rather than clobbers one, so `Relaxed`
/// would also be correct. It is kept because that argument is a subtlety a later edit
/// could quietly invalidate, and the counter is touched once per registry write and
/// once per 1500 ms watcher tick, so the ordering costs nothing measurable.
static REGISTRY_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn registry_generation() -> u64 {
    REGISTRY_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

fn bump_registry_generation() {
    REGISTRY_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Refresh the in-memory cache from disk. Formerly `flush_to_disk`, which PUSHED the
/// in-memory snapshot to disk; that blind write could revert a concurrent gateway/team
/// change (SOU-23), and it is now unnecessary because every mutation persists immediately
/// via `write_registry`, so the in-memory copy never holds unsaved changes. Pulling instead
/// keeps the cache current for the team flows without ever clobbering the file.
fn refresh_from_disk(state: &RegistryState) -> Result<(), String> {
    reload_into_state(state).map(|_| ())
}

/// Pull the registry from disk into the cache.
///
/// Guarded exactly like the watcher, and for the same reason: the disk load happens
/// before the mutex is taken, so a `write_registry` that persists and caches B in
/// that window would otherwise be overwritten here by the earlier A. This is the
/// same defect as SOU-329 in a second function, reachable through `refresh_from_disk`
/// and the team-sync paths rather than through the file watcher.
///
/// On a lost race the caller gets the cached registry, which is the newer of the
/// two, so the return value is always the authoritative current state.
fn reload_into_state(state: &RegistryState) -> Result<Registry, String> {
    reload_with(state, registry::load)
}

/// The body of [`reload_into_state`], with the disk read left as a parameter.
///
/// Split out purely so a test can drive the real sample -> load -> publish -> fall back
/// sequence: `registry::load` reads the user's actual registry file, so a test calling
/// `reload_into_state` could neither choose what comes back nor land a competing write
/// inside the window. Passing the load in lets the test do both, by performing the racing
/// write from inside the closure - which is exactly where the real race happens.
///
/// This is the only body; `reload_into_state` is a one-line delegation. Inlining a disk
/// load back into it would mean deleting that delegation, which is the visible edit this
/// arrangement is meant to force.
fn reload_with(
    state: &RegistryState,
    load: impl FnOnce() -> Result<Registry, String>,
) -> Result<Registry, String> {
    let sampled = registry_generation();
    let fresh = load()?;
    if publish_if_unchanged(state, sampled, &fresh) {
        return Ok(fresh);
    }
    // Lost the race: the cache holds the newer value, so return that rather than
    // handing the caller the disk read we just declined to publish.
    let guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(guard.clone())
}

/// Publish a registry read from disk, unless the cache moved underneath the read.
///
/// Shared by the file watcher and by [`reload_into_state`]: both read the file
/// outside the mutex and then publish under it, so both have the same window and
/// must not have two copies of the guard that could drift apart.
///
/// The watcher reads the file outside the mutex (loading it under the lock would
/// hold the registry across file IO on every change). That leaves a window: the
/// watcher samples disk state A, a command writes B to both disk and cache, and the
/// watcher then assigns its stale A over B and emits `registry-changed` with A. The
/// UI shows the reverted state and the cache disagrees with the file until something
/// else touches it.
///
/// `sampled` is the generation read *before* the load. Any in-memory write in the
/// meantime bumps it, so a mismatch means the cache is now fresher than what we
/// read, and the load is dropped. Nothing is lost: that write persisted to disk
/// too, so its own mtime change brings the watcher back with the newer content on
/// the next tick.
///
/// Returns whether the value was applied, so the caller only emits on a real change.
fn publish_if_unchanged(state: &RegistryState, sampled: u64, fresh: &Registry) -> bool {
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if registry_generation() != sampled {
        return false;
    }
    *guard = fresh.clone();
    bump_registry_generation();
    true
}

/// Result of a connect (or a pending-join poll). `status` is "connected" (joined; `registry`
/// is the fresh merged state), "pending" (an approval-gated link — poll `request_token` via
/// `team_join_poll`), "denied", or "unknown". The frontend switches on `status`.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TeamConnectResult {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry: Option<Registry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_token: Option<String>,
}

/// Join a Toolport Teams server with an invite or join-link code. A normal code vaults the
/// member token in the OS keychain, pulls the team's server set, and merges it into the local
/// registry non-destructively. An approval-gated link instead returns `status: "pending"` with
/// a `request_token` the frontend polls (nothing is stored locally until an admin approves).
#[tauri::command]
async fn team_connect(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    server_url: String,
    invite_code: String,
    member_name: Option<String>,
) -> Result<TeamConnectResult, String> {
    refresh_from_disk(state.inner())?;
    // Same reason as team_sync: a synchronous command runs on Tauri's main (UI) thread, and
    // teams::connect does a blocking network join + first config pull. Run it off-thread so
    // clicking "Connect" to join a team doesn't freeze the whole app until the join returns.
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        teams::connect(&server_url, &invite_code, member_name.as_deref())
    })
    .await
    .map_err(|e| format!("connect task join failed: {e}"))??;
    match outcome {
        teams::ConnectOutcome::Connected(review) => {
            let fresh = reload_into_state(state.inner())?;
            nudge_gateway(state.inner());
            // Team config adds local/stdio + LAN servers OFF (the member reviews + enables them)
            // and refuses link-local/metadata URLs. Surface both so the state is never a mystery.
            emit_team_review(&app, review);
            Ok(TeamConnectResult {
                status: "connected",
                registry: Some(fresh),
                request_token: None,
            })
        }
        teams::ConnectOutcome::Pending { request_token } => Ok(TeamConnectResult {
            status: "pending",
            registry: None,
            request_token: Some(request_token),
        }),
    }
}

/// Poll a pending, approval-gated join. The frontend calls this on an interval after
/// `team_connect` returned `status: "pending"`, handing back the `request_token` (and the same
/// `member_name`). On approval it finalizes exactly like a direct connect and returns the fresh
/// registry; otherwise it reports still-pending, denied, or unknown (expired/invalid).
#[tauri::command]
async fn team_join_poll(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    server_url: String,
    request_token: String,
    member_name: Option<String>,
) -> Result<TeamConnectResult, String> {
    let poll = tauri::async_runtime::spawn_blocking(move || {
        teams::poll_join(&server_url, &request_token, member_name.as_deref())
    })
    .await
    .map_err(|e| format!("poll task join failed: {e}"))??;
    match poll {
        teams::JoinPoll::Connected(review) => {
            let fresh = reload_into_state(state.inner())?;
            nudge_gateway(state.inner());
            emit_team_review(&app, review);
            Ok(TeamConnectResult {
                status: "connected",
                registry: Some(fresh),
                request_token: None,
            })
        }
        teams::JoinPoll::Pending => Ok(TeamConnectResult {
            status: "pending",
            registry: None,
            request_token: None,
        }),
        teams::JoinPoll::Denied => Ok(TeamConnectResult {
            status: "denied",
            registry: None,
            request_token: None,
        }),
        teams::JoinPoll::Unknown => Ok(TeamConnectResult {
            status: "unknown",
            registry: None,
            request_token: None,
        }),
    }
}

/// Pull the latest team config and re-merge it. A no-op when nothing changed.
///
/// `async` + `spawn_blocking` is load-bearing, not stylistic: a synchronous Tauri command
/// runs on the main (UI) thread, and the config pull is a blocking network call. The
/// long-poll variant below blocks for up to 30s per cycle, and the member's background loop
/// re-invokes it continuously, so as a sync command it froze the whole app ("Not Responding")
/// for anyone connected to a team and starved every other command (probe_servers, etc.).
/// Running the blocking pull on a worker thread keeps the event loop free.
#[tauri::command]
async fn team_sync(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
) -> Result<Registry, String> {
    refresh_from_disk(state.inner())?;
    let result = tauri::async_runtime::spawn_blocking(teams::sync_now)
        .await
        .map_err(|e| format!("sync task join failed: {e}"))??;
    finish_sync(&app, state.inner(), result)
}

/// Long-polling sync for the member's background loop: the config pull parks on the server
/// for up to `wait_secs` (clamped) and returns the instant the team config view changes, so
/// a dashboard policy edit enforces in ~1s instead of at the next interval. Otherwise
/// identical to [`team_sync`]; retained for explicit callers. The native lifecycle owns background polling. See [`team_sync`] for
/// why the blocking pull must run off the main thread.
#[tauri::command]
async fn team_sync_wait(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    wait_secs: u64,
) -> Result<Registry, String> {
    refresh_from_disk(state.inner())?;
    let wait = wait_secs.min(30);
    let result = tauri::async_runtime::spawn_blocking(move || teams::sync_wait(wait))
        .await
        .map_err(|e| format!("sync task join failed: {e}"))??;
    finish_sync(&app, state.inner(), result)
}

/// Owns required Teams work for the application's lifetime, including hidden/tray
/// and straight-to-tray launches. No webview timers or visibility signal participates.
struct TeamLifecycleStop(std::sync::Arc<std::sync::atomic::AtomicBool>);
fn start_team_lifecycle(app: &tauri::AppHandle) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    app.manage(TeamLifecycleStop(stop.clone()));
    let handle = app.clone();
    std::thread::spawn(move || {
        let mut failures = 0u32;
        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            let connected = registry::load().map(|r| r.team.is_some());
            let delay = match connected {
                Ok(false) => {
                    failures = 0;
                    3
                }
                Ok(true) => match teams::background_sync(25) {
                    // The keyring is locked: no prompt, no error, the next tick tries again.
                    None => 5,
                    Some(result) => {
                        let _ = handle.emit("team-sync-status", crate::team_sync_status::current());
                        match result {
                            Ok(result) => {
                                failures = 0;
                                if stop.load(std::sync::atomic::Ordering::Acquire) {
                                    break;
                                }
                                let state = handle.state::<RegistryState>();
                                match finish_sync(&handle, state.inner(), result) {
                                    Ok(fresh) => {
                                        let _ = handle.emit("team-sync-registry", &fresh);
                                    }
                                    Err(error) => {
                                        let _ = handle.emit("team-sync-error", &error);
                                    }
                                }
                                teams::retry_delay_seconds(0)
                            }
                            Err(error) => {
                                failures = failures.saturating_add(1);
                                let _ = handle.emit("team-sync-error", &error);
                                if let Ok(fresh) = registry::load() {
                                    let _ = handle.emit("team-sync-registry", &fresh);
                                }
                                registry::load()
                                    .map(|r| teams::sync_retry_seconds(&r, failures))
                                    .unwrap_or_else(|_| teams::retry_delay_seconds(failures))
                            }
                        }
                    }
                },
                Err(error) => {
                    failures = failures.saturating_add(1);
                    eprintln!("Toolport: Teams registry unavailable: {error}");
                    teams::retry_delay_seconds(failures)
                }
            };
            for _ in 0..delay {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    });
}

/// Apply a sync result to the shared registry state and tell the UI what happened. Shared by
/// the immediate ([`team_sync`]) and long-polling ([`team_sync_wait`]) commands.
fn finish_sync(
    app: &tauri::AppHandle,
    state: &RegistryState,
    result: teams::SyncResult,
) -> Result<Registry, String> {
    match result {
        teams::SyncResult::Removed => {
            // The member was removed; sync already cleared the local team. Reload so the UI
            // drops the team, and tell it why so it can surface a notice rather than the raw
            // error the config pull used to throw.
            let fresh = reload_into_state(state)?;
            nudge_gateway(state);
            let _ = app.emit("team-removed", serde_json::json!({}));
            Ok(fresh)
        }
        teams::SyncResult::Ok { applied, .. } => {
            let outcome = applied.map(|(_, o)| o).unwrap_or_default();
            let fresh = reload_into_state(state)?;
            nudge_gateway(state);
            emit_team_review(app, outcome);
            Ok(fresh)
        }
    }
}

/// Tell the UI how a team config landed: how many servers need the member's review (they
/// run a local command or hit a LAN URL, so they're added OFF) and how many were blocked
/// outright (link-local / cloud-metadata URLs). Only fires when there's something to say.
fn emit_team_review(app: &tauri::AppHandle, outcome: teams::MergeOutcome) {
    if outcome.review > 0 || outcome.blocked > 0 {
        let _ = app.emit(
            "team-servers-review",
            serde_json::json!({ "review": outcome.review, "blocked": outcome.blocked }),
        );
    }
}

/// Member-facing Team Instructions status (spec W4): the org content on this machine, its
/// version, and each installed client's on-disk state. `None` when the team has no active
/// instructions. Read-only. Async + `spawn_blocking` because it scans every installed client's
/// rules file, which must not run on the UI thread.
#[tauri::command]
async fn team_instructions_status() -> Option<teams::InstructionsStatusView> {
    tauri::async_runtime::spawn_blocking(teams::instructions_status)
        .await
        .ok()
        .flatten()
}

/// Skills and rules each installed client loads, with their effective on/off state. Read-only.
/// Scans home folders and client settings, so it runs off the UI thread.
#[tauri::command]
async fn skills_inventory(project: Option<String>) -> Result<crate::skills::Inventory, String> {
    tauri::async_runtime::spawn_blocking(move || crate::skills::inventory(project.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Turn one skill on, off, or name-only in one client through that client's own setting.
#[tauri::command]
async fn set_skill_state(
    agent: String,
    key: String,
    state: crate::skills::Wanted,
    project: Option<String>,
) -> Result<crate::skills::Inventory, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::set_skill_state(&agent, &key, state, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Apply the automatic fix for one "Needs a look" item.
#[tauri::command]
async fn fix_skill_issue(
    issue: String,
    fingerprint: String,
    project: Option<String>,
) -> Result<crate::skills::Inventory, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::fix_issue(&issue, &fingerprint, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open a skill or rules file in the default app, or reveal its folder. Only paths from a fresh
/// inventory are accepted.
#[tauri::command]
async fn open_skill_path(
    path: String,
    reveal: bool,
    project: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::open_path(&path, reveal, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open a skill or rules file in `app` and keep using that app for these files.
#[tauri::command]
async fn open_skill_path_with(
    path: String,
    app: String,
    project: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::open_path_with(&path, &app, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Apps that can open a file like `path`, for the Open button's menu.
#[tauri::command]
async fn skill_open_apps(path: String) -> Vec<crate::skills::OpenApp> {
    tauri::async_runtime::spawn_blocking(move || crate::skills::open_apps(&path))
        .await
        .unwrap_or_default()
}

/// Move a skill to the trash and remove the links that reach it.
#[tauri::command]
async fn remove_skill(
    key: String,
    project: Option<String>,
) -> Result<crate::skills::Removed, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::remove_skill(&key, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Hide a "Needs a look" item until it changes, or show it again.
#[tauri::command]
async fn dismiss_skill_issue(
    fingerprint: String,
    dismissed: bool,
    project: Option<String>,
) -> Result<crate::skills::Inventory, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::skills::dismiss_issue(&fingerprint, dismissed, project.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn team_sync_status() -> crate::team_sync_status::SyncStatus {
    tauri::async_runtime::spawn_blocking(crate::team_sync_status::current)
        .await
        .unwrap_or_default()
}

// --- Agent hook sensor (SBS-822), retired -------------------------------------
//
// 2.0 removed the sensor. `hooks::cleanup_on_startup` (called on the launch thread
// below) does the one-time removal of entries an earlier release installed; no IPC
// command remains.

/// Leave the team: remove its merged servers, clear the connection and the token.
#[tauri::command]
async fn personal_sync_local_only(
    app: AppHandle,
    server_id: String,
    local_only: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        crate::personal_sync::set_local_only(&server_id, local_only)?;
        reload_into_state(state)
    })
    .await
}
/// Pair this machine again with its own account after its sign-in went missing.
#[tauri::command]
fn reconnect_sync(app: AppHandle) -> Result<(), String> {
    let reg = registry::load()?;
    let team = reg.team.ok_or("This machine is not signed in to sync")?;
    deliver_team_pair(&app, team.server_url, team.team_id);
    Ok(())
}
#[tauri::command]
async fn personal_sync_portable(
    app: AppHandle,
    server_id: String,
    kind: String,
    key: String,
    enabled: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        crate::personal_sync::set_portable(&server_id, &kind, &key, enabled)?;
        reload_into_state(state)
    })
    .await
}
#[derive(serde::Deserialize)]
struct PortableMark {
    kind: String,
    key: String,
    enabled: bool,
}
/// All of a server's portable marks in one registry write, so a failure saves none.
#[tauri::command]
async fn personal_sync_portable_many(
    app: AppHandle,
    server_id: String,
    marks: Vec<PortableMark>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let marks: Vec<_> = marks
            .into_iter()
            .map(|m| (m.kind, m.key, m.enabled))
            .collect();
        crate::personal_sync::set_portable_many(&server_id, &marks)?;
        reload_into_state(state)
    })
    .await
}
#[tauri::command]
async fn personal_sync_new_servers_local_only(
    app: AppHandle,
    local_only: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        crate::personal_sync::set_new_servers_local_only(local_only)?;
        reload_into_state(state)
    })
    .await
}
#[tauri::command]
async fn personal_sync_finish_selection(app: AppHandle) -> Result<Registry, String> {
    on_registry(app, move |state| {
        crate::personal_sync::finish_local_selection()?;
        reload_into_state(state)
    })
    .await
}

#[tauri::command]
async fn personal_sync_resolve_conflict(
    app: AppHandle,
    id: String,
    expected: String,
    keep_mine: bool,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        crate::personal_sync::resolve_conflict(&id, &expected, keep_mine)?;
        reload_into_state(state)
    })
    .await
}

#[tauri::command]
async fn team_account_link() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(teams::account_link)
        .await
        .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TeamDisconnected {
    registry: Registry,
    /// The team is gone, but something was left behind (its keychain token).
    warning: Option<String>,
}

/// Leaving cleans rules files and the keychain, so it runs off the main thread.
#[tauri::command]
async fn team_disconnect(state: State<'_, RegistryState>) -> Result<TeamDisconnected, String> {
    refresh_from_disk(state.inner())?;
    let warning = tauri::async_runtime::spawn_blocking(teams::disconnect)
        .await
        .map_err(|e| e.to_string())??;
    let registry = reload_into_state(state.inner())?;
    nudge_gateway(state.inner());
    Ok(TeamDisconnected { registry, warning })
}

#[tauri::command]
async fn team_use_managed(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    server_id: String,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || teams::use_managed_server(&server_id))
        .await
        .map_err(|e| e.to_string())??;
    let fresh = reload_into_state(state.inner())?;
    let _ = app.emit("team-sync-registry", &fresh);
    Ok(fresh)
}

#[tauri::command]
async fn team_review(
    app: tauri::AppHandle,
    state: State<'_, RegistryState>,
    key: String,
    hash: String,
    accept: bool,
) -> Result<Registry, String> {
    tauri::async_runtime::spawn_blocking(move || teams::review_team_change(&key, &hash, accept))
        .await
        .map_err(|e| e.to_string())??;
    let fresh = reload_into_state(state.inner())?;
    let _ = app.emit("team-sync-registry", &fresh);
    Ok(fresh)
}

#[tauri::command]
fn team_open_confirmation(url: String) -> Result<(), String> {
    teams::open_confirmation(&url)
}

/// Admin: replace only the team's shared server list with the current local set (own servers
/// only, secret values never sent). Remote instructions and policy fields are preserved, and
/// an optimistic-concurrency conflict is returned rather than overwriting another admin.
#[tauri::command]
async fn team_push_preview(
    state: State<'_, RegistryState>,
    selected_ids: Option<Vec<String>>,
) -> Result<teams::PushPreview, String> {
    refresh_from_disk(state.inner())?;
    tauri::async_runtime::spawn_blocking(move || match selected_ids {
        Some(ids) => teams::preview_push_selected(&ids),
        None => teams::preview_push_current(),
    })
    .await
    .map_err(|e| format!("push preview task join failed: {e}"))?
}

#[tauri::command]
async fn team_push(
    state: State<'_, RegistryState>,
    base_version: i64,
    local_fingerprint: String,
    selected_ids: Option<Vec<String>>,
) -> Result<teams::PublishResult, String> {
    refresh_from_disk(state.inner())?;
    // push_current does a blocking GET + PUT to the team server; keep it off the main thread.
    tauri::async_runtime::spawn_blocking(move || match selected_ids {
        Some(ids) => teams::push_selected(&ids, base_version, &local_fingerprint),
        None => teams::push_current(base_version, &local_fingerprint)
            .map(teams::PublishResult::whole_set),
    })
    .await
    .map_err(|e| format!("push task join failed: {e}"))?
}

/// Re-save the registry to bump its mtime. The running gateway watches that file
/// and rebuilds on change, so freshly-vaulted credentials take effect (and the
/// server's tools flow to connected clients) without a manual restart.
/// Refresh the in-memory cache from disk. Formerly a blind re-save meant to bump the
/// registry mtime so the gateway would reload; that reverted concurrent gateway/team writes
/// (SOU-23) and, because the no-op guard skips a same-content save, rarely bumped the mtime
/// anyway. A real change (e.g. `bump_secrets_generation`) advances the file under the lock
/// and triggers the gateway reload on its own.
fn nudge_gateway(state: &RegistryState) {
    let _ = reload_into_state(state);
}

/// Bump [`Registry::secrets_generation`] and save under the lock so gateways reload even
/// when only the keychain changed. Increments the FRESH on-disk value (not a stale `+1`) so
/// a concurrent bump from another writer isn't lost. Propagates registry write failures:
/// callers must not report success when the running gateway was never told to reload (#737).
fn bump_secrets_generation(state: &RegistryState) -> Result<(), String> {
    write_registry(state, |reg| {
        reg.secrets_generation = reg.secrets_generation.wrapping_add(1);
        Ok(())
    })
    .map(|_| ())
    .map_err(|e| format!("could not reload the running gateway after the secret change: {e}"))
}

/// Copy for a secret change whose keychain half succeeded but whose gateway reload
/// failed. Named helpers so the exact wording is reachable from tests; the frontend
/// shows these messages as-is, so they must stand alone without a "failed" prefix
/// (they would otherwise read as a sentence arguing with itself) (#743).
/// Sentence wrappers for the pre-bump failures on the auth paths. Keychain and
/// sign-in-state errors are bare fragments (e.g. an OS keychain error), so they
/// are wrapped into complete sentences before the frontend shows them as-is;
/// the frontend renders these messages verbatim, so a bare fragment would leave
/// users staring at an untethered error (#743).
/// The keychain half of `clear_auth_token`, extracted from the Tauri command so the
/// whole clear-token path (not just the bump) is reachable from tests (#743).
fn clear_auth_token_inner(server_id: &str, state: &RegistryState) -> Result<(), String> {
    crate::registry_controller::clear_auth_token_with(server_id, || bump_secrets_generation(state))
}

#[tauri::command]
fn take_registry_recovery_notice() -> Option<registry::RegistryRecoveryNotice> {
    registry::take_recovery_notice()
}

/// Store a bearer token for an http server (used as `Authorization: Bearer ...`).
#[tauri::command]
async fn set_auth_token(app: AppHandle, server_id: String, token: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::set_auth_token_with(&server_id, &token, || {
            bump_secrets_generation(app.state::<RegistryState>().inner())
        })?;
        Ok(())
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

#[tauri::command]
async fn clear_auth_token(app: AppHandle, server_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        clear_auth_token_inner(&server_id, app.state::<RegistryState>().inner())
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

/// Errs on a failed vault read instead of reporting `false` (SBS-789): a locked
/// keychain must not make a vaulted token look like "never authenticated".
#[tauri::command]
async fn has_auth_token(server_id: String) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::registry_controller::has_auth_token(&server_id)
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

/// Figure out what a remote server needs to connect (none / oauth / token) and
/// how to get it. Runs off the UI thread (it makes a network call).
#[tauri::command]
async fn probe_auth(url: String) -> vendors::AuthInfo {
    tauri::async_runtime::spawn_blocking(move || vendors::probe_auth(&url))
        .await
        .unwrap_or_else(|_| vendors::AuthInfo::fallback())
}

/// Run the OAuth 2.1 browser flow for a remote server and vault the resulting
/// access token (and refresh token). Runs on a blocking worker so the UI thread
/// stays responsive while the user completes sign-in in their browser.
#[tauri::command]
async fn authenticate_oauth(
    app: AppHandle,
    server_id: String,
    url: String,
    attempt_id: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::oauth_controller::authenticate_with(&server_id, &url, &attempt_id, || {
            bump_secrets_generation(app.state::<RegistryState>().inner())
        })
    })
    .await
    .map_err(|error| format!("OAuth task join failed: {error}"))?
}

#[tauri::command]
fn start_oauth_attempt() -> String {
    crate::oauth_controller::start_attempt()
}

#[tauri::command]
async fn cancel_oauth_attempt(attempt_id: String) -> Result<bool, String> {
    crate::oauth_controller::request_cancel_attempt(&attempt_id);
    tauri::async_runtime::spawn_blocking(move || {
        crate::oauth_controller::cancel_attempt(&attempt_id)
    })
    .await
    .map_err(|error| format!("Could not cancel browser sign-in: {error}"))
}

/// The popular catalog (the curated set).
#[tauri::command]
fn popular_catalog() -> Vec<catalog::CatalogEntry> {
    catalog::popular()
}

/// Search the official MCP Registry for servers to add. Network call, so it runs
/// on a blocking worker. Empty query returns popular/recent servers.
#[tauri::command]
async fn search_catalog(query: String) -> Result<catalog::CatalogSearch, String> {
    tauri::async_runtime::spawn_blocking(move || catalog::search(&query))
        .await
        .map_err(|e| e.to_string())
}

/// Which of a server's env keys currently have a value stored in the keychain.
///
/// Errs on a failed vault read instead of reporting `(key, false)` (SBS-841): a
/// locked keychain must not make a vaulted env secret look like "not stored".
#[tauri::command]
async fn secret_status(
    server_id: String,
    keys: Vec<String>,
) -> Result<Vec<(String, bool)>, String> {
    // Async, like every keychain command here: a Secret Service read is a
    // synchronous D-Bus round trip that can stall for seconds on a locked or
    // slow keyring, and as sync commands they ran on the GTK main loop,
    // freezing window controls while a dialog probed the vault (SBS-813).
    //
    // Errs rather than returning an empty list on a worker failure, and rather
    // than mapping a failed per-key read to `false`, for the same reason
    // `has_auth_token` / `has_client_secret` err (SBS-789 / SBS-722 / SBS-841):
    // the dialog treats a resolved list as authoritative and would mark every
    // key unvaulted, while its `catch` leaves the badges alone. `get_secret`
    // swallows a locked or failed keyring into `None`; the presence probe must
    // use `get_secret_result` so that becomes `Err`. The polled readers below
    // can absorb a panic as an empty result because they run again in seconds;
    // this is a one-shot probe.
    //
    // All-or-nothing on purpose, rather than a per-key `Option<bool>`. The
    // realistic failures are process-wide (locked keyring, no Secret Service,
    // denied keychain access), so a per-key answer would report "unknown" for
    // every key anyway, while pushing a third state through the dialog's
    // `vaulted` map at every use site - badge, placeholder, Remove button. One
    // `Err` maps to the one "couldn't check the keychain" warning the dialog
    // now shows, and keeps the shape of `has_auth_token` / `has_client_secret`.
    tauri::async_runtime::spawn_blocking(move || {
        keys.into_iter()
            .map(|k| {
                let present = secrets::get_secret_result(&server_id, &k)?.is_some();
                Ok((k, present))
            })
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|e| format!("keychain task join failed: {e}"))?
}

/// Open Toolport's data directory (registry, logs, audit) in the OS file manager,
/// so users can back it up or inspect it.
#[tauri::command]
fn open_data_dir() -> Result<(), String> {
    crate::diagnostics_controller::open_data_dir()
}

#[tauri::command]
fn open_gateway_log() -> Result<(), String> {
    crate::diagnostics_controller::open_gateway_log()
}

#[tauri::command]
fn open_exports_dir() -> Result<(), String> {
    crate::diagnostics_controller::open_exports_dir()
}

#[tauri::command]
async fn dismiss_removed_features_notice(app: AppHandle) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| {
            reg.dismiss_removed_features_notice();
            Ok(())
        })?;
        Ok(reg)
    })
    .await
}

/// Serialize the user's servers into a shareable setup (server definitions only,
/// never secret values). A teammate imports this and adds their own keys, so a
/// curated server set can be shared without leaking any credentials. An optional
/// name/description lets the sharer label the set.
#[tauri::command]
async fn export_config(
    app: AppHandle,
    name: Option<String>,
    description: Option<String>,
    server_ids: Option<Vec<String>>,
) -> Result<String, String> {
    on_registry(app, move |state| {
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        serde_json::to_string_pretty(&build_export(
            &reg,
            name.as_deref(),
            description.as_deref(),
            server_ids.as_deref(),
        ))
        .map_err(|e| e.to_string())
    })
    .await
}

/// Write a shareable setup to a file on disk (the path comes from a save dialog).
/// Same content as export_config; just easier to hand to a teammate than a paste.
#[tauri::command]
async fn export_config_to_path(
    app: AppHandle,
    path: String,
    name: Option<String>,
    description: Option<String>,
    server_ids: Option<Vec<String>>,
) -> Result<(), String> {
    on_registry(app, move |state| {
        let json = {
            let reg = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            serde_json::to_string_pretty(&build_export(
                &reg,
                name.as_deref(),
                description.as_deref(),
                server_ids.as_deref(),
            ))
            .map_err(|e| e.to_string())?
        };
        std::fs::write(&path, json).map_err(|e| format!("Couldn't write the file: {e}"))
    })
    .await
}

/// Export the audit log to a file (path from a save dialog). `format` is "csv" or
/// "json". CSV is formula-injection-safe (see `audit::to_csv`) since tool names and
/// error text come from untrusted downstream servers. Exports the full retained
/// log, which the audit module already caps.
#[tauri::command]
async fn export_audit_to_path(path: String, format: String) -> Result<(), String> {
    off_main_thread(move || {
        crate::diagnostics_controller::export_audit(std::path::Path::new(&path), &format)
    })
    .await
}

/// POST a shareable setup (the secret-stripped JSON from `export_config`) to the
/// share service and return the short link to copy. The service stores it with a
/// 90-day TTL and renders a preview page; secrets are never in the payload.
#[tauri::command]
async fn share_stack(setup_json: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::sharing_controller::share_setup(&setup_json)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Holds a share id captured from a toolport:// (or legacy conduit://) deep link
/// that arrived before the UI was ready (cold start). The frontend claims it on mount.
type PendingShare = Mutex<Option<String>>;

/// Remembers an approvals tray request that arrived before the frontend listener.
#[derive(Default)]
struct PendingTrayApprovals(Mutex<TrayApprovalsDelivery>);

#[derive(Default)]
struct TrayApprovalsDelivery {
    frontend_ready: bool,
    pending: bool,
}

/// Queue a request until the frontend is ready, or tell the caller it is safe
/// to emit live. The decision and state change are atomic with the readiness claim.
fn should_emit_tray_approvals(state: &PendingTrayApprovals) -> bool {
    let mut delivery = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if delivery.frontend_ready {
        true
    } else {
        delivery.pending = true;
        false
    }
}

fn claim_pending_tray_approvals(state: &PendingTrayApprovals) -> bool {
    let mut delivery = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    delivery.frontend_ready = true;
    std::mem::take(&mut delivery.pending)
}

/// Parse a `toolport://import?s=<id>` (or legacy `conduit://…`) deep link into its
/// share id. Tolerates an optional trailing slash after the host; the id must look
/// like a share id.
fn parse_share_url(url: &str) -> Option<String> {
    crate::sharing_controller::parse_share_url(url)
}

/// Resolve a shared-stack id (from a deep link) by fetching its setup JSON from
/// the share service; the frontend then previews it like any other import.
#[tauri::command]
async fn fetch_shared_setup(id: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || crate::sharing_controller::fetch_shared_setup(&id))
        .await
        .map_err(|e| e.to_string())?
}

/// Claim a share id captured from a deep link before the UI was listening.
#[tauri::command]
fn take_pending_shared(state: State<PendingShare>) -> Option<String> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// Claim an approvals tray request captured before the UI was listening.
#[tauri::command]
fn take_pending_tray_approvals(state: State<PendingTrayApprovals>) -> bool {
    claim_pending_tray_approvals(state.inner())
}

/// Deliver a shared-stack id from a deep link to the UI: stash it so a cold start
/// can claim it on mount, reveal the window from every tray/minimized state, and
/// emit the live event for a running app. Idempotent enough that delivering the
/// same id twice just re-opens it.
fn deliver_shared_import(handle: &tauri::AppHandle, id: String) {
    if let Some(st) = handle.try_state::<PendingShare>() {
        *st.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.clone());
    }
    show_main_window(handle);
    let _ = handle.emit("import-shared", id);
}

/// Import a shared setup. Adds servers not already present (by name), or only
/// the reviewed names in `selected`; secret values are never included, so each
/// new server is left for the user to vault.
#[tauri::command]
async fn import_config(
    app: AppHandle,
    json: String,
    selected: Option<Vec<String>>,
) -> Result<Registry, String> {
    on_registry(app, move |state| {
        let (reg, _) = write_registry(state, |reg| apply_import(reg, &json, selected.as_deref()))?;
        Ok(reg)
    })
    .await
}

/// Read a shared-setup file from disk (path from an open dialog), capped so a
/// malicious or accidental huge file can't OOM the app. The contents go to the UI
/// for a preview/confirm step; nothing is imported here.
#[tauri::command]
async fn read_setup_file(path: String) -> Result<String, String> {
    off_main_thread(move || {
        const MAX_SETUP_BYTES: u64 = 4 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > MAX_SETUP_BYTES {
                return Err("That file is too large to be a Toolport setup.".to_string());
            }
        }
        std::fs::read_to_string(&path).map_err(|e| format!("Couldn't read the file: {e}"))
    })
    .await
}

/// One server a shared setup would add. The UI shows the exact command/args/url so
/// the user reviews what an (attacker-controllable) shared config will run before
/// accepting it - enabling a server later spawns its command.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportItem {
    /// Stable only for the current detected-import preview. Shared setup previews
    /// have no key because they are confirmed as one complete document.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    name: String,
    transport: String,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    /// False if a server with this name already exists (the import would skip it).
    is_new: bool,
    reference_review: Vec<String>,
    credentials: Vec<crate::registry_controller::CredentialReview>,
    unsupported: Option<String>,
    /// The client's own name when `name`, the name the import saves, differs.
    #[serde(skip_serializing_if = "Option::is_none")]
    source_name: Option<String>,
    /// Opaque id matching `importableKeys` from `detect_clients`.
    #[serde(skip_serializing_if = "Option::is_none")]
    connection: Option<String>,
}

/// Show exactly what the bulk client import would add without changing the
/// registry. The same import key is accepted by `import_servers` after review.
#[tauri::command]
async fn preview_import_servers(
    _state: State<'_, RegistryState>,
    client_id: Option<String>,
) -> Result<Vec<ImportItem>, String> {
    let candidates = tauri::async_runtime::spawn_blocking(move || match client_id {
        Some(id) => crate::registry_controller::preview_client_imports_for(&id),
        None => crate::registry_controller::preview_client_imports(),
    })
    .await
    .map_err(|_| "Import preview stopped".to_string())??;
    Ok(candidates
        .into_iter()
        .map(|server| ImportItem {
            reference_review: Vec::new(),
            key: Some(server.key),
            name: server.name,
            transport: server.transport,
            command: server.command,
            args: server.args,
            url: server.url,
            is_new: true,
            credentials: server.credentials,
            unsupported: server.unsupported,
            source_name: server.source_name,
            connection: Some(server.connection),
        })
        .collect())
}

/// Parse a shared setup and report what it WOULD add, without importing anything.
#[tauri::command]
async fn preview_import(app: AppHandle, json: String) -> Result<Vec<ImportItem>, String> {
    on_registry(app, move |state| {
        #[derive(serde::Deserialize)]
        struct Doc {
            servers: Vec<ServerEntry>,
        }
        let doc: Doc =
            serde_json::from_str(&json).map_err(|e| crate::sharing_controller::not_a_setup(&e))?;
        let reg = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(doc
            .servers
            .into_iter()
            .map(|s| {
                let is_new = !reg
                    .servers
                    .iter()
                    .any(|e| e.name.eq_ignore_ascii_case(&s.name));
                ImportItem {
                    reference_review: crate::sharing_controller::import_review_lines(&s),
                    key: None,
                    name: s.name,
                    transport: s.transport,
                    command: s.command,
                    args: s.args,
                    url: s.url,
                    is_new,
                    credentials: Vec::new(),
                    unsupported: None,
                    source_name: None,
                    connection: None,
                }
            })
            .collect())
    })
    .await
}

/// Build a shareable setup document: server definitions only, with the gateway
/// entry excluded and every secret value stripped. Pure, so the never-leak-a-key
/// invariant is testable without Tauri state.
fn build_export(
    reg: &Registry,
    name: Option<&str>,
    description: Option<&str>,
    server_ids: Option<&[String]>,
) -> serde_json::Value {
    crate::sharing_controller::build_export(reg, name, description, server_ids)
}

/// Merge a shared setup into the registry: add servers not already present (by
/// name, case-insensitive), or only the `selected` names, stripping any secret
/// values. Pure (no Tauri state).
fn apply_import(reg: &mut Registry, json: &str, selected: Option<&[String]>) -> Result<(), String> {
    crate::sharing_controller::apply_import_selected(reg, json, selected)?;
    Ok(())
}

/// Mutable loop state for [`watch_registry_for_app`] / [`watch_registry_tick`].
struct RegistryWatchLoop {
    /// Last-seen registry-file mtime after a successful load. Advanced on
    /// identical / applied / lost-race so we do not reload every tick. A
    /// transient `load_from` failure does not consume it (issue #695).
    last_mtime: Option<SystemTime>,
    /// Serialized form of the last applied registry. Identical JSON (an mtime-only
    /// bump) skips emit but still advances `last_mtime`.
    last_json: String,
    /// Last load-failure string, used with `consecutive_failures` to log the
    /// first failure, changed errors, and periodic reminders without spamming.
    last_error: Option<String>,
    /// Consecutive failed loads for bounded exponential retry delay.
    consecutive_failures: u32,
}

impl RegistryWatchLoop {
    /// Seed comparison from the registry value already applied to the app. The
    /// mtime deliberately starts empty so the first tick validates disk through
    /// the same load/publish path as every later change.
    fn from_state(state: &RegistryState) -> Self {
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            last_mtime: None,
            last_json: serde_json::to_string(&*guard).unwrap_or_default(),
            last_error: None,
            consecutive_failures: 0,
        }
    }
}

/// What one watcher iteration did. Extracted so tests can drive a tick without
/// the infinite sleep loop or a Tauri `AppHandle` (issue #695).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistryWatchTick {
    Unchanged,
    LoadFailed,
    Identical,
    LostRace,
    Applied,
}

fn clear_watch_failure(loop_state: &mut RegistryWatchLoop) {
    loop_state.consecutive_failures = 0;
    if loop_state.last_error.take().is_some() {
        eprintln!("toolport: registry reload recovered");
    }
}

/// One iteration of the desktop registry watcher (no sleep).
///
/// `mtime`, `load`, and `emit` are parameters so a test can present a changed
/// mtime, fail the first load, keep that mtime, and succeed on the second tick
/// — the path `watch_registry_for_app` used to skip forever (issue #695).
fn watch_registry_tick(
    state: &RegistryState,
    loop_state: &mut RegistryWatchLoop,
    mtime: impl FnOnce() -> Option<SystemTime>,
    load: impl FnOnce() -> Result<Registry, String>,
    emit: impl FnOnce(&Registry),
) -> RegistryWatchTick {
    let cur = mtime();
    if cur == loop_state.last_mtime {
        // A previously failing change may have been rolled back to the last
        // applied cursor. There is nothing left to retry, so return to the
        // normal poll interval without claiming a successful recovery.
        loop_state.consecutive_failures = 0;
        loop_state.last_error = None;
        return RegistryWatchTick::Unchanged;
    }
    // Sampled BEFORE the load, so any in-memory write racing this read is
    // visible as a mismatch when we go to apply it (SOU-329).
    let sampled = registry_generation();
    let fresh = match load() {
        Ok(r) => r,
        Err(e) => {
            loop_state.consecutive_failures = loop_state.consecutive_failures.saturating_add(1);
            let error_changed = loop_state.last_error.as_deref() != Some(e.as_str());
            if watch_failure_should_log(loop_state.consecutive_failures, error_changed) {
                eprintln!(
                    "toolport: registry reload failed ({} consecutive failures; will retry): {e}",
                    loop_state.consecutive_failures
                );
            }
            loop_state.last_error = Some(e);
            return RegistryWatchTick::LoadFailed;
        }
    };
    let fresh_json = serde_json::to_string(&fresh).unwrap_or_default();
    if fresh_json == loop_state.last_json {
        // Identical content (e.g. an mtime bump to nudge the gateway): consume
        // the cursor so we do not reload every tick, but do not emit.
        loop_state.last_mtime = cur;
        clear_watch_failure(loop_state);
        return RegistryWatchTick::Identical;
    }
    if !publish_if_unchanged(state, sampled, &fresh) {
        // A command wrote a newer registry while we were reading. Consume
        // `last_mtime` so a retry cannot publish this stale load over the
        // winner (SOU-329). Leave `last_json` alone so this content is not
        // remembered as applied, and do not emit: the winning write persisted
        // to disk, so its mtime change brings us back with the newer value.
        loop_state.last_mtime = cur;
        clear_watch_failure(loop_state);
        return RegistryWatchTick::LostRace;
    }
    loop_state.last_mtime = cur;
    loop_state.last_json = fresh_json;
    clear_watch_failure(loop_state);
    emit(&fresh);
    RegistryWatchTick::Applied
}

fn watch_retry_delay(consecutive_failures: u32) -> Duration {
    const BASE_MS: u64 = 1500;
    const CAP_MS: u64 = 60_000;
    let exponent = consecutive_failures.saturating_sub(1).min(6);
    Duration::from_millis((BASE_MS << exponent).min(CAP_MS))
}

fn watch_failure_should_log(consecutive_failures: u32, error_changed: bool) -> bool {
    consecutive_failures > 0
        && (consecutive_failures == 1 || error_changed || consecutive_failures.is_multiple_of(20))
}

/// Watch the registry file and mirror external changes (e.g. an agent enabling a
/// server through the gateway) back into the app's in-memory state, then nudge the
/// UI to refetch. Without this, a gateway-written change would be invisible to the
/// app and clobbered by its next save. Polls mtime (the gateway uses the same
/// approach), skips identical touches so an mtime-only bump doesn't churn the UI,
/// and backs off repeated load failures without consuming their mtime.
fn watch_registry_for_app(handle: tauri::AppHandle) {
    let Some(path) = registry::resolved_path() else {
        return;
    };
    let mtime = |p: &std::path::Path| std::fs::metadata(p).ok().and_then(|m| m.modified().ok());
    let mut loop_state = RegistryWatchLoop::from_state(&handle.state::<RegistryState>());
    loop {
        let registry_state = handle.state::<RegistryState>();
        let _ = watch_registry_tick(
            &registry_state,
            &mut loop_state,
            || mtime(&path),
            || registry::load_from(&path),
            |fresh| {
                let _ = handle.emit("registry-changed", fresh);
            },
        );
        std::thread::sleep(watch_retry_delay(loop_state.consecutive_failures));
    }
}

/// Reap the child if it has already exited; returns true if it is still alive.
fn http_bridge_alive(bridge: &mut HttpBridge) -> bool {
    crate::http_bridge::alive(bridge)
}

/// Get client-spawned gateways out of the way of an in-app update. Windows stops
/// the ones its installer replaces. Elsewhere open sessions keep running on the
/// old version, and only idle daemons are asked to exit. MCP clients stay open.
///
/// The supervised HTTP endpoint is the one gateway Toolport can recreate itself.
/// Capture its port before reaping so a failed install can explicitly recover it;
/// client-owned stdio gateways must be recreated by their owning applications.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateShutdownReport {
    #[serde(flatten)]
    reaper: crate::gateway_publish::ReapReport,
    http_bridge_port: Option<u16>,
    /// Failures managing Toolport's owned HTTP child or its durable recovery
    /// marker. Kept separate from `ReapReport::failed`, whose entries are
    /// external process labels and drive different user guidance.
    lifecycle_errors: Vec<String>,
}

#[tauri::command]
fn stop_spawned_gateways(bridge: State<HttpBridgeState>) -> UpdateShutdownReport {
    enum OwnedBridgeStop {
        Absent,
        Stopped(u16),
        FailedWithIntent { port: u16, error: String },
        FailedBeforeIntent(String),
    }

    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let owned_bridge = {
        let mut bridge = bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if http_bridge_alive(&mut bridge) {
            match (bridge.port, bridge.token.clone()) {
                (Some(port), Some(token)) => {
                    let intent = UpdateHttpBridgeIntent { port, token };
                    match save_update_http_bridge_intent(&intent) {
                        Ok(()) => {
                            let stopped = crate::http_bridge::stop_with(
                                &mut bridge,
                                std::process::Child::kill,
                            );
                            match stopped {
                                Ok(_) => OwnedBridgeStop::Stopped(port),
                                Err(error) => OwnedBridgeStop::FailedWithIntent {
                                    port,
                                    error: format!(
                                        "Toolport HTTP endpoint on port {port}: {error}"
                                    ),
                                },
                            }
                        }
                        Err(error) => OwnedBridgeStop::FailedBeforeIntent(error),
                    }
                }
                _ => OwnedBridgeStop::FailedBeforeIntent(
                    "live HTTP endpoint is missing its port or token".to_string(),
                ),
            }
        } else {
            OwnedBridgeStop::Absent
        }
    };

    // Do not proceed with gateway preflight unless the owned endpoint's exact
    // recovery identity is persisted. Recovery needs its trustworthy port/token.
    if let OwnedBridgeStop::FailedBeforeIntent(error) = &owned_bridge {
        return UpdateShutdownReport {
            reaper: crate::gateway_publish::ReapReport {
                ..Default::default()
            },
            http_bridge_port: None,
            lifecycle_errors: vec![error.clone()],
        };
    }

    let reaper = crate::gateway_publish::stop_spawned_gateways();
    let mut lifecycle_errors = Vec::new();
    let http_bridge_port = match owned_bridge {
        OwnedBridgeStop::Absent => None,
        OwnedBridgeStop::Stopped(port) => Some(port),
        OwnedBridgeStop::FailedWithIntent { port, error } => {
            lifecycle_errors.push(error);
            // The durable intent was written before touching the owned child.
            // Keep it on a partial shutdown failure: the global reaper may still
            // stop that process, and recovery must then restore the exact port
            // and bearer token. If it stayed live, recovery verifies the same
            // endpoint and can safely clear the intent.
            Some(port)
        }
        OwnedBridgeStop::FailedBeforeIntent(_) => unreachable!("returned before global reaper"),
    };
    UpdateShutdownReport {
        reaper,
        http_bridge_port,
        lifecycle_errors,
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRecoveryReport {
    /// True only when an HTTP endpoint existed before shutdown and is available
    /// again. External stdio clients are deliberately not represented as restored.
    http_bridge_recovered: bool,
    /// The endpoint is live, but its durable token or registry state could not
    /// be saved. The recovery marker is retained so a later launch can retry.
    persistence_warning: Option<String>,
    /// Endpoint availability and marker cleanup are separate facts. A failed
    /// delete must not turn a verified live endpoint into a false "not restored"
    /// message, but the retained marker still needs to be surfaced.
    cleanup_warning: Option<String>,
}

/// Restore the transport Toolport owns after an update aborts. External clients
/// own their gateway stdin/stdout pipes, so fabricating replacement children here
/// would create disconnected processes and a false recovery claim.
#[tauri::command]
fn recover_update_gateways(
    app: AppHandle,
    http_bridge_port: Option<u16>,
) -> Result<UpdateRecoveryReport, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(port) = http_bridge_port else {
        return Ok(UpdateRecoveryReport::default());
    };
    let intent = load_update_http_bridge_intent()?.ok_or_else(|| {
        "HTTP bridge update state is missing; start it again from Settings".to_string()
    })?;
    if intent.port != port {
        return Err(format!(
            "HTTP bridge update state expected port {}, not {port}",
            intent.port
        ));
    }
    ensure_http_bridge_at(
        app.state::<HttpBridgeState>().inner(),
        port,
        Some(intent.token.clone()),
    )?;
    let persistence_warning =
        persist_restored_http_bridge(app.state::<RegistryState>().inner(), port, &intent.token)
            .err();
    let cleanup_warning = persistence_warning
        .is_none()
        .then(clear_update_http_bridge_intent)
        .and_then(Result::err);
    Ok(UpdateRecoveryReport {
        http_bridge_recovered: true,
        persistence_warning,
        cleanup_warning,
    })
}

/// Apps still launching an obsolete gateway, accumulated across reaper passes.
///
/// Held rather than recomputed on demand because the advice is only knowable from
/// a pre-kill process table: once a pass has stopped the obsolete gateways, a fresh
/// query reads a table with the evidence already removed.
///
/// The merge is a **union keyed by client pid**, never a replace. #542 shipped an
/// unconditional write and the failure was immediate: the launch pass correctly
/// recorded "restart Claude" and killed the process, the user opened Settings and
/// clicked **Run** (the obvious next action), Claude had not made a tool call yet so
/// the new snapshot was empty, and the empty snapshot overwrote the good advice. The
/// panel vanished and the UI claimed "No old gateway processes found" while Claude
/// was still pinned to an obsolete binary, for the rest of the session.
///
/// Entries expire on their own terms: a pid that is no longer running means the user
/// restarted that app, which is the only evidence of compliance that actually exists.
/// Absence of a respawned gateway is not evidence, because a client that simply has
/// not made a tool call yet looks identical.
#[derive(Default)]
struct RestartAdvice(Mutex<Vec<crate::gateway_publish::ClientNeedingRestart>>);

impl RestartAdvice {
    /// Fold one pass's pre-kill findings into the stored set and return the result.
    fn merge(
        &self,
        fresh: Vec<crate::gateway_publish::ClientNeedingRestart>,
    ) -> Vec<crate::gateway_publish::ClientNeedingRestart> {
        let mut stored = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in fresh {
            // One row per app to act on. A client that respawned two different
            // obsolete gateways is still one restart.
            if !stored.iter().any(|e| e.client_pid == entry.client_pid) {
                stored.push(entry);
            }
        }
        stored.retain(|e| crate::gateway_publish::pid_is_running(e.client_pid));
        stored.clone()
    }

    fn current(&self) -> Vec<crate::gateway_publish::ClientNeedingRestart> {
        let mut stored = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stored.retain(|e| crate::gateway_publish::pid_is_running(e.client_pid));
        stored.clone()
    }
}

/// What a reaper run did and what the user still has to do about it.
///
/// One payload rather than a killed-list plus a separate advice query, so the two
/// cannot describe different moments: any second call necessarily observes a table
/// the first one already changed.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ReapOutcome {
    killed: Vec<String>,
    /// Processes that matched but could not be stopped. Previously dropped, which
    /// made "found nothing stale" and "found something and failed to kill it"
    /// indistinguishable in the UI (#542 review).
    failed: Vec<String>,
    needs_restart: Vec<crate::gateway_publish::ClientNeedingRestart>,
}

/// Stop obsolete gateway processes (older versions / stale paths), keeping the
/// current resolved binary. Safe to run any time; used from Settings and launch.
/// Scanning and stopping processes can take seconds, so off the main thread.
#[tauri::command]
async fn stop_stale_gateways(app: tauri::AppHandle) -> Result<ReapOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || {
        reap_stale_and_restore_bridge(
            app.state::<HttpBridgeState>().inner(),
            app.state::<RestartAdvice>().inner(),
        )
    })
    .await
    .map_err(|e| e.to_string())
}

/// Apps that need restarting, without running a reaper pass.
#[tauri::command]
fn clients_needing_restart(
    advice: State<RestartAdvice>,
) -> Vec<crate::gateway_publish::ClientNeedingRestart> {
    advice.current()
}

/// Log a reaper pass. `failed` is logged separately from `killed` so "found nothing"
/// and "found something and could not stop it" are distinguishable in a support log.
fn log_reap_outcome(kind: &str, outcome: &ReapOutcome) {
    if !outcome.killed.is_empty() {
        eprintln!(
            "toolport: {kind} stopped {} stale gateway process(es): {}",
            outcome.killed.len(),
            outcome.killed.join("; ")
        );
    }
    if !outcome.failed.is_empty() {
        eprintln!(
            "toolport: {kind} could not stop {} gateway process(es): {}",
            outcome.failed.len(),
            outcome.failed.join("; ")
        );
    }
    if !outcome.needs_restart.is_empty() {
        eprintln!(
            "toolport: {} app(s) are still launching an obsolete gateway and need restarting: {}",
            outcome.needs_restart.len(),
            outcome
                .needs_restart
                .iter()
                .map(|c| format!("{} (pid {}) -> {}", c.client, c.client_pid, c.gateway))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
}

/// Entries whose client has not already been announced.
///
/// A later pass reads the merged advice, which by design still holds everything an
/// earlier pass found, so it must be filtered before it becomes a second toast for
/// the same app. Pure so the "only new clients interrupt the user" rule is pinned by
/// a test rather than by the shape of a closure.
fn unannounced(
    already: &[u32],
    current: Vec<crate::gateway_publish::ClientNeedingRestart>,
) -> Vec<crate::gateway_publish::ClientNeedingRestart> {
    current
        .into_iter()
        .filter(|c| !already.contains(&c.client_pid))
        .collect()
}

/// Tell the frontend which apps need restarting, if any.
fn announce_restart_needed(
    handle: &tauri::AppHandle,
    needs_restart: &[crate::gateway_publish::ClientNeedingRestart],
) {
    if needs_restart.is_empty() {
        return;
    }
    if let Err(e) = handle.emit("gateway-restart-needed", needs_restart) {
        eprintln!("toolport: could not emit gateway-restart-needed: {e}");
    }
}

/// Run the stale reaper, then bring the supervised HTTP bridge back if the reaper
/// stopped it (SOU-418 / SOU-432).
///
/// The reaper is *supposed* to kill a bridge running a replaced binary - that is the
/// whole point of SOU-414, and on Linux `2ba9f95` guarantees it, because an exe ending
/// in ` (deleted)` deliberately misses keep-paths after an in-place upgrade. But nothing
/// respawns it: `http_bridge_alive` only clears the tracking state, so HTTP/OpenAPI
/// clients would stay dark until someone re-opened Settings. Restarting on the same port
/// keeps SOU-414's guarantee (the old image dies) without stranding the transport.
///
/// Connected clients are unaffected by the new process: they authenticate with the
/// per-client bearers in `http_clients`, not the bridge's own env token.
fn reap_stale_and_restore_bridge(bridge: &HttpBridgeState, advice: &RestartAdvice) -> ReapOutcome {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut extra_keep = Vec::new();
    if let Some(p) = clients::resolve_gateway_path_readonly() {
        extra_keep.push(p);
    }
    // Port of a bridge that is alive *before* the reap; None means there is nothing
    // to restore and the reaper's outcome is final.
    let was_serving = {
        let mut b = bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        http_bridge_alive(&mut b).then(|| (b.port, b.token.clone()))
    };
    let report = crate::gateway_publish::reap_stale(&extra_keep);
    // Merged from this pass's pre-kill snapshot, which is the only moment it can be
    // known. Union, not replace: see `RestartAdvice`.
    let mut failed = report.failed.clone();
    for remaining in &report.remaining {
        if !failed.contains(remaining) {
            failed.push(remaining.clone());
        }
    }
    failed.extend(report.serving);
    let outcome = ReapOutcome {
        killed: report.killed.clone(),
        // Include the final alive set in the existing failure surface so Settings
        // cannot report success merely because the OS accepted a termination request.
        failed,
        needs_restart: advice.merge(report.needs_restart),
    };
    if let Some((Some(port), token)) = was_serving {
        let still_serving = {
            let mut b = bridge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            http_bridge_alive(&mut b)
        };
        if !still_serving {
            match ensure_http_bridge_at(bridge, port, token) {
                Ok(()) => eprintln!(
                    "toolport: restarted the HTTP endpoint on port {port} after the stale \
                     reaper stopped its previous (replaced) binary"
                ),
                Err(last) => eprintln!(
                    "toolport: the stale reaper stopped the HTTP endpoint on port {port} and it \
                     could not be restarted: {last}. Start it again from Settings."
                ),
            }
        }
    }
    outcome
}

/// Ensure the supervised HTTP bridge is available on its previous port. The
/// just-stopped child may need a moment to release the listener, so retry within a
/// short, deterministic bound. Idempotent when the tracked bridge is already alive.
fn ensure_http_bridge_at(
    state: &HttpBridgeState,
    port: u16,
    token: Option<String>,
) -> Result<(), String> {
    let tracked_live = {
        let mut bridge = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if http_bridge_alive(&mut bridge) {
            if bridge.port == Some(port)
                && token
                    .as_ref()
                    .is_none_or(|expected| bridge.token.as_ref() == Some(expected))
            {
                true
            } else {
                return Err(format!(
                    "another Toolport HTTP endpoint is already running on port {}",
                    bridge.port.unwrap_or_default()
                ));
            }
        } else {
            false
        }
    };
    if tracked_live {
        let expected = token.as_deref().ok_or_else(|| {
            "could not verify the tracked HTTP endpoint without its bearer token".to_string()
        })?;
        return http_bridge_identity_ready(port, expected)
            .then_some(())
            .ok_or_else(|| {
                format!(
                    "the tracked Toolport HTTP endpoint on port {port} did not pass authenticated readiness"
                )
            });
    }

    let mut last = String::new();
    for attempt in 0..5 {
        match start_http_bridge_with_token_at(state, Some(port), token.clone()) {
            Ok(status)
                if status.port == Some(port)
                    && token
                        .as_ref()
                        .is_none_or(|expected| status.token.as_ref() == Some(expected)) =>
            {
                return Ok(());
            }
            Ok(status) => {
                return Err(format!(
                    "another Toolport HTTP endpoint is already running on port {}",
                    status.port.unwrap_or_default()
                ));
            }
            Err(error) => last = error,
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Err(last)
}

/// Start `toolport-gateway --http <port>` as a supervised child so HTTP/OpenAPI
/// clients can connect. Idempotent: if it's already running, returns the current
/// status; otherwise spawns the bundled gateway binary and tracks it.
#[tauri::command]
async fn start_http_bridge(app: AppHandle, port: Option<u16>) -> Result<HttpBridgeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<HttpBridgeState>();
        let registry = app.state::<RegistryState>();
        if let Some(held) = hold_http_bridge_turned_on(state.inner(), registry.inner(), port)? {
            // Starts on the first unlock, like one left on; Retry may ask.
            restore_http_bridge_on_start(app.clone());
            return Ok(held);
        }
        start_persisted_http_bridge(state.inner(), registry.inner(), port)
    })
    .await
    .map_err(|error| format!("HTTP endpoint task failed: {error}"))?
}

/// Turning the endpoint on while the keyring is locked saves the setting and
/// waits, like an endpoint left on at start: it shows "Keyring locked", and
/// only Retry may ask to unlock. `None`: the keyring would not ask; start it.
fn hold_http_bridge_turned_on(
    state: &HttpBridgeState,
    registry: &RegistryState,
    port: Option<u16>,
) -> Result<Option<HttpBridgeStatus>, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if crate::http_bridge::status(state).running || !secrets::store_would_prompt() {
        return Ok(None);
    }
    write_registry(registry, |reg| {
        reg.http_bridge_enabled = true;
        if port.is_some() {
            reg.http_bridge_port = port;
        }
        Ok(())
    })?;
    crate::http_bridge::mark_waiting(state, true);
    Ok(Some(crate::http_bridge::status(state)))
}

/// Start the endpoint and durably remember the user's intent. Shared HTTP client
/// setup also uses this path, since those clients need the endpoint after restart.
fn start_persisted_http_bridge(
    state: &HttpBridgeState,
    registry: &RegistryState,
    port: Option<u16>,
) -> Result<HttpBridgeStatus, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let was_alive = {
        let mut bridge = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        http_bridge_alive(&mut bridge)
    };
    let saved_token = secrets::get_secret_result(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY)?;
    clear_update_http_bridge_intent()?;
    let status = start_http_bridge_with_token_at(state, port, saved_token)?;
    let token = status
        .token
        .as_deref()
        .ok_or("The HTTP endpoint started without a bearer token")?;
    if let Err(error) = secrets::set_secret(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY, token)
    {
        if !was_alive {
            let mut bridge = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = stop_http_bridge_with(&mut bridge, std::process::Child::kill);
        }
        return Err(format!("Could not save the HTTP endpoint token: {error}"));
    }
    if let Err(error) = write_registry(registry, |reg| {
        reg.http_bridge_enabled = true;
        reg.http_bridge_port = status.port;
        Ok(())
    }) {
        if !was_alive {
            let mut bridge = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = stop_http_bridge_with(&mut bridge, std::process::Child::kill);
        }
        return Err(format!("Could not save the HTTP endpoint setting: {error}"));
    }
    Ok(status)
}

fn http_bridge_identity_ready(port: u16, token: &str) -> bool {
    crate::http_bridge::identity_ready(port, token)
}

fn start_http_bridge_with_token_at(
    state: &HttpBridgeState,
    port: Option<u16>,
    token: Option<String>,
) -> Result<HttpBridgeStatus, String> {
    #[cfg(test)]
    if FAKE_BRIDGE_START.with(std::cell::Cell::get) {
        return Ok(HttpBridgeStatus::new(
            port,
            Some(token.unwrap_or_else(|| "minted-test-token".into())),
        ));
    }
    crate::http_bridge::start_with_token_at(state, port, token)
}

#[cfg(test)]
thread_local! {
    /// A start that "comes up" with the token it was given, or a new one.
    static FAKE_BRIDGE_START: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn stop_http_bridge_with(
    bridge: &mut HttpBridge,
    kill_child: impl FnOnce(&mut std::process::Child) -> std::io::Result<()>,
) -> Result<HttpBridgeStatus, String> {
    crate::http_bridge::stop_with(bridge, kill_child)
}

/// Stop the supervised HTTP bridge child, if any.
#[tauri::command]
async fn stop_http_bridge(app: AppHandle) -> Result<HttpBridgeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let registry = app.state::<RegistryState>();
        let state = app.state::<HttpBridgeState>();
        stop_persisted_http_bridge(state.inner(), registry.inner())
    })
    .await
    .map_err(|error| format!("HTTP endpoint task failed: {error}"))?
}

/// Turn the endpoint off and forget the user's intent. One waiting for the
/// keyring is on too: this clears its saved setting and ends the wait, without
/// reading the keyring, so an unlock never starts it.
fn stop_persisted_http_bridge(
    state: &HttpBridgeState,
    registry: &RegistryState,
) -> Result<HttpBridgeStatus, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_update_http_bridge_intent()?;
    write_registry(registry, |reg| {
        reg.http_bridge_enabled = false;
        Ok(())
    })?;
    let mut bridge = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    stop_http_bridge_with(&mut bridge, std::process::Child::kill)
}

/// At start: bring back an endpoint the user left on. Never asks to unlock
/// the keyring: while it would, the endpoint shows as locked (`Ok(false)`),
/// and [`restore_http_bridge_on_start`] starts it on the first unlock.
#[cfg(test)]
fn restore_persisted_http_bridge(state: &HttpBridgeState) -> Result<bool, String> {
    match restore_http_bridge_once(state) {
        crate::http_bridge::Restore::Running => Ok(true),
        crate::http_bridge::Restore::Off | crate::http_bridge::Restore::Held => Ok(false),
        crate::http_bridge::Restore::Failed(error) => Err(error),
    }
}

/// One restore attempt at start: no keyring call in it may ask to unlock.
fn restore_http_bridge_once(state: &HttpBridgeState) -> crate::http_bridge::Restore {
    use crate::http_bridge::Restore;
    match secrets::without_prompts(|| restore_saved_http_bridge(state, false)) {
        Ok(true) => Restore::Running,
        Ok(false) if crate::http_bridge::waiting_for_keyring(state) => Restore::Held,
        Ok(false) => Restore::Off,
        Err(error) => Restore::Failed(error),
    }
}

/// `may_prompt` only for the user's Retry.
fn restore_saved_http_bridge(state: &HttpBridgeState, may_prompt: bool) -> Result<bool, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let registry = registry::load()?;
    if !registry.http_bridge_enabled {
        // Turned off between an attempt and its wait: no wait left to show.
        crate::http_bridge::mark_waiting(state, false);
        return Ok(false);
    }
    if crate::http_bridge::status(state).running {
        return Ok(true);
    }
    if !may_prompt && crate::http_bridge::hold_for_keyring(state) {
        return Ok(false);
    }
    let saved = secrets::get_secret_result(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY)?;
    let minted = saved.is_none();
    let status = start_http_bridge_with_token_at(state, registry.http_bridge_port, saved)?;
    if minted {
        // Turned on while locked before any token was saved: save the new
        // one, as a first start does.
        let saved = status
            .token
            .as_deref()
            .ok_or("The HTTP endpoint started without a bearer token")
            .map_err(str::to_string)
            .and_then(|token| {
                secrets::set_secret(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY, token)
            });
        if let Err(error) = saved {
            let mut bridge = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = stop_http_bridge_with(&mut bridge, std::process::Child::kill);
            return Err(format!("Could not save the HTTP endpoint token: {error}"));
        }
    }
    Ok(true)
}

/// Restore the saved endpoint at start: if the keyring is locked, again as
/// soon as it is unlocked; if it fails, again a few times while it shows the
/// wait.
fn restore_http_bridge_on_start(app: AppHandle) {
    fn state_of(app: &AppHandle) -> &HttpBridgeState {
        app.state::<HttpBridgeState>().inner()
    }
    fn attempt(app: &AppHandle) -> crate::http_bridge::Restore {
        restore_http_bridge_once(state_of(app))
    }
    match crate::http_bridge::restore_with_retries(app, state_of, attempt, 1) {
        crate::http_bridge::Restore::Running => {
            eprintln!("toolport: restored the saved HTTP endpoint")
        }
        crate::http_bridge::Restore::Held => {
            eprintln!("toolport: the saved HTTP endpoint waits for the keyring to unlock")
        }
        crate::http_bridge::Restore::Off => {}
        crate::http_bridge::Restore::Failed(error) => {
            eprintln!("toolport: could not restore the saved HTTP endpoint yet: {error}")
        }
    }
}

/// The user's Retry on an endpoint that waited for the keyring. It may ask to
/// unlock it.
#[tauri::command]
async fn retry_http_bridge(app: AppHandle) -> Result<HttpBridgeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<HttpBridgeState>();
        restore_saved_http_bridge(state.inner(), true)?;
        Ok(crate::http_bridge::status(state.inner()))
    })
    .await
    .map_err(|error| format!("HTTP endpoint task failed: {error}"))?
}

/// Make an update-restored endpoint durable before its one-shot recovery marker
/// is removed, including when upgrading from a version without registry state.
fn persist_restored_http_bridge(
    registry: &RegistryState,
    port: u16,
    token: &str,
) -> Result<(), String> {
    secrets::set_secret(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY, token)
        .map_err(|error| format!("Could not save the HTTP endpoint token: {error}"))?;
    write_registry(registry, |reg| {
        reg.http_bridge_enabled = true;
        reg.http_bridge_port = Some(port);
        Ok(())
    })?;
    Ok(())
}

fn resume_http_bridge_after_update(
    state: &HttpBridgeState,
    registry: &RegistryState,
) -> Result<bool, String> {
    let _lifecycle = HTTP_BRIDGE_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(intent) = load_update_http_bridge_intent()? else {
        return Ok(false);
    };
    ensure_http_bridge_at(state, intent.port, Some(intent.token.clone()))?;
    if crate::secrets::write_would_ask() {
        // Saving the token would ask to unlock the keyring. The endpoint runs
        // from the update's marker, which stays until a start can save it.
        eprintln!(
            "toolport: restored the HTTP endpoint after the update; it is saved once the keyring is unlocked"
        );
        return Ok(true);
    }
    if let Err(error) = persist_restored_http_bridge(registry, intent.port, &intent.token) {
        eprintln!(
            "toolport: restored the HTTP endpoint, but could not save its persistent state: {error}"
        );
        return Ok(true);
    }
    if let Err(error) = clear_update_http_bridge_intent() {
        eprintln!(
            "toolport: restored the HTTP endpoint, but could not clear its update resume state: {error}"
        );
    }
    Ok(true)
}

/// Report whether the HTTP bridge is running, reaping it if it has exited.
/// Off the main thread: a start holds the bridge's state while it waits for
/// the endpoint to come up.
#[tauri::command]
async fn http_bridge_status(app: AppHandle) -> Result<HttpBridgeStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        Ok(crate::http_bridge::status(
            app.state::<HttpBridgeState>().inner(),
        ))
    })
    .await
    .map_err(|error| format!("HTTP endpoint task failed: {error}"))?
}

/// macOS only: show the Dock icon when a window is visible, and drop it (Accessory
/// activation policy) when the app is only in the menu bar, so Toolport is never in
/// both the Dock and the menu bar at once. No-op on Windows/Linux, which have no
/// such concept and keep their normal taskbar/tray behavior.
#[cfg(target_os = "macos")]
fn set_dock_icon_visible(app: &AppHandle, visible: bool) {
    let policy = if visible {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    };
    let _ = app.set_activation_policy(policy);
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon_visible(_app: &AppHandle, _visible: bool) {}

/// Wayland workaround (SBS-813): a window created hidden and shown later has a
/// stale input region under tao 0.35, so the native titlebar buttons ignore
/// clicks until something forces a surface reconfigure (the user's repro:
/// maximize + restore heals it). Nudge the size by one pixel and back to force
/// that reconfigure invisibly. Fixed upstream in tao 0.36 (tauri-apps/tao#1218,
/// ships with Tauri 2.12) — remove this when the dependency bump lands.
#[cfg(target_os = "linux")]
static WAYLAND_NUDGE_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "linux")]
fn nudge_wayland_input_region(w: &tauri::WebviewWindow) {
    use std::sync::atomic::Ordering;

    if std::env::var("WAYLAND_DISPLAY").is_err() {
        return; // X11 sessions are unaffected.
    }
    // One nudge at a time. `show_main_window` runs on every tray click, second
    // instance, and approval reveal, and each nudge drives the window through
    // maximize -> unmaximize -> set_size over about a second. Overlapping runs
    // would fight each other: one reads `prior` while another has the window
    // maximized, then restores that maximized size as the "real" one. A window
    // already visible enough to be re-shown does not need a second heal anyway.
    if WAYLAND_NUDGE_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    // The reconfigure only heals a MAPPED surface, and `show()` has not mapped
    // it yet when this runs — an immediate resize is a no-op for the bug. Give
    // the compositor a beat to map the window first, off the main thread so a
    // slow map never delays the reveal itself.
    let w = w.clone();
    std::thread::spawn(move || {
        // Cleared however this thread leaves, including the early returns below.
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                WAYLAND_NUDGE_RUNNING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _done = Done;
        std::thread::sleep(std::time::Duration::from_millis(150));
        // A maximized window already has a fresh configure (that's why the
        // manual maximize/restore workaround heals the buttons) — and it's
        // also the state we must not disturb. Fullscreen is the same story with
        // a worse failure: maximize/unmaximize on a fullscreen surface drops
        // fullscreen and leaves the user in a windowed frame they never asked
        // for. Both states are already configured, so there is nothing to heal.
        if w.is_maximized().unwrap_or(false) || w.is_fullscreen().unwrap_or(false) {
            return;
        }
        // A plain 1px resize was tested and does NOT heal the input region;
        // only the maximize state change does. The flick can be briefly
        // visible — the lesser evil next to dead window controls.
        //
        // Unmaximize restores broken geometry on this compositor (oversized,
        // titlebar off-screen), so remember the real size and put it back
        // explicitly, then re-center (a no-op where the compositor owns
        // placement, correct everywhere else).
        let prior = w.inner_size().ok();
        let _ = w.maximize();
        std::thread::sleep(std::time::Duration::from_millis(80));
        let _ = w.unmaximize();
        // Unmaximize completes asynchronously (a compositor configure
        // round-trip), and its restore geometry lands AFTER any set_size
        // issued immediately — overwriting it with a broken oversized frame.
        // Wait for the state to actually flip before enforcing a size.
        let mut settled = false;
        for attempt in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if !w.is_maximized().unwrap_or(true) {
                settled = true;
                break;
            }
            // Re-issue periodically: the maximize has already happened, so
            // giving up here would leave the user staring at a maximized window
            // they never asked for. A dropped request is the likely cause, and
            // unmaximize on an already-restored window is a no-op.
            if attempt % 5 == 4 {
                let _ = w.unmaximize();
            }
        }
        if !settled {
            // Out of retries. Restoring the size is unsafe now (the window is
            // still maximized, so the geometry would be wrong), but leaving it
            // maximized is not an option either: one last request, then stop.
            let _ = w.unmaximize();
            return;
        }
        // Clamp the remembered size to the current monitor's usable area. The
        // window-state plugin can hold a size that no longer fits (a broken
        // restore geometry persisted on quit, or a saved state from a larger
        // monitor); restoring it verbatim opens the window below the fold.
        // Clamping here also heals the persisted state: the plugin saves the
        // clamped size on the next quit.
        let target = prior.map(|mut s| {
            if let Ok(Some(mon)) = w.current_monitor() {
                let m = mon.size();
                s.width = s.width.min(m.width * 95 / 100);
                s.height = s.height.min(m.height * 85 / 100);
            }
            s
        });
        if let Some(size) = target {
            for _ in 0..10 {
                let _ = w.set_size(size);
                std::thread::sleep(std::time::Duration::from_millis(50));
                if w.inner_size().map(|s| s == size).unwrap_or(false) {
                    break;
                }
            }
        }
        let _ = w.center();
    });
}

#[cfg(not(target_os = "linux"))]
fn nudge_wayland_input_region(_w: &tauri::WebviewWindow) {}

/// The one Teams pairing attempt in progress. The webview shows its approval
/// prompt from `team-pair` events, so the prompt closes when pairing ends; a
/// native dialog here could not be dismissed from code.
struct TeamPairing {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set once the browser page is open.
    check: Option<String>,
}
static TEAM_PAIRING: Mutex<Option<TeamPairing>> = Mutex::new(None);

fn team_pairing() -> std::sync::MutexGuard<'static, Option<TeamPairing>> {
    TEAM_PAIRING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears its own attempt however its worker ends, including a panic. A newer
/// attempt started after this one finished is left alone.
struct TeamPairGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl TeamPairGuard {
    fn owns(&self, pairing: &TeamPairing) -> bool {
        std::sync::Arc::ptr_eq(&pairing.cancel, &self.0)
    }
}
impl Drop for TeamPairGuard {
    fn drop(&mut self) {
        let mut pairing = team_pairing();
        if pairing.as_ref().is_some_and(|current| self.owns(current)) {
            pairing.take();
        }
    }
}

/// Payload of the `team-pair` event and of `team_pair_state`.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TeamPairEvent {
    /// "pending", "connected", "cancelled" or "failed".
    state: &'static str,
    check: Option<String>,
    message: Option<String>,
}

impl TeamPairEvent {
    fn new(state: &'static str) -> Self {
        Self {
            state,
            check: None,
            message: None,
        }
    }
}

fn deliver_team_pair(app: &AppHandle, origin: String, team: String) {
    show_main_window(app);
    // Already connected here, unless this machine lost its sign-in: then
    // pairing again is exactly how it reconnects.
    if registry::load().is_ok_and(|reg| {
        teams::pair_target_is_current(&reg, &origin, &team)
            && !crate::personal_sync::state(&reg).is_ok_and(|st| st.sign_in_required)
    }) {
        let _ = app.emit("show-teams", ());
        return;
    }
    let cancel = {
        let mut pairing = team_pairing();
        if let Some(current) = pairing.as_ref() {
            // A repeated link brings the waiting prompt back instead of pairing twice.
            if let Some(check) = &current.check {
                let _ = app.emit(
                    "team-pair",
                    TeamPairEvent {
                        check: Some(check.clone()),
                        ..TeamPairEvent::new("pending")
                    },
                );
            }
            return;
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        *pairing = Some(TeamPairing {
            cancel: std::sync::Arc::clone(&cancel),
            check: None,
        });
        cancel
    };
    let pending = TeamPairGuard(std::sync::Arc::clone(&cancel));
    let handle = app.clone();
    app.dialog()
        .message(teams::pairing_confirm_copy(
            &origin,
            crate::registry::load().is_ok_and(|r| r.team.is_some()),
        ))
        .title(tr("Sign in to sync?"))
        .buttons(MessageDialogButtons::OkCancel)
        .show(move |approved| {
            if !approved {
                drop(pending);
                return;
            }
            std::thread::spawn(move || {
                let result = teams::pair_device(&origin, &team, &cancel, |url, check| {
                    if let Some(current) = team_pairing()
                        .as_mut()
                        .filter(|current| pending.owns(current))
                    {
                        current.check = Some(check.to_string());
                    }
                    let _ = handle.emit(
                        "team-pair",
                        TeamPairEvent {
                            check: Some(check.to_string()),
                            ..TeamPairEvent::new("pending")
                        },
                    );
                    let _ = crate::oauth::open_web_url(url);
                });
                drop(pending);
                let event = match result {
                    Ok(reg) => {
                        let _ = handle.emit("team-sync-registry", &reg);
                        TeamPairEvent::new("connected")
                    }
                    Err(e) if e == teams::PAIRING_CANCELLED => TeamPairEvent::new("cancelled"),
                    Err(e) => TeamPairEvent {
                        message: Some(e),
                        ..TeamPairEvent::new("failed")
                    },
                };
                let _ = handle.emit("team-pair", event);
            });
        });
}

/// The waiting approval prompt, for a webview that started listening after the
/// `team-pair` event was sent.
#[tauri::command]
fn team_pair_state() -> Option<TeamPairEvent> {
    team_pairing().as_ref().and_then(|current| {
        current.check.clone().map(|check| TeamPairEvent {
            check: Some(check),
            ..TeamPairEvent::new("pending")
        })
    })
}

/// Stop waiting for browser approval. The unredeemed request expires on the server.
#[tauri::command]
fn team_pair_cancel() {
    if let Some(current) = team_pairing().as_ref() {
        current
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn close_to_tray(tray_created: bool, host_present: bool) -> bool {
    tray_created && host_present
}

#[cfg(target_os = "linux")]
fn tray_host_present() -> bool {
    use gio::prelude::*;
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return false;
    };
    bus.call_sync(
        Some("org.kde.StatusNotifierWatcher"),
        "/StatusNotifierWatcher",
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(
            &(
                "org.kde.StatusNotifierWatcher",
                "IsStatusNotifierHostRegistered",
            )
                .to_variant(),
        ),
        None,
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    )
    .ok()
    .and_then(|reply| reply.child_value(0).as_variant())
    .and_then(|value| value.get::<bool>())
    .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn tray_host_present() -> bool {
    let class: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    // Windows owns this class for Explorer's notification area.
    unsafe {
        !windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(class.as_ptr(), std::ptr::null())
            .is_null()
    }
}

#[cfg(target_os = "macos")]
fn tray_host_present() -> bool {
    true
}

fn usable_tray(app: &AppHandle) -> bool {
    close_to_tray(app.tray_by_id("main").is_some(), tray_host_present())
}

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        // A visible window means the app should own a Dock icon again (macOS).
        set_dock_icon_visible(app, true);
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        nudge_wayland_input_region(&w);
        // Tell visibility-aware UI observers that the window is visible again.
        // Required Teams synchronization continues independently in Rust. The webview's Page Visibility API doesn't report Tauri
        // tray show/hide on Windows, so this event is the authoritative signal (see the
        // visibility observers and `main_window_visible`).
        let _ = app.emit("team-window-visible", true);
    }
}

/// Whether the main window is currently shown (vs hidden to the tray). Seeds the frontend
/// UI visibility observers on mount - live changes come via the `team-window-visible`
/// event emitted from show/hide. Defaults to visible if the window is missing or the platform
/// query fails. This does not control Teams synchronization.
#[tauri::command]
fn main_window_visible(app: AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(true)
}

/// Reflect the pending-approval count on the tray tooltip, so a glance at the tray
/// tells you something is waiting even with the window hidden (complements the OS
/// notification the broker already fires). Best-effort.
fn update_tray_tooltip(app: &AppHandle) {
    let pending = app
        .try_state::<approval_broker::ApprovalBroker>()
        .map(|b| b.list().len())
        .unwrap_or(0);
    if let Some(menu) = app.try_state::<TrayMenuState>() {
        let _ = menu.pending_approvals.set_enabled(pending > 0);
        let _ = menu.pending_approvals.set_text(trf(
            "Pending approvals ({count})",
            &[("count", &pending.to_string())],
        ));
        let _ = menu.open.set_text(tr("Open Toolport"));
        let _ = menu.check_updates.set_text(tr("Check for updates"));
        let _ = menu.quit.set_text(tr("Quit Toolport"));
    }
    if let Some(tray) = app.tray_by_id("main") {
        let tip = if pending > 0 {
            if pending == 1 {
                tr("Toolport - 1 request awaiting action")
            } else {
                trf(
                    "Toolport - {count} requests awaiting action",
                    &[("count", &pending.to_string())],
                )
            }
        } else {
            "Toolport".to_string()
        };
        let _ = tray.set_tooltip(Some(tip));
    }
}

/// The first time the window is closed to the tray, tell the user it's still running
/// (so a background HITL gate isn't a surprise) and how to fully quit. Once ever: a
/// marker file in the data dir gates it.
fn maybe_show_tray_hint(app: &AppHandle) {
    let Some(dir) = registry::conduit_dir() else {
        return;
    };
    let marker = dir.join(".tray-hint-shown");
    if marker.exists() {
        return;
    }
    let _ = std::fs::write(&marker, b"1");
    let _ = app
        .notification()
        .builder()
        .title(tr("Toolport is still running"))
        .body(
            tr("It stays in your tray so it can hold tool calls for your approval. Quit it any time from the tray icon."),
        )
        .show();
}

/// Build the system-tray (Windows) / menu-bar (macOS) icon. The menu exposes the two
/// background actions users need without hunting through a hidden window: pending
/// approvals and update checks. Quit fully exits (the run-loop's Exit handler tears
/// down the HTTP bridge); closing the window only hides it (see the window-event
/// handler), so the gateway/broker keep running and HITL stays live.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "tray_open", tr("Open Toolport"), true, None::<&str>)?;
    let approvals = MenuItem::with_id(
        app,
        "tray_approvals",
        trf("Pending approvals ({count})", &[("count", "0")]),
        false,
        None::<&str>,
    )?;
    let check_updates = MenuItem::with_id(
        app,
        "tray_check_updates",
        tr("Check for updates"),
        true,
        None::<&str>,
    )?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "tray_quit", tr("Quit Toolport"), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &approvals, &check_updates, &sep, &quit])?;
    app.manage(TrayMenuState {
        pending_approvals: approvals,
        open,
        check_updates,
        quit,
    });

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Toolport")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray_open" => show_main_window(app),
            "tray_approvals" => {
                let should_emit = app
                    .try_state::<PendingTrayApprovals>()
                    .is_none_or(|state| should_emit_tray_approvals(state.inner()));
                show_main_window(app);
                if should_emit {
                    let _ = app.emit("tray-open-approvals", ());
                }
            }
            "tray_check_updates" => {
                show_main_window(app);
                let _ = app.emit("tray-check-updates", ());
            }
            "tray_quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    // macOS: use a monochrome glyph rendered as a template image, so the menu bar
    // tints it to match every other status item (white on the dark bar) instead of
    // showing the full-color app icon. Every other platform keeps the colored icon.
    #[cfg(target_os = "macos")]
    {
        let glyph =
            tauri::image::Image::from_bytes(include_bytes!("../icons/tray-mac-template.png"))?;
        builder = builder.icon(glyph).icon_as_template(true);
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    update_tray_tooltip(app);
    Ok(())
}

/// Launch-at-login enable. On Linux this writes the XDG autostart entry with
/// `$APPIMAGE` when set, so AppImage sessions do not register the FUSE mount
/// (`/tmp/.mount_*`) that `current_exe` returns. Other platforms keep the
/// autostart plugin (`current_exe`).
#[tauri::command]
fn enable_launch_at_login(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::autostart::enable_linux(&app.package_info().name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use tauri_plugin_autostart::ManagerExt;
        app.autolaunch().enable().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn disable_launch_at_login(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::autostart::disable_linux(&app.package_info().name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use tauri_plugin_autostart::ManagerExt;
        app.autolaunch().disable().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn is_launch_at_login_enabled(app: AppHandle) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        crate::autostart::is_enabled_linux(&app.package_info().name)
    }
    #[cfg(target_os = "windows")]
    {
        return crate::windows_autostart::is_enabled(&app.package_info().name);
    }
    #[cfg(target_os = "macos")]
    {
        use tauri_plugin_autostart::ManagerExt;
        app.autolaunch().is_enabled().map_err(|e| e.to_string())
    }
}

/// Open a web link in the user's browser.
///
/// This replaces `tauri-plugin-opener` for the frontend. The plugin spawns with
/// our inherited environment and offers no hook to change it, so under an
/// AppImage the browser it launches inherits the bundle's library paths and dies
/// on `undefined symbol` before drawing anything (see `hostenv`). Going through
/// `oauth::open_browser` gives every link the same sanitised spawn the OAuth
/// sign-in already uses, on all three platforms.
///
/// SECURITY: some of these URLs come from registry/vendor data, which is not
/// fully trusted. `openUrl.ts` refuses anything that is not an `http`/`https`
/// URL with a non-link-local host; this is the matching guard on the IPC
/// boundary, which the renderer cannot talk its way around.
#[tauri::command]
fn open_external(url: String) -> Result<(), String> {
    crate::oauth::open_web_url(&url)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before anything can resolve a secret: the shell's stderr (a terminal, the
    // journal, or a console) and its children's are redacted from here on.
    crate::daemon_log::install_stderr_redaction();
    // The relay can only remove values it knows: learn the inline ones now,
    // off the startup path. Vault values are learned when first read for use,
    // so a hidden start never raises a keyring prompt.
    let _ = std::thread::Builder::new()
        .name("toolport-secret-preload".into())
        .spawn(crate::secret_refs::preload_inline_secrets);
    let _ = crate::i18n::initialize();
    // `generate_context!()` must expand exactly once in this crate: on macOS dev
    // builds each expansion embeds a `_EMBED_INFO_PLIST` byte section, and two
    // collide at codegen ("symbol is already defined"). Both startup paths share
    // this one Context; exactly one of them consumes it.
    let context = tauri::generate_context!();
    let registry = match registry::load_for_desktop_startup() {
        Ok(registry) => registry,
        Err(error) => {
            run_registry_startup_failure(error, context);
            return;
        }
    };

    // Migrate legacy keychain secrets into the data-protection keychain (the
    // team-scoped shared access group) in the background. On macOS, older versions
    // of Toolport stored secrets as per-app-ACL keychain items that trigger a
    // password prompt every time a freshly-signed app/gateway reads them. This
    // moves each value into the data-protection keychain, which the separately
    // signed gateway reads with NO prompt across updates — read each value, write +
    // verify the data-protection copy, then delete the legacy item (no secret is
    // lost; an item that can't move is left in place). Guarded by a marker file so
    // it runs once. Only the app runs this (the gateway is read-only). Best-effort:
    // failures are logged but never block startup.
    {
        let reg = registry.clone();
        std::thread::spawn(move || {
            // Collect every secret key the registry knows about: env vars marked
            // secret, plus the reserved keys for remote servers and team tokens.
            let mut keys: Vec<(String, String)> = Vec::new();
            for server in &reg.servers {
                for e in &server.env {
                    if e.secret {
                        keys.push((server.id.clone(), e.key.clone()));
                    }
                }
                if server.url.is_some() {
                    // Remote servers store both the auth token and OAuth state.
                    keys.push((server.id.clone(), secrets::HTTP_AUTH_KEY.to_string()));
                    keys.push((server.id.clone(), remote::OAUTH_STATE_KEY.to_string()));
                }
            }
            // Team member token (one global slot, not per-server).
            keys.push((
                teams::TEAM_TOKEN_SERVER.to_string(),
                teams::TEAM_TOKEN_KEY.to_string(),
            ));
            let report = secrets::migrate_secrets_to_dpk(&keys);
            if report.migrated > 0 || report.failed > 0 {
                eprintln!(
                    "toolport: keychain migration complete ({} entries moved to data-protection keychain, {} failed, {} not found)",
                    report.migrated, report.failed, report.not_found
                );
            }
        });
    }

    if !registry.live_inspect {
        inspect::clear();
    }

    tauri::Builder::default()
        // Single-instance must be registered first. With its `deep-link` feature
        // a second launch carrying a conduit:// URL is forwarded to the deep-link
        // plugin's on_open_url (set up below); here we just focus the window.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // A second launch (or clicking the app while it's hidden in the tray) should
            // bring the window back, not just focus a hidden window.
            show_main_window(app);
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        // Launch at login (opt-in via Settings). `--hidden` is passed on auto-launch so
        // the app starts to the tray without flashing a window (see setup()).
        // Linux AppImage sessions do not use this plugin's path: Settings goes
        // through enable_launch_at_login, which writes $APPIMAGE (SBS-844).
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        // Remember where the user put the window (SBS-144). Without this every cold
        // start reopens at the fixed 1240x820 centered geometry from tauri.conf.json,
        // undoing a resize or a move on every quit, reboot, and update relaunch.
        //
        // VISIBLE is skipped deliberately: the window is configured `visible: false` and
        // shown by `setup()` (or kept hidden for a `--hidden` autostart into the tray).
        // Letting the plugin restore visibility would fight that and flash a window on
        // every launch-at-login.
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        - tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .manage(Mutex::new(registry))
        .manage(Mutex::new(HttpBridge::default()))
        .manage(PendingShare::default())
        .manage(PendingTrayApprovals::default())
        .manage(RestartAdvice::default())
        .invoke_handler(crate::activity_revision_ipc::handler(tauri::generate_handler![
            detect_clients,
            list_client_recoveries,
            retry_client_recovery,
            prepare_client_recovery_discard,
            discard_client_recovery,
            refresh_client_recovery_notice,
            refresh_client_recovery_status,
            dismiss_client_recovery,
            t3_code_revision,
            t3_code_other_instances,
            client_location_types,
            add_client_location,
            remove_client_location,
            get_registry,
            get_ui_language,
            get_ui_language_suggestion,
            set_ui_language,
            take_registry_recovery_notice,
            import_servers,
            preview_import_servers,
            parse_server_snippet,
            add_snippet_servers,
            add_server,
            add_server_with_rows,
            update_server,
            remove_server,
            set_server_enabled,
            create_profile,
            set_default_access,
            set_access_server,
            delete_profile,
            dismiss_access_upgrade_notice,
            dismiss_removed_features_notice,
            open_exports_dir,
            set_folder_profiles,
            set_profile_server_tools,
            install_gateway,
            uninstall_gateway,
            disconnect_all_clients,
            data_removal_plan,
            remove_toolport_data,
            migrate_client,
            preview_client_setup,
            keyring_locked_after,
            preview_gateway_settings,
            set_secret,
            set_secret_reference,
            test_secret_reference,
            secret_reference_providers,
            set_launch_secret,
            set_launch_input_value,
            delete_secret,
            set_client_credentials,
            clear_client_credentials,
            has_client_secret,
            secret_status,
            release_activity_revision,
            activity_health,
            get_audit_log,
            get_client_sessions,
            audit_stats,
            get_security_events,
            activity_safety,
            get_baseline_notice,
            savings_summary,
            gather_diagnostics,
            probe_servers,
            test_server,
            probe_registered,
            list_server_tools,
            list_server_resources,
            list_server_prompts,
            read_resource,
            get_prompt,
            add_http_client,
            remove_http_client,
            call_tool,
            cancel_tool_call,
            set_tool_enabled,
            set_tool_pinned,
            set_safety_level,
            list_pending_approvals,
            decide_approval,
            list_allowed_tools,
            revoke_allowed_tool,
            set_tool_override,
            clear_tool_override,
            set_live_inspect,
            get_inspect_log,
            clear_inspect_log,
            get_search_traces,
            clear_activity_logs,
            list_tool_identities,
            set_pii_redaction,
            list_quarantined,
            get_quarantine_definition,
            release_quarantine,
            release_all_quarantine,
            set_lazy_discovery,
            set_code_mode,
            set_client_discovery,
            personal_sync_local_only,
            personal_sync_portable,
            personal_sync_portable_many,
            reconnect_sync,
            personal_sync_resolve_conflict,
            personal_sync_finish_selection,
            personal_sync_new_servers_local_only,
            team_connect,
            team_join_poll,
            team_sync,
            team_sync_wait,
            main_window_visible,
            team_instructions_status,
            skills_inventory,
            set_skill_state,
            fix_skill_issue,
            open_skill_path_with,
            skill_open_apps,
            remove_skill,
            dismiss_skill_issue,
            open_skill_path,
            team_sync_status,
            team_disconnect,
            team_push_preview,
            team_pair_state,
            team_pair_cancel,
            team_use_managed,
            team_account_link,
            team_push,
            team_review,
            team_open_confirmation,
            set_auth_token,
            clear_auth_token,
            has_auth_token,
            authenticate_oauth,
            start_oauth_attempt,
            cancel_oauth_attempt,
            probe_auth,
            popular_catalog,
            search_catalog,
            open_data_dir,
            open_gateway_log,
            set_all_enabled,
            export_config,
            export_config_to_path,
            export_audit_to_path,
            share_stack,
            fetch_shared_setup,
            take_pending_shared,
            take_pending_tray_approvals,
            import_config,
            read_setup_file,
            preview_import,
            start_http_bridge,
            stop_http_bridge,
            http_bridge_status,
            retry_http_bridge,
            stop_spawned_gateways,
            recover_update_gateways,
            stop_stale_gateways,
            clients_needing_restart,
            enable_launch_at_login,
            disable_launch_at_login,
            is_launch_at_login_enabled,
            open_external,
        ]))
        // Only a usable tray can keep a closed window reachable. Without one,
        // close exits through the normal run-loop cleanup.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    if !usable_tray(window.app_handle()) {
                        window.app_handle().exit(0);
                        return;
                    }
                    api.prevent_close();
                    let _ = window.hide();
                    // Hidden to the tray => menu-bar only, so drop the Dock icon (macOS).
                    set_dock_icon_visible(window.app_handle(), false);
                    // Notify visibility-aware UI observers; the native Teams worker
                    // continues config delivery and reporting while the window is hidden.
                    let _ = window.app_handle().emit("team-window-visible", false);
                    maybe_show_tray_hint(window.app_handle());
                }
            }
        })
        .setup(|app| {
            let handle = app.handle();

            // AppImage launch-at-login: if a previous session registered the
            // ephemeral FUSE mount, rewrite Exec to $APPIMAGE (SBS-844).
            #[cfg(target_os = "linux")]
            crate::autostart::repair_linux(&app.package_info().name);

            // Build the tray icon, then show the window - unless launched with `--hidden`
            // (auto-start at login), in which case we start straight to the tray. The
            // window is created hidden (visible:false) so a normal launch never flashes.
            if let Err(error) = build_tray(handle) {
                eprintln!("toolport: tray unavailable: {error}");
            }
            let start_hidden = std::env::args().any(|a| a == "--hidden");
            if start_hidden && usable_tray(handle) {
                // Auto-start at login goes straight to the tray: menu-bar only, no
                // Dock icon until the user opens the window.
                set_dock_icon_visible(handle, false);
            } else {
                show_main_window(handle);
            }

            // Keep the tray tooltip's pending-approval count fresh as calls are held and
            // resolved (the broker emits these; the window may be hidden in the tray).
            let h = handle.clone();
            app.listen("approval-pending", move |_| update_tray_tooltip(&h));
            let h = handle.clone();
            app.listen("approval-resolved", move |_| update_tray_tooltip(&h));

            // Mirror external registry changes (an agent toggling a server through
            // the gateway) back into the app and the UI, in a background thread.
            let handle = app.handle().clone();
            std::thread::spawn(move || watch_registry_for_app(handle));

            // One-time, idempotent migrations on launch:
            //   1. Rename the data-dir leaf Conduit → Toolport when safe (legacy
            //      installs keep working on the old leaf until this succeeds).
            //   2. Publish the versioned gateway binary into that dir.
            //   3. Re-point client configs that still use the conduit entry name,
            //      CONDUIT_* env keys, conduit-gateway binary, or the old data-dir
            //      path. Surgical + backed up; a no-op once every client is current.
            // Handle for the migration thread: the reaper at the end of it needs
            // HttpBridgeState so a stopped bridge can be brought back (SOU-418).
            let migrate_handle = app.handle().clone();
            std::thread::spawn(move || {
                // A data-dir override is a separate Toolport instance. Its bundled
                // gateway and bridge belong to that instance, but the detected AI
                // client configs and startup hooks live in the user's normal home.
                // Do not redirect those clients to this instance on launch.
                let isolated_data_dir =
                    crate::brand::env_var_os("TOOLPORT_DATA_DIR", "CONDUIT_DATA_DIR").is_some();
                // Prefer a quiet data-dir rename before publishing/repointing so the
                // new bin path is under Toolport and client configs get that path.
                // Gateways holding files open may block the rename; we then keep the
                // legacy leaf and still repoint names/env keys.
                if !isolated_data_dir {
                    if let Some(migrated) = registry::migrate_legacy_data_dir() {
                        eprintln!(
                            "toolport: migrated data directory to {}",
                            migrated.display()
                        );
                    }
                }
                match crate::gateway_publish::publish_bundled_gateway() {
                    Ok(Some(published)) => eprintln!("toolport: published client gateway at {}", published.display()),
                    Ok(None) => {}
                    Err(error) => {
                        crate::daemon::add_status_note("Gateway publication incomplete. Retry after fixing data directory access.");
                        eprintln!("toolport: gateway publication incomplete: {error}");
                        let _ = migrate_handle.notification().builder().title(tr("Gateway publication incomplete"))
                            .body(tr("The gateway manifest could not be saved. Fix data directory access and reopen Toolport.")).show();
                    }
                }
                // An in-app update deliberately stops the supervised HTTP child
                // before replacing files. The durable intent carries its exact
                // port and bearer across relaunch, so the newly installed app
                // restores connectivity without rotating credentials.
                match resume_http_bridge_after_update(
                    migrate_handle.state::<HttpBridgeState>().inner(),
                    migrate_handle.state::<RegistryState>().inner(),
                ) {
                    Ok(true) => eprintln!(
                        "toolport: restored the HTTP endpoint after the in-app update"
                    ),
                    Ok(false) => {}
                    Err(error) => eprintln!(
                        "toolport: could not restore the HTTP endpoint after the in-app update: {error}"
                    ),
                }
                restore_http_bridge_on_start(migrate_handle.clone());
                // Ownership map from disk (this launch thread has no RegistryState handle).
                if !isolated_data_dir {
                    let managed_snapshot = registry::load()
                        .map(|r| r.client_managed_entries)
                        .unwrap_or_default();
                    let repoint = clients::repoint_stale_gateways(&managed_snapshot);
                    clients::backup_vault::note_startup_deferred(!repoint.deferred.is_empty());
                    if !repoint.repointed.is_empty() {
                        let ids: Vec<&str> = repoint
                            .repointed
                            .iter()
                            .map(|(id, _)| id.as_str())
                            .collect();
                        eprintln!(
                            "toolport: re-pointed {} client config(s) to the renamed gateway: {}",
                            repoint.repointed.len(),
                            ids.join(", ")
                        );
                        // Refresh ownership records for everything we rewrote (SOU-406).
                        if let Err(error) = crate::gateway_publish::persist_repointed_ownership(&repoint.repointed) {
                            crate::daemon::add_status_note("Client configs updated, but ownership state was not saved. Retry after fixing registry access.");
                            eprintln!("toolport: client configs updated, but ownership state was not saved: {error}");
                            let _ = migrate_handle.notification().builder().title(tr("Client update incomplete"))
                                .body(tr("Client configs changed, but their ownership state could not be saved. Fix registry access and reopen Toolport.")).show();
                        }
                    }
                    if !repoint.customized.is_empty() {
                        eprintln!(
                            "toolport: left {} client config(s) alone (custom configuration): {}",
                            repoint.customized.len(),
                            repoint.customized.join(", ")
                        );
                    }
                    if !repoint.failed.is_empty() {
                        // A client that needed migrating and could not be written stays
                        // on a superseded gateway until someone notices. Keep it
                        // distinguishable from "nothing to do" at the call site too,
                        // not just in the gateway log.
                        eprintln!(
                            "toolport: FAILED to re-point {} client config(s); they will keep \
                             launching their previous gateway: {}",
                            repoint.failed.len(),
                            repoint
                                .failed
                                .iter()
                                .map(|(id, why)| format!("{id} ({why})"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    // Remove the retired agent activity sensor's hook entries once. 2.0
                    // cut the feature; entries an earlier release installed stay harmless
                    // (the subcommand is a no-op) but should go. Guarded by a data-dir
                    // marker, so this scans once ever.
                    hooks::cleanup_on_startup();
                    // One-time removal of the retired agent guard hook entries, then the
                    // marker file stops it running again.
                    guard_cleanup::run_once();
                }

                // Stop obsolete gateway processes. Path-based identity on all OS
                // (SOU-414); not gated on repoint (SOU-306).
                //
                // Reaping alone does NOT always deliver new gateway code. A client reads
                // its config once at its own startup and caches the spawn command. Where
                // that cached path is replaced in place the next spawn picks up the new
                // binary and the reap is sufficient. Where the path is one an upgrade
                // never rewrites (a versioned filename, or an install location the app has
                // since moved away from) the client relaunches the same obsolete binary
                // and only restarting that application fixes it. Do not restate the old
                // claim that no agent restart is needed; it was false for every client
                // observed in the SOU-418 smoke pass (SOU-435).
                //
                // Pass resolve_gateway_path so the nested macOS helper /
                // AppImage stable path is kept even when publish is Windows-only.
                //
                // Run once immediately, then again after a short delay so a client that
                // race-respawns an old path between repoint and the first kill is cleaned up
                // without another full app restart.
                //
                // Both passes go through `reap_stale_and_restore_bridge` so a supervised
                // HTTP bridge the reaper stops (correctly, when its binary was replaced)
                // comes back instead of leaving HTTP/OpenAPI clients dark (SOU-418).
                //
                // The FIRST pass is the one that can see the restart advice: it runs
                // before anything has been killed, so its snapshot still holds the
                // obsolete gateways their clients spawned. The delayed pass contributes
                // whatever raced in after it, which the union in `RestartAdvice`
                // folds together rather than overwriting.
                let advice_state = migrate_handle.state::<RestartAdvice>();
                let stale = reap_stale_and_restore_bridge(
                    migrate_handle.state::<HttpBridgeState>().inner(),
                    advice_state.inner(),
                );
                log_reap_outcome("stale reaper", &stale);
                announce_restart_needed(&migrate_handle, &stale.needs_restart);
                // What the user has already been told about. The delayed pass reads
                // the MERGED list, which by design still contains everything the
                // first pass found, so announcing it wholesale would toast the same
                // apps twice three seconds apart. Only genuinely new clients are
                // worth interrupting for; the Settings panel is the durable view.
                let already_announced: Vec<u32> =
                    stale.needs_restart.iter().map(|c| c.client_pid).collect();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let again = reap_stale_and_restore_bridge(
                        migrate_handle.state::<HttpBridgeState>().inner(),
                        migrate_handle.state::<RestartAdvice>().inner(),
                    );
                    log_reap_outcome("delayed reaper", &again);
                    let newly_found = unannounced(&already_announced, again.needs_restart);
                    announce_restart_needed(&migrate_handle, &newly_found);

                    // Only now delete old gateway binaries (SOU-484). Both reaper
                    // passes have run, so clients that were going to respawn an
                    // obsolete image have done so and are recorded in the advice;
                    // deleting one a client still spawns would break it outright
                    // rather than leave it on old code. Last, and deliberately
                    // after the delay, because every input this needs is evidence
                    // the passes above produced.
                    let advised = migrate_handle
                        .state::<RestartAdvice>()
                        .current()
                        .into_iter()
                        .map(|c| c.gateway)
                        .collect();
                    crate::gateway_publish::prune_published_gateways(
                        clients::referenced_gateway_paths(),
                        advised,
                    );
                });
            });

            // Start the human-approval broker: it publishes a loopback endpoint that every
            // gateway process dials into, and holds gated tool calls until the user approves
            // or denies them here. Always managed so the approve/deny commands have state.
            let broker = approval_broker::start(app.handle().clone());
            app.manage(broker);
            start_team_lifecycle(app.handle());

            // toolport://import?s=<id> (and legacy conduit://) deep links open the
            // shared-stack import. The installer registers the schemes; we also
            // register at runtime so they work unpackaged (dev). Three delivery
            // paths are covered:
            //   - cold start (app launched by the link): the URL is in this
            //     process's launch args, read via get_current();
            //   - already running (second launch): the single-instance plugin
            //     forwards the URL to on_open_url;
            //   - macOS: the OS delivers via on_open_url at launch and runtime.
            // Cold starts can arrive before the UI is listening, so the id is also
            // stashed for the frontend to claim on mount (take_pending_shared).
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    let _ = app.deep_link().register("toolport");
                    let _ = app.deep_link().register("conduit");
                }

                // Cold start: the URL(s) the app was launched with.
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    for url in urls {
                        if let Some((origin,team)) = teams::parse_pair_link(url.as_str()) { deliver_team_pair(app.handle(), origin, team); }
                        else if let Some(id) = parse_share_url(url.as_str()) {
                            deliver_shared_import(app.handle(), id);
                        }
                    }
                }

                // While running (and macOS launch): delivered as an event.
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        if let Some((origin,team)) = teams::parse_pair_link(url.as_str()) { deliver_team_pair(&handle, origin, team); }
                        else if let Some(id) = parse_share_url(url.as_str()) {
                            deliver_shared_import(&handle, id);
                        }
                    }
                });
            }
            Ok(())
        })
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Never orphan the HTTP bridge: kill the supervised child on exit.
            if matches!(
                event,
                tauri::RunEvent::Exit | tauri::RunEvent::ExitRequested { .. }
            ) {
                if let Some(state) = app_handle.try_state::<HttpBridgeState>() {
                    let mut bridge =
                        state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(mut child) = bridge.child.take() {
                        let _ = child.kill();
                    }
                }
            }
            // On FINAL exit only (not a cancelable ExitRequested), remove the approval
            // endpoint descriptor so a gateway dialing after we're gone reads no broker
            // (a clean Unreachable) rather than connecting to the dead port we left behind.
            if matches!(event, tauri::RunEvent::Exit) {
                // Land any queued audit/savings/search-trace lines before the app exits.
                crate::telemetry::shutdown();
                // Quitting with no client connected leaves no gateway behind.
                crate::daemon::stop_when_idle_on_app_quit();
                if let Some(stop) = app_handle.try_state::<TeamLifecycleStop>() {
                    stop.0.store(true, std::sync::atomic::Ordering::Release);
                }
                crate::oauth_controller::cancel_all_attempts();
                if let Some(broker) = app_handle.try_state::<approval_broker::ApprovalBroker>() {
                    broker.clear_endpoint();
                }
                // Tauri exits the process after this event; land the last
                // redacted stderr lines first.
                crate::daemon_log::flush_stderr_relay(std::time::Duration::from_millis(500));
            }
        });
}

/// Start only the native recovery dialog when the registry cannot be loaded safely. The
/// normal app (and therefore every mutating command) is never initialized with an invented
/// empty registry. Closing the dialog exits; the user can then resolve a stuck lock or restore
/// one of the preserved backup/unreadable files before relaunching (SOU-331).
fn run_registry_startup_failure(error: String, context: tauri::Context) {
    let _ = crate::i18n::initialize();
    let message = registry_startup_failure_message(registry::resolved_path().as_deref(), &error);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            let handle = app.handle().clone();
            app.dialog()
                .message(message)
                .title(tr("Toolport could not start safely"))
                .kind(MessageDialogKind::Error)
                .buttons(MessageDialogButtons::OkCustom(tr("Close Toolport")))
                .show(move |_| handle.exit(1));
            Ok(())
        })
        .run(context)
        .expect("error while showing the Toolport registry recovery dialog");
}

fn registry_startup_failure_message(path: Option<&std::path::Path>, error: &str) -> String {
    let path = path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| tr("the Toolport data directory"));
    // Version skew has a different fix from corruption: restoring a backup or
    // moving the file aside is the wrong advice when the file is simply newer.
    if registry::is_newer_version_error(error) {
        return trf("Toolport stopped before touching your registry because it was written by a newer version.\n\n{error}\n\nRegistry: {path}", &[("error", error), ("path", &path)]);
    }
    trf("Toolport could not safely load its registry, so it stopped before showing or saving an empty configuration. Your registry was not replaced.\n\nClose any other Toolport processes and try again. If the problem continues, restore a registry backup or move the unreadable registry aside, then reopen Toolport.\n\nRegistry: {path}\n\nError: {error}", &[("path", &path), ("error", error)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity::build_tool_identities;
    use crate::registry::{arg_looks_secret, redact_url_userinfo};
    use crate::registry_controller::import_client_servers_for_migration;
    use registry::EnvVar;

    #[test]
    fn blocking_commands_run_in_the_order_they_arrived() {
        // Workers start in reverse ticket order, as a busy pool might schedule them;
        // each must still wait its turn, so the later write cannot land first.
        let order: &'static CommandOrder = Box::leak(Box::new(CommandOrder {
            next: std::sync::atomic::AtomicU64::new(0),
            serving: Mutex::new(0),
            turn: std::sync::Condvar::new(),
        }));
        let tickets: Vec<u64> = (0..4).map(|_| order.take_ticket()).collect();
        let ran = std::sync::Arc::new(Mutex::new(Vec::new()));
        let workers: Vec<_> = tickets
            .into_iter()
            .rev()
            .map(|ticket| {
                let ran = ran.clone();
                std::thread::spawn(move || {
                    let _turn = order.wait_for(ticket);
                    ran.lock().unwrap().push(ticket);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(*ran.lock().unwrap(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn a_panicking_command_still_hands_over_its_turn() {
        let order: &'static CommandOrder = Box::leak(Box::new(CommandOrder {
            next: std::sync::atomic::AtomicU64::new(0),
            serving: Mutex::new(0),
            turn: std::sync::Condvar::new(),
        }));
        let first = order.take_ticket();
        let second = order.take_ticket();
        let panicked = std::thread::spawn(move || {
            let _turn = order.wait_for(first);
            panic!("command failed");
        })
        .join();
        assert!(panicked.is_err());
        let _turn = order.wait_for(second);
    }

    #[test]
    fn editor_test_server_snapshot_clears_recreated_credentials_before_connecting() {
        use crate::registry_controller::{EditorSnapshot, EDITOR_SAVE_RACE};
        crate::secrets::tests::with_isolated_vault(|| {
            let entry: ServerEntry = serde_json::from_value(serde_json::json!({
                "id": "probe", "name": "Probe", "transport": "stdio",
                "command": "synthetic-nonexistent-toolport-test-program",
                "env": [{"key": "TOKEN", "secret": true}]
            }))
            .unwrap();
            let registry = Registry {
                servers: vec![entry.clone()],
                secrets_generation: 7,
                ..Default::default()
            };
            registry::save(&registry).unwrap();
            crate::secrets::set_secret("probe", "TOKEN", "synthetic-old-token").unwrap();

            let saved = tauri::async_runtime::block_on(test_server(entry.clone(), None)).unwrap();
            assert!(!saved.ok);
            assert!(!saved.auth_required);
            assert!(!saved.error.unwrap().contains("missing secret 'TOKEN'"));
            let snapshot = EditorSnapshot {
                secrets_generation: Some(7),
                ..Default::default()
            };
            let cleared =
                tauri::async_runtime::block_on(test_server(entry.clone(), Some(snapshot))).unwrap();
            assert!(!cleared.ok);
            assert!(cleared.auth_required);
            assert!(cleared.error.unwrap().contains("missing secret 'TOKEN'"));
            assert_eq!(
                crate::secrets::get_vault_secret_result("probe", "TOKEN")
                    .unwrap()
                    .as_deref(),
                Some("synthetic-old-token")
            );
            let stale = EditorSnapshot {
                secrets_generation: Some(6),
                ..Default::default()
            };
            assert_eq!(
                tauri::async_runtime::block_on(test_server(entry, Some(stale))).unwrap_err(),
                crate::i18n::lookup(EDITOR_SAVE_RACE)
            );
        });
    }

    fn unique_update_test_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "toolport-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Failure mode: with the endpoint left on, every start read its saved
    /// bearer token, and a locked keyring asked to be unlocked.
    #[test]
    fn a_start_with_the_endpoint_left_on_never_asks_to_unlock_the_keyring() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry {
                http_bridge_enabled: true,
                http_bridge_port: Some(1),
                ..Default::default()
            })
            .unwrap();
            let state = HttpBridgeState::default();
            let mut restored = None;
            let prompts = crate::secrets::locked_store::prompts_during(|| {
                restored = Some(restore_persisted_http_bridge(&state));
            });
            assert!(prompts.is_empty(), "{prompts:?}");
            assert_eq!(restored, Some(Ok(false)));
            assert!(!crate::http_bridge::status(&state).running);
        });
    }

    /// Failure mode: an endpoint waiting for the keyring showed as off, and
    /// its switch started it instead of turning it off; the saved setting
    /// stayed on and the first unlock started it.
    #[test]
    fn turning_off_an_endpoint_that_waits_for_the_keyring_clears_it_for_good() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry {
                http_bridge_enabled: true,
                http_bridge_port: Some(1),
                ..Default::default()
            })
            .unwrap();
            let state = HttpBridgeState::default();
            let registry_state = Mutex::new(registry::load().unwrap());
            let prompts = crate::secrets::locked_store::prompts_during(|| {
                assert_eq!(restore_persisted_http_bridge(&state), Ok(false));
                assert!(crate::http_bridge::status(&state).keyring_locked);
                let stopped = stop_persisted_http_bridge(&state, &registry_state).unwrap();
                assert!(!stopped.running && !stopped.keyring_locked, "{stopped:?}");
            });
            assert!(
                prompts.is_empty(),
                "turning it off read the keyring: {prompts:?}"
            );
            assert!(!registry::load().unwrap().http_bridge_enabled);
            assert!(!crate::http_bridge::waiting_for_keyring(&state));
            // A late restore (the waiter after an unlock) keeps it off.
            assert_eq!(restore_persisted_http_bridge(&state), Ok(false));
            assert!(!crate::http_bridge::status(&state).running);
        });
    }

    /// A token read that fails at start (here: the store refuses it) is a
    /// failed attempt the caller retries while it shows the wait, never a read
    /// that asks to unlock.
    #[test]
    fn a_restore_whose_token_read_fails_is_a_failed_attempt() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry {
                http_bridge_enabled: true,
                http_bridge_port: Some(1),
                ..Default::default()
            })
            .unwrap();
            let state = HttpBridgeState::default();
            let outcome = crate::secrets::tests::with_failed_read(HTTP_BRIDGE_VAULT_KEY, || {
                restore_http_bridge_once(&state)
            });
            assert!(
                matches!(outcome, crate::http_bridge::Restore::Failed(_)),
                "{outcome:?}"
            );
            assert!(!crate::http_bridge::status(&state).running);
        });
    }

    /// Failure mode: turned on for the first time while locked, the endpoint
    /// had no saved token, and every Retry failed with "saved bearer token is
    /// missing". Retry now starts it with a new token and saves it.
    #[test]
    fn retry_starts_an_endpoint_turned_on_before_any_token_was_saved() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry::default()).unwrap();
            let state = HttpBridgeState::default();
            let registry_state = Mutex::new(registry::load().unwrap());
            crate::secrets::locked_store::prompts_during(|| {
                hold_http_bridge_turned_on(&state, &registry_state, Some(1))
                    .unwrap()
                    .expect("held while locked");
            });
            FAKE_BRIDGE_START.with(|fake| fake.set(true));
            let retried = restore_saved_http_bridge(&state, true);
            FAKE_BRIDGE_START.with(|fake| fake.set(false));
            assert_eq!(retried, Ok(true));
            assert_eq!(
                secrets::get_secret(HTTP_BRIDGE_VAULT_SERVER, HTTP_BRIDGE_VAULT_KEY).as_deref(),
                Some("minted-test-token")
            );
            crate::http_bridge::mark_waiting(&state, false);
        });
    }

    /// Failure mode: a Stop between a failed attempt and its wait left the
    /// wait set with the setting off; the desktop restore read that as held,
    /// so it showed "Keyring locked" and polled for good.
    #[test]
    fn a_desktop_restore_that_finds_it_off_clears_the_wait() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry::default()).unwrap();
            let state = HttpBridgeState::default();
            crate::http_bridge::mark_waiting(&state, true);
            assert_eq!(
                restore_http_bridge_once(&state),
                crate::http_bridge::Restore::Off
            );
            assert!(!crate::http_bridge::status(&state).keyring_locked);
        });
    }

    /// Turning it on while the keyring is locked never asks: it saves the
    /// setting and shows the wait; Retry is the one that may ask.
    #[test]
    fn turning_the_endpoint_on_while_the_keyring_is_locked_waits() {
        crate::secrets::tests::with_isolated_vault(|| {
            registry::save(&Registry::default()).unwrap();
            let state = HttpBridgeState::default();
            let registry_state = Mutex::new(registry::load().unwrap());
            let mut held = None;
            let prompts = crate::secrets::locked_store::prompts_during(|| {
                held = Some(hold_http_bridge_turned_on(&state, &registry_state, None));
            });
            assert!(prompts.is_empty(), "{prompts:?}");
            let held = held.unwrap().unwrap().expect("held while locked");
            assert!(held.keyring_locked && !held.running, "{held:?}");
            assert!(registry::load().unwrap().http_bridge_enabled);
            // Unlocked: nothing to hold, so the switch starts it.
            assert!(hold_http_bridge_turned_on(&state, &registry_state, None)
                .unwrap()
                .is_none());
            crate::http_bridge::mark_waiting(&state, false);
        });
    }

    #[test]
    fn close_hides_only_with_a_created_tray_and_registered_host() {
        assert!(close_to_tray(true, true));
        assert!(!close_to_tray(true, false));
        assert!(!close_to_tray(false, true));
        assert!(!close_to_tray(false, false));
    }

    #[test]
    fn stop_http_bridge_failed_kill_keeps_live_state_for_retry() {
        #[cfg(windows)]
        let child = std::process::Command::new("ping")
            .args(["-t", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        #[cfg(not(windows))]
        let child = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .unwrap();

        let child_id = child.id();
        let mut bridge = HttpBridge {
            child: Some(child),
            port: Some(9876),
            token: Some("preserved-secret-token".to_string()),
            proxy_mode: false,
            waiting_for_keyring: false,
        };

        let error = stop_http_bridge_with(&mut bridge, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "kill denied",
            ))
        })
        .expect_err("failed kill must be reported");

        assert!(error.contains("kill denied"));
        assert_eq!(bridge.port, Some(9876));
        assert_eq!(bridge.token.as_deref(), Some("preserved-secret-token"));

        let retained = bridge.child.as_mut().expect("child handle retained");
        assert_eq!(retained.id(), child_id);
        assert!(retained.try_wait().unwrap().is_none());

        retained.kill().unwrap();
        retained.wait().unwrap();
    }
    #[test]
    fn update_http_bridge_intent_round_trips_exact_token_and_clear_failures_surface() {
        let dir = unique_update_test_dir("update-bridge-intent");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("resume.json");
        let intent = UpdateHttpBridgeIntent {
            port: 9876,
            token: "preserved-secret-token".to_string(),
        };

        save_update_http_bridge_intent_to(&path, &intent).unwrap();
        let loaded = load_update_http_bridge_intent_from(&path)
            .unwrap()
            .expect("intent exists");
        assert_eq!(loaded.port, intent.port);
        assert_eq!(loaded.token, intent.token);
        clear_update_http_bridge_intent_at(&path).unwrap();
        assert!(load_update_http_bridge_intent_from(&path)
            .unwrap()
            .is_none());

        let directory_marker = dir.join("not-a-file");
        std::fs::create_dir(&directory_marker).unwrap();
        assert!(clear_update_http_bridge_intent_at(&directory_marker).is_err());
        std::fs::remove_dir(&directory_marker).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn update_http_bridge_readiness_requires_the_exact_bearer_and_identity() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let request = server.recv().unwrap();
                let authorized = request.headers().iter().any(|header| {
                    header.field.equiv("Authorization")
                        && header.value.as_str() == "Bearer exact-secret"
                });
                let response = if authorized {
                    tiny_http::Response::from_string("Toolport gateway (HTTP mode).\n")
                        .with_status_code(200)
                } else {
                    tiny_http::Response::from_string("not authorized").with_status_code(401)
                };
                request.respond(response).unwrap();
            }
        });

        assert!(!http_bridge_identity_ready(port, "wrong-secret"));
        assert!(http_bridge_identity_ready(port, "exact-secret"));
        handle.join().unwrap();
    }

    #[test]
    fn tray_approvals_requests_choose_exactly_one_delivery_mode() {
        let pending = PendingTrayApprovals::default();

        // Before the frontend claims readiness, queue without emitting.
        assert!(!should_emit_tray_approvals(&pending));
        assert!(claim_pending_tray_approvals(&pending));
        assert!(!claim_pending_tray_approvals(&pending));

        // Once ready, deliver live without leaving a queued duplicate.
        assert!(should_emit_tray_approvals(&pending));
        assert!(!claim_pending_tray_approvals(&pending));
    }

    #[test]
    fn registry_startup_failure_is_blocking_and_preserves_the_real_path_and_error() {
        let path = std::path::Path::new(r"C:\Toolport\registry.json");
        let message = registry_startup_failure_message(Some(path), "Corrupt registry: bad json");
        assert!(message.contains("stopped before showing or saving an empty configuration"));
        assert!(message.contains(r"C:\Toolport\registry.json"));
        assert!(message.contains("Corrupt registry: bad json"));
        assert!(message.contains("Your registry was not replaced"));
    }

    /// A failed keychain read must surface as an error, never as "no secret
    /// stored": `Ok(false)` sends the UI down the first-time path and blocks a
    /// user whose secret really is vaulted (SBS-722). The reserved internal
    /// namespace is the one deterministic way to make `get_secret_result` fail
    /// on every platform, and `secrets::get_secret` swallows exactly that error
    /// into `None` -- which is the regression this pins against.
    #[test]
    fn has_client_secret_reports_a_failed_read_as_an_error_not_missing() {
        // The command went async (SBS-813); the probe semantics under test are
        // unchanged, so drive the future to completion on the runtime.
        let result =
            tauri::async_runtime::block_on(has_client_secret("__toolport_internal__".to_string()));
        assert!(
            result.is_err(),
            "a failed secret read must propagate, not resolve to a boolean: {result:?}"
        );
    }

    /// Same fail-closed contract as `has_client_secret` (SBS-841): a locked or
    /// otherwise failed vault read must not resolve to `(key, false)`, which the
    /// Secrets dialog treats as "not vaulted" and would overwrite. The reserved
    /// internal namespace is the deterministic way to make `get_secret_result`
    /// fail on every platform; `get_secret` swallows that into `None`.
    #[test]
    fn secret_status_reports_a_failed_read_as_an_error_not_missing() {
        let result = tauri::async_runtime::block_on(secret_status(
            "__toolport_internal__".to_string(),
            vec!["SOME_KEY".to_string()],
        ));
        assert!(
            result.is_err(),
            "a failed secret read must propagate, not resolve to unvaulted: {result:?}"
        );
    }

    /// An unreadable activity log must reject `audit_stats`, not resolve to
    /// `null` (SBS-873). Activity hides the dashboard on `null`, so a failed
    /// read looked like "no data" while `get_audit_log` on the same file
    /// rejected.
    #[test]
    fn audit_stats_rejects_an_unreadable_activity_log() {
        let _lock = crate::registry::data_dir_test_lock();
        let dir = unique_update_test_dir("audit-stats-unreadable");
        std::fs::create_dir_all(&dir).unwrap();
        let _override = crate::registry::DataDirOverride::set(&dir);
        let path = audit::audit_path().expect("audit path under override");
        // IsADirectory: the log path exists but cannot be read as a file.
        std::fs::create_dir_all(&path).unwrap();

        let result = tauri::async_runtime::block_on(audit_stats());
        assert!(
            result.is_err(),
            "a failed activity-log read must reject, not resolve to null: {result:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other half of the contract: a missing log is an honest empty
    /// dashboard, so a first run still resolves.
    #[test]
    fn audit_stats_resolves_when_the_activity_log_is_missing() {
        let _lock = crate::registry::data_dir_test_lock();
        let dir = unique_update_test_dir("audit-stats-missing");
        std::fs::create_dir_all(&dir).unwrap();
        let _override = crate::registry::DataDirOverride::set(&dir);
        let path = audit::audit_path().expect("audit path under override");
        assert!(!path.exists(), "fixture must not create the log");

        let stats = tauri::async_runtime::block_on(audit_stats())
            .expect("a missing log is an empty dashboard, not a failure");
        assert!(stats.is_object(), "expected aggregated stats: {stats}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn github_with_secret() -> ServerEntry {
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "gh".into(),
            name: "GitHub".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec![],
            env: vec![EnvVar {
                key: "TOKEN".into(),
                value: Some("sk-live-xyz".into()),
                secret: true,
                unknown_fields: Default::default(),
            }],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    #[test]
    fn probe_one_bounded_passes_through_a_fast_failure_well_under_the_timeout() {
        // A bogus command fails to spawn immediately, so the bounded wrapper must
        // return that result promptly (nowhere near PROBE_TIMEOUT) and carry the
        // server id - it only times out for a genuinely hung probe.
        let mut server = plain_server("bogus", "Bogus");
        server.command = Some("toolport-no-such-binary-xyz".into());
        let start = std::time::Instant::now();
        let r = crate::server_runtime::probe_one_bounded(&server);
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "a fast failure must not wait on the timeout"
        );
        assert!(!r.ok);
        assert_eq!(r.server_id, "bogus");
    }

    fn plain_server(id: &str, name: &str) -> ServerEntry {
        ServerEntry {
            enabled: false,
            inherit_env: false,
            id: id.into(),
            name: name.into(),
            transport: "stdio".into(),
            command: Some("x".into()),
            args: vec![],
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        }
    }

    fn detected_mcp_server(name: &str) -> clients::McpServer {
        clients::McpServer {
            name: name.into(),
            transport: "stdio".into(),
            command: Some(name.to_lowercase()),
            args: vec![],
            env_keys: vec![],
            url: None,
        }
    }

    fn detected_mcp_server_with_command(name: &str, command: &str) -> clients::McpServer {
        clients::McpServer {
            command: Some(command.into()),
            ..detected_mcp_server(name)
        }
    }

    fn detected_mcp_server_with_args(
        name: &str,
        command: &str,
        args: &[&str],
    ) -> clients::McpServer {
        clients::McpServer {
            command: Some(command.into()),
            args: args.iter().map(|arg| (*arg).into()).collect(),
            ..detected_mcp_server(name)
        }
    }

    fn detected_client(
        id: &str,
        servers: Vec<&str>,
        plugin_servers: Vec<&str>,
    ) -> clients::DetectedClient {
        clients::DetectedClient {
            discovery: clients::discovery_capabilities("fixture"),
            id: id.into(),
            name: id.into(),
            uses_connectors: false,
            location_removable: false,
            location_kept_by_t3_code: false,
            config_path: String::new(),
            config_exists: true,
            app_present: true,
            servers: servers.into_iter().map(detected_mcp_server).collect(),
            plugin_servers: plugin_servers
                .into_iter()
                .map(detected_mcp_server)
                .collect(),
            gateway_installed: false,
            entry_state: clients::GatewayEntryState::Absent,
            error: None,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
        }
    }

    #[test]
    fn servers_to_import_includes_plugin_detected_servers() {
        // The onboarding banner promises a count across BOTH client.servers and
        // client.plugin_servers (see importableServers in src/lib/types.ts); the
        // import used to only walk client.servers, silently dropping every
        // plugin-detected one (e.g. Cursor/Roo project-level scans) and leaving
        // the actual import far short of the promised count.
        let detected = vec![detected_client(
            "cursor",
            vec!["node_repl"],
            vec!["linear", "github", "figma"],
        )];
        let reg = Registry::default();
        let picked = servers_to_import(&detected, &reg);
        let names: std::collections::HashSet<_> =
            picked.iter().map(|s| s.name.to_lowercase()).collect();
        assert_eq!(names.len(), 4);
        assert!(names.contains("node_repl"));
        assert!(names.contains("linear"));
        assert!(names.contains("github"));
        assert!(names.contains("figma"));
    }

    #[test]
    fn servers_to_import_dedupes_by_name_across_clients_and_sources() {
        let detected = vec![
            detected_client("cursor", vec!["Linear"], vec!["linear"]),
            detected_client("claude-code", vec!["linear"], vec![]),
        ];
        let reg = Registry::default();
        let picked = servers_to_import(&detected, &reg);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name.to_lowercase(), "linear");
    }

    #[test]
    fn selected_servers_to_import_respects_the_reviewed_keys() {
        let detected = vec![detected_client("cursor", vec!["linear", "github"], vec![])];
        let selected =
            std::collections::HashSet::from([crate::registry_controller::import_review_key(
                &crate::registry_controller::server_from_detected(
                    &detected_mcp_server("github"),
                    "cursor",
                ),
                "github",
            )]);
        let picked =
            selected_servers_to_import(&detected, &Registry::default(), Some(&selected)).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0.name, "github");
    }

    #[test]
    fn servers_to_import_keeps_distinct_packages_with_the_same_friendly_name() {
        // Bare package-runner entries use the package-derived friendly name. The
        // scopes below both become "weather", but the runner invocations target
        // different packages and must survive bulk import as separate entries.
        let mut client = detected_client("cursor", vec![], vec![]);
        client.servers = vec![
            detected_mcp_server_with_args("weather", "npx", &["-y", "@acme/mcp-weather"]),
            detected_mcp_server_with_args("weather", "npx", &["-y", "@other/mcp-weather"]),
        ];
        let mut reg = Registry::default();
        let picked = servers_to_import(&[client], &reg);
        assert_eq!(picked.len(), 2);
        assert!(picked.iter().all(|server| server.name == "weather"));

        for server in picked {
            reg.add_server(server);
        }
        let ids: std::collections::HashSet<_> = reg
            .servers
            .iter()
            .map(|server| server.id.as_str())
            .collect();
        assert_eq!(
            ids,
            std::collections::HashSet::from(["weather", "weather-2"])
        );
    }

    #[test]
    fn servers_to_import_keeps_same_package_under_distinct_names() {
        // A multi-account setup runs the SAME package twice under different
        // names, each with its own token in env (a personal and a work token).
        // Keying on the package alone would collapse them and silently drop one;
        // the name tiebreaker keeps both while still distinguishing different
        // packages (see the test above).
        let account = |name: &str| clients::McpServer {
            env_keys: vec!["GITHUB_TOKEN".into()],
            ..detected_mcp_server_with_args(name, "npx", &["-y", "@mcp/server-github"])
        };
        let mut client = detected_client("claude", vec![], vec![]);
        client.servers = vec![account("github-personal"), account("github-work")];
        let picked = servers_to_import(&[client], &Registry::default());
        assert_eq!(picked.len(), 2);
        let names: std::collections::HashSet<_> =
            picked.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(
            names,
            std::collections::HashSet::from(["github-personal", "github-work"])
        );
    }

    #[test]
    fn servers_to_import_offers_one_server_listed_twice_without_credentials() {
        // With nothing in env or headers the two entries cannot differ, so one
        // connection imports once whatever the names, in one pass or two.
        let mut client = detected_client("claude", vec![], vec![]);
        client.servers = vec![
            detected_mcp_server_with_args("gh", "npx", &["-y", "@mcp/server-github"]),
            detected_mcp_server_with_args("github", "npx", &["-y", "@mcp/server-github"]),
        ];
        let picked = servers_to_import(&[client], &Registry::default());
        assert_eq!(
            picked
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["gh"]
        );
    }

    #[test]
    fn servers_to_import_skips_existing_and_own_gateway_entry() {
        let detected = vec![detected_client(
            "cursor",
            vec!["already-here", clients::GATEWAY_ENTRY_NAME],
            vec!["new-one"],
        )];
        let mut reg = Registry::default();
        let mut existing = plain_server("x", "already-here");
        existing.command = Some("already-here".into());
        reg.add_server(existing);
        let picked = servers_to_import(&detected, &reg);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "new-one");
    }

    #[test]
    fn servers_to_import_skips_gateway_registered_under_a_different_name() {
        // Regression: a real config had the gateway entry named "toolport"
        // (not "conduit"), pointing at toolport-gateway.exe - a leftover from
        // before the rename or a manual add. The name-only check let it through
        // and imported the gateway as if it were a normal downstream server,
        // which risks the gateway proxying itself if ever enabled.
        let mut client = detected_client("claude-code", vec!["linear"], vec![]);
        client.servers.push(detected_mcp_server_with_command(
            "toolport",
            r"C:\Users\x\AppData\Local\Toolport\toolport-gateway.exe",
        ));
        let reg = Registry::default();
        let picked = servers_to_import(&[client], &reg);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name.to_lowercase(), "linear");
    }

    #[test]
    fn migration_filter_skips_gateway_identities_before_reporting_moved() {
        let mut client = detected_client("test-client", vec![], vec![]);
        client.servers = vec![
            // Name-based identity: the legacy gateway name is not the current
            // GATEWAY_ENTRY_NAME and must not regress to a current-name-only check.
            detected_mcp_server_with_command("conduit", "manual-wrapper"),
            // Command-based identity: an arbitrary slot name still points at the
            // gateway binary and would recurse if imported as a downstream server.
            detected_mcp_server_with_command(
                "stale",
                r"C:\Users\x\AppData\Local\Toolport\toolport-gateway.exe",
            ),
        ];
        let mut reg = Registry::default();

        let (imported, moved) = import_client_servers_for_migration(&mut reg, &client).unwrap();

        assert_eq!(imported, 0);
        assert!(moved.is_empty());
        assert!(reg.servers.is_empty());
    }

    #[test]
    fn oauth_lock_serializes_concurrent_attempts() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("conduit-oauth-lock-{unique}.lock"));
        let lock1 = try_acquire_oauth_lock(&path)
            .expect("first lock should not fail")
            .expect("first lock should be acquired");
        assert!(
            try_acquire_oauth_lock(&path)
                .expect("second lock should not fail")
                .is_none(),
            "second concurrent lock must wait"
        );
        drop(lock1);
        let lock2 = try_acquire_oauth_lock(&path)
            .expect("third lock should not fail")
            .expect("lock should be available after release");
        drop(lock2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn oauth_lock_key_is_stable_and_scoped() {
        let a = oauth_lock_key("srv-1", "https://mcp.example.com");
        let b = oauth_lock_key("srv-1", "https://mcp.example.com");
        let c = oauth_lock_key("srv-2", "https://mcp.example.com");
        assert_eq!(a, b, "same server identity must map to same lock key");
        assert_ne!(
            a, c,
            "different server identity must map to different lock keys"
        );
    }

    #[test]
    fn oauth_waiter_uses_attempt_completion_id() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("conduit-oauth-lock-{unique}.lock"));

        let lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let attempt_id = lock.attempt_id.clone();

        let stale_attempt = format!("old-attempt-{unique}");
        let stale_done = oauth_completion_path(&path, &stale_attempt);
        std::fs::write(&stale_done, "done=1").expect("stale completion should be writable");
        assert!(
            !completion_exists(&path, &attempt_id),
            "completion from a prior attempt must not satisfy current waiter"
        );

        drop(lock);
        assert!(
            completion_exists(&path, &attempt_id),
            "lock drop should mark the specific attempt complete"
        );

        let _ = std::fs::remove_file(stale_done);
        let _ = std::fs::remove_file(oauth_completion_path(&path, &attempt_id));
        let _ = std::fs::remove_file(path);
    }

    fn unique_oauth_lock_path(label: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("conduit-oauth-lock-{label}-{unique}.lock"))
    }

    fn cleanup_oauth_lock(path: &std::path::Path, attempt_ids: &[&str]) {
        for attempt_id in attempt_ids {
            let _ = std::fs::remove_file(oauth_completion_path(path, attempt_id));
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn oauth_lock_drop_without_success_is_a_failed_completion() {
        let path = unique_oauth_lock_path("fail-drop");
        let lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let attempt_id = lock.attempt_id.clone();
        drop(lock);
        assert_eq!(
            read_oauth_completion(&path, &attempt_id),
            Some(OAuthCompletion::Failed),
            "Drop without mark_succeeded must not look like a finished sign-in"
        );
        assert_eq!(
            oauth_waiter_outcome(&path, &attempt_id)
                .expect("failure completion should produce an outcome")
                .expect_err("waiter must not treat a failed flow as success"),
            "another Toolport process failed to complete OAuth for this server"
        );
        cleanup_oauth_lock(&path, &[&attempt_id]);
    }

    #[test]
    fn oauth_lock_drop_after_success_is_an_ok_completion() {
        let path = unique_oauth_lock_path("ok-drop");
        let mut lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let attempt_id = lock.attempt_id.clone();
        lock.mark_succeeded();
        drop(lock);
        assert_eq!(
            read_oauth_completion(&path, &attempt_id),
            Some(OAuthCompletion::Succeeded)
        );
        assert!(
            oauth_waiter_outcome(&path, &attempt_id)
                .expect("success completion should produce an outcome")
                .is_ok(),
            "a vaulted first flow must still let a waiter treat the attempt as done"
        );
        cleanup_oauth_lock(&path, &[&attempt_id]);
    }

    #[test]
    fn oauth_waiter_returns_err_when_first_flow_fails() {
        let path = unique_oauth_lock_path("fail-wait");
        let lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let first_attempt = lock.attempt_id.clone();
        let wait_path = path.clone();
        let waiter = std::thread::spawn(move || acquire_or_wait_oauth_lock_at(&wait_path));
        // Let the waiter observe the live lock before we fail it (SBS-842).
        std::thread::sleep(Duration::from_millis(OAUTH_LOCK_POLL_MS * 2));
        drop(lock);
        let outcome = waiter.join().expect("waiter thread should finish");
        let err = match outcome {
            Err(e) => e,
            Ok(None) => panic!("failed first flow must not report waiter success"),
            Ok(Some(_)) => panic!("failed first flow must not start a second browser"),
        };
        assert!(
            err.contains("failed to complete OAuth"),
            "unexpected waiter error: {err}"
        );
        cleanup_oauth_lock(&path, &[&first_attempt]);
    }

    #[test]
    fn oauth_waiter_returns_ok_none_when_first_flow_succeeds() {
        let path = unique_oauth_lock_path("ok-wait");
        let mut lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let first_attempt = lock.attempt_id.clone();
        let wait_path = path.clone();
        let waiter = std::thread::spawn(move || acquire_or_wait_oauth_lock_at(&wait_path));
        std::thread::sleep(Duration::from_millis(OAUTH_LOCK_POLL_MS * 2));
        lock.mark_succeeded();
        drop(lock);
        let outcome = waiter.join().expect("waiter thread should finish");
        match outcome {
            Ok(None) => {}
            Ok(Some(_)) => panic!(
                "successful first flow should let the waiter finish without a second browser"
            ),
            Err(e) => panic!("successful first flow should not error the waiter: {e}"),
        }
        cleanup_oauth_lock(&path, &[&first_attempt]);
    }

    #[test]
    fn truncated_completion_file_is_not_a_failure_verdict() {
        let path = unique_oauth_lock_path("torn-read");
        let attempt_id = "attempt-torn-read";
        let completion = oauth_completion_path(&path, attempt_id);
        // Every shape a reader can catch while a writer is mid-write: the file
        // exists but the verdict is not in it yet.
        for partial in ["", "\n", "status=", "status=o"] {
            std::fs::write(&completion, partial).expect("partial completion should be writable");
            assert_eq!(
                read_oauth_completion(&path, attempt_id),
                None,
                "a partially written completion ({partial:?}) must read as no verdict yet, not as failure"
            );
            assert!(
                oauth_waiter_outcome(&path, attempt_id).is_none(),
                "a partially written completion ({partial:?}) must not resolve the waiter"
            );
        }
        cleanup_oauth_lock(&path, &[attempt_id]);
    }

    #[test]
    fn oauth_waiter_keeps_polling_through_a_torn_completion_file() {
        let path = unique_oauth_lock_path("torn-wait");
        let mut lock = try_acquire_oauth_lock(&path)
            .expect("lock acquisition should not fail")
            .expect("lock should be acquired");
        let first_attempt = lock.attempt_id.clone();
        let wait_path = path.clone();
        let waiter = std::thread::spawn(move || acquire_or_wait_oauth_lock_at(&wait_path));
        // Let the waiter latch the live attempt id off the lock file.
        std::thread::sleep(Duration::from_millis(OAUTH_LOCK_POLL_MS * 2));
        // Stand in for the truncate half of a non-atomic completion write: the file
        // is there, the bytes are not.
        std::fs::write(oauth_completion_path(&path, &first_attempt), "")
            .expect("torn completion should be writable");
        std::thread::sleep(Duration::from_millis(OAUTH_LOCK_POLL_MS * 3));
        // ...and only now does the first window finish vaulting its tokens.
        lock.mark_succeeded();
        drop(lock);
        match waiter.join().expect("waiter thread should finish") {
            Ok(None) => {}
            Ok(Some(_)) => panic!("successful first flow should not start a second browser"),
            Err(e) => {
                panic!("a torn completion read must not be reported as a failed sign-in: {e}")
            }
        }
        cleanup_oauth_lock(&path, &[&first_attempt]);
    }

    #[test]
    fn tool_identities_attribute_alias_to_server_and_profiles() {
        use std::collections::{BTreeMap, BTreeSet};
        let servers = vec![
            plain_server("gh", "GitHub"),
            plain_server("my-server", "My Server"),
        ];
        let profiles = vec![Profile {
            id: "default".into(),
            name: "Default".into(),
            enabled_server_ids: vec!["gh".into()],
            tool_scope: Default::default(),
            instructions: None,
            unknown_fields: Default::default(),
        }];
        let mut baselines = BTreeMap::new();
        let bl = |fp: &str, fs: u64, lc: u64| integrity::ToolBaseline {
            fingerprint: fp.into(),
            first_seen: fs,
            last_changed: lc,
        };
        baselines.insert("gh__create_issue".to_string(), bl("v2:abc", 100, 200));
        baselines.insert("my_server__do_thing".to_string(), bl("v2:def", 50, 60));
        baselines.insert("orphan_alias".to_string(), bl("v2:ghi", 1, 2));
        let quarantined: BTreeSet<String> = ["gh__create_issue".to_string()].into_iter().collect();

        let ids = build_tool_identities(&baselines, &quarantined, &servers, &profiles);
        let get = |a: &str| ids.iter().find(|i| i.alias == a).cloned().unwrap();

        let gh = get("gh__create_issue");
        assert_eq!(gh.server_id, "gh");
        assert_eq!(gh.server_name, "GitHub");
        assert_eq!(gh.upstream, "create_issue");
        assert_eq!(gh.profiles, vec!["Default".to_string()]);
        assert_eq!(gh.fingerprint, "v2:abc");
        assert!(gh.quarantined);

        // The REAL server id ("my-server") is recovered even though its exposed prefix
        // is the sanitized "my_server". Not enabled in any profile -> empty profiles.
        let my = get("my_server__do_thing");
        assert_eq!(my.server_id, "my-server");
        assert_eq!(my.upstream, "do_thing");
        assert!(my.profiles.is_empty());
        assert!(!my.quarantined);

        // An alias matching no server prefix is honestly left unattributed, not guessed.
        let orphan = get("orphan_alias");
        assert_eq!(orphan.server_id, "");
        assert_eq!(orphan.server_name, "");
        assert!(orphan.profiles.is_empty());
    }

    #[test]
    fn export_strips_secrets_and_excludes_gateway() {
        let mut reg = Registry::default();
        reg.add_server(github_with_secret());
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: String::new(),
            name: "conduit".into(),
            transport: "stdio".into(),
            command: Some("conduit-gateway".into()),
            args: vec![],
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });

        let doc = build_export(&reg, Some("Team setup"), Some("Our shared servers"), None);
        let serialized = serde_json::to_string(&doc).unwrap();
        // The secret value must never appear in a shared setup.
        assert!(!serialized.contains("sk-live-xyz"));
        let servers = doc["servers"].as_array().unwrap();
        // Gateway entry excluded.
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["env"][0]["value"], serde_json::Value::Null);
        // Optional label is carried through.
        assert_eq!(doc["name"], "Team setup");
        assert_eq!(doc["description"], "Our shared servers");

        // Selective share: an id filter includes only the matching servers, so a
        // user can share a focused stack instead of their whole setup.
        let shared_id = reg
            .servers
            .iter()
            .find(|server| server.name == "GitHub")
            .unwrap()
            .id
            .clone();
        let subset = build_export(&reg, None, None, Some(&[shared_id]));
        assert_eq!(subset["servers"].as_array().unwrap().len(), 1);
        let empty = build_export(&reg, None, None, Some(&["does-not-exist".to_string()]));
        assert_eq!(empty["servers"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn export_selection_uses_stable_ids_and_an_explicit_snapshot() {
        let mut reg = Registry::default();
        let mut first = github_with_secret();
        first.name = "Duplicate".into();
        first.command = Some("first-command".into());
        reg.add_server(first);
        let mut second = github_with_secret();
        second.name = "Duplicate".into();
        second.command = Some("second-command".into());
        reg.add_server(second);

        let first_id = reg
            .servers
            .iter()
            .find(|server| server.command.as_deref() == Some("first-command"))
            .unwrap()
            .id
            .clone();
        let snapshot = vec![first_id];

        // A same-name server is not accidentally selected, and a later registry
        // addition cannot widen the explicit snapshot.
        let mut later = github_with_secret();
        later.name = "Added later".into();
        later.command = Some("later-command".into());
        reg.add_server(later);
        let doc = build_export(&reg, None, None, Some(&snapshot));
        let exported = doc["servers"].as_array().unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0]["command"], "first-command");

        let empty = build_export(&reg, None, None, Some(&[]));
        assert!(empty["servers"].as_array().unwrap().is_empty());
    }

    #[test]
    fn redact_url_userinfo_strips_credentials_only() {
        // Password AND token-as-username are both stripped; the host/path survive.
        assert_eq!(
            redact_url_userinfo("https://user:s3cr3t@mcp.example.com/mcp"),
            "https://<redacted>@mcp.example.com/mcp"
        );
        assert_eq!(
            redact_url_userinfo("https://gh_tok3n@api.example.com/v1?x=1"),
            "https://<redacted>@api.example.com/v1?x=1"
        );
        // No userinfo -> unchanged (host with '@' only after a '/' is not authority).
        assert_eq!(
            redact_url_userinfo("https://api.githubcopilot.com/mcp/"),
            "https://api.githubcopilot.com/mcp/"
        );
        assert_eq!(
            redact_url_userinfo("https://host.example.com/path/u@v"),
            "https://host.example.com/path/u@v"
        );
        // Non-URL input is returned verbatim.
        assert_eq!(redact_url_userinfo("not a url"), "not a url");
    }

    #[test]
    fn export_redacts_url_embedded_credentials() {
        // A remote server whose URL carries inline creds must not leak them in a share.
        let mut reg = Registry::default();
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "remote".into(),
            name: "Remote".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some("https://user:hunter2@mcp.example.com/mcp".into()),
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        let doc = build_export(&reg, None, None, None);
        let serialized = serde_json::to_string(&doc).unwrap();
        assert!(
            !serialized.contains("hunter2"),
            "url password leaked: {serialized}"
        );
        assert_eq!(
            doc["servers"][0]["url"].as_str().unwrap(),
            "https://<redacted>@mcp.example.com/mcp"
        );
    }

    #[test]
    fn export_redacts_inline_secret_args() {
        // The connection-URI and inline-credential heuristics.
        assert!(arg_looks_secret(
            "postgresql://admin:hunter2@db.example.com:5432/app"
        ));
        assert!(arg_looks_secret("--dsn=postgres://u:p@h/db"));
        assert!(arg_looks_secret("PASSWORD=hunter2"));
        assert!(arg_looks_secret("Authorization: token=abc123"));
        assert!(arg_looks_secret("Authorization: Bearer sk-live-secret"));
        assert!(arg_looks_secret("authorization:Basic Zm9vOmJhcg=="));
        assert!(arg_looks_secret("Bearer sk-live-secret"));
        assert!(arg_looks_secret("Basic dXNlcjpwYXNz"));
        assert!(arg_looks_secret("Digest username=admin,response=secret"));
        assert!(arg_looks_secret("Proxy-Authorization: Basic dXNlcjpwYXNz"));
        // SBS-889: spellings the needle list and the prefix-only header test
        // walked past. Every one of these shipped a live credential.
        assert!(arg_looks_secret("--api-key=sk-live-secret"));
        assert!(arg_looks_secret("--auth-token=sk-live-secret"));
        assert!(arg_looks_secret(
            "--header=Authorization: Bearer sk-live-secret"
        ));
        assert!(arg_looks_secret("--header=X-API-Key: sk-live-secret"));
        assert!(arg_looks_secret("X-API-Key: sk-live-secret"));
        assert!(arg_looks_secret("Cookie: session=abc123"));
        assert!(arg_looks_secret("--token=sk-live-secret"));
        // Legitimate args must NOT be redacted.
        assert!(!arg_looks_secret("-y"));
        assert!(!arg_looks_secret("@modelcontextprotocol/server-postgres"));
        assert!(!arg_looks_secret("--stdio"));
        assert!(!arg_looks_secret("https://api.githubcopilot.com/mcp/")); // no userinfo
                                                                          // A bare flag carries nothing on its own; only the value after it does,
                                                                          // and that is secret_arg_mask's job.
        assert!(!arg_looks_secret("--token"));
        assert!(!arg_looks_secret("--header"));

        let mut reg = Registry::default();
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "pg".into(),
            name: "PostgreSQL".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-postgres".into(),
                "postgresql://admin:hunter2@db.example.com:5432/app".into(),
                "Authorization: Bearer sk-live-secret".into(),
            ],
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        let doc = build_export(&reg, None, None, None);
        let serialized = serde_json::to_string(&doc).unwrap();
        // The password must never appear in a shared setup.
        assert!(!serialized.contains("hunter2"));
        assert!(!serialized.contains("sk-live-secret"));
        let args = doc["servers"][0]["args"].as_array().unwrap();
        // Benign args are kept; only the credential-bearing one is redacted.
        assert_eq!(args[0], "-y");
        assert_eq!(args[1], "@modelcontextprotocol/server-postgres");
        assert_eq!(args[2], "<redacted>");
        assert_eq!(args[3], "<redacted>");
    }

    /// SBS-889: the split form. `--token` `sk-...` puts the credential in an argv
    /// entry that looks like any other word on its own, so a per-argument test
    /// cannot see it. Every egress sink must use the slice-aware mask.
    #[test]
    fn export_redacts_space_separated_secret_args() {
        let secret_args = vec![
            "-y".to_string(),
            "mcp-remote".to_string(),
            "--header".to_string(),
            "Authorization: Bearer sk-live-secret".to_string(),
            "--api-key".to_string(),
            "sk-live-other".to_string(),
            "-H".to_string(),
            "X-API-Key: sk-live-third".to_string(),
        ];
        let mask = registry::secret_arg_mask(&secret_args);
        // Benign args survive, and so does the flag NAME - only its value goes.
        assert_eq!(
            mask,
            vec![false, false, false, true, false, true, false, true]
        );

        let mut reg = Registry::default();
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "remote".into(),
            name: "Remote".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: secret_args.clone(),
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        let serialized = serde_json::to_string(&build_export(&reg, None, None, None)).unwrap();
        for leaked in ["sk-live-secret", "sk-live-other", "sk-live-third"] {
            assert!(
                !serialized.contains(leaked),
                "{leaked} leaked: {serialized}"
            );
        }
        // The diagnostics bundle is the second sink, over the same argv.
        let diagnostics = safe_command_target("npx", &secret_args);
        for leaked in ["sk-live-secret", "sk-live-other", "sk-live-third"] {
            assert!(
                !diagnostics.contains(leaked),
                "{leaked} leaked into diagnostics: {diagnostics}"
            );
        }
        assert!(diagnostics.contains("--header"), "flag name kept readable");
    }

    #[test]
    fn secret_arg_never_survives_export_then_import() {
        // End-to-end invariant: a credential pasted into args must not leak
        // through the full share path (export -> serialize -> import elsewhere).
        let mut reg = Registry::default();
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "pg".into(),
            name: "PostgreSQL".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec![
                "-y".into(),
                "postgresql://admin:hunter2@db.example.com/app".into(),
            ],
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        let json = serde_json::to_string(&build_export(&reg, None, None, None)).unwrap();
        let mut recipient = Registry::default();
        apply_import(&mut recipient, &json, None).unwrap();
        let imported = recipient
            .servers
            .iter()
            .find(|s| s.name == "PostgreSQL")
            .expect("server imported");
        assert!(
            imported.args.iter().all(|a| !a.contains("hunter2")),
            "secret leaked through export+import"
        );
        assert!(imported.args.iter().any(|a| a == "<redacted>"));
    }

    #[test]
    fn import_keeps_only_the_reviewed_names() {
        let mut reg = Registry::default();
        let doc = r#"{"kind":"conduit-setup","version":1,"servers":[
            {"name":"Linear","transport":"stdio","command":"npx"},
            {"name":"Stripe","transport":"http","url":"https://x"}
        ]}"#;
        apply_import(&mut reg, doc, Some(&["stripe".to_string()])).unwrap();
        let names = reg
            .servers
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["Stripe"]);
    }

    #[test]
    fn import_dedups_by_name_and_nulls_secrets() {
        let mut reg = Registry::default();
        reg.add_server(github_with_secret());
        let doc = r#"{"kind":"conduit-setup","version":1,"servers":[
            {"name":"github","transport":"stdio","command":"npx"},
            {"name":"Stripe","transport":"http","url":"https://x",
             "env":[{"key":"K","value":"shh","secret":true}]}
        ]}"#;
        apply_import(&mut reg, doc, None).unwrap();

        // "github" is deduped case-insensitively; only Stripe is added.
        assert_eq!(
            reg.servers
                .iter()
                .filter(|s| s.name.eq_ignore_ascii_case("github"))
                .count(),
            1
        );
        let stripe = reg.servers.iter().find(|s| s.name == "Stripe").unwrap();
        assert_eq!(stripe.env[0].value, None);
        assert_eq!(stripe.source.as_deref(), Some("shared"));
    }

    #[test]
    fn import_rejects_garbage() {
        let mut reg = Registry::default();
        assert!(apply_import(&mut reg, "{not json", None).is_err());
    }

    #[test]
    fn parse_share_url_extracts_id() {
        assert_eq!(
            parse_share_url("toolport://import?s=071g6i3h5f5g6h2i"),
            Some("071g6i3h5f5g6h2i".to_string())
        );
        // Legacy scheme still accepted so existing share links keep working.
        assert_eq!(
            parse_share_url("conduit://import?s=071g6i3h5f5g6h2i"),
            Some("071g6i3h5f5g6h2i".to_string())
        );
        // Tolerate a trailing slash after the host, and pick s out of many params.
        assert_eq!(
            parse_share_url("toolport://import/?ref=x&s=abc123"),
            Some("abc123".to_string())
        );
        // Reject the wrong action, missing id, and non-alphanumeric ids.
        assert_eq!(parse_share_url("conduit://other?s=abc"), None);
        assert_eq!(parse_share_url("toolport://import?x=1"), None);
        assert_eq!(parse_share_url("conduit://import?s=../etc"), None);
        assert_eq!(parse_share_url("https://example.com?s=abc"), None);
    }

    #[test]
    fn last_lines_returns_the_tail() {
        let text = "a\nb\nc\nd\ne";
        // Fewer requested than available: just the tail, newline-terminated.
        assert_eq!(last_lines(text, 2), "d\ne\n");
        // More requested than available: everything.
        assert_eq!(last_lines(text, 99), "a\nb\nc\nd\ne\n");
        // Empty input stays empty (no stray newline).
        assert_eq!(last_lines("", 10), "");
    }

    #[test]
    fn diagnostics_lists_env_keys_but_never_values() {
        let mut reg = Registry::default();
        reg.add_server(github_with_secret());
        let s = registry_summary(&reg);
        // The key is shown (with a secret marker) so a report says what's set...
        assert!(s.contains("TOKEN (secret)"), "got: {s}");
        // ...but the secret value itself must never appear in a pasted report.
        assert!(!s.contains("sk-live-xyz"), "secret value leaked: {s}");
        // The launch command is present for debugging.
        assert!(s.contains("(stdio) npx"), "missing launch line: {s}");
    }

    #[test]
    fn diagnostics_redacts_inline_arg_and_url_secrets() {
        let mut reg = Registry::default();
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "pg".into(),
            name: "Postgres".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec![
                "@modelcontextprotocol/server-postgres".into(),
                "postgresql://admin:hunter2@db.example.com/app".into(),
                "--token=sk-live-xyz".into(),
                "https://api.example.com/path".into(),
            ],
            env: vec![],
            url: None,
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });
        reg.add_server(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "remote".into(),
            name: "Remote".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some("https://user:hunter2@mcp.example.com/mcp".into()),
            source: None,
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        });

        let s = registry_summary(&reg);
        assert!(!s.contains("hunter2"), "secret value leaked: {s}");
        assert!(!s.contains("sk-live-xyz"), "secret token leaked: {s}");
        assert!(s.contains("<redacted>"), "missing redaction marker: {s}");
        assert!(
            s.contains("https://api.example.com/path"),
            "safe URL was over-redacted: {s}"
        );
    }

    // ----- SOU-435: restart advice survives later passes ----------------------

    fn advice_entry(pid: u32, client: &str) -> crate::gateway_publish::ClientNeedingRestart {
        crate::gateway_publish::ClientNeedingRestart {
            client: client.into(),
            client_pid: pid,
            gateway: "toolport-gateway-1.9.4.exe".into(),
        }
    }

    /// A pid guaranteed to be running for the length of the test.
    fn live_pid() -> u32 {
        std::process::id()
    }

    /// A pid guaranteed not to be running. Near the top of the numeric range, so it
    /// is not a pid any real process on the machine would have been assigned.
    fn dead_pid() -> u32 {
        u32::MAX - 1
    }

    /// The exact #542 failure, as a test.
    ///
    /// Launch pass finds "restart Claude" and kills the process. The user opens
    /// Settings and clicks Run. Claude has not made a tool call yet, so that pass
    /// finds nothing. The old code wrote unconditionally, so the empty result erased
    /// the advice and the UI then claimed nothing was stale while Claude was still
    /// pinned to an obsolete binary.
    #[test]
    fn an_empty_later_pass_does_not_erase_earlier_advice() {
        let advice = RestartAdvice::default();
        let pid = live_pid();

        let after_launch = advice.merge(vec![advice_entry(pid, "claude.exe")]);
        assert_eq!(after_launch.len(), 1, "launch pass records the advice");

        // The Settings button: a second pass whose snapshot is empty.
        let after_button = advice.merge(Vec::new());
        assert_eq!(
            after_button, after_launch,
            "an empty pass must not erase advice the user has not acted on yet"
        );
        assert_eq!(
            advice.current().len(),
            1,
            "and the panel must still have something to show"
        );
    }

    /// A second live pid, for union cases that need two distinct surviving entries.
    /// Killed by the caller; the merge only ever asks whether the pid is running.
    fn spawn_live_child() -> std::process::Child {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", "ping", "-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("30");
            c
        };
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn a short-lived helper process")
    }

    /// Union across SEPARATE passes is the behaviour `RestartAdvice` exists for:
    /// the delayed launch pass must add what it finds without discarding what the
    /// first pass already recorded.
    #[test]
    fn merge_unions_apps_found_by_different_passes() {
        let advice = RestartAdvice::default();
        let mut child = spawn_live_child();
        let other_pid = child.id();

        let first = advice.merge(vec![advice_entry(live_pid(), "claude.exe")]);
        assert_eq!(first.len(), 1);

        // A later pass finds a genuinely different app. Both must survive.
        let merged = advice.merge(vec![advice_entry(other_pid, "grok.exe")]);
        let mut names: Vec<&str> = merged.iter().map(|c| c.client.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec!["claude.exe", "grok.exe"],
            "a later pass adds to the advice instead of replacing it"
        );

        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn merge_keeps_one_row_per_app() {
        let advice = RestartAdvice::default();
        let pid = live_pid();

        advice.merge(vec![advice_entry(pid, "claude.exe")]);
        // The same app seen by a later pass is still one restart to perform.
        let merged = advice.merge(vec![advice_entry(pid, "claude.exe")]);
        assert_eq!(merged.len(), 1);

        // Same app, second obsolete gateway: still one thing for the user to do.
        let mut second_gateway = advice_entry(pid, "claude.exe");
        second_gateway.gateway = "toolport-gateway-1.9.5.exe".into();
        let merged = advice.merge(vec![second_gateway]);
        assert_eq!(
            merged.len(),
            1,
            "advice is keyed by client pid, so one row per app regardless of gateway count"
        );
    }

    /// Compliance is only observable through the pid disappearing. Absence of a
    /// respawned gateway is not evidence: a client that has not made a tool call yet
    /// looks exactly the same.
    #[test]
    fn advice_expires_once_the_user_restarts_the_app() {
        let advice = RestartAdvice::default();
        let stored = advice.merge(vec![advice_entry(dead_pid(), "claude.exe")]);
        assert!(
            stored.is_empty(),
            "a client pid that is no longer running means the app was restarted"
        );
        assert!(advice.current().is_empty());
    }

    #[test]
    fn expiry_is_per_entry_not_all_or_nothing() {
        let advice = RestartAdvice::default();
        let merged = advice.merge(vec![
            advice_entry(live_pid(), "claude.exe"),
            advice_entry(dead_pid(), "grok.exe"),
        ]);
        assert_eq!(merged.len(), 1, "only the restarted app drops out");
        assert_eq!(merged[0].client, "claude.exe");
    }

    /// The delayed launch pass reads the merged advice, so without this filter the
    /// same app would toast twice three seconds apart (Copilot review, PR #622).
    #[test]
    fn only_newly_seen_clients_are_announced_again() {
        let first = advice_entry(101, "claude.exe");
        let second = advice_entry(202, "grok.exe");
        let already = vec![first.client_pid];

        // The delayed pass sees the merged list: the first app plus a new one.
        let merged = vec![first.clone(), second.clone()];
        assert_eq!(
            unannounced(&already, merged),
            vec![second],
            "only the app the user has not been told about interrupts them again"
        );

        // Nothing new raced in: the merged list is entirely old news.
        assert!(
            unannounced(&already, vec![first]).is_empty(),
            "re-announcing stored advice would double-toast the same app"
        );

        // Nothing announced yet (an empty first pass): everything is new.
        assert_eq!(
            unannounced(&[], vec![advice_entry(303, "cursor.exe")]).len(),
            1
        );
    }

    // ----- SOU-329: the watcher must not clobber a fresher cache ---------------

    /// The generation counter is process-wide, so these tests must not interleave
    /// with each other or an unrelated bump would look like a racing write.
    static GEN_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Tagged via `active_profile_id`, a field `Registry` already carries, so the
    /// test does not need a `Default` impl on a production type it is not testing.
    fn registry_named(tag: &str) -> Registry {
        Registry {
            active_profile_id: Some(tag.to_string()),
            ..Registry::default()
        }
    }

    fn only_server(reg: &Registry) -> &str {
        reg.active_profile_id.as_deref().unwrap_or("")
    }

    /// The race from SOU-329, in order: the watcher reads disk state A outside the
    /// mutex, a command writes B to both disk and cache, and the watcher then tries
    /// to publish its now-stale A. Before the generation guard this overwrote B and
    /// emitted `registry-changed` with A, so the UI showed the reverted state and
    /// the cache disagreed with the file until something else touched it.
    #[test]
    fn a_racing_write_beats_a_stale_watcher_load() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("before"));

        // Watcher samples the generation, then reads the file (slow, unlocked).
        let sampled = registry_generation();
        let from_disk = registry_named("stale-A");

        // A command writes B in the meantime: cache updated under the mutex, and
        // the generation bumped, exactly as `write_registry` does.
        {
            let mut guard = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = registry_named("fresh-B");
            bump_registry_generation();
        }

        assert!(
            !publish_if_unchanged(&state, sampled, &from_disk),
            "a load that predates a cache write must be dropped, not published"
        );
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            only_server(&guard),
            "fresh-B",
            "the newer in-memory write must survive the watcher"
        );
    }

    /// The ordinary case this must not break: another process (gateway, team sync)
    /// changed the file and nothing touched the cache, so the watcher publishes it.
    #[test]
    fn an_uncontended_watcher_load_is_applied() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("before"));

        let sampled = registry_generation();
        let from_disk = registry_named("from-another-process");

        assert!(
            publish_if_unchanged(&state, sampled, &from_disk),
            "a disk change with no competing cache write is exactly what the watcher is for"
        );
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(only_server(&guard), "from-another-process");
    }

    /// The same race reached through a second caller. `reload_into_state` also loads
    /// disk before taking the mutex, so `refresh_from_disk` and the team-sync paths
    /// could restore a stale cache even after the watcher was fixed. Found by review
    /// on #624, not by the original SOU-329 report.
    ///
    /// Drives the real body via `reload_with` and lands the competing write from
    /// inside the load closure, i.e. in the actual window between the generation
    /// sample and the publish. An earlier version of this test open-coded that
    /// sequence and called `publish_if_unchanged` directly; it passed with the whole
    /// guard stripped out of `reload_into_state`, because it never ran that function.
    #[test]
    fn the_reload_path_drops_a_load_older_than_the_cache() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("before"));

        let returned = reload_with(&state, || {
            // Runs where the disk read runs: after the generation sample, before the
            // publish. A command persisting and caching B lands right here.
            let mut guard = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = registry_named("fresh-B");
            bump_registry_generation();
            Ok(registry_named("stale-A"))
        })
        .expect("a lost race is not an error");

        assert_eq!(
            only_server(&returned),
            "fresh-B",
            "the caller must get the newer cached registry, not the stale disk read"
        );
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            only_server(&guard),
            "fresh-B",
            "refresh_from_disk must not be able to restore stale cached state"
        );
    }

    /// A failed registry write must not be swallowed: `bump_secrets_generation` returns
    /// the error so `clear_auth_token` (and friends) can tell the user the keychain half
    /// succeeded but the running gateway was never told to reload (#737). The registry
    /// "file" is an existing directory, so the atomic temp+rename save fails fast.
    #[test]
    fn bump_secrets_generation_propagates_registry_write_failure() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = registry::DataDirTestEnv::new("bump-failure");
        let _env = registry::REGISTRY_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // TOOLPORT_REGISTRY is process-global and OUTRANKS the data-dir override,
        // so while this test points it at a deliberately broken path, any
        // concurrent test using DataDirOverride reads and writes the wrong
        // registry and fails on state it just saved. Take the same lock those
        // tests hold (as clear_auth_token_propagates_reload_failure... already
        // does) so the two can never overlap.
        let dir = data.dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("registry.json")).unwrap();

        let previous = std::env::var_os("TOOLPORT_REGISTRY");
        struct RestoreEnv(Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("TOOLPORT_REGISTRY", value),
                    None => std::env::remove_var("TOOLPORT_REGISTRY"),
                }
            }
        }
        let _restore = RestoreEnv(previous);
        std::env::set_var("TOOLPORT_REGISTRY", dir.join("registry.json"));

        let state: RegistryState = Mutex::new(Registry::default());
        let err = bump_secrets_generation(&state).expect_err("a failed bump must propagate");
        assert!(
            err.contains("could not reload the running gateway"),
            "unexpected error: {err}"
        );
    }

    /// The happy path: the bump persists the incremented generation so a running gateway
    /// (which watches the file) reloads with the freshly vaulted credentials.
    #[test]
    fn bump_secrets_generation_increments_generation_on_disk() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let data = registry::DataDirTestEnv::new("bump-success");
        let _env = registry::REGISTRY_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Same reason as above: this sets the process-global TOOLPORT_REGISTRY,
        // which outranks any concurrent test's data-dir override.
        let dir = data.dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("registry.json");

        let previous = std::env::var_os("TOOLPORT_REGISTRY");
        struct RestoreEnv(Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("TOOLPORT_REGISTRY", value),
                    None => std::env::remove_var("TOOLPORT_REGISTRY"),
                }
            }
        }
        let _restore = RestoreEnv(previous);
        std::env::set_var("TOOLPORT_REGISTRY", &path);

        let state: RegistryState = Mutex::new(Registry::default());
        bump_secrets_generation(&state).expect("bump should succeed");
        let persisted = registry::load_from(&path).expect("registry should exist");
        assert_eq!(persisted.secrets_generation, 1);
    }

    /// The three partial-failure messages are the exact copy users see (the frontend
    /// shows them as-is, without an "OAuth failed:" prefix), so pin them here to keep
    /// the wording deliberate and non-contradictory (#743).
    #[test]
    fn partial_secret_change_messages_state_the_outcome() {
        assert_eq!(
            crate::registry_controller::stored_token_but_reload_failed(
                "could not reload the running gateway"
            ),
            "The token was stored in the keychain, but could not reload the running gateway"
        );
        assert_eq!(
            crate::registry_controller::removed_token_but_reload_failed(
                "could not reload the running gateway"
            ),
            "The token was removed from the keychain, but could not reload the running gateway; \
             the running gateway may still serve it"
        );
        assert_eq!(
            crate::oauth_controller::stored_sign_in_token_but_reload_failed(
                "could not reload the running gateway"
            ),
            "The sign-in token was stored in the keychain, but could not reload the running gateway"
        );
        // The pre-bump vault failures are wrapped into complete sentences so a bare
        // keychain fragment never reaches the frontend verbatim (#743).
        assert_eq!(
            crate::oauth_controller::could_not_finish_sign_in(
                "state mismatch (possible CSRF); try connecting again"
            ),
            "Could not finish sign-in: state mismatch (possible CSRF); try connecting again"
        );
        assert_eq!(
            crate::registry_controller::could_not_store_token("keychain is locked"),
            "Could not store the token: keychain is locked"
        );
        assert_eq!(
            crate::registry_controller::could_not_clear_sign_in_state("keychain is locked"),
            "Could not clear the previous sign-in state: keychain is locked"
        );
        assert_eq!(
            crate::registry_controller::could_not_remove_token("keychain is locked"),
            "Could not remove the token: keychain is locked"
        );
    }

    /// The clear-token path (not just the bump): with a file-backed keychain, a registry
    /// write failure must surface the partial state — the token is gone from the keychain
    /// but the running gateway was never told to reload (#737, #743).
    #[test]
    fn clear_auth_token_checks_ownership_and_propagates_reload_failure() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _data = registry::data_dir_test_lock();
        let _env = registry::REGISTRY_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = unique_update_test_dir("clear-auth-reload-fail");
        std::fs::create_dir_all(&dir).unwrap();
        let _override = registry::DataDirOverride::set(&dir);

        let previous_key = std::env::var_os("TOOLPORT_SECRET_KEY");
        struct RestoreKey(Option<std::ffi::OsString>);
        impl Drop for RestoreKey {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("TOOLPORT_SECRET_KEY", value),
                    None => std::env::remove_var("TOOLPORT_SECRET_KEY"),
                }
            }
        }
        let _restore_key = RestoreKey(previous_key);
        std::env::set_var("TOOLPORT_SECRET_KEY", "test-secret-key-for-clear-auth");

        let previous = std::env::var_os("TOOLPORT_REGISTRY");
        struct RestoreEnv(Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("TOOLPORT_REGISTRY", value),
                    None => std::env::remove_var("TOOLPORT_REGISTRY"),
                }
            }
        }
        let _restore = RestoreEnv(previous);
        std::env::set_var("TOOLPORT_REGISTRY", dir.join("registry.json"));

        // A real vaulted token so the delete half has something to remove.
        secrets::set_secret("srv-clear-auth", secrets::HTTP_AUTH_KEY, "tok-123").unwrap();
        assert_eq!(
            secrets::get_secret_result("srv-clear-auth", secrets::HTTP_AUTH_KEY).unwrap(),
            Some("tok-123".to_string())
        );

        // An unreadable registry cannot establish which vault owns this token.
        // Refuse deletion, then prove the token survives once access is restored.
        std::fs::create_dir_all(dir.join("registry.json")).unwrap();
        let state: RegistryState = Mutex::new(Registry::default());
        let err = clear_auth_token_inner("srv-clear-auth", &state)
            .expect_err("unverifiable ownership must prevent deletion");
        assert!(err.contains("Cannot verify local authentication ownership"));
        std::fs::remove_dir(dir.join("registry.json")).unwrap();
        assert_eq!(
            secrets::get_secret_result("srv-clear-auth", secrets::HTTP_AUTH_KEY).unwrap(),
            Some("tok-123".to_string())
        );

        // Inject the later reload failure after ownership has been verified.
        let err = crate::registry_controller::clear_auth_token_with("srv-clear-auth", || {
            Err("the registry could not be saved".into())
        })
        .expect_err("a failed bump must propagate on the clear path");
        assert!(
            err.contains("removed from the keychain"),
            "unexpected error: {err}"
        );
        assert!(
            err.contains("may still serve it"),
            "unexpected error: {err}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The uncontended reload: nothing touches the cache during the load, so the disk
    /// value is published and handed back.
    #[test]
    fn the_reload_path_applies_an_uncontended_load() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("before"));

        let returned = reload_with(&state, || Ok(registry_named("from-disk")))
            .expect("an uncontended reload must succeed");

        assert_eq!(only_server(&returned), "from-disk");
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(only_server(&guard), "from-disk");
    }

    /// Applying must itself bump the generation, or a second stale load sampled at
    /// the same moment would still be able to overwrite the value just published.
    #[test]
    fn applying_advances_the_generation() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("before"));

        // Two watcher ticks sample the same generation, as they would if both read
        // the file before either published.
        let sampled = registry_generation();
        assert!(publish_if_unchanged(
            &state,
            sampled,
            &registry_named("first")
        ));
        assert!(
            !publish_if_unchanged(&state, sampled, &registry_named("second")),
            "the second load is stale relative to the first and must be dropped"
        );
        let guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(only_server(&guard), "first");
    }

    // ----- issue #695: a failed load must not consume the mtime cursor --------

    fn watch_mtime(offset_secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + offset_secs)
    }

    fn json_of(reg: &Registry) -> String {
        serde_json::to_string(reg).unwrap()
    }

    fn seeded_watch(tag: &str, mtime: SystemTime) -> RegistryWatchLoop {
        RegistryWatchLoop {
            last_mtime: Some(mtime),
            last_json: json_of(&registry_named(tag)),
            last_error: None,
            consecutive_failures: 0,
        }
    }

    fn tick_watch(
        state: &RegistryState,
        loop_state: &mut RegistryWatchLoop,
        mtime: Option<SystemTime>,
        load: impl FnOnce() -> Result<Registry, String>,
        emitted: &std::cell::RefCell<Vec<String>>,
    ) -> RegistryWatchTick {
        watch_registry_tick(
            state,
            loop_state,
            || mtime,
            load,
            |r| {
                emitted.borrow_mut().push(only_server(r).to_string());
            },
        )
    }

    fn cache_tag(state: &RegistryState) -> String {
        only_server(
            &state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .to_string()
    }

    /// The defect in #695: the watcher recorded a new mtime before `load_from`
    /// succeeded. A lock timeout (or corrupt file with no backup) then left the
    /// next tick seeing the same mtime and skipping forever, so a later successful
    /// read of that same file never published.
    #[test]
    fn registry_watch_retries_same_mtime_after_transient_load_failure() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("old"));
        let mut loop_state = seeded_watch("old", watch_mtime(0));
        let emitted = std::cell::RefCell::new(Vec::new());

        let first = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || {
                Err(
                    "The registry is locked by another Toolport process (os error); try again."
                        .into(),
                )
            },
            &emitted,
        );
        assert_eq!(first, RegistryWatchTick::LoadFailed);
        assert_eq!(loop_state.consecutive_failures, 1);
        assert_eq!(
            loop_state.last_mtime,
            Some(watch_mtime(0)),
            "a failed load must not consume the change"
        );
        assert_eq!(loop_state.last_json, json_of(&registry_named("old")));
        assert!(emitted.borrow().is_empty(), "a failed load must not emit");
        assert_eq!(cache_tag(&state), "old");

        let second = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Ok(registry_named("new")),
            &emitted,
        );
        assert_eq!(
            second,
            RegistryWatchTick::Applied,
            "the same mtime must be retried once the lock is free"
        );
        assert_eq!(loop_state.last_mtime, Some(watch_mtime(1)));
        assert_eq!(loop_state.last_json, json_of(&registry_named("new")));
        assert_eq!(loop_state.consecutive_failures, 0);
        assert_eq!(emitted.borrow().as_slice(), ["new"]);
        assert_eq!(cache_tag(&state), "new");
        assert!(
            loop_state.last_error.is_none(),
            "a successful apply clears the logged error so a later failure can print again"
        );
    }

    /// An mtime-only bump (the gateway nudge) must consume the cursor so we do
    /// not reload every tick, and must not churn the UI.
    #[test]
    fn registry_watch_identical_content_advances_mtime_without_emitting() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = registry_named("old");
        let state: RegistryState = Mutex::new(old.clone());
        let mut loop_state = seeded_watch("old", watch_mtime(0));
        let emitted = std::cell::RefCell::new(Vec::new());

        let outcome = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Ok(old.clone()),
            &emitted,
        );
        assert_eq!(outcome, RegistryWatchTick::Identical);
        assert_eq!(loop_state.last_mtime, Some(watch_mtime(1)));
        assert_eq!(loop_state.last_json, json_of(&old));
        assert!(emitted.borrow().is_empty());

        let mut loaded = false;
        let quiet = watch_registry_tick(
            &state,
            &mut loop_state,
            || Some(watch_mtime(1)),
            || {
                loaded = true;
                Ok(old.clone())
            },
            |_| panic!("identical content must not emit"),
        );
        assert_eq!(quiet, RegistryWatchTick::Unchanged);
        assert!(
            !loaded,
            "a consumed identical mtime must not load again until the file moves"
        );
    }

    /// A SOU-329 lost race must consume the mtime. Retrying the same cursor
    /// would publish stale disk over the newer cache the generation guard just
    /// protected. The winner persisted, so a later mtime still reaches load.
    #[test]
    fn registry_watch_lost_race_consumes_mtime_and_keeps_newer_cache() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("old"));
        let mut loop_state = seeded_watch("old", watch_mtime(0));
        let emitted = std::cell::RefCell::new(Vec::new());

        let failed = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Err("registry locked".into()),
            &emitted,
        );
        assert_eq!(failed, RegistryWatchTick::LoadFailed);

        let lost = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = registry_named("fresh-B");
                bump_registry_generation();
                Ok(registry_named("stale-A"))
            },
            &emitted,
        );
        assert_eq!(lost, RegistryWatchTick::LostRace);
        assert_eq!(
            loop_state.last_mtime,
            Some(watch_mtime(1)),
            "a dropped publish must consume the mtime so stale disk cannot retry"
        );
        assert_eq!(loop_state.last_json, json_of(&registry_named("old")));
        assert_eq!(loop_state.consecutive_failures, 0);
        assert!(loop_state.last_error.is_none());
        assert!(emitted.borrow().is_empty());
        assert_eq!(cache_tag(&state), "fresh-B");

        let mut loaded = false;
        let quiet = watch_registry_tick(
            &state,
            &mut loop_state,
            || Some(watch_mtime(1)),
            || {
                loaded = true;
                Ok(registry_named("from-disk"))
            },
            |_| panic!("a lost race must not emit on the same mtime"),
        );
        assert_eq!(quiet, RegistryWatchTick::Unchanged);
        assert!(
            !loaded,
            "a consumed lost-race mtime must not load again until the file moves"
        );
        assert_eq!(cache_tag(&state), "fresh-B");

        let persisted = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(2)),
            || Ok(registry_named("fresh-B")),
            &emitted,
        );
        assert_eq!(
            persisted,
            RegistryWatchTick::Applied,
            "the winner's later mtime must still be loadable"
        );
        assert_eq!(loop_state.last_mtime, Some(watch_mtime(2)));
        assert_eq!(emitted.borrow().as_slice(), ["fresh-B"]);
        assert_eq!(cache_tag(&state), "fresh-B");
    }

    /// The app loads the registry before the watcher thread starts. If another
    /// process persists B in that startup window, the watcher's first tick must
    /// compare disk against the already-applied in-memory A and publish B. A
    /// separate priming load used to remember B without applying it, leaving the
    /// UI stale indefinitely.
    #[test]
    fn registry_watch_startup_disk_change_is_applied_on_first_tick() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("startup-A"));
        let mut loop_state = RegistryWatchLoop::from_state(&state);
        let emitted = std::cell::RefCell::new(Vec::new());

        let outcome = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Ok(registry_named("disk-B")),
            &emitted,
        );

        assert_eq!(outcome, RegistryWatchTick::Applied);
        assert_eq!(loop_state.last_mtime, Some(watch_mtime(1)));
        assert_eq!(loop_state.last_json, json_of(&registry_named("disk-B")));
        assert_eq!(emitted.borrow().as_slice(), ["disk-B"]);
        assert_eq!(cache_tag(&state), "disk-B");
    }

    #[test]
    fn registry_watch_retry_delay_is_bounded() {
        assert_eq!(watch_retry_delay(0), Duration::from_millis(1500));
        assert_eq!(watch_retry_delay(1), Duration::from_millis(1500));
        assert_eq!(watch_retry_delay(2), Duration::from_millis(3000));
        assert_eq!(watch_retry_delay(3), Duration::from_millis(6000));
        assert_eq!(watch_retry_delay(6), Duration::from_millis(48000));
        assert_eq!(watch_retry_delay(7), Duration::from_millis(60000));
        assert_eq!(watch_retry_delay(u32::MAX), Duration::from_millis(60000));
    }

    #[test]
    fn registry_watch_failure_diagnostics_are_throttled() {
        assert!(!watch_failure_should_log(0, false));
        assert!(watch_failure_should_log(1, false));
        assert!(!watch_failure_should_log(2, false));
        assert!(!watch_failure_should_log(19, false));
        assert!(watch_failure_should_log(20, false));
        assert!(watch_failure_should_log(2, true));
    }

    #[test]
    fn registry_watch_reverted_mtime_clears_pending_failure_backoff() {
        let state: RegistryState = Mutex::new(registry_named("old"));
        let mut loop_state = seeded_watch("old", watch_mtime(0));
        let emitted = std::cell::RefCell::new(Vec::new());

        let failed = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Err("registry locked".into()),
            &emitted,
        );
        assert_eq!(failed, RegistryWatchTick::LoadFailed);

        let mut loaded = false;
        let reverted = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(0)),
            || {
                loaded = true;
                Ok(registry_named("should-not-load"))
            },
            &emitted,
        );
        assert_eq!(reverted, RegistryWatchTick::Unchanged);
        assert!(!loaded);
        assert_eq!(loop_state.consecutive_failures, 0);
        assert!(loop_state.last_error.is_none());
    }

    /// A failed first tick must leave the startup cursor empty and retry the same
    /// observed mtime once the registry becomes readable.
    #[test]
    fn registry_watch_startup_failure_retries_same_mtime() {
        let _serial = GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state: RegistryState = Mutex::new(registry_named("startup"));
        let mut loop_state = RegistryWatchLoop::from_state(&state);
        let emitted = std::cell::RefCell::new(Vec::new());

        let first = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Err("The registry is locked by another Toolport process; try again.".into()),
            &emitted,
        );
        assert_eq!(first, RegistryWatchTick::LoadFailed);
        assert_eq!(loop_state.last_mtime, None);
        assert_eq!(loop_state.last_json, json_of(&registry_named("startup")));
        assert_eq!(loop_state.consecutive_failures, 1);
        assert!(emitted.borrow().is_empty());

        let second = tick_watch(
            &state,
            &mut loop_state,
            Some(watch_mtime(1)),
            || Ok(registry_named("from-disk")),
            &emitted,
        );
        assert_eq!(second, RegistryWatchTick::Applied);
        assert_eq!(loop_state.last_mtime, Some(watch_mtime(1)));
        assert_eq!(loop_state.consecutive_failures, 0);
        assert_eq!(emitted.borrow().as_slice(), ["from-disk"]);
        assert_eq!(cache_tag(&state), "from-disk");
        assert!(loop_state.last_error.is_none());
    }

    /// SBS-524: whitespace decides only whether the field was blank; the value
    /// itself must reach the keychain byte-for-byte. Trimming it would corrupt an
    /// opaque secret that legitimately carries edge whitespace, and the resulting
    /// `invalid_client` would be uncorrectable from a field that cannot be read back.
    #[test]
    fn supplied_secret_keeps_the_value_verbatim() {
        assert_eq!(
            supplied_secret(Some("  s3cret  ".into())).as_deref(),
            Some("  s3cret  ")
        );
        assert_eq!(
            supplied_secret(Some("s3cret".into())).as_deref(),
            Some("s3cret")
        );
        // Blank in any form means "keep the vaulted one".
        assert_eq!(supplied_secret(Some(String::new())), None);
        assert_eq!(supplied_secret(Some("   ".into())), None);
        assert_eq!(supplied_secret(Some("\t\n".into())), None);
        assert_eq!(supplied_secret(None), None);
    }

    fn fail_next_registry_write() {
        FAIL_NEXT_REGISTRY_WRITE.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn clear_revoke_hooks() {
        FAIL_NEXT_REGISTRY_WRITE.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    // ----- React Disconnect goes through the registry controller -------------
    //
    // `disconnect_client_in_app` is the body of the `uninstall_gateway` command.
    // These drive it against a scratch Claude Code config and data dir. The
    // vault delete is injected: headless Linux CI has no Secret Service, so a
    // real `delete_secret` would assert on the runner instead of on Disconnect.

    /// Scratch Claude Code home and data dir with Toolport connected through the
    /// stdio adapter. `GEN_TEST_LOCK` is held because `write_registry` bumps the
    /// registry generation the watcher tests sample; the rest follow the
    /// controller's `MoveFixture` order. Fields drop in declaration order, so the
    /// env vars and data dir are put back before the locks are released.
    struct DisconnectFixture {
        root: std::path::PathBuf,
        _vars: Vec<clients::EnvRestore>,
        _override: crate::registry::DataDirOverride,
        _env: std::sync::MutexGuard<'static, ()>,
        _registry_env: std::sync::MutexGuard<'static, ()>,
        _data_dir: std::sync::MutexGuard<'static, ()>,
        _hooks: std::sync::MutexGuard<'static, ()>,
        _generation: std::sync::MutexGuard<'static, ()>,
        state: RegistryState,
        connected: String,
    }

    impl Drop for DisconnectFixture {
        fn drop(&mut self) {
            clear_revoke_hooks();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl DisconnectFixture {
        const CLIENT: &'static str = "claude-code";
        const ORIGINAL: &'static str = "{\"mcpServers\":{}}";

        fn new(label: &str, shared_http: bool) -> Self {
            let generation = GEN_TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let hooks = REVOKE_HOOK_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clear_revoke_hooks();
            let data_dir = crate::registry::data_dir_test_lock();
            let registry_env = crate::registry::REGISTRY_ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let env = clients::env_test_lock();
            let root = unique_update_test_dir(label);
            for dir in ["data", "claude"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let over = crate::registry::DataDirOverride::set(root.join("data"));
            let vars = vec![
                clients::EnvRestore::set("CLAUDE_CONFIG_DIR", &root.join("claude")),
                clients::EnvRestore::set(
                    "TOOLPORT_SECRET_KEY",
                    std::path::Path::new("synthetic-disconnect-fixture"),
                ),
            ];
            let mut reg = Registry::default();
            if shared_http {
                reg.http_clients.push(registry::HttpClient {
                    id: format!("client:{}", Self::CLIENT),
                    label: "Claude Code".into(),
                    token_sha256: registry::sha256_hex("synthetic-bearer"),
                    profile: String::new(),
                    unknown_fields: Default::default(),
                });
            }
            registry::save(&reg).unwrap();
            let config = root.join("claude").join(".claude.json");
            std::fs::write(&config, Self::ORIGINAL).unwrap();
            let outcome = clients::install_gateway(Self::CLIENT, None).unwrap();
            registry::update(|reg| {
                reg.set_client_unscoped(Self::CLIENT);
                reg.set_client_managed_entry(Self::CLIENT, outcome.managed.clone().unwrap());
                Ok(())
            })
            .unwrap();
            let connected = std::fs::read_to_string(&config).unwrap();
            assert_ne!(connected, Self::ORIGINAL);
            Self {
                root,
                _vars: vars,
                _override: over,
                _env: env,
                _registry_env: registry_env,
                _data_dir: data_dir,
                _hooks: hooks,
                _generation: generation,
                state: Mutex::new(registry::load().unwrap()),
                connected,
            }
        }

        fn config(&self) -> String {
            std::fs::read_to_string(self.root.join("claude").join(".claude.json")).unwrap()
        }

        fn client_registered(reg: &Registry) -> bool {
            reg.client_scopes.contains_key(Self::CLIENT)
                || reg.client_managed_entries.contains_key(Self::CLIENT)
        }

        fn http_row_present(reg: &Registry) -> bool {
            let http_id = format!("client:{}", Self::CLIENT);
            reg.http_clients.iter().any(|c| c.id == http_id)
        }

        fn cached(&self) -> Registry {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    /// F1 for the React shell: a registry write that fails after Disconnect
    /// changed the client config puts the config back from the backup this
    /// Disconnect took, instead of leaving the client half disconnected.
    #[test]
    fn react_disconnect_rolls_the_client_config_back_when_the_registry_write_fails() {
        let fixture = DisconnectFixture::new("react-disconnect-rollback", false);
        fail_next_registry_write();
        let err =
            disconnect_client_in_app(&fixture.state, DisconnectFixture::CLIENT, |_, _| Ok(()))
                .expect_err("a failed registry write must fail Disconnect");
        assert!(err.contains("injected registry write"), "{err}");
        assert!(err.contains("rolled back"), "{err}");
        assert_eq!(fixture.config(), fixture.connected);
        let on_disk = registry::load().unwrap();
        assert!(DisconnectFixture::client_registered(&on_disk));
        assert!(DisconnectFixture::client_registered(&fixture.cached()));
    }

    #[test]
    fn react_disconnect_returns_the_outcome_and_clears_the_client() {
        let fixture = DisconnectFixture::new("react-disconnect-success", false);
        let vault_called = std::cell::Cell::new(false);
        let outcome =
            disconnect_client_in_app(&fixture.state, DisconnectFixture::CLIENT, |_, _| {
                vault_called.set(true);
                Ok(())
            })
            .expect("Disconnect succeeds");
        let config = fixture.root.join("claude").join(".claude.json");
        assert_eq!(outcome.path, config.display().to_string());
        assert!(outcome.restored.is_empty(), "{:?}", outcome.restored);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let after: serde_json::Value = serde_json::from_str(&fixture.config()).unwrap();
        assert!(after["mcpServers"]
            .get(clients::GATEWAY_ENTRY_NAME)
            .is_none());
        let on_disk = registry::load().unwrap();
        assert!(!DisconnectFixture::client_registered(&on_disk));
        // The app's cached registry follows the write.
        assert!(!DisconnectFixture::client_registered(&fixture.cached()));
        // A stdio client has no Shared HTTP bearer to revoke.
        assert!(!vault_called.get());
    }

    /// React can still disconnect a Shared HTTP client: the bearer row goes in
    /// the same registry write as the scope, then the vault copy is deleted.
    #[test]
    fn react_disconnect_of_a_shared_http_client_revokes_the_bearer() {
        let fixture = DisconnectFixture::new("react-disconnect-http", true);
        let deleted = std::cell::RefCell::new(Vec::new());
        let outcome = disconnect_client_in_app(
            &fixture.state,
            DisconnectFixture::CLIENT,
            |server, client| {
                deleted
                    .borrow_mut()
                    .push((server.to_string(), client.to_string()));
                Ok(())
            },
        )
        .expect("a Shared HTTP client can be disconnected");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(
            deleted.into_inner(),
            vec![(
                "__toolport_http_clients__".to_string(),
                DisconnectFixture::CLIENT.to_string()
            )]
        );
        let on_disk = registry::load().unwrap();
        assert!(!DisconnectFixture::http_row_present(&on_disk));
        assert!(!DisconnectFixture::client_registered(&on_disk));
        assert!(!DisconnectFixture::http_row_present(&fixture.cached()));
    }

    /// A failed vault delete after the row is gone no longer fails Disconnect:
    /// the bearer cannot authenticate, the config and registry already changed,
    /// so the leftover keychain copy is reported as a warning (same as GTK).
    #[test]
    fn react_disconnect_reports_a_failed_vault_delete_as_a_warning() {
        let fixture = DisconnectFixture::new("react-disconnect-vault", true);
        let outcome =
            disconnect_client_in_app(&fixture.state, DisconnectFixture::CLIENT, |_, _| {
                Err("the keychain is locked".into())
            })
            .expect("the bearer is revoked even when the vault delete fails");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("the keychain is locked")),
            "{:?}",
            outcome.warnings
        );
        let on_disk = registry::load().unwrap();
        assert!(!DisconnectFixture::http_row_present(&on_disk));
    }

    /// A failed registry write on a Shared HTTP client keeps the bearer row and
    /// its vault copy, and rolls the config back.
    #[test]
    fn react_disconnect_of_a_shared_http_client_keeps_the_bearer_when_the_write_fails() {
        let fixture = DisconnectFixture::new("react-disconnect-http-rollback", true);
        let vault_called = std::cell::Cell::new(false);
        fail_next_registry_write();
        let err = disconnect_client_in_app(&fixture.state, DisconnectFixture::CLIENT, |_, _| {
            vault_called.set(true);
            Ok(())
        })
        .expect_err("a failed registry write must fail Disconnect");
        assert!(err.contains("rolled back"), "{err}");
        assert_eq!(fixture.config(), fixture.connected);
        let on_disk = registry::load().unwrap();
        assert!(DisconnectFixture::http_row_present(&on_disk));
        assert!(DisconnectFixture::client_registered(&on_disk));
        assert!(!vault_called.get());
    }
}
