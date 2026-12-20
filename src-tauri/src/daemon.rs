//! Host daemon rendezvous: Phase 2 of `docs/design/one-gateway-per-host.md`.
//!
//! Primitives only. A version-keyed descriptor, an authenticated identity
//! handshake, and a cross-process election so exactly one compatible daemon runs
//! per data directory and gateway build. Nothing here changes the default
//! topology: the stdio adapter that speaks the full session protocol lands in a
//! later slice.
//!
//! The pieces deliberately mirror the approval broker's endpoint descriptor
//! (`crate::approval`) and reuse the registry's cross-process lock
//! ([`crate::registry::lock_at`]) rather than inventing new primitives.
use crate::http_client::{RequestHeaderExt as _, ResponseResultExt as _};

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::registry;
use crate::topology::CompatKey;

/// Internal adapter/daemon wire generation. Bumped whenever the contract between
/// the two changes; two processes may only share a runtime when this and the
/// compat fingerprint match.
pub const PROTOCOL_GENERATION: u32 = 1;

/// The daemon's internal identity endpoint. Authenticated with the descriptor
/// token; never the user-facing HTTP surface.
pub const IDENTITY_PATH: &str = "/host/identity";
/// Private, bearer-gated counts for the opt-in topology acceptance run.
pub const TOPOLOGY_PATH: &str = "/host/topology";
/// Private, bearer-gated read-only status snapshot for `toolport status`.
pub const STATUS_PATH: &str = "/host/status";
/// Private lease for the desktop's lightweight public HTTP bridge.
pub const HTTP_SERVICE_LEASE_PATH: &str = "/host/http-service-lease";
/// Ask an unused daemon to leave before replacing its executable during update.
pub const SHUTDOWN_IF_IDLE_PATH: &str = "/host/shutdown-if-idle";

/// Bounded wait for a spawned daemon to publish a reachable descriptor.
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the winner may hold the election lock while waiting for readiness.
/// Must exceed everything a lock holder can spend probing: the under-lock
/// recheck (at most two [`PROBE_TIMEOUT`] attempts), [`READY_TIMEOUT`], and
/// one in-flight poll past its deadline, so a blocked contender never gives up
/// first.
const ELECTION_TIMEOUT: Duration = Duration::from_secs(20);
/// Per-sample network budget for repeated readiness and liveness checks.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// One-shot installer/control requests cannot rely on a later health sample.
/// Give one response the same total budget used to judge a silent live daemon.
const CONTROL_TIMEOUT: Duration = SILENT_RETRY_TIMEOUT;
/// Descriptor publication and cleanup are short filesystem operations. Keep
/// their lock separate from election, which is deliberately held across spawn
/// and readiness polling.
const DESCRIPTOR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the fast path keeps re-probing a silent endpoint before giving up
/// on it. A loaded machine can outrun [`PROBE_TIMEOUT`] while its daemon is
/// perfectly live. Twenty concurrent adapters exceeded the old six-second
/// budget on macOS CI; silence alone is never evidence against the pointer.
///
/// It is also the bound after which an adapter treats a daemon as wedged and
/// moves its client to a private gateway. The identity probe is answered
/// outside the request worker pool, so this much silence means the process is
/// stopped or its accept path is stuck, not that it is busy with calls.
pub const SILENT_RETRY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL: Duration = Duration::from_millis(50);
/// Operational idle grace: the daemon exits after this long with no requests.
/// A default, not a user setting, in the first release.
pub const DAEMON_IDLE_GRACE: Duration = Duration::from_secs(300);

/// Test-only hook for shortening the silent-daemon probe budget in subprocess
/// integration fixtures without weakening the production default.
fn effective_probe_timeout() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("TOOLPORT_TEST_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(1));
    }
    PROBE_TIMEOUT
}

/// Test-only hook for shortening [`SILENT_RETRY_TIMEOUT`] in subprocess
/// integration fixtures without weakening the production default.
pub(crate) fn effective_silent_retry_timeout() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("TOOLPORT_TEST_SILENT_RETRY_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(1));
    }
    SILENT_RETRY_TIMEOUT
}

/// Test-only hook for shortening [`BINARY_CHECK_INTERVAL`] in subprocess
/// integration fixtures without weakening the production default.
fn effective_binary_check_interval() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("TOOLPORT_TEST_BINARY_CHECK_INTERVAL_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(1));
    }
    BINARY_CHECK_INTERVAL
}

/// The idle grace in effect: [`DAEMON_IDLE_GRACE`] unless a test shortens it.
/// A daemon inherits the environment of the adapter that spawned it, so both
/// sides read the same value. Never zero: the watchdog polls at a fraction of it.
pub fn idle_grace() -> Duration {
    crate::brand::env_var(
        "TOOLPORT_DAEMON_IDLE_GRACE_MS",
        "CONDUIT_DAEMON_IDLE_GRACE_MS",
    )
    .and_then(|value| value.trim().parse::<u64>().ok())
    .map(|millis| Duration::from_millis(millis.max(1)))
    .unwrap_or(DAEMON_IDLE_GRACE)
}

/// Everything an adapter needs to reach and trust a running daemon. Written
/// atomically into the data directory with user-only permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonDescriptor {
    /// Loopback `host:port` for the internal endpoint.
    pub endpoint: String,
    /// Random bearer both sides hold; only a process that can read the data
    /// directory can obtain it.
    pub token: String,
    /// Advertised PID, replaced in memory by the authenticated identity's PID.
    /// Existence never proves a live daemon; definitive death is negative evidence
    /// only for an exact previously authenticated descriptor after connect timeout.
    pub pid: u32,
    /// [`CompatKey::fingerprint`] of the daemon.
    pub compat: String,
    /// [`PROTOCOL_GENERATION`] of the daemon.
    pub protocol: u32,
    pub created_at_ms: u128,
}

impl DaemonDescriptor {
    pub fn new(endpoint: impl Into<String>, token: impl Into<String>, compat: &CompatKey) -> Self {
        Self {
            endpoint: endpoint.into(),
            token: token.into(),
            pid: std::process::id(),
            compat: compat.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: now_ms(),
        }
    }

    /// Whether this descriptor claims the same compatibility domain as `compat`.
    /// A claim, not proof; [`probe_identity`] is what proves it.
    pub fn claims_compat(&self, compat: &CompatKey) -> bool {
        self.compat == compat.fingerprint() && self.protocol == PROTOCOL_GENERATION
    }
}

/// What a live daemon returns from [`IDENTITY_PATH`]. The handshake compares this
/// against the expected [`CompatKey`], so a stale file or a port squatter can
/// never be mistaken for a compatible daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonIdentity {
    pub compat: String,
    pub protocol: u32,
    pub pid: u32,
    pub gateway_version: String,
    #[serde(default)]
    pub telemetry: Option<crate::telemetry::Health>,
}

impl DaemonIdentity {
    pub fn is_compatible_with(&self, compat: &CompatKey) -> bool {
        self.compat == compat.fingerprint() && self.protocol == PROTOCOL_GENERATION
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// The descriptor file for one compatibility domain. Keyed by the compat
/// fingerprint, so a build or data-directory mismatch can never read another
/// domain's pointer.
pub fn descriptor_path(data_dir: &Path, compat: &CompatKey) -> PathBuf {
    data_dir.join(format!("daemon-{}.json", compat.fingerprint()))
}

/// The lock base for the election. `registry::lock_at` appends `.lock` to this
/// path, so the on-disk lock is `daemon-<fingerprint>.lock`.
pub fn election_lock_base(data_dir: &Path, compat: &CompatKey) -> PathBuf {
    data_dir.join(format!("daemon-{}", compat.fingerprint()))
}

pub fn read_descriptor(path: &Path) -> Option<DaemonDescriptor> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Publish a descriptor atomically and restrict it to the owning user. A missing
/// or corrupt file is always treated as "no daemon", never as an error a caller
/// has to handle.
pub fn write_descriptor(path: &Path, descriptor: &DaemonDescriptor) -> Result<(), String> {
    let _descriptor_lock = registry::lock_at_for(path, DESCRIPTOR_LOCK_TIMEOUT)?;
    let raw = serde_json::to_string(descriptor).map_err(|e| e.to_string())?;
    registry::atomic_write(path, &raw)?;
    restrict_to_owner(path)
}

pub fn clear_descriptor(path: &Path) {
    let Ok(_descriptor_lock) = registry::lock_at_for(path, DESCRIPTOR_LOCK_TIMEOUT) else {
        return;
    };
    clear_descriptor_locked(path);
}

fn clear_descriptor_locked(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Every `daemon-*.json` descriptor file under `data_dir`, sorted for stable output.
/// Read-only: never deletes files or takes locks.
pub fn list_descriptor_paths(data_dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(data_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with("daemon-") && name.ends_with(".json")).then(|| entry.path())
        })
        .collect();
    paths.sort();
    paths
}

/// Whether `endpoint` parses as a numeric loopback socket address (IPv4 `127.*` or IPv6 `::1`).
/// Checked before sending any descriptor bearer token.
pub fn is_loopback_endpoint(endpoint: &str) -> bool {
    endpoint
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback())
}

/// Remove descriptors, from any build, whose daemon process is gone, so dead
/// daemons do not accumulate pointers in the data directory. A descriptor whose
/// pid is in use stays: the rendezvous probe, not a pid, decides whether it is
/// live. Lock files stay too. They are advisory locks the OS releases when
/// their holder exits and carry no owner, and deleting one another process has
/// open would break the mutual exclusion it provides. Returns how many went.
pub fn clear_dead_descriptors(data_dir: &Path) -> usize {
    let mut cleared = 0;
    for path in list_descriptor_paths(data_dir) {
        let Some(seen) = read_descriptor(&path) else {
            continue;
        };
        if process_exists(seen.pid) {
            continue;
        }
        let Ok(_descriptor_lock) = registry::lock_at_for(&path, DESCRIPTOR_LOCK_TIMEOUT) else {
            continue;
        };
        if read_descriptor(&path).as_ref() == Some(&seen) {
            clear_descriptor_locked(&path);
            cleared += 1;
        }
    }
    cleared
}

/// Whether any process has `pid`. Where that cannot be asked, assume one does,
/// so nothing is removed.
#[cfg(unix)]
pub(crate) fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: signal 0 only checks that the pid exists and may be signalled.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
pub(crate) fn process_exists(pid: u32) -> bool {
    crate::gateway_publish::pid_is_running(pid)
}

/// A fresh bearer for the internal endpoint.
pub fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("Could not generate a token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Authenticated `GET /host/identity`. Verifies nothing about compatibility
/// itself; the caller compares the returned identity against its own
/// [`CompatKey`]. This one-shot control request uses the full silence budget;
/// repeated readiness and health samples keep their short per-probe budget.
/// Any transport error is a failed probe, not a hard error.
pub fn probe_identity(descriptor: &DaemonDescriptor) -> Result<DaemonIdentity, String> {
    identity_probe_with_timeout(descriptor, CONTROL_TIMEOUT).map_err(|failure| match failure {
        ProbeFailure::Answered(detail) => detail,
        ProbeFailure::Unreachable => "the daemon endpoint is not reachable".to_string(),
        ProbeFailure::Silent => "the daemon did not answer within the probe budget".to_string(),
    })
}

/// What one authenticated identity probe says about a daemon an adapter is
/// already using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// It answered the handshake.
    Answering,
    /// It accepted the connection, or answered busy, but gave no identity
    /// within the probe budget.
    Silent,
    /// Nothing usable is there any more.
    Gone,
}

/// One bounded liveness check against a daemon this process already trusts.
pub fn probe_health(descriptor: &DaemonDescriptor) -> Health {
    match identity_probe_with_deadlines(
        descriptor,
        PROBE_TIMEOUT,
        true,
        Some(descriptor),
        false,
        false,
    ) {
        Ok(_) => Health::Answering,
        Err(ProbeFailure::Silent) => Health::Silent,
        Err(ProbeFailure::Answered(_) | ProbeFailure::Unreachable) => Health::Gone,
    }
}

/// One-line health notes `toolport_status` shows for this process, such as a
/// client moved to a private gateway because the shared daemon stopped answering.
static STATUS_NOTES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Record a note for `toolport_status`. Repeats are kept once.
pub fn add_status_note(note: impl Into<String>) {
    let note = note.into();
    let mut notes = STATUS_NOTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !notes.contains(&note) {
        notes.push(note);
    }
}

pub fn status_notes() -> Vec<String> {
    STATUS_NOTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Secret-free display target for a configured server: program basename for stdio,
/// `scheme://host[:port]` for remote URLs (never command arguments, URL userinfo, paths,
/// or query strings).
pub fn safe_server_target(command: Option<&str>, url: Option<&str>) -> String {
    if let Some(raw_url) = url.filter(|u| !u.trim().is_empty()) {
        return match url::Url::parse(raw_url) {
            Ok(parsed) => {
                let host = parsed.host_str().unwrap_or("");
                match parsed.port() {
                    Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                    None => format!("{}://{host}", parsed.scheme()),
                }
            }
            Err(_) => "(invalid url)".to_string(),
        };
    }
    if let Some(cmd) = command.map(str::trim).filter(|c| !c.is_empty()) {
        // Handle a quoted executable path packed with args (`"C:\Program Files\Node\node.exe" --key x`).
        let unquoted = if let Some(rest) = cmd.strip_prefix('"') {
            rest.split('"').next().unwrap_or(rest)
        } else if let Some(rest) = cmd.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or(rest)
        } else {
            cmd
        };
        let (normalized, _) = crate::downstream::normalize_invocation(unquoted, &[]);
        // Strip packed flags or path arguments after an absolute executable path while
        // preserving spaces in directory names like `C:\Program Files\Node\node.exe`.
        let cutoff = [" -", " /", " \\"]
            .into_iter()
            .filter_map(|needle| normalized.find(needle))
            .min();
        let program = match cutoff {
            Some(idx) => &normalized[..idx],
            None => &normalized,
        };
        let basename = program
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(program);
        let safe = basename.split_whitespace().next().unwrap_or(basename);
        if !safe.is_empty() {
            return safe.to_string();
        }
    }
    "(none)".to_string()
}

/// One server row returned by `GET /host/status`. Carries only fixed labels, counts,
/// safe target identifiers (program basename or scheme+host), and secret-free error
/// summaries — never raw stderr, command arguments, URL queries, or credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonServerStatus {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub target: String,
    /// `ready`, `idle`, `starting`, `retrying`, `needs_auth`, `stopped`, or `per_project`.
    pub state: String,
    /// Human-readable label aligned with desktop probe labels (`Ready`, `Idle (starts on demand)`,
    /// `Connecting`, `Retrying`, `Needs sign-in`, `Service key required`, `Keyring locked`,
    /// `Permission required`, `Timed out`, `Unreachable`, `Command or file not found`,
    /// `Connection closed`, `Server stopped`, or `Per project`).
    pub label: String,
    pub tool_count: usize,
    pub tool_count_live: bool,
    pub failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_launches: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
}

/// Live snapshot returned by `GET /host/status` in daemon mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusSnapshot {
    pub version: String,
    pub pid: u32,
    pub compat: String,
    pub protocol: u32,
    pub sessions: usize,
    pub ordinary_launches: usize,
    pub rooted_launches: usize,
    pub discovery_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    pub servers: Vec<DaemonServerStatus>,
}

/// Outcome of a read-only probe of one verified live daemon descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveDaemonProbe {
    /// Answered `/host/identity` and `/host/status` cleanly.
    Live {
        descriptor_path: PathBuf,
        endpoint: String,
        status: DaemonStatusSnapshot,
    },
    /// Answered `/host/identity`, but `/host/status` returned 503 or timed out.
    Busy {
        descriptor_path: PathBuf,
        pid: u32,
        version: String,
        endpoint: String,
    },
    /// Answered `/host/identity`, but `/host/status` returned 404 (older daemon).
    /// Counts come from `/host/topology` when available.
    Legacy {
        descriptor_path: PathBuf,
        pid: u32,
        version: String,
        endpoint: String,
        sessions: Option<usize>,
        ordinary_launches: Option<usize>,
        rooted_launches: Option<usize>,
    },
}

/// Scan every `daemon-*.json` in `data_dir` and return all verified live daemons without
/// taking locks, deleting descriptors, or reading credentials.
pub fn probe_live_daemons(data_dir: &Path) -> Vec<LiveDaemonProbe> {
    let mut out = Vec::new();
    for path in list_descriptor_paths(data_dir) {
        let Some(descriptor) = read_descriptor(&path) else {
            continue;
        };
        if let Some(live) = probe_daemon_descriptor(path, &descriptor) {
            out.push(live);
        }
    }
    out
}

/// Verify one descriptor read-only: check process liveness, require a loopback endpoint
/// before sending its bearer, and probe `/host/status` first so current daemons answer
/// without touching idle activity or `http_inflight`. Falls back to `/host/identity?quiet=1`
/// and `/host/topology` on 404 or schema mismatch, and reports `Busy` on 429/503/timeout
/// (including when identity itself is silent).
pub fn probe_daemon_descriptor(
    descriptor_path: PathBuf,
    descriptor: &DaemonDescriptor,
) -> Option<LiveDaemonProbe> {
    if !process_exists(descriptor.pid) || !is_loopback_endpoint(&descriptor.endpoint) {
        return None;
    }
    let url = format!("http://{}{}", descriptor.endpoint, STATUS_PATH);
    let response = crate::http_client::agent()
        .get(&url)
        .set_header("Authorization", &format!("Bearer {}", descriptor.token))
        .config()
        .timeout_global(Some(PROBE_TIMEOUT))
        .build()
        .call()
        .retain_status_body();
    match response {
        Ok(mut resp) => {
            if let Ok(status) = resp
                .body_mut()
                .with_config()
                .limit(2 * 1024 * 1024)
                .read_json::<DaemonStatusSnapshot>()
            {
                if status.pid != descriptor.pid
                    || status.compat != descriptor.compat
                    || status.protocol != descriptor.protocol
                {
                    return None;
                }
                return Some(LiveDaemonProbe::Live {
                    descriptor_path,
                    endpoint: descriptor.endpoint.clone(),
                    status,
                });
            }
            // A future schema change on `/host/status` should degrade to a legacy row
            // rather than making a live daemon vanish.
            probe_identity_fallback(descriptor_path, descriptor, true, false)
        }
        Err(crate::http_client::Error::Status(404, _)) => {
            probe_identity_fallback(descriptor_path, descriptor, true, false)
        }
        Err(crate::http_client::Error::Status(429 | 503, _))
        | Err(crate::http_client::Error::Transport(ureq::Error::Timeout(_))) => {
            probe_identity_fallback(descriptor_path, descriptor, false, true)
        }
        Err(crate::http_client::Error::Transport(ureq::Error::Io(ref io)))
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            probe_identity_fallback(descriptor_path, descriptor, false, true)
        }
        Err(crate::http_client::Error::Status(401 | 403, _))
        | Err(crate::http_client::Error::Transport(_)) => None,
        Err(crate::http_client::Error::Status(_, _)) => {
            probe_identity_fallback(descriptor_path, descriptor, false, false)
        }
    }
}

fn probe_identity_fallback(
    descriptor_path: PathBuf,
    descriptor: &DaemonDescriptor,
    fetch_topology: bool,
    status_was_busy: bool,
) -> Option<LiveDaemonProbe> {
    match identity_probe_quiet(descriptor, PROBE_TIMEOUT) {
        Ok(identity) => {
            if identity.pid != descriptor.pid
                || identity.compat != descriptor.compat
                || identity.protocol != descriptor.protocol
            {
                return None;
            }
            if status_was_busy {
                return Some(LiveDaemonProbe::Busy {
                    descriptor_path,
                    pid: identity.pid,
                    version: identity.gateway_version,
                    endpoint: descriptor.endpoint.clone(),
                });
            }
            let (sessions, ordinary_launches, rooted_launches) = if fetch_topology {
                probe_legacy_topology(descriptor).unwrap_or((None, None, None))
            } else {
                (None, None, None)
            };
            Some(LiveDaemonProbe::Legacy {
                descriptor_path,
                pid: identity.pid,
                version: identity.gateway_version,
                endpoint: descriptor.endpoint.clone(),
                sessions,
                ordinary_launches,
                rooted_launches,
            })
        }
        Err(ProbeFailure::Silent) => Some(LiveDaemonProbe::Busy {
            descriptor_path,
            pid: descriptor.pid,
            version: "unknown".to_string(),
            endpoint: descriptor.endpoint.clone(),
        }),
        Err(ProbeFailure::Answered(_) | ProbeFailure::Unreachable) => None,
    }
}

fn probe_legacy_topology(
    descriptor: &DaemonDescriptor,
) -> Option<(Option<usize>, Option<usize>, Option<usize>)> {
    let topology: serde_json::Value = crate::http_client::agent()
        .get(&format!("http://{}{}", descriptor.endpoint, TOPOLOGY_PATH))
        .config()
        .timeout_global(Some(PROBE_TIMEOUT))
        .build()
        .set_header("Authorization", &format!("Bearer {}", descriptor.token))
        .call()
        .ok()?
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_json()
        .ok()?;
    if topology["pid"].as_u64() != Some(descriptor.pid as u64)
        || topology["compat"].as_str() != Some(descriptor.compat.as_str())
    {
        return None;
    }
    Some((
        topology["sessions"].as_u64().map(|n| n as usize),
        topology["ordinaryLaunches"].as_u64().map(|n| n as usize),
        topology["rootedLaunches"].as_u64().map(|n| n as usize),
    ))
}

/// Request a graceful exit. The daemon keeps serving while any session, public
/// service lease, or request is active and withdraws its descriptor before exit.
pub fn request_shutdown_if_idle(descriptor: &DaemonDescriptor) -> Result<(), String> {
    if !is_loopback_endpoint(&descriptor.endpoint) {
        return Err("daemon endpoint must be a loopback address".to_string());
    }
    crate::http_client::agent()
        .post(&format!(
            "http://{}{}",
            descriptor.endpoint, SHUTDOWN_IF_IDLE_PATH
        ))
        .config()
        .timeout_global(Some(CONTROL_TIMEOUT))
        .build()
        .set_header("Authorization", &format!("Bearer {}", descriptor.token))
        .send_empty()
        .retain_status_body()
        .map(|_| ())
        .map_err(|error| format!("could not request idle daemon shutdown: {error}"))
}

/// What [`stop_when_idle`] found for one advertised daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleStop {
    /// It exited (or was already gone).
    Stopped(u32),
    /// It accepted the request but is still serving a client session. It exits
    /// on its own as soon as that session ends.
    Serving(u32),
    /// It could not be asked: its identity did not check out, or the request failed.
    Failed(u32, String),
}

/// Ask every daemon this data directory advertises to exit once no client
/// session is open, then wait up to `wait` for the idle ones to go. A daemon
/// whose identity does not authenticate against its descriptor is never asked:
/// it may be an unrelated process that reused the pid.
///
/// Used when Toolport's own presence ends: the app quits ("no wait"), the user
/// removes Toolport from every client, or an uninstaller runs `--disconnect-all`.
/// A daemon serving a live client keeps serving; the request stays set inside it,
/// so it exits the moment that client disconnects instead of after the idle grace.
pub fn stop_when_idle(data_dir: &Path, wait: Duration) -> Vec<IdleStop> {
    let mut asked = Vec::new();
    let mut outcomes = Vec::new();
    for path in purge_descriptors(data_dir) {
        let Some(descriptor) = read_descriptor(&path) else {
            continue;
        };
        let pid = descriptor.pid;
        let request = match attempt_identity_probe(&descriptor) {
            Ok(identity) if identity.pid == pid && identity.compat == descriptor.compat => {
                request_shutdown_if_idle(&descriptor)
            }
            Ok(_) => Err("its identity does not match its descriptor".to_string()),
            // Nothing is listening: the daemon is already gone.
            Err(ProbeFailure::Unreachable) if !process_exists(pid) => {
                outcomes.push(IdleStop::Stopped(pid));
                continue;
            }
            Err(ProbeFailure::Unreachable | ProbeFailure::Answered(_)) => {
                Err("it does not answer as a Toolport daemon".to_string())
            }
            Err(ProbeFailure::Silent) => Err("it did not answer".to_string()),
        };
        match request {
            Ok(()) => asked.push(pid),
            Err(error) => outcomes.push(IdleStop::Failed(pid, error)),
        }
    }
    let deadline = Instant::now() + wait;
    loop {
        let running = asked.iter().any(|pid| process_exists(*pid));
        if !running || Instant::now() >= deadline {
            break;
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
    outcomes.extend(asked.into_iter().map(|pid| {
        if process_exists(pid) {
            IdleStop::Serving(pid)
        } else {
            IdleStop::Stopped(pid)
        }
    }));
    outcomes
}

/// Called as the desktop app (either shell) exits: ask this data directory's
/// daemons to stop once no client is connected. Never blocks the quit for long;
/// a wedged daemon is left to its idle grace.
pub fn stop_when_idle_on_app_quit() {
    let Some(dir) = registry::conduit_dir() else {
        return;
    };
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcomes = stop_when_idle(&dir, Duration::ZERO);
        for line in describe_idle_stops(&outcomes) {
            crate::gatewaylog::append(&format!("app quit: {line}"));
        }
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(Duration::from_secs(3));
}

/// After Toolport was removed from every client (Settings, `--disconnect-all`,
/// or an uninstaller): stop the daemons that no connected client still uses.
pub fn stop_when_idle_after_disconnect() -> Vec<String> {
    let Some(dir) = registry::conduit_dir() else {
        return Vec::new();
    };
    let lines = describe_idle_stops(&stop_when_idle(&dir, Duration::from_secs(5)));
    for line in &lines {
        crate::gatewaylog::append(&format!("disconnect all: {line}"));
    }
    lines
}

/// One line per outcome for logs and stderr.
pub fn describe_idle_stops(outcomes: &[IdleStop]) -> Vec<String> {
    outcomes
        .iter()
        .map(|outcome| match outcome {
            IdleStop::Stopped(pid) => format!("Toolport daemon pid {pid} stopped."),
            IdleStop::Serving(pid) => format!(
                "Toolport daemon pid {pid} is serving a connected client; it stops when that client disconnects."
            ),
            IdleStop::Failed(pid, error) => {
                format!("Toolport daemon pid {pid} was not stopped: {error}.")
            }
        })
        .collect()
}

/// The identity of the executable a daemon was started from, so it can notice
/// that its app was deleted, moved to the Trash, or replaced by a package
/// upgrade. Every OS compares size and modification time, which catches a copy
/// written in place over the file (`cp`, some package managers). Unix also
/// compares device and inode, which catches a new file renamed over the path.
/// Windows uses size and modification time only: it cannot delete or overwrite
/// a running image, but it can rename one, and stable `std` exposes no file
/// index there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableIdentity {
    path: PathBuf,
    id: FileId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileId {
    fn of(path: &Path) -> std::io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// What one look at the executable's path found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryCheck {
    /// The same file is still there.
    Same,
    /// A different file is at the path (replaced, or rewritten in place).
    Changed,
    /// Nothing is at the path.
    Missing,
    /// The path could not be read (permissions, a volume that is not ready).
    /// Never evidence that the app is gone.
    Unknown,
}

/// Nothing at the path: the file, or a folder above it, is gone.
fn says_missing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

impl ExecutableIdentity {
    pub fn of(path: &Path) -> std::io::Result<Self> {
        // Resolve `Contents/MacOS/../Helpers/...` and symlinks now: after the
        // app moves, the launch path no longer resolves at all.
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let id = FileId::of(&path)?;
        Ok(Self { path, id })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Look at the path the process started from once.
    pub fn check(&self) -> BinaryCheck {
        match FileId::of(&self.path) {
            Ok(id) if id == self.id => BinaryCheck::Same,
            Ok(_) => BinaryCheck::Changed,
            Err(error) if says_missing(&error) => BinaryCheck::Missing,
            Err(_) => BinaryCheck::Unknown,
        }
    }

    /// Whether the file the process started from is still at its path.
    pub fn still_installed(&self) -> bool {
        self.check() == BinaryCheck::Same
    }
}

/// Minimum spacing between two counted looks at the executable.
pub const BINARY_CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// Consecutive changed-or-missing looks, at least [`BINARY_CHECK_INTERVAL`]
/// apart, before the daemon treats its app as gone: the mismatch must hold for
/// at least four seconds of awake time. `Instant` does not advance while the
/// machine sleeps, so a wake cannot shortcut the window.
pub const BINARY_CONFIRMATIONS: u32 = 3;

/// Watches the daemon's own executable and decides, conservatively, when its
/// app is gone. A look that cannot read the path (`Unknown`) or finds the same
/// file again resets the count, so a volume that drops for a moment or a path
/// that is unreadable for a while never counts. When the identity could not be
/// taken at startup, a later look takes it instead of giving up.
#[derive(Debug)]
pub struct BinaryWatch {
    launch: Option<PathBuf>,
    identity: Option<ExecutableIdentity>,
    streak: u32,
    last: Option<Instant>,
    gone: bool,
    check_interval: Duration,
}

impl BinaryWatch {
    /// Watch this process's executable.
    pub fn current() -> Self {
        let launch = std::env::current_exe().ok();
        let identity = launch
            .as_deref()
            .and_then(|path| ExecutableIdentity::of(path).ok());
        Self::new_with_interval(launch, identity, effective_binary_check_interval())
    }

    /// Watch `path`, as if the process had started from it.
    pub fn of(path: &Path) -> Self {
        Self::new(Some(path.to_path_buf()), ExecutableIdentity::of(path).ok())
    }

    fn new(launch: Option<PathBuf>, identity: Option<ExecutableIdentity>) -> Self {
        Self::new_with_interval(launch, identity, BINARY_CHECK_INTERVAL)
    }

    fn new_with_interval(
        launch: Option<PathBuf>,
        identity: Option<ExecutableIdentity>,
        check_interval: Duration,
    ) -> Self {
        Self {
            launch,
            identity,
            streak: 0,
            last: None,
            gone: false,
            check_interval,
        }
    }

    /// The executable's path, once known.
    pub fn path(&self) -> Option<&Path> {
        self.identity
            .as_ref()
            .map(ExecutableIdentity::path)
            .or(self.launch.as_deref())
    }

    /// Look at the executable if [`BINARY_CHECK_INTERVAL`] has passed since the
    /// last look. Returns true once the app is confirmed gone, and from then on.
    pub fn poll(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= self.check_interval);
        if self.gone || !due {
            return self.gone;
        }
        let check = self.look();
        self.record(now, check)
    }

    fn look(&mut self) -> BinaryCheck {
        if let Some(identity) = &self.identity {
            return identity.check();
        }
        if self.launch.is_none() {
            self.launch = std::env::current_exe().ok();
        }
        let Some(launch) = self.launch.as_deref() else {
            return BinaryCheck::Unknown;
        };
        match ExecutableIdentity::of(launch) {
            Ok(identity) => {
                self.identity = Some(identity);
                BinaryCheck::Same
            }
            Err(error) if says_missing(&error) => BinaryCheck::Missing,
            Err(_) => BinaryCheck::Unknown,
        }
    }

    fn record(&mut self, now: Instant, check: BinaryCheck) -> bool {
        self.last = Some(now);
        match check {
            BinaryCheck::Same | BinaryCheck::Unknown => self.streak = 0,
            BinaryCheck::Changed | BinaryCheck::Missing => self.streak += 1,
        }
        self.gone = self.streak >= BINARY_CONFIRMATIONS;
        self.gone
    }
}

/// Stale or malformed descriptors are data, not live-process evidence.
fn purge_descriptors(data_dir: &Path) -> Vec<PathBuf> {
    list_descriptor_paths(data_dir)
}

fn purge_descriptor_process(
    pid: u32,
    processes: &[crate::gateway_publish::GatewayProcess],
    owned: impl FnOnce(u32) -> bool,
) -> Result<bool, String> {
    let Some(process) = processes.iter().find(|process| process.pid == pid) else {
        // Process inventory includes known gateway images even when query access is denied.
        return Ok(false);
    };
    match process.is_host_daemon {
        Some(false) => return Ok(false),
        None => {
            return Err("Could not verify this gateway's daemon role; close it and retry".into())
        }
        Some(true) => {}
    }
    if !owned(pid) {
        return Err("Could not verify this daemon belongs to your user and session".into());
    }
    Ok(true)
}

fn verified_purge_descriptor(path: &Path) -> Result<Option<DaemonDescriptor>, String> {
    let Some(descriptor) = read_descriptor(path) else {
        return Ok(None);
    };
    // PID liveness alone is unsafe: it may now be a completely unrelated process.
    let processes = crate::gateway_publish::list_gateway_processes();
    if !purge_descriptor_process(
        descriptor.pid,
        &processes,
        crate::gateway_publish::purge_process_owned,
    )? {
        return Ok(None);
    }
    match attempt_identity_probe(&descriptor) {
        Ok(identity)
            if identity.pid == descriptor.pid
                && identity.compat == descriptor.compat
                && identity.protocol == descriptor.protocol =>
        {
            Ok(Some(descriptor))
        }
        Ok(_) => {
            Err("Live daemon identity does not match its descriptor; close it and retry".into())
        }
        Err(ProbeFailure::Answered(_) | ProbeFailure::Unreachable) => {
            Err("Live daemon could not prove its authenticated identity; close it and retry".into())
        }
        Err(ProbeFailure::Silent) => {
            Err("Daemon did not answer its authenticated identity probe; close it and retry".into())
        }
    }
}

fn probe_purge_idle(descriptor: &DaemonDescriptor) -> Result<(), String> {
    let topology: serde_json::Value = crate::http_client::agent()
        .get(&format!("http://{}{}", descriptor.endpoint, TOPOLOGY_PATH))
        .config()
        .timeout_global(Some(CONTROL_TIMEOUT))
        .build()
        .set_header("Authorization", &format!("Bearer {}", descriptor.token))
        .call()
        .map_err(|error| error.to_string())?
        .body_mut()
        .read_json()
        .map_err(|error| error.to_string())?;
    if topology["pid"].as_u64() != Some(descriptor.pid as u64)
        || topology["compat"].as_str() != Some(descriptor.compat.as_str())
    {
        return Err("Daemon topology does not match its descriptor".into());
    }
    if topology["purgeIdle"].as_bool() != Some(true) {
        return Err("Daemon has active requests, listeners or a service lease, or cannot prove it is idle. Close sessions and retry using the current gateway.".into());
    }
    Ok(())
}

/// Read-only preflight: do not disconnect clients or request shutdown yet.
pub(crate) fn purge_idle_blockers(data_dir: &Path) -> Vec<crate::purge::Leftover> {
    let mut leftovers = Vec::new();
    for path in purge_descriptors(data_dir) {
        let result = verified_purge_descriptor(&path).and_then(|descriptor| {
            descriptor.map_or(Ok(()), |descriptor| probe_purge_idle(&descriptor))
        });
        if let Err(error) = result {
            leftovers.push(crate::purge::Leftover {
                path: path.display().to_string(),
                error,
            });
        }
    }
    leftovers
}

/// Stop only authenticated, idle daemons advertised by this data directory.
pub(crate) fn stop_for_purge(data_dir: &Path) -> Vec<crate::purge::Leftover> {
    let mut leftovers = Vec::new();
    for path in purge_descriptors(data_dir) {
        let result = (|| {
            let Some(descriptor) = verified_purge_descriptor(&path)? else {
                return Ok(());
            };
            probe_purge_idle(&descriptor)?;
            request_shutdown_if_idle(&descriptor)?;
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while process_exists(descriptor.pid) {
                // Recheck image identity too: never wait forever on a reused PID.
                if !purge_descriptor_process(
                    descriptor.pid,
                    &crate::gateway_publish::list_gateway_processes(),
                    crate::gateway_publish::purge_process_owned,
                )? {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!("Daemon PID {} remains busy or could not exit. Close active sessions and retry.", descriptor.pid));
                }
                std::thread::park_timeout(Duration::from_millis(100));
            }
            Ok(())
        })();
        if let Err(error) = result {
            leftovers.push(crate::purge::Leftover {
                path: path.display().to_string(),
                error,
            });
        }
    }
    leftovers
}

/// Why an identity probe failed, in the terms the rendezvous decides on: what
/// may be cleared, and what may spawn.
#[derive(Debug)]
pub(crate) enum ProbeFailure {
    /// The endpoint answered, but not as a compatible daemon would: a refused
    /// status or a body that is not an identity. A stale pointer.
    Answered(String),
    /// Nothing usable is at the endpoint: the connection is refused or reset,
    /// or the endpoint itself is malformed or unresolvable. Deterministic
    /// failures, every one of them. A stale pointer.
    Unreachable,
    /// The endpoint stayed silent for the whole `PROBE_TIMEOUT`. A daemon may
    /// be alive but wedged, so this is never evidence against its pointer.
    Silent,
}

/// Read the outcome out of a ureq error. A refused or reset connection, or an
/// endpoint that cannot be parsed or resolved, says the pointer is unusable
/// garbage; an answered status or a mangled response says someone else owns
/// the port; silence alone says nothing either way. A busy answer (503 or 429)
/// is a live daemon shedding load, so it counts as silence: clearing its
/// pointer would elect a second daemon beside it.
fn classify_probe_error(error: crate::http_client::Error) -> ProbeFailure {
    if let crate::http_client::Error::Transport(transport) = &error {
        if let Some(connect) = crate::http_client::connect_error(transport) {
            return match connect {
                ureq::Error::Timeout(_) => ProbeFailure::Silent,
                ureq::Error::Io(io)
                    if matches!(
                        io.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    ProbeFailure::Silent
                }
                _ => ProbeFailure::Unreachable,
            };
        }
    }
    match &error {
        crate::http_client::Error::Status(429 | 503, _) => ProbeFailure::Silent,
        crate::http_client::Error::Status(..) => ProbeFailure::Answered(error.to_string()),
        crate::http_client::Error::Transport(transport) => match transport {
            ureq::Error::Timeout(_) => ProbeFailure::Silent,
            ureq::Error::ConnectionFailed | ureq::Error::BadUri(_) | ureq::Error::HostNotFound => {
                ProbeFailure::Unreachable
            }
            ureq::Error::Protocol(_)
            | ureq::Error::LargeResponseHeader(..)
            | ureq::Error::Http(_) => ProbeFailure::Answered(error.to_string()),
            ureq::Error::Io(io) => match io.kind() {
                std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe => ProbeFailure::Unreachable,
                _ => ProbeFailure::Silent,
            },
            _ => ProbeFailure::Silent,
        },
    }
}

/// One authenticated attempt against `GET /host/identity`, keeping the
/// failure kind so the rendezvous can decide on it.
pub(crate) fn attempt_identity_probe(
    descriptor: &DaemonDescriptor,
) -> Result<DaemonIdentity, ProbeFailure> {
    identity_probe_with_timeout(descriptor, effective_probe_timeout())
}

pub(crate) fn identity_probe_with_timeout(
    descriptor: &DaemonDescriptor,
    timeout: Duration,
) -> Result<DaemonIdentity, ProbeFailure> {
    identity_probe_with_deadlines(descriptor, timeout, false, None, false, false)
}

fn identity_probe_quiet(
    descriptor: &DaemonDescriptor,
    timeout: Duration,
) -> Result<DaemonIdentity, ProbeFailure> {
    identity_probe_with_deadlines(descriptor, timeout, false, None, false, true)
}

pub(crate) fn identity_probe_for_recovery(
    descriptor: &DaemonDescriptor,
    timeout: Duration,
) -> Result<DaemonIdentity, ProbeFailure> {
    identity_probe_with_deadlines(descriptor, timeout, true, None, false, false)
}

fn classify_identity_error(
    descriptor: &DaemonDescriptor,
    known: Option<&DaemonDescriptor>,
    error: crate::http_client::Error,
) -> ProbeFailure {
    let connect_timeout = match &error {
        crate::http_client::Error::Transport(transport) => {
            if let Some(connect) = crate::http_client::connect_error(transport) {
                match connect {
                    ureq::Error::Timeout(_) => true,
                    ureq::Error::Io(error) => matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ),
                    _ => false,
                }
            } else {
                matches!(transport, ureq::Error::Timeout(ureq::Timeout::Connect))
            }
        }
        _ => false,
    };
    // A disk PID is not trusted. Only negative evidence for this exact, previously
    // authenticated process can turn an unestablished TCP connection into loss.
    if connect_timeout && known == Some(descriptor) && !process_exists(descriptor.pid) {
        return ProbeFailure::Unreachable;
    }
    classify_probe_error(error)
}

fn identity_probe_with_deadlines(
    descriptor: &DaemonDescriptor,
    timeout: Duration,
    recovery: bool,
    known: Option<&DaemonDescriptor>,
    startup: bool,
    quiet: bool,
) -> Result<DaemonIdentity, ProbeFailure> {
    let url = if quiet {
        format!("http://{}{}?quiet=1", descriptor.endpoint, IDENTITY_PATH)
    } else {
        format!("http://{}{}", descriptor.endpoint, IDENTITY_PATH)
    };
    let agent = if startup {
        crate::http_client::startup_agent()
    } else {
        crate::http_client::agent()
    };
    let request = agent
        .get(&url)
        .set_header("Authorization", &format!("Bearer {}", descriptor.token))
        .config()
        .timeout_global(Some(timeout));
    let request = if recovery {
        request.timeout_connect(Some(timeout))
    } else {
        request
    };
    let response = request
        .build()
        .call()
        .retain_status_body()
        .map_err(|error| classify_identity_error(descriptor, known, error))?;
    response
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json::<DaemonIdentity>()
        .map_err(|e| ProbeFailure::Answered(format!("Daemon identity was not valid JSON: {e}")))
}

/// Why [`Rendezvous::ensure`] could not hand back a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureError {
    /// A daemon owns the pointer but stayed silent for [`SILENT_RETRY_TIMEOUT`].
    /// Its descriptor was left in place and nothing was spawned beside it.
    Unresponsive(DaemonDescriptor),
    /// Anything else: the election, the spawn, or readiness failed.
    Failed(String),
}

impl std::fmt::Display for EnsureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unresponsive(descriptor) => f.write_str(&unresponsive_daemon_error(descriptor)),
            Self::Failed(detail) => f.write_str(detail),
        }
    }
}

impl From<String> for EnsureError {
    fn from(detail: String) -> Self {
        Self::Failed(detail)
    }
}

/// One compatibility domain's rendezvous: the data directory and the build it may
/// share a runtime with.
///
/// The correctness rule lives here: only a proven-live daemon is reused, only
/// a proven-stale pointer is cleared, and an endpoint that stays silent is
/// neither — it may be a live daemon too wedged to answer.
pub struct Rendezvous {
    data_dir: PathBuf,
    compat: CompatKey,
    probe_timeout: Duration,
    silent_retry_timeout: Duration,
    ready_timeout: Duration,
}

/// Cancellation shared by recovery stages, with an optional per-stage deadline.
pub(crate) struct RecoveryBudget<'a> {
    deadline: Option<Instant>,
    cancelled: &'a std::sync::atomic::AtomicBool,
}

impl<'a> RecoveryBudget<'a> {
    pub(crate) fn new(timeout: Duration, cancelled: &'a std::sync::atomic::AtomicBool) -> Self {
        Self {
            deadline: Some(Instant::now() + timeout),
            cancelled,
        }
    }

    pub(crate) fn cancellable(cancelled: &'a std::sync::atomic::AtomicBool) -> Self {
        Self {
            deadline: None,
            cancelled,
        }
    }

    fn limited(&self, timeout: Duration) -> Self {
        let deadline = Instant::now() + timeout;
        Self {
            deadline: Some(self.deadline.map_or(deadline, |outer| outer.min(deadline))),
            cancelled: self.cancelled,
        }
    }

    pub(crate) fn remaining(&self) -> Result<Duration, String> {
        if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the adapter is closing".into());
        }
        let Some(deadline) = self.deadline else {
            return Ok(Duration::MAX);
        };
        deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| "the host daemon recovery deadline expired".into())
    }

    fn lock(&self, path: &Path) -> Result<registry::FileLock, String> {
        loop {
            match registry::lock_at_for(path, self.remaining()?.min(READY_POLL)) {
                Ok(lock) => return Ok(lock),
                Err(error) if error.starts_with("The registry is locked") => {}
                Err(error) => return Err(error),
            }
            std::thread::sleep(READY_POLL);
        }
    }
}

impl Rendezvous {
    pub fn new(data_dir: impl Into<PathBuf>, compat: CompatKey) -> Self {
        Self {
            data_dir: data_dir.into(),
            compat,
            probe_timeout: effective_probe_timeout(),
            silent_retry_timeout: effective_silent_retry_timeout(),
            ready_timeout: READY_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_silent_timeouts(
        mut self,
        probe_timeout: Duration,
        silent_retry_timeout: Duration,
    ) -> Self {
        self.probe_timeout = probe_timeout;
        self.silent_retry_timeout = silent_retry_timeout;
        self
    }

    #[cfg(test)]
    fn with_ready_timeout(mut self, ready_timeout: Duration) -> Self {
        self.ready_timeout = ready_timeout;
        self
    }

    pub fn descriptor_path(&self) -> PathBuf {
        descriptor_path(&self.data_dir, &self.compat)
    }

    /// Return the reachable compatible daemon's descriptor, starting one if
    /// needed. `spawn` is the caller's way to launch `--daemon` (a detached child
    /// in production, an in-process thread in tests). Exactly one caller in a
    /// concurrent cold start runs `spawn`.
    pub fn ensure(
        &self,
        spawn: impl FnMut() -> Result<(), String>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        self.ensure_with_budget(spawn, None)
    }

    pub(crate) fn ensure_with_budget(
        &self,
        spawn: impl FnMut() -> Result<(), String>,
        budget: Option<&RecoveryBudget<'_>>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        self.ensure_known_with_budget(spawn, budget, None)
    }

    pub(crate) fn ensure_known_with_budget(
        &self,
        mut spawn: impl FnMut() -> Result<(), String>,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        crate::startup_trace::Span::start(crate::startup_trace::Stage::Discovery)
            .finish(self.ensure_known_inner(|| spawn().map(|()| None), budget, known))
    }

    pub(crate) fn ensure_managed(
        &self,
        spawn: impl FnMut() -> Result<std::process::Child, String>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        self.ensure_known_managed_with_budget(spawn, None, None)
    }

    pub(crate) fn ensure_known_managed_with_budget(
        &self,
        mut spawn: impl FnMut() -> Result<std::process::Child, String>,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        crate::startup_trace::Span::start(crate::startup_trace::Stage::Discovery)
            .finish(self.ensure_known_inner(|| spawn().map(Some), budget, known))
    }

    fn ensure_known_inner(
        &self,
        mut spawn: impl FnMut() -> Result<Option<std::process::Child>, String>,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<DaemonDescriptor, EnsureError> {
        let path = self.descriptor_path();
        // A descriptor may appear while we wait for the election lock. If it
        // then stays silent, retry outside the lock so other adapters are not
        // serialized behind one slow identity endpoint. A disappearing pointer
        // gets one more election attempt, bounded against repeated churn.
        for _ in 0..2 {
            let observed_before_lock =
                read_descriptor(&path).filter(|descriptor| descriptor.claims_compat(&self.compat));
            match self.probe_for_reuse_with_budget(&path, budget, known)? {
                Probe::Live(descriptor) => {
                    if let Some(descriptor) =
                        self.confirm_live_descriptor(&path, &descriptor, budget, known)?
                    {
                        return Ok(descriptor);
                    }
                    continue;
                }
                // A silent daemon may still be alive: reuse is unproven, and
                // clearing or spawning beside it is the double-election defect.
                Probe::Silent(descriptor) => return Err(EnsureError::Unresponsive(descriptor)),
                Probe::Gone => {}
            }

            // Elect: `lock_at` appends `.lock` and creates parent directories.
            let lock_base = election_lock_base(&self.data_dir, &self.compat);
            let election_span =
                crate::startup_trace::Span::start(crate::startup_trace::Stage::ElectionLock);
            let election = election_span.finish(if let Some(budget) = budget {
                budget.limited(ELECTION_TIMEOUT).lock(&lock_base)
            } else {
                registry::lock_at_for(&lock_base, ELECTION_TIMEOUT)
            })?;

            // If another contender published while we waited, leave the lock
            // before probing it. A slow identity response must not make the
            // remaining contenders time out on election lock acquisition.
            let current =
                read_descriptor(&path).filter(|descriptor| descriptor.claims_compat(&self.compat));
            if current.is_some() && current != observed_before_lock {
                drop(election);
                match self.probe_for_reuse_with_budget(&path, budget, known)? {
                    Probe::Live(descriptor) => {
                        if let Some(descriptor) =
                            self.confirm_live_descriptor(&path, &descriptor, budget, known)?
                        {
                            return Ok(descriptor);
                        }
                        continue;
                    }
                    Probe::Silent(descriptor) => {
                        return Err(EnsureError::Unresponsive(descriptor));
                    }
                    Probe::Gone => continue,
                }
            }

            // Recheck under the lock: another contender may have started the
            // daemon while we waited. Silence needs the same patience as the
            // fast path, but must not hold the election lock during that wait.
            match self.probe_with_budget(&path, budget, known, false)? {
                Probe::Live(descriptor) => return Ok(descriptor),
                Probe::Silent(_) => {
                    drop(election);
                    match self.probe_for_reuse_with_budget(&path, budget, known)? {
                        Probe::Live(descriptor) => {
                            if let Some(descriptor) =
                                self.confirm_live_descriptor(&path, &descriptor, budget, known)?
                            {
                                return Ok(descriptor);
                            }
                            continue;
                        }
                        Probe::Silent(descriptor) => {
                            return Err(EnsureError::Unresponsive(descriptor));
                        }
                        Probe::Gone => continue,
                    }
                }
                Probe::Gone => {}
            }

            // We are the winner. Drop any stale pointer first so readiness
            // polling cannot mistake it for the daemon we are about to start.
            if let Some(budget) = budget {
                budget.remaining()?;
            }
            let lock_span =
                crate::startup_trace::Span::start(crate::startup_trace::Stage::DescriptorLock);
            if let Some(budget) = budget {
                let _descriptor_lock =
                    lock_span.finish(budget.limited(DESCRIPTOR_LOCK_TIMEOUT).lock(&path))?;
                budget.remaining()?;
                clear_descriptor_locked(&path);
            } else if let Ok(_descriptor_lock) =
                lock_span.finish(registry::lock_at_for(&path, DESCRIPTOR_LOCK_TIMEOUT))
            {
                clear_descriptor_locked(&path);
            }
            if let Some(budget) = budget {
                budget.remaining()?;
            }
            let child = crate::startup_trace::Span::start(crate::startup_trace::Stage::Spawn)
                .finish(spawn())?;
            // Once spawned, retain the existing readiness window under election.
            // EOF must not release it early and let another adapter double-spawn.
            let not_cancelled = std::sync::atomic::AtomicBool::new(false);
            let startup_budget =
                budget.map(|_| RecoveryBudget::new(self.ready_timeout, &not_cancelled));

            // Wait for readiness while still holding the lock, so no second
            // contender spawns a daemon of its own. Until the daemon is ready,
            // silence and refusals both just mean "not answering yet", so every
            // non-live outcome keeps polling inside the budget.
            let ready = crate::startup_trace::Span::start(crate::startup_trace::Stage::Readiness)
                .finish(self.wait_until_ready(&path, startup_budget.as_ref(), known));
            return match ready {
                Ok(descriptor) => {
                    if let Some(child) = child {
                        if child.id() == descriptor.pid {
                            reap_child(child);
                        } else {
                            let pid = child.id();
                            stop_child(child);
                            reconcile_stopped_child_descriptor(
                                &path,
                                &self.compat,
                                pid,
                                Some(&descriptor),
                            );
                        }
                    }
                    Ok(descriptor)
                }
                Err(error) => {
                    if let Some(child) = child {
                        let pid = child.id();
                        stop_child(child);
                        reconcile_stopped_child_descriptor(&path, &self.compat, pid, None);
                    }
                    Err(EnsureError::from(error))
                }
            };
        }
        Err("the daemon descriptor changed repeatedly during startup"
            .to_string()
            .into())
    }

    fn wait_until_ready(
        &self,
        path: &Path,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<DaemonDescriptor, String> {
        let deadline = Instant::now() + self.ready_timeout;
        // A new daemon usually answers within a few milliseconds, so start with
        // short polls instead of making every cold start wait a full READY_POLL.
        let mut poll = Duration::from_millis(5);
        while Instant::now() < deadline {
            if let Probe::Live(descriptor) = self.probe_with_budget(path, budget, known, false)? {
                return Ok(descriptor);
            }
            std::thread::sleep(poll);
            poll = (poll * 2).min(READY_POLL);
        }
        Err("the daemon did not become ready before the deadline".to_string())
    }

    /// A fast-path probe is optimistic and happens without the election lock.
    /// Confirm that the exact descriptor still owns the pointer while holding
    /// that lock before handing it to an adapter. Startup cleanup holds the same
    /// lock, so it cannot kill a daemon after another caller adopts it.
    fn confirm_live_descriptor(
        &self,
        path: &Path,
        descriptor: &DaemonDescriptor,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<Option<DaemonDescriptor>, EnsureError> {
        let lock_base = election_lock_base(&self.data_dir, &self.compat);
        let _election = if let Some(budget) = budget {
            budget.limited(ELECTION_TIMEOUT).lock(&lock_base)?
        } else {
            registry::lock_at_for(&lock_base, ELECTION_TIMEOUT)?
        };
        let Probe::Live(current) = self.probe_with_budget(path, budget, known, false)? else {
            return Ok(None);
        };
        let same_owner = {
            let current = &current;
            current.endpoint == descriptor.endpoint
                && current.token == descriptor.token
                && current.compat == descriptor.compat
                && current.protocol == descriptor.protocol
                && current.created_at_ms == descriptor.created_at_ms
        };
        Ok(same_owner.then_some(current))
    }

    /// Read, claim-check, then prove with the authenticated handshake. A
    /// missing, mismatched, answered-wrong, or unreachable descriptor is "no
    /// live daemon"; a silent endpoint is not ([`Probe::Silent`]). One refusal
    /// is thin evidence for destroying a pointer, so the unreachable case
    /// rechecks once before declaring it stale.
    fn probe_with_budget(
        &self,
        path: &Path,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
        startup: bool,
    ) -> Result<Probe, String> {
        let attempt = |descriptor: &DaemonDescriptor| {
            let timeout = match budget {
                Some(budget) => budget.remaining()?.min(self.probe_timeout),
                None => self.probe_timeout,
            };
            Ok::<_, String>(identity_probe_with_deadlines(
                descriptor,
                timeout,
                budget.is_some(),
                known,
                startup,
                false,
            ))
        };
        let Some(mut descriptor) = read_descriptor(path) else {
            return Ok(Probe::Gone);
        };
        if !descriptor.claims_compat(&self.compat) {
            return Ok(Probe::Gone);
        }
        Ok(match attempt(&descriptor)? {
            Ok(identity) if identity.is_compatible_with(&self.compat) => {
                descriptor.pid = identity.pid;
                Probe::Live(descriptor)
            }
            Ok(_) | Err(ProbeFailure::Answered(_)) => Probe::Gone,
            Err(ProbeFailure::Unreachable) => match attempt(&descriptor)? {
                Ok(identity) if identity.is_compatible_with(&self.compat) => {
                    descriptor.pid = identity.pid;
                    Probe::Live(descriptor)
                }
                Err(ProbeFailure::Silent) => Probe::Silent(descriptor),
                _ => Probe::Gone,
            },
            Err(ProbeFailure::Silent) => Probe::Silent(descriptor),
        })
    }

    /// The fast-path probe with bounded patience: give a live-but-slow daemon
    /// the whole [`SILENT_RETRY_TIMEOUT`] to answer before concluding
    /// anything about its pointer.
    fn probe_for_reuse_with_budget(
        &self,
        path: &Path,
        budget: Option<&RecoveryBudget<'_>>,
        known: Option<&DaemonDescriptor>,
    ) -> Result<Probe, String> {
        let deadline = Instant::now() + self.silent_retry_timeout;
        // Only a startup's first connection is traced, not each retry or recovery.
        let mut startup = budget.is_none();
        loop {
            let probe = self.probe_with_budget(path, budget, known, startup)?;
            startup = false;
            match probe {
                Probe::Silent(_) if Instant::now() < deadline => {}
                outcome => return Ok(outcome),
            }
            std::thread::sleep(READY_POLL);
        }
    }
}

fn reap_child(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn stop_child(mut child: std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Reconcile the shared pointer after stopping a child that lost readiness.
/// If it still names that child, restore the authenticated successor when
/// readiness found one; otherwise remove the dead child's pointer. A different
/// descriptor is already a successor and must be left untouched.
fn reconcile_stopped_child_descriptor(
    path: &Path,
    compat: &CompatKey,
    stopped_pid: u32,
    ready: Option<&DaemonDescriptor>,
) {
    reconcile_stopped_child_descriptor_with_writer(
        path,
        compat,
        stopped_pid,
        ready,
        registry::atomic_write,
    );
}

fn reconcile_stopped_child_descriptor_with_writer(
    path: &Path,
    compat: &CompatKey,
    stopped_pid: u32,
    ready: Option<&DaemonDescriptor>,
    mut write: impl FnMut(&Path, &str) -> Result<(), String>,
) {
    let Ok(_descriptor_lock) = registry::lock_at_for(path, DESCRIPTOR_LOCK_TIMEOUT) else {
        return;
    };
    let Some(current) = read_descriptor(path) else {
        return;
    };
    if current.pid != stopped_pid || !current.claims_compat(compat) {
        return;
    }
    if let Some(ready) =
        ready.filter(|descriptor| descriptor.claims_compat(compat) && descriptor.pid != stopped_pid)
    {
        let raw =
            serde_json::to_string(ready).expect("daemon descriptor serialization is infallible");
        let mut retry_delay = Duration::from_millis(10);
        loop {
            if write(path, &raw).is_ok() {
                let _ = restrict_to_owner(path);
                return;
            }
            // Election and descriptor locks remain held: releasing either with
            // the stopped child's pointer still published could let another
            // adapter spawn beside this authenticated live successor.
            std::thread::sleep(retry_delay);
            retry_delay = (retry_delay * 2).min(Duration::from_secs(1));
        }
    }
    clear_descriptor_locked(path);
}

/// What one look at the descriptor file concluded. The distinction carries the
/// correctness rule above: only `Gone` justifies clearing the pointer, and
/// only `Live` justifies reusing it.
enum Probe {
    /// A compatible daemon answered the authenticated handshake.
    Live(DaemonDescriptor),
    /// The pointer is stale: nothing answers, or something else does. The
    /// rendezvous may clear it and elect a new daemon.
    Gone,
    /// The endpoint stayed silent for the whole probe budget. A daemon may be
    /// alive but wedged; never clear or spawn beside it on this evidence.
    Silent(DaemonDescriptor),
}

/// The error a persistent silence becomes: never a clearing, never a second
/// daemon, and a name the operator can act on.
fn unresponsive_daemon_error(descriptor: &DaemonDescriptor) -> String {
    format!(
        "the daemon at {} (pid {}) did not answer its identity probe; its descriptor was left in place",
        descriptor.endpoint, descriptor.pid
    )
}

/// The daemon side of the handshake. Binds an ephemeral loopback port, publishes
/// the descriptor, signals `ready`, then serves identity requests until the
/// process exits. Blocking on purpose: the daemon owns this thread.
pub fn serve_identity(
    descriptor_path: &Path,
    compat: &CompatKey,
    token: String,
    ready: Option<std::sync::mpsc::Sender<DaemonDescriptor>>,
    idle_timeout: Option<Duration>,
) -> Result<(), String> {
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|e| format!("Could not bind the daemon endpoint: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .ok_or("the daemon endpoint was not an IP socket")?
        .port();
    let identity = DaemonIdentity {
        compat: compat.fingerprint(),
        protocol: PROTOCOL_GENERATION,
        pid: std::process::id(),
        gateway_version: env!("CARGO_PKG_VERSION").to_string(),
        telemetry: Some(crate::telemetry::health()),
    };
    let descriptor = DaemonDescriptor::new(format!("127.0.0.1:{port}"), token.clone(), compat);
    write_descriptor(descriptor_path, &descriptor)?;
    if let Some(sender) = ready {
        let _ = sender.send(descriptor.clone());
    }

    // Poll so an idle daemon can exit without a request to wake it; a real
    // request still returns immediately.
    let mut last_activity = Instant::now();
    loop {
        match server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(request)) => {
                last_activity = Instant::now();
                let is_identity = request.method() == &tiny_http::Method::Get
                    && request.url().split('?').next() == Some(IDENTITY_PATH);
                let authorized = request.headers().iter().any(|header| {
                    header.field.equiv("Authorization")
                        && header.value.as_str() == format!("Bearer {token}")
                });
                let response = if !is_identity {
                    text_response(404, "not found")
                } else if !authorized {
                    text_response(401, "unauthorized")
                } else {
                    let body = serde_json::to_string(&DaemonIdentity {
                        telemetry: Some(crate::telemetry::health()),
                        ..identity.clone()
                    })
                    .unwrap_or_else(|_| "{}".to_string());
                    tiny_http::Response::from_string(body)
                        .with_status_code(200)
                        .with_header(json_header())
                };
                let _ = request.respond(response);
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if idle_timeout.is_some_and(|grace| last_activity.elapsed() >= grace) {
            break;
        }
    }
    // Leave no stale pointer behind for the next rendezvous to trip over —
    // but only ours. If another daemon has already published over this path,
    // the file is the survivor's, and deleting it would strand every later
    // rendezvous with the wrong daemon.
    if let Ok(_descriptor_lock) = registry::lock_at_for(descriptor_path, DESCRIPTOR_LOCK_TIMEOUT) {
        if let Some(current) = read_descriptor(descriptor_path) {
            if current.token == token && current.endpoint == descriptor.endpoint {
                clear_descriptor_locked(descriptor_path);
            }
        }
    }
    Ok(())
}

fn text_response(code: u16, body: &str) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_string(body.to_string()).with_status_code(code)
}

fn json_header() -> tiny_http::Header {
    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .expect("static header is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn executable_identity_sees_an_in_place_rewrite() {
        // `cp` over the file, or a package manager writing in place, keeps the
        // inode. The identity must still change, on every OS.
        let dir = temp_dir("identity-rewrite");
        let exe = dir.join("toolport-gateway");
        std::fs::write(&exe, b"first build").unwrap();
        let identity = ExecutableIdentity::of(&exe).expect("identity");
        assert!(identity.still_installed());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&exe)
            .unwrap();
        std::io::Write::write_all(&mut file, b"second, longer build").unwrap();
        drop(file);
        assert!(
            !identity.still_installed(),
            "an in-place rewrite went unseen"
        );
        assert_eq!(identity.check(), BinaryCheck::Changed);
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(identity.check(), BinaryCheck::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_watch_needs_a_held_mismatch_and_ignores_unknown() {
        use BinaryCheck::*;
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // (case, looks two seconds apart, gone after the last one)
        let cases: &[(&str, &[BinaryCheck], bool)] = &[
            ("removed and held", &[Missing, Missing, Missing], true),
            ("replaced and held", &[Changed, Missing, Changed], true),
            ("two looks are not enough", &[Missing, Missing], false),
            (
                "a transient that recovers",
                &[Missing, Missing, Same, Missing, Missing],
                false,
            ),
            ("unreadable for a long time", &[Unknown; 10], false),
            (
                "unreadable between misses",
                &[Missing, Unknown, Missing, Missing],
                false,
            ),
            (
                "unreadable then readable",
                &[Unknown, Unknown, Unknown, Same, Same],
                false,
            ),
        ];
        for (case, looks, gone) in cases {
            let mut watch = BinaryWatch::new(None, None);
            let mut result = false;
            for (i, check) in looks.iter().enumerate() {
                result = watch.record(at(2 * i as u64), *check);
            }
            assert_eq!(result, *gone, "{case}");
        }
        // Once confirmed, it stays confirmed without looking again.
        let mut watch = BinaryWatch::new(None, None);
        for i in 0..3 {
            watch.record(at(2 * i), Missing);
        }
        assert!(watch.poll(at(100)));
    }

    #[test]
    fn binary_watch_spaces_its_looks_and_confirms_removal_of_a_real_file() {
        let dir = temp_dir("binary-watch");
        let exe = dir.join("toolport-gateway");
        std::fs::write(&exe, b"build").unwrap();
        let mut watch = BinaryWatch::of(&exe);
        let start = Instant::now();
        assert!(!watch.poll(start));
        std::fs::remove_file(&exe).unwrap();
        // Looks closer together than the interval do not count.
        for ms in [100, 500, 1_000, 1_900] {
            assert!(!watch.poll(start + Duration::from_millis(ms)));
        }
        assert_eq!(watch.streak, 0);
        assert!(!watch.poll(start + Duration::from_secs(2)));
        assert!(!watch.poll(start + Duration::from_secs(4)));
        assert!(watch.poll(start + Duration::from_secs(6)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_watch_takes_its_identity_later_when_startup_could_not() {
        let dir = temp_dir("binary-watch-late");
        let exe = dir.join("toolport-gateway");
        // Not readable at startup (a volume still mounting): no identity yet.
        let mut watch = BinaryWatch::of(&exe);
        assert!(watch.identity.is_none());
        let start = Instant::now();
        assert!(!watch.poll(start));
        std::fs::write(&exe, b"build").unwrap();
        assert!(!watch.poll(start + Duration::from_secs(2)));
        assert!(watch.identity.is_some(), "the identity was not taken later");
        assert_eq!(watch.streak, 0);
        // The late identity still notices a rewrite in place.
        std::fs::write(&exe, b"rewritten build").unwrap();
        assert!(!watch.poll(start + Duration::from_secs(4)));
        assert!(!watch.poll(start + Duration::from_secs(6)));
        assert!(watch.poll(start + Duration::from_secs(8)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(label: &str) -> PathBuf {
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!(
            "toolport-daemon-{label}-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn compat(version: &str, dir: &Path) -> CompatKey {
        CompatKey::new(version, dir.display().to_string())
    }

    fn spawn_exiting_child() -> std::process::Child {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd.exe")
                .args(["/C", "exit", "/B", "0"])
                .spawn()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            std::process::Command::new("sh")
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap()
        }
    }

    #[test]
    fn only_a_known_dead_process_turns_connect_timeout_into_loss() {
        let mut child = spawn_exiting_child();
        child.wait().unwrap();
        assert!(!process_exists(child.id()));
        let key = CompatKey::new("test", "known-dead-process");
        let mut descriptor = DaemonDescriptor::new("127.0.0.1:9", "known", &key);
        descriptor.pid = child.id();
        let connect_timeout =
            || crate::http_client::Error::Transport(ureq::Error::Timeout(ureq::Timeout::Connect));
        assert!(matches!(
            classify_identity_error(&descriptor, Some(&descriptor), connect_timeout()),
            ProbeFailure::Unreachable
        ));
        for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::WouldBlock] {
            let raw =
                crate::http_client::Error::Transport(ureq::Error::Io(std::io::Error::from(kind)));
            assert!(matches!(
                classify_identity_error(&descriptor, Some(&descriptor), raw),
                ProbeFailure::Silent
            ));
            let wrapped =
                crate::http_client::Error::Transport(crate::http_client::mark_connect_failure(
                    ureq::Error::Io(std::io::Error::from(kind)),
                ));
            assert!(matches!(
                classify_identity_error(&descriptor, Some(&descriptor), wrapped),
                ProbeFailure::Unreachable
            ));
        }
        assert!(matches!(
            classify_identity_error(&descriptor, None, connect_timeout()),
            ProbeFailure::Silent
        ));
        let mut other = descriptor.clone();
        other.token = "different-daemon".into();
        assert!(matches!(
            classify_identity_error(&descriptor, Some(&other), connect_timeout()),
            ProbeFailure::Silent
        ));
        let read_timeout =
            crate::http_client::Error::Transport(ureq::Error::Timeout(ureq::Timeout::RecvBody));
        assert!(matches!(
            classify_identity_error(&descriptor, Some(&descriptor), read_timeout),
            ProbeFailure::Silent
        ));
        for status in ["503 Service Unavailable", "429 Too Many Requests"] {
            descriptor.endpoint = start_status_responder(status);
            assert_eq!(probe_health(&descriptor), Health::Silent);
        }
        descriptor.pid = std::process::id();
        assert!(matches!(
            classify_identity_error(&descriptor, Some(&descriptor), connect_timeout()),
            ProbeFailure::Silent
        ));
    }

    #[test]
    fn successful_identity_corrects_only_the_in_memory_pid() {
        let env = crate::registry::DataDirTestEnv::new("authenticated-pid");
        let key = compat("test", &env.dir);
        let authenticated = start_listener(&env.dir, &key);
        let mut child = spawn_exiting_child();
        child.wait().unwrap();
        assert!(!process_exists(child.id()));
        let mut disk = authenticated.clone();
        disk.pid = child.id();
        let path = descriptor_path(&env.dir, &key);
        write_descriptor(&path, &disk).unwrap();
        let recovered = Rendezvous::new(&env.dir, key)
            .ensure(|| panic!("authenticated live daemon must be reused"))
            .unwrap();
        assert_eq!(recovered, authenticated);
        assert_eq!(read_descriptor(&path), Some(disk.clone()));
        assert_eq!(probe_health(&recovered), Health::Answering);
        let timeout =
            crate::http_client::Error::Transport(ureq::Error::Timeout(ureq::Timeout::Connect));
        assert!(matches!(
            classify_identity_error(&disk, Some(&recovered), timeout),
            ProbeFailure::Silent
        ));
    }

    #[test]
    fn recovery_budget_bounds_election_and_stops_before_startup() {
        let env = crate::registry::DataDirTestEnv::new("recovery-budget-election");
        let key = compat("test", &env.dir);
        let rendezvous = Rendezvous::new(&env.dir, key.clone());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let election =
            registry::lock_at_for(&election_lock_base(&env.dir, &key), Duration::from_secs(1))
                .unwrap();
        let budget = RecoveryBudget::new(Duration::from_millis(80), &cancelled);
        let started = Instant::now();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let result = rendezvous.ensure_with_budget(
            move || {
                started_tx.send(()).unwrap();
                panic!("must not spawn")
            },
            Some(&budget),
        );
        assert!(result.unwrap_err().to_string().contains("deadline"));
        assert_eq!(
            started_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(election);
        cancelled.store(true, Ordering::SeqCst);
        let budget = RecoveryBudget::new(Duration::from_secs(10), &cancelled);
        assert!(rendezvous
            .ensure_with_budget(|| panic!("must not spawn after EOF"), Some(&budget))
            .is_err());
    }

    #[test]
    fn cancellable_discovery_preserves_each_lock_limit_and_cancellation() {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let control = RecoveryBudget::cancellable(&cancelled);
        let before = Instant::now();
        let election = control.limited(ELECTION_TIMEOUT);
        let descriptor = control.limited(DESCRIPTOR_LOCK_TIMEOUT);
        let after = Instant::now();
        assert!(election.deadline.unwrap() >= before + ELECTION_TIMEOUT);
        assert!(election.deadline.unwrap() <= after + ELECTION_TIMEOUT);
        assert!(descriptor.deadline.unwrap() >= before + DESCRIPTOR_LOCK_TIMEOUT);
        assert!(descriptor.deadline.unwrap() <= after + DESCRIPTOR_LOCK_TIMEOUT);
        let short = RecoveryBudget::new(Duration::from_millis(80), &cancelled);
        assert_eq!(short.limited(ELECTION_TIMEOUT).deadline, short.deadline);
        cancelled.store(true, Ordering::SeqCst);
        assert_eq!(election.remaining().unwrap_err(), "the adapter is closing");
        assert_eq!(
            descriptor.remaining().unwrap_err(),
            "the adapter is closing"
        );
    }

    #[test]
    fn cancellable_discovery_reaches_the_existing_silence_fallback() {
        let env = crate::registry::DataDirTestEnv::new("recovery-silence-window");
        let key = compat("test", &env.dir);
        let descriptor = DaemonDescriptor::new(start_stalled_listener(), "silent", &key);
        write_descriptor(&descriptor_path(&env.dir, &key), &descriptor).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let control = RecoveryBudget::cancellable(&cancelled);
        let retry_timeout = Duration::from_millis(450);
        let probe_timeout = Duration::from_millis(150);
        let started = Instant::now();
        let result = Rendezvous::new(&env.dir, key)
            .with_silent_timeouts(probe_timeout, retry_timeout)
            .ensure_with_budget(
                || panic!("must not spawn beside a silent daemon"),
                Some(&control),
            );
        assert_eq!(result.unwrap_err(), EnsureError::Unresponsive(descriptor));
        assert!(started.elapsed() >= retry_timeout);
    }

    #[test]
    fn recovery_budget_includes_a_silent_identity_probe() {
        let env = crate::registry::DataDirTestEnv::new("recovery-budget-probe");
        let key = compat("test", &env.dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let descriptor =
            DaemonDescriptor::new(listener.local_addr().unwrap().to_string(), "silent", &key);
        write_descriptor(&descriptor_path(&env.dir, &key), &descriptor).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let budget = RecoveryBudget::new(Duration::from_millis(80), &cancelled);
        let started = Instant::now();
        let result = Rendezvous::new(&env.dir, key).ensure_with_budget(
            || panic!("must not spawn beside a silent daemon"),
            Some(&budget),
        );
        assert!(result.unwrap_err().to_string().contains("deadline"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cancelled_startup_retains_election_until_its_daemon_is_ready() {
        let env = crate::registry::DataDirTestEnv::new("recovery-startup-election");
        let key = compat("test", &env.dir);
        let dir = &env.dir;
        let rendezvous = Rendezvous::new(dir, key.clone());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let budget = RecoveryBudget::cancellable(&cancelled);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let endpoint = server.server_addr().to_ip().unwrap().to_string();
        let descriptor = DaemonDescriptor::new(endpoint, "test", &key);
        let identity = serde_json::to_string(&DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: std::process::id(),
            gateway_version: "test".into(),
            telemetry: None,
        })
        .unwrap();

        std::thread::scope(|scope| {
            let check_election = || {
                let next_probe = || {
                    server
                        .recv_timeout(Duration::from_secs(1))
                        .unwrap()
                        .expect("expected a daemon identity probe")
                };
                let first_probe = next_probe();
                let lock = registry::lock_once_at(&election_lock_base(dir, &key));
                assert!(
                    lock.is_err() && registry::take_lock_busy(),
                    "cancellation released the election before readiness"
                );
                let second = scope.spawn(|| {
                    Rendezvous::new(dir, key.clone())
                        .ensure(|| panic!("must not start a second daemon"))
                        .unwrap()
                });
                let second_probe = next_probe();
                for probe in [first_probe, second_probe] {
                    assert_eq!(probe.url(), IDENTITY_PATH);
                    probe
                        .respond(tiny_http::Response::from_string(&identity))
                        .unwrap();
                }
                let confirmed_probe = next_probe();
                assert_eq!(confirmed_probe.url(), IDENTITY_PATH);
                confirmed_probe
                    .respond(tiny_http::Response::from_string(&identity))
                    .unwrap();
                second.join().unwrap()
            };
            let mut responder = None;
            let first = rendezvous
                .ensure_with_budget(
                    || {
                        assert!(responder.is_none(), "must spawn only once");
                        write_descriptor(&rendezvous.descriptor_path(), &descriptor)?;
                        cancelled.store(true, Ordering::SeqCst);
                        // Start the clock after filesystem setup. Hold the first
                        // readiness response until we observe the election lock
                        // and a second caller probing the same daemon.
                        responder = Some(scope.spawn(check_election));
                        Ok(())
                    },
                    Some(&budget),
                )
                .unwrap();
            assert_eq!(first, descriptor);
            assert_eq!(responder.unwrap().join().unwrap(), first);
        });
    }

    #[test]
    fn shutdown_request_rejects_non_loopback_descriptors_before_sending_bearer() {
        let key = CompatKey::new("test", "scratch");
        for endpoint in ["192.0.2.1:9", "not-a-socket"] {
            let descriptor = DaemonDescriptor::new(endpoint, "private-token", &key);
            assert!(request_shutdown_if_idle(&descriptor).is_err());
        }
    }

    /// Start an in-process identity listener and return its descriptor.
    fn start_listener(dir: &Path, compat: &CompatKey) -> DaemonDescriptor {
        let path = descriptor_path(dir, compat);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let compat = compat.clone();
        std::thread::spawn(move || {
            let _ = serve_identity(&path, &compat, new_token().unwrap(), Some(ready_tx), None);
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// A TCP listener that accepts connections and then stalls, holding each
    /// socket open without ever answering: a daemon alive enough to own its
    /// port, but wedged past the probe budget.
    fn start_stalled_listener() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        endpoint
    }

    /// Simulate a live daemon whose identity endpoint is delayed by cold-start
    /// load beyond the old six-second retry budget.
    fn start_delayed_responder(delay: Duration, identity: DaemonIdentity) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let body = serde_json::to_string(&identity).unwrap();
            for mut stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut scratch = [0u8; 1024];
                let _ = stream.read(&mut scratch);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        endpoint
    }

    /// A TCP listener that answers every request with a 200 and a body that is
    /// not an identity: a port squatter the handshake must reject, then route
    /// around. The response closes the connection so probes never pool.
    fn start_garbage_responder() -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut scratch = [0u8; 1024];
                let _ = stream.read(&mut scratch);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\noops!",
                );
            }
        });
        endpoint
    }

    /// A listener that answers every request with `status`, as a saturated
    /// daemon used to answer its own identity probe.
    fn start_status_responder(status: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut scratch = [0u8; 1024];
                let _ = stream.read(&mut scratch);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
            }
        });
        endpoint
    }

    #[test]
    fn a_busy_answer_is_silence_not_a_stale_pointer() {
        let key = CompatKey::new("test", "scratch");
        for status in ["503 Service Unavailable", "429 Too Many Requests"] {
            let descriptor = DaemonDescriptor::new(start_status_responder(status), "busy", &key);
            assert!(
                matches!(
                    attempt_identity_probe(&descriptor),
                    Err(ProbeFailure::Silent)
                ),
                "{status} must not let the rendezvous clear a live daemon's pointer"
            );
            assert_eq!(probe_health(&descriptor), Health::Silent);
        }
        let refused = DaemonDescriptor::new(start_status_responder("401 Unauthorized"), "x", &key);
        assert!(matches!(
            attempt_identity_probe(&refused),
            Err(ProbeFailure::Answered(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn dead_daemons_descriptors_are_cleared_and_live_ones_kept() {
        let dir = temp_dir("dead-descriptors");
        let live = DaemonDescriptor::new("127.0.0.1:9", "live", &compat("1.0.0", &dir));
        let mut dead = DaemonDescriptor::new("127.0.0.1:9", "dead", &compat("0.9.0", &dir));
        // Far above any real pid_max, so no process can have it.
        dead.pid = 999_999_999;
        let live_path = descriptor_path(&dir, &compat("1.0.0", &dir));
        let dead_path = descriptor_path(&dir, &compat("0.9.0", &dir));
        write_descriptor(&live_path, &live).unwrap();
        write_descriptor(&dead_path, &dead).unwrap();
        assert_eq!(clear_dead_descriptors(&dir), 1);
        assert!(!dead_path.exists());
        assert_eq!(read_descriptor(&live_path), Some(live));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn descriptor_path_is_keyed_by_compat() {
        let dir = temp_dir("keyed");
        let a = compat("1.0.0", &dir);
        let b = compat("1.0.1", &dir);
        let c = compat("1.0.0", &temp_dir("keyed-other"));
        assert_ne!(descriptor_path(&dir, &a), descriptor_path(&dir, &b));
        assert_ne!(descriptor_path(&dir, &a), descriptor_path(&dir, &c));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_returns_a_compatible_identity() {
        let dir = temp_dir("probe-ok");
        let compat = compat("1.0.0", &dir);
        let descriptor = start_listener(&dir, &compat);
        let identity = probe_identity(&descriptor).unwrap();
        assert!(identity.is_compatible_with(&compat));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_shot_identity_probe_survives_a_delayed_control_response() {
        delayed_control_response(false);
    }

    #[test]
    fn one_shot_idle_shutdown_survives_a_delayed_control_response() {
        delayed_control_response(true);
    }

    fn delayed_control_response(shutdown: bool) {
        use std::io::{Read as _, Write as _};
        use std::sync::mpsc;
        let dir = temp_dir("probe-delayed-control");
        let key = compat("1.0.0", &dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let descriptor =
            DaemonDescriptor::new(listener.local_addr().unwrap().to_string(), "x", &key);
        let identity = DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: std::process::id(),
            gateway_version: "test".into(),
            telemetry: None,
        };
        let expected = (!shutdown).then(|| identity.clone());
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(READY_TIMEOUT)).unwrap();
            let mut scratch = [0; 4096];
            // This fixture needs the request arrival, not the complete request body.
            let _received = stream.read(&mut scratch).unwrap();
            accepted_tx.send(()).unwrap();
            // Hold the real response until the caller has outlived a health
            // sample. Channels control the order; no retry or startup race.
            release_rx.recv_timeout(READY_TIMEOUT).unwrap();
            let body = serde_json::to_string(&identity).unwrap();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        });
        let (result_tx, result_rx) = mpsc::channel();
        let probe = std::thread::spawn(move || {
            let result = if shutdown {
                request_shutdown_if_idle(&descriptor).map(|()| None)
            } else {
                probe_identity(&descriptor).map(Some)
            };
            result_tx.send(result).unwrap();
        });
        accepted_rx.recv_timeout(READY_TIMEOUT).unwrap();
        let early = result_rx.recv_timeout(PROBE_TIMEOUT + Duration::from_millis(250));
        release_tx.send(()).unwrap();
        server.join().unwrap();
        probe.join().unwrap();
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "control probe used the health sample budget: {early:?}"
        );
        assert_eq!(
            result_rx.recv_timeout(READY_TIMEOUT).unwrap().unwrap(),
            expected
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn probe_rejects_a_wrong_token() {
        let dir = temp_dir("probe-token");
        let compat = compat("1.0.0", &dir);
        let mut descriptor = start_listener(&dir, &compat);
        descriptor.token = "not-the-token".to_string();
        assert!(probe_identity(&descriptor).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_timeouts_are_silence_not_evidence_of_a_dead_daemon() {
        for wrapped in [false, true] {
            for error in [
                ureq::Error::Timeout(ureq::Timeout::Connect),
                ureq::Error::Timeout(ureq::Timeout::Global),
                ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
                ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
            ] {
                let error = if wrapped {
                    crate::http_client::mark_connect_failure(error)
                } else {
                    error
                };
                assert!(matches!(
                    classify_probe_error(crate::http_client::Error::Transport(error)),
                    ProbeFailure::Silent
                ));
            }
            for kind in [
                std::io::ErrorKind::ConnectionRefused,
                std::io::ErrorKind::ConnectionReset,
            ] {
                let error = ureq::Error::Io(std::io::Error::from(kind));
                let error = if wrapped {
                    crate::http_client::mark_connect_failure(error)
                } else {
                    error
                };
                assert!(matches!(
                    classify_probe_error(crate::http_client::Error::Transport(error)),
                    ProbeFailure::Unreachable
                ));
            }
        }
    }

    #[test]
    fn identity_from_one_build_is_not_compatible_with_another() {
        let dir = temp_dir("probe-compat");
        let running = compat("1.0.0", &dir);
        let other = compat("2.0.0", &dir);
        let descriptor = start_listener(&dir, &running);
        let identity = probe_identity(&descriptor).unwrap();
        assert!(identity.is_compatible_with(&running));
        assert!(!identity.is_compatible_with(&other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let compat = compat("1.0.0", &dir);
        let descriptor = start_listener(&dir, &compat);
        assert!(descriptor.claims_compat(&compat));
        let mode = std::fs::metadata(descriptor_path(&dir, &compat))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "descriptor must not be group/world readable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_cold_starts_elect_one_daemon() {
        let dir = temp_dir("election");
        let compat = compat("1.0.0", &dir);
        let spawns = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let dir = dir.clone();
            let compat = compat.clone();
            let spawns = Arc::clone(&spawns);
            handles.push(std::thread::spawn(move || {
                let rendezvous = Rendezvous::new(&dir, compat.clone());
                rendezvous
                    .ensure(move || {
                        spawns.fetch_add(1, Ordering::SeqCst);
                        let _ = start_listener(&dir, &compat);
                        Ok(())
                    })
                    .map(|d| d.endpoint)
            }));
        }

        let endpoints: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("every contender reaches a daemon"))
            .collect();
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "only one contender may spawn"
        );
        assert!(
            endpoints.windows(2).all(|w| w[0] == w[1]),
            "all contenders must observe the same daemon"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_descriptor_adoption_waits_for_startup_election_owner() {
        let dir = temp_dir("adoption-election");
        let key = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &key);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let descriptor = DaemonDescriptor::new(
            server.server_addr().to_ip().unwrap().to_string(),
            "adoption-race",
            &key,
        );
        write_descriptor(&path, &descriptor).unwrap();
        let election =
            registry::lock_at_for(&election_lock_base(&dir, &key), ELECTION_TIMEOUT).unwrap();
        let identity = serde_json::to_string(&DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: std::process::id(),
            gateway_version: "1.0.0".to_string(),
            telemetry: None,
        })
        .unwrap();
        let (probed_tx, probed_rx) = std::sync::mpsc::channel();
        let probe_server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("the contender should probe the live descriptor");
                request
                    .respond(tiny_http::Response::from_string(&identity))
                    .unwrap();
                if attempt == 0 {
                    probed_tx.send(()).unwrap();
                }
            }
        });
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker_dir = dir.clone();
        let worker_key = key.clone();
        let worker = std::thread::spawn(move || {
            let result = Rendezvous::new(worker_dir, worker_key)
                .ensure(|| Err("must not spawn beside a live daemon".to_string()));
            result_tx.send(result).unwrap();
        });

        probed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            result_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "a caller adopted a daemon while the startup owner held election"
        );
        drop(election);
        assert_eq!(
            result_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap(),
            descriptor
        );
        probe_server.join().unwrap();
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_descriptor_is_reprobed_after_waiting_for_election() {
        let dir = temp_dir("adoption-reprobe");
        let key = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &key);
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let descriptor = DaemonDescriptor::new(
            server.server_addr().to_ip().unwrap().to_string(),
            "adoption-reprobe",
            &key,
        );
        write_descriptor(&path, &descriptor).unwrap();
        let election =
            registry::lock_at_for(&election_lock_base(&dir, &key), ELECTION_TIMEOUT).unwrap();
        let identity = serde_json::to_string(&DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: descriptor.pid,
            gateway_version: "1.0.0".to_string(),
            telemetry: None,
        })
        .unwrap();
        let (probed_tx, probed_rx) = std::sync::mpsc::channel();
        let probe_server = std::thread::spawn(move || {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("the contender should probe the live descriptor");
            request
                .respond(tiny_http::Response::from_string(identity))
                .unwrap();
            drop(server);
            probed_tx.send(()).unwrap();
        });
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker_dir = dir.clone();
        let worker_key = key.clone();
        let worker = std::thread::spawn(move || {
            let result = Rendezvous::new(worker_dir, worker_key)
                .ensure(|| Err("stale cached descriptor must not be adopted".to_string()));
            result_tx.send(result).unwrap();
        });

        probed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(election);
        let error = result_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("stale cached descriptor must not be adopted"),
            "a stopped daemon's cached probe was accepted: {error}"
        );
        assert_eq!(read_descriptor(&path), None);
        probe_server.join().unwrap();
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const READINESS_CHILD_ENV: &str = "TOOLPORT_TEST_READINESS_CHILD";
    const READINESS_CHILD_PUBLISH_DIR: &str = "TOOLPORT_TEST_READINESS_CHILD_PUBLISH_DIR";

    #[test]
    fn readiness_timeout_child_process() {
        if let Some(dir) = std::env::var_os(READINESS_CHILD_PUBLISH_DIR).map(PathBuf::from) {
            let key = compat("1.0.0", &dir);
            while !dir.join("publish-child-pointer").exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let descriptor = DaemonDescriptor::new(
                listener.local_addr().unwrap().to_string(),
                "readiness-child",
                &key,
            );
            write_descriptor(&descriptor_path(&dir, &key), &descriptor).unwrap();
            std::fs::write(dir.join("child-pointer-published"), b"ready").unwrap();
            loop {
                std::thread::park_timeout(Duration::from_secs(60));
            }
        }
        if std::env::var_os(READINESS_CHILD_ENV).is_some() {
            loop {
                std::thread::park_timeout(Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn managed_readiness_timeout_kills_and_reaps_child() {
        let dir = temp_dir("managed-readiness-timeout");
        let key = compat("1.0.0", &dir);
        let rendezvous = Rendezvous::new(&dir, key).with_ready_timeout(Duration::from_millis(150));
        let mut child_pid = None;
        let result = rendezvous.ensure_managed(|| {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "daemon::tests::readiness_timeout_child_process",
                    "--nocapture",
                ])
                .env(READINESS_CHILD_ENV, "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            child_pid = Some(child.id());
            Ok(child)
        });
        assert!(result.unwrap_err().to_string().contains("ready"));
        assert!(
            !process_exists(child_pid.unwrap()),
            "the failed startup child must be terminated and reaped"
        );
        assert_eq!(read_descriptor(&rendezvous.descriptor_path()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopped_child_cleanup_restores_ready_successor_only_over_child_pointer() {
        let dir = temp_dir("readiness-successor");
        let key = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &key);
        let mut child = DaemonDescriptor::new("127.0.0.1:1", "child", &key);
        child.pid = 42;
        let mut ready = DaemonDescriptor::new("127.0.0.1:2", "ready-successor", &key);
        ready.pid = 43;
        write_descriptor(&path, &child).unwrap();
        reconcile_stopped_child_descriptor(&path, &key, child.pid, Some(&ready));
        assert_eq!(read_descriptor(&path), Some(ready.clone()));

        let mut unrelated = DaemonDescriptor::new("127.0.0.1:3", "unrelated", &key);
        unrelated.pid = 44;
        write_descriptor(&path, &unrelated).unwrap();
        reconcile_stopped_child_descriptor(&path, &key, child.pid, Some(&ready));
        assert_eq!(read_descriptor(&path), Some(unrelated));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopped_child_cleanup_retries_a_failed_successor_restore() {
        let dir = temp_dir("readiness-successor-retry");
        let key = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &key);
        let mut child = DaemonDescriptor::new("127.0.0.1:1", "child", &key);
        child.pid = 42;
        let mut ready = DaemonDescriptor::new("127.0.0.1:2", "ready-successor", &key);
        ready.pid = 43;
        write_descriptor(&path, &child).unwrap();

        let mut attempts = 0;
        reconcile_stopped_child_descriptor_with_writer(
            &path,
            &key,
            child.pid,
            Some(&ready),
            |path, raw| {
                attempts += 1;
                if attempts == 1 {
                    Err("injected transient write failure".to_string())
                } else {
                    registry::atomic_write(path, raw)
                }
            },
        );

        assert_eq!(attempts, 2);
        assert_eq!(read_descriptor(&path), Some(ready));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn managed_startup_reconciles_successor_before_releasing_election() {
        use std::io::{Read as _, Write as _};

        let dir = temp_dir("managed-successor-race");
        let key = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &key);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let successor = DaemonDescriptor::new(
            listener.local_addr().unwrap().to_string(),
            "ready-successor",
            &key,
        );
        let identity = serde_json::to_string(&DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: successor.pid,
            gateway_version: "1.0.0".to_string(),
            telemetry: None,
        })
        .unwrap();
        let accepted_probes = Arc::new(AtomicUsize::new(2));
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let response_gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let stop_server = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = {
            let accepted_probes = Arc::clone(&accepted_probes);
            let response_gate = Arc::clone(&response_gate);
            let stop_server = Arc::clone(&stop_server);
            std::thread::spawn(move || {
                while !stop_server.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let accepted_probes = Arc::clone(&accepted_probes);
                            let response_gate = Arc::clone(&response_gate);
                            let accepted_tx = accepted_tx.clone();
                            let identity = identity.clone();
                            std::thread::spawn(move || {
                                let mut request = [0; 2048];
                                let _ = stream.read(&mut request);
                                let initial = loop {
                                    let remaining = accepted_probes.load(Ordering::SeqCst);
                                    if remaining == 0 {
                                        break false;
                                    }
                                    if accepted_probes
                                        .compare_exchange_weak(
                                            remaining,
                                            remaining - 1,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                    {
                                        break true;
                                    }
                                };
                                if initial {
                                    accepted_tx.send(()).unwrap();
                                    let (gate, changed) = &*response_gate;
                                    let mut released = gate.lock().unwrap();
                                    while !*released {
                                        released = changed.wait(released).unwrap();
                                    }
                                }
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{identity}",
                                    identity.len()
                                );
                                let _ = stream.write_all(response.as_bytes());
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let (child_pid_tx, child_pid_rx) = std::sync::mpsc::channel();
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();
        let startup_dir = dir.clone();
        let startup_key = key.clone();
        let startup = std::thread::spawn(move || {
            let result = Rendezvous::new(&startup_dir, startup_key)
                .with_ready_timeout(Duration::from_secs(5))
                .ensure_managed(|| {
                    let child = std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "daemon::tests::readiness_timeout_child_process",
                            "--nocapture",
                        ])
                        .env(READINESS_CHILD_ENV, "1")
                        .env(READINESS_CHILD_PUBLISH_DIR, &startup_dir)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .map_err(|error| error.to_string())?;
                    child_pid_tx.send(child.id()).unwrap();
                    Ok(child)
                });
            startup_tx.send(result).unwrap();
        });
        let child_pid = child_pid_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        write_descriptor(&path, &successor).unwrap();

        let (adopter_tx, adopter_rx) = std::sync::mpsc::channel();
        let adopter_dir = dir.clone();
        let adopter_key = key.clone();
        let adopter = std::thread::spawn(move || {
            let result = Rendezvous::new(adopter_dir, adopter_key)
                .ensure(|| Err("must reuse the live successor".to_string()));
            adopter_tx.send(result).unwrap();
        });

        accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::fs::write(dir.join("publish-child-pointer"), b"publish").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("child-pointer-published").exists() {
            assert!(
                Instant::now() < deadline,
                "child did not publish its pointer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let descriptor_lock = registry::lock_at_for(&path, DESCRIPTOR_LOCK_TIMEOUT).unwrap();
        {
            let (gate, changed) = &*response_gate;
            *gate.lock().unwrap() = true;
            changed.notify_all();
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        while process_exists(child_pid) {
            assert!(Instant::now() < deadline, "losing child was not stopped");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            startup_rx.try_recv().is_err(),
            "startup returned before descriptor reconciliation completed"
        );
        assert!(
            adopter_rx.try_recv().is_err(),
            "another adapter adopted the successor before startup cleanup released election"
        );

        drop(descriptor_lock);
        assert_eq!(
            startup_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap(),
            successor
        );
        assert_eq!(
            adopter_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap(),
            successor
        );
        assert_eq!(read_descriptor(&path), Some(successor.clone()));
        assert!(probe_identity(&successor).unwrap().is_compatible_with(&key));

        startup.join().unwrap();
        adopter.join().unwrap();
        stop_server.store(true, Ordering::SeqCst);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_descriptor_is_replaced() {
        let dir = temp_dir("stale");
        let compat = compat("1.0.0", &dir);
        // A descriptor pointing at a closed port, as after a daemon crash.
        let stale = DaemonDescriptor::new("127.0.0.1:1", "stale", &compat);
        write_descriptor(&descriptor_path(&dir, &compat), &stale).unwrap();

        let rendezvous = Rendezvous::new(&dir, compat.clone());
        let descriptor = rendezvous
            .ensure(|| {
                let _ = start_listener(&dir, &compat);
                Ok(())
            })
            .unwrap();
        assert_ne!(descriptor.endpoint, "127.0.0.1:1");
        assert!(probe_identity(&descriptor)
            .unwrap()
            .is_compatible_with(&compat));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_daemon_exits_and_clears_its_descriptor() {
        let dir = temp_dir("idle");
        let compat = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &compat);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread_path = path.clone();
        let thread_compat = compat.clone();
        std::thread::spawn(move || {
            let _ = serve_identity(
                &thread_path,
                &thread_compat,
                new_token().unwrap(),
                Some(ready_tx),
                Some(Duration::from_millis(150)),
            );
            let _ = done_tx.send(());
        });
        let _ = ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(path.exists(), "the descriptor should exist while idle");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("an idle daemon should exit after its grace period");
        assert!(!path.exists(), "idle exit must clear the descriptor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unresponsive_daemon_is_never_cleared_or_duplicated() {
        let dir = temp_dir("silent");
        let compat = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &compat);
        let wedged = DaemonDescriptor::new(start_stalled_listener(), "wedged", &compat);
        write_descriptor(&path, &wedged).unwrap();

        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let closure_dir = dir.clone();
        let closure_compat = compat.clone();
        let rendezvous = Rendezvous::new(&dir, compat.clone())
            .with_silent_timeouts(Duration::from_millis(150), Duration::from_millis(450));
        let started = Instant::now();
        let error = rendezvous
            .ensure(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = start_listener(&closure_dir, &closure_compat);
                Ok(())
            })
            .expect_err("a silent daemon must not be silently replaced")
            .to_string();
        assert!(
            error.contains(&wedged.endpoint),
            "the error must name the unresponsive daemon: {error}"
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "a silent daemon must not be duplicated"
        );
        assert_eq!(
            read_descriptor(&path),
            Some(wedged),
            "a silent daemon's descriptor must survive untouched"
        );
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "the bounded retry must stay bounded: {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delayed_live_daemon_is_reused_after_the_old_probe_budget() {
        let dir = temp_dir("delayed");
        let key = compat("1.0.0", &dir);
        let identity = DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: std::process::id(),
            gateway_version: "1.0.0".to_string(),
            telemetry: Some(crate::telemetry::Health::default()),
        };
        let endpoint = start_delayed_responder(Duration::from_secs(8), identity);
        let descriptor = DaemonDescriptor::new(endpoint, "delayed", &key);
        let path = descriptor_path(&dir, &key);
        write_descriptor(&path, &descriptor).unwrap();

        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let reused = Rendezvous::new(&dir, key)
            .ensure(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Err("must not spawn beside a live daemon".to_string())
            })
            .expect("a delayed but live daemon should be reused");
        assert_eq!(reused, descriptor);
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert_eq!(read_descriptor(&path), Some(descriptor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_published_while_waiting_for_election_gets_silent_retry() {
        let dir = temp_dir("delayed-election");
        let key = compat("1.0.0", &dir);
        let election =
            registry::lock_at_for(&election_lock_base(&dir, &key), ELECTION_TIMEOUT).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_dir = dir.clone();
        let worker_key = key.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            Rendezvous::new(&worker_dir, worker_key)
                .ensure(|| Err("must not spawn beside a published daemon".to_string()))
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // Let the worker observe an absent descriptor and block on our lock.
        std::thread::sleep(Duration::from_millis(500));

        let identity = DaemonIdentity {
            compat: key.fingerprint(),
            protocol: PROTOCOL_GENERATION,
            pid: std::process::id(),
            gateway_version: "1.0.0".to_string(),
            telemetry: Some(crate::telemetry::Health::default()),
        };
        let endpoint = start_delayed_responder(Duration::from_secs(6), identity);
        let descriptor = DaemonDescriptor::new(endpoint, "delayed", &key);
        let path = descriptor_path(&dir, &key);
        write_descriptor(&path, &descriptor).unwrap();
        drop(election);

        let reused = worker
            .join()
            .unwrap()
            .expect("a daemon published during election should be reused");
        assert_eq!(reused, descriptor);
        assert_eq!(read_descriptor(&path), Some(descriptor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_answer_is_replaced() {
        let dir = temp_dir("garbage");
        let compat = compat("1.0.0", &dir);
        let squatter = DaemonDescriptor::new(start_garbage_responder(), "squatter", &compat);
        write_descriptor(&descriptor_path(&dir, &compat), &squatter).unwrap();

        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let closure_dir = dir.clone();
        let closure_compat = compat.clone();
        let rendezvous = Rendezvous::new(&dir, compat.clone());
        let descriptor = rendezvous
            .ensure(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = start_listener(&closure_dir, &closure_compat);
                Ok(())
            })
            .expect("a squatter's pointer is stale and gets replaced");
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_ne!(descriptor.endpoint, squatter.endpoint);
        assert!(probe_identity(&descriptor)
            .unwrap()
            .is_compatible_with(&compat));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_endpoint_is_replaced() {
        let dir = temp_dir("malformed");
        let compat = compat("1.0.0", &dir);
        let broken = DaemonDescriptor::new("not a valid endpoint", "broken", &compat);
        write_descriptor(&descriptor_path(&dir, &compat), &broken).unwrap();

        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let closure_dir = dir.clone();
        let closure_compat = compat.clone();
        let rendezvous = Rendezvous::new(&dir, compat.clone());
        let descriptor = rendezvous
            .ensure(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = start_listener(&closure_dir, &closure_compat);
                Ok(())
            })
            .expect("an endpoint that cannot parse is garbage, not a live daemon");
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_ne!(descriptor.endpoint, broken.endpoint);
        assert!(probe_identity(&descriptor)
            .unwrap()
            .is_compatible_with(&compat));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unresolvable_host_is_replaced() {
        let dir = temp_dir("unresolvable");
        let compat = compat("1.0.0", &dir);
        let broken = DaemonDescriptor::new("no-such-host.toolport.invalid:9123", "broken", &compat);
        write_descriptor(&descriptor_path(&dir, &compat), &broken).unwrap();

        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&spawns);
        let closure_dir = dir.clone();
        let closure_compat = compat.clone();
        let rendezvous = Rendezvous::new(&dir, compat.clone());
        let descriptor = rendezvous
            .ensure(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = start_listener(&closure_dir, &closure_compat);
                Ok(())
            })
            .expect("a host that cannot resolve is garbage, not a live daemon");
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_ne!(descriptor.endpoint, broken.endpoint);
        assert!(probe_identity(&descriptor)
            .unwrap()
            .is_compatible_with(&compat));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exiting_daemon_does_not_clear_a_successors_descriptor() {
        let dir = temp_dir("successor");
        let compat = compat("1.0.0", &dir);
        let path = descriptor_path(&dir, &compat);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread_path = path.clone();
        let thread_compat = compat.clone();
        std::thread::spawn(move || {
            let _ = serve_identity(
                &thread_path,
                &thread_compat,
                new_token().unwrap(),
                Some(ready_tx),
                Some(Duration::from_millis(150)),
            );
            let _ = done_tx.send(());
        });
        let _ = ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Another daemon takes over the pointer while this one is serving.
        let successor = DaemonDescriptor::new("127.0.0.1:9", "successor", &compat);
        write_descriptor(&path, &successor).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the serving daemon exits after its grace");
        assert_eq!(
            read_descriptor(&path),
            Some(successor),
            "an exiting daemon must not clear a successor's pointer"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn separate_compat_domains_elect_separate_daemons() {
        let dir = temp_dir("partition");
        let a = compat("1.0.0", &dir);
        let b = compat("2.0.0", &dir);
        let spawns = Arc::new(AtomicUsize::new(0));

        let mut endpoints = Vec::new();
        for key in [&a, &b] {
            let counter = Arc::clone(&spawns);
            let closure_dir = dir.clone();
            let closure_key = key.clone();
            let rendezvous = Rendezvous::new(&dir, key.clone());
            let descriptor = rendezvous
                .ensure(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let _ = start_listener(&closure_dir, &closure_key);
                    Ok(())
                })
                .expect("each domain elects its own daemon");
            assert!(descriptor.claims_compat(key));
            endpoints.push(descriptor.endpoint);
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
        assert_ne!(endpoints[0], endpoints[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn purge_malformed_descriptor_and_reused_pid_are_stale() {
        let env = crate::registry::DataDirTestEnv::new("purge_stale_descriptors");
        let malformed = env.dir.join("daemon-broken.json");
        std::fs::write(&malformed, "invalid json").unwrap();
        assert!(verified_purge_descriptor(&malformed).unwrap().is_none());
        let reused = env.dir.join("daemon-reused.json");
        std::fs::write(
            &reused,
            serde_json::to_vec(&DaemonDescriptor {
                endpoint: "127.0.0.1:1".into(),
                token: "fixture".into(),
                pid: std::process::id(),
                compat: "fixture".into(),
                protocol: PROTOCOL_GENERATION,
                created_at_ms: 0,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(verified_purge_descriptor(&reused).unwrap().is_none());
        assert!(purge_idle_blockers(&env.dir).is_empty());
        assert!(stop_for_purge(&env.dir).is_empty());
        assert!(malformed.exists() && reused.exists());
    }

    #[test]
    fn purge_unknown_daemon_role_or_owner_blocks_instead_of_becoming_stale() {
        let mut process = crate::gateway_publish::GatewayProcess {
            pid: 42,
            start_time: None,
            is_host_daemon: None,
            path: None,
            basename: "toolport-gateway.exe".into(),
            parent: None,
        };
        assert!(purge_descriptor_process(42, &[process.clone()], |_| false).is_err());
        process.is_host_daemon = Some(true);
        assert!(purge_descriptor_process(42, &[process.clone()], |_| false).is_err());
        assert!(purge_descriptor_process(42, &[process.clone()], |_| true).unwrap());
        process.is_host_daemon = Some(false);
        assert!(
            !purge_descriptor_process(42, &[process], |_| panic!("proven other role")).unwrap()
        );
        assert!(!purge_descriptor_process(42, &[], |_| panic!("no gateway process")).unwrap());
    }

    #[test]
    fn probe_daemon_descriptor_handles_live_busy_legacy_and_rejects_non_loopback() {
        let pid = std::process::id();
        let compat = "compat-abc".to_string();
        let token = "secret-bearer".to_string();

        // Non-loopback endpoint is rejected before any network attempt.
        let remote_desc = DaemonDescriptor {
            endpoint: "192.0.2.10:8765".into(),
            token: token.clone(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        assert!(
            probe_daemon_descriptor(PathBuf::from("daemon-remote.json"), &remote_desc).is_none()
        );

        // Helper spinning up a tiny mock daemon answering status and optional identity/topology.
        let spawn_mock = |expected: usize,
                          status_code: u16,
                          status_body: String,
                          identity_code: u16,
                          topology_body: Option<String>| {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().unwrap().to_string();
            let compat = compat.clone();
            let token = token.clone();
            let handle = std::thread::spawn(move || {
                let mut seen = Vec::new();
                for _ in 0..expected {
                    let Some(req) = server.recv_timeout(Duration::from_secs(5)).unwrap() else {
                        break;
                    };
                    let authed = req.headers().iter().any(|h| {
                        h.field.equiv("Authorization")
                            && h.value.as_str() == format!("Bearer {token}")
                    });
                    if !authed {
                        let _ = req
                            .respond(tiny_http::Response::from_string("{}").with_status_code(401));
                        continue;
                    }
                    seen.push(req.url().to_string());
                    let path = req.url().split('?').next().unwrap_or("");
                    if path == IDENTITY_PATH {
                        if identity_code == 200 {
                            let body = serde_json::to_string(&DaemonIdentity {
                                compat: compat.clone(),
                                protocol: PROTOCOL_GENERATION,
                                gateway_version: "2.4.8".into(),
                                pid,
                                telemetry: None,
                            })
                            .unwrap();
                            let _ = req.respond(
                                tiny_http::Response::from_string(body).with_status_code(200),
                            );
                        } else {
                            let _ = req.respond(
                                tiny_http::Response::from_string("{}")
                                    .with_status_code(identity_code),
                            );
                        }
                    } else if path == STATUS_PATH {
                        let _ = req.respond(
                            tiny_http::Response::from_string(status_body.clone())
                                .with_status_code(status_code),
                        );
                    } else if path == TOPOLOGY_PATH {
                        if let Some(body) = &topology_body {
                            let _ = req.respond(
                                tiny_http::Response::from_string(body.clone())
                                    .with_status_code(200),
                            );
                        } else {
                            let _ = req.respond(
                                tiny_http::Response::from_string("{}").with_status_code(404),
                            );
                        }
                    }
                }
                seen
            });
            (addr, handle)
        };

        // 1. Live 200 status probes ONLY /host/status (never /host/identity).
        let snapshot = DaemonStatusSnapshot {
            version: "2.4.8".into(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            sessions: 2,
            ordinary_launches: 1,
            rooted_launches: 0,
            discovery_mode: "lazy".into(),
            log_path: Some("/tmp/gateway.log".into()),
            servers: Vec::new(),
        };
        let (addr, handle) =
            spawn_mock(1, 200, serde_json::to_string(&snapshot).unwrap(), 200, None);
        let desc = DaemonDescriptor {
            endpoint: addr.clone(),
            token: token.clone(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        let live = probe_daemon_descriptor(PathBuf::from("daemon-live.json"), &desc).unwrap();
        assert_eq!(
            live,
            LiveDaemonProbe::Live {
                descriptor_path: PathBuf::from("daemon-live.json"),
                endpoint: addr,
                status: snapshot,
            }
        );
        let seen = handle.join().unwrap();
        assert_eq!(seen, vec![STATUS_PATH.to_string()]);

        // 2. Busy 503 status + 200 quiet identity -> Busy with version.
        let (addr, handle) = spawn_mock(2, 503, r#"{"error":"busy"}"#.into(), 200, None);
        let desc = DaemonDescriptor {
            endpoint: addr.clone(),
            token: token.clone(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        let busy = probe_daemon_descriptor(PathBuf::from("daemon-busy.json"), &desc).unwrap();
        assert_eq!(
            busy,
            LiveDaemonProbe::Busy {
                descriptor_path: PathBuf::from("daemon-busy.json"),
                pid,
                version: "2.4.8".into(),
                endpoint: addr,
            }
        );
        let seen = handle.join().unwrap();
        assert_eq!(
            seen,
            vec![STATUS_PATH.to_string(), format!("{IDENTITY_PATH}?quiet=1")]
        );

        // 3. Silent daemon (503 on both /host/status and /host/identity) -> Busy, never None.
        let (addr, handle) = spawn_mock(2, 503, r#"{"error":"busy"}"#.into(), 503, None);
        let desc = DaemonDescriptor {
            endpoint: addr.clone(),
            token: token.clone(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        let silent = probe_daemon_descriptor(PathBuf::from("daemon-silent.json"), &desc).unwrap();
        assert_eq!(
            silent,
            LiveDaemonProbe::Busy {
                descriptor_path: PathBuf::from("daemon-silent.json"),
                pid,
                version: "unknown".into(),
                endpoint: addr,
            }
        );
        handle.join().unwrap();

        // 4. Legacy 404 -> falls back to quiet identity + /host/topology.
        let topo = serde_json::json!({
            "pid": pid,
            "compat": compat,
            "sessions": 3,
            "ordinaryLaunches": 2,
            "rootedLaunches": 1,
        })
        .to_string();
        let (addr, handle) = spawn_mock(
            3,
            404,
            r#"{"error":"not found"}"#.into(),
            200,
            Some(topo.clone()),
        );
        let desc = DaemonDescriptor {
            endpoint: addr.clone(),
            token: token.clone(),
            pid,
            compat: compat.clone(),
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        let legacy = probe_daemon_descriptor(PathBuf::from("daemon-old.json"), &desc).unwrap();
        assert_eq!(
            legacy,
            LiveDaemonProbe::Legacy {
                descriptor_path: PathBuf::from("daemon-old.json"),
                pid,
                version: "2.4.8".into(),
                endpoint: addr,
                sessions: Some(3),
                ordinary_launches: Some(2),
                rooted_launches: Some(1),
            }
        );
        handle.join().unwrap();

        // 5. Unparseable 200 /host/status degrades to Legacy instead of vanishing.
        let (addr, handle) = spawn_mock(3, 200, r#"{"futureSchema":true}"#.into(), 200, Some(topo));
        let desc = DaemonDescriptor {
            endpoint: addr.clone(),
            token,
            pid,
            compat,
            protocol: PROTOCOL_GENERATION,
            created_at_ms: 0,
        };
        let future_legacy =
            probe_daemon_descriptor(PathBuf::from("daemon-future.json"), &desc).unwrap();
        assert_eq!(
            future_legacy,
            LiveDaemonProbe::Legacy {
                descriptor_path: PathBuf::from("daemon-future.json"),
                pid,
                version: "2.4.8".into(),
                endpoint: addr,
                sessions: Some(3),
                ordinary_launches: Some(2),
                rooted_launches: Some(1),
            }
        );
        handle.join().unwrap();
    }

    #[test]
    fn safe_server_target_strips_packed_command_arguments_and_url_secrets() {
        assert_eq!(
            safe_server_target(Some("uvx my-mcp --token abc"), None),
            "uvx"
        );
        assert_eq!(
            safe_server_target(Some("npx -y @scope/pkg --api-key sk-1"), None),
            "npx"
        );
        assert_eq!(
            safe_server_target(Some("/usr/bin/my-mcp --api-key sk-1"), None),
            "my-mcp"
        );
        assert_eq!(
            safe_server_target(Some("/opt/tools/node /tmp/secret/script.js"), None),
            "node"
        );
        assert_eq!(
            safe_server_target(Some(r"C:\Program Files\Node\node.exe"), None),
            "node.exe"
        );
        assert_eq!(
            safe_server_target(Some(r#""C:\Program Files\Node\node.exe" --secret x"#), None),
            "node.exe"
        );
        assert_eq!(
            safe_server_target(
                None,
                Some("https://user:pass@api.example.com:8443/v1?token=secret")
            ),
            "https://api.example.com:8443"
        );
    }
}
