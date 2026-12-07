//! "A newer Toolport is available" for people who run the `toolport` CLI in a terminal.
//!
//! Toolport is a security gateway, so it only calls out when a person asked for it: the
//! interactive CLI (see [`crate::cli`]) checks at most once a day, on a terminal, outside
//! CI, unless [`OPT_OUT_ENV`] is set. The gateway, its daemon and the stdio adapters never
//! fetch; `toolport_status` only reads the cached answer through [`status_line`].
//!
//! The check reads the release manifest the desktop updater already uses
//! (`plugins.updater.endpoints` in `tauri.conf.json`). It sends no body and no identifiers,
//! only a `toolport/<version>` user agent.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The desktop updater's manifest. Its `version` field is the latest stable release.
pub const MANIFEST_URL: &str =
    "https://github.com/btsouth/toolport/releases/latest/download/latest.json";
pub const RELEASES_URL: &str = "https://github.com/btsouth/toolport/releases";
/// Set to any non-empty value to turn the check and the notice off.
pub const OPT_OUT_ENV: &str = "TOOLPORT_NO_UPDATE_CHECK";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

const CACHE_FILE: &str = "update-check.json";
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// The whole fetch, connect to body, must finish in this time.
pub const FETCH_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

/// A plain `major.minor.patch`, with an optional leading `v`. Prereleases, build
/// metadata and anything else return `None`, so they are never offered.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let mut next = || -> Option<u64> {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// Whether `latest` is a newer release than `current`. Unparseable values never are.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

/// What the data directory remembers between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cache {
    /// Unix seconds of the last attempt, successful or not.
    pub checked_at: u64,
    /// The latest stable version seen, without a leading `v`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
}

fn cache_path() -> Option<PathBuf> {
    crate::registry::conduit_dir().map(|dir| dir.join(CACHE_FILE))
}

pub fn read_cache() -> Option<Cache> {
    let text = std::fs::read_to_string(cache_path()?).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cache(cache: &Cache) {
    let Some(path) = cache_path() else {
        return;
    };
    let Ok(text) = serde_json::to_string(cache) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Written in place. A run cut short can leave half a file; that reads as no
    // cache, so the next run checks again and rewrites it.
    let _ = std::fs::write(&path, text);
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether the last attempt is old enough to try again. A clock that moved back counts
/// as due, so a bad timestamp can't silence the check for good.
pub fn is_due(cache: Option<&Cache>, now: u64) -> bool {
    match cache {
        None => true,
        Some(cache) => now < cache.checked_at || now - cache.checked_at >= INTERVAL.as_secs(),
    }
}

/// Whether this run may check: not opted out, not CI, and on a terminal.
pub fn allowed(env: impl Fn(&str) -> Option<String>, terminal: bool) -> bool {
    let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    terminal && !set(OPT_OUT_ENV) && !set("CI")
}

/// The newer version the cache knows about, if any. Never fetches.
pub fn cached_newer(current: &str) -> Option<String> {
    read_cache()?
        .latest
        .filter(|latest| is_newer(latest, current))
}

/// One line for `toolport_status`, from the cache only. `None` when the cache is missing
/// or says this build is current.
pub fn status_line(current: &str) -> Option<String> {
    cached_newer(current).map(|latest| {
        format!("Toolport {latest} is available (this gateway runs {current}). See {RELEASES_URL}")
    })
}

/// The CLI's notice line.
pub fn notice_text(latest: &str, current: &str, advice: &str) -> String {
    format!("Toolport {latest} is available (you have {current}). {advice}")
}

/// Fetch the manifest's `version`. Only [`CliCheck::start`] calls this.
fn fetch_latest() -> Result<String, String> {
    let config = crate::http_client::config_builder!()
        .timeout_global(Some(FETCH_TIMEOUT))
        .build();
    let response = config
        .new_agent()
        .get(MANIFEST_URL)
        .header("User-Agent", format!("toolport/{CURRENT}"))
        .call()
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let manifest: serde_json::Value = response
        .into_body()
        .with_config()
        .limit(MAX_MANIFEST_BYTES)
        .read_json()
        .map_err(|e| e.to_string())?;
    manifest
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "no version in the manifest".to_string())
}

/// One run's check: the cached answer, plus a fetch in the background when one is due.
pub struct CliCheck {
    cached: Option<Cache>,
    pending: Option<mpsc::Receiver<Cache>>,
    worker: Option<std::thread::JoinHandle<()>>,
    deadline: Instant,
}

impl CliCheck {
    /// Does nothing at all, cache included, when `allowed` is false.
    pub fn start(allowed: bool) -> Self {
        Self::start_with(allowed, now_secs(), fetch_latest)
    }

    pub fn start_with(
        allowed: bool,
        now: u64,
        fetch: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) -> Self {
        let deadline = Instant::now() + FETCH_TIMEOUT;
        if !allowed {
            return CliCheck {
                cached: None,
                pending: None,
                worker: None,
                deadline,
            };
        }
        let cached = read_cache();
        let mut worker = None;
        let pending = is_due(cached.as_ref(), now).then(|| {
            let previous = cached.as_ref().and_then(|c| c.latest.clone());
            // Record the attempt before the fetch. A fetch that hangs is cut off when
            // the command exits, and must not make every later run try again.
            write_cache(&Cache {
                checked_at: now,
                latest: previous.clone(),
            });
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("toolport-update-check".into())
                .spawn(move || {
                    let latest = fetch()
                        .ok()
                        .and_then(|v| parse_version(&v).map(|(a, b, c)| format!("{a}.{b}.{c}")))
                        .or(previous);
                    let cache = Cache {
                        checked_at: now,
                        latest,
                    };
                    write_cache(&cache);
                    let _ = tx.send(cache);
                });
            worker = spawned.ok();
            worker.is_some().then_some(rx)
        });
        CliCheck {
            cached,
            pending: pending.flatten(),
            worker,
            deadline,
        }
    }

    /// The notice line, if a newer version is known. See [`CliCheck::newer`].
    pub fn finish(self, current: &str, advice: &str) -> Option<String> {
        self.newer(current)
            .map(|latest| notice_text(&latest, current, advice))
    }

    /// The newer version, if one is known. Waits for a running fetch only until
    /// [`FETCH_TIMEOUT`] after [`CliCheck::start`], and not at all once that has passed.
    /// A fetch still running is left behind; it ends with the process.
    pub fn newer(self, current: &str) -> Option<String> {
        // Detached, never joined: the command must not wait on the network.
        drop(self.worker);
        let fresh = self.pending.and_then(|rx| {
            let left = self.deadline.saturating_duration_since(Instant::now());
            rx.recv_timeout(left).ok()
        });
        let latest = fresh.or(self.cached)?.latest?;
        is_newer(&latest, current).then_some(latest)
    }
}

/// How to update a standalone `toolport` binary, guessed from where it lives. The Linux
/// desktop packages pass their own advice through [`crate::cli::Host`].
pub fn standalone_advice(executable: Option<&std::path::Path>) -> String {
    let path = executable
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if path.contains("/node_modules/@toolport/") {
        "Update with: npm install -g @toolport/cli@latest".to_string()
    } else if path.contains("/.cargo/bin/") {
        "Update with the cargo install command in docs/cli.md.".to_string()
    } else {
        format!("See {RELEASES_URL}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::DataDirTestEnv;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn versions_compare_numerically_and_ignore_prereleases_and_junk() {
        assert!(is_newer("2.4.10", "2.4.9"));
        assert!(is_newer("v2.5.0", "2.4.6"));
        assert!(is_newer("3.0.0", "2.99.99"));
        assert!(!is_newer("2.4.6", "2.4.6"));
        assert!(!is_newer("2.4.5", "2.4.6"), "never a downgrade");
        assert!(!is_newer("2.4.7-beta.1", "2.4.6"));
        assert!(!is_newer("2.4.7+build", "2.4.6"));
        assert!(!is_newer("2.4", "2.4.6"));
        assert!(!is_newer("2.4.7.1", "2.4.6"));
        assert!(!is_newer("", "2.4.6"));
        assert!(!is_newer("vx.y.z", "2.4.6"));
        assert!(!is_newer("2.4.7", "2.4.6-dev"));
        assert_eq!(parse_version(" v2.4.6 "), Some((2, 4, 6)));
    }

    #[test]
    fn throttle_waits_a_day_and_survives_a_clock_moving_back() {
        let cache = Cache {
            checked_at: 1_000_000,
            latest: None,
        };
        assert!(is_due(None, 0));
        assert!(!is_due(Some(&cache), 1_000_000));
        assert!(!is_due(Some(&cache), 1_000_000 + DAY - 1));
        assert!(is_due(Some(&cache), 1_000_000 + DAY));
        assert!(is_due(Some(&cache), 999_999));
    }

    #[test]
    fn opt_out_ci_and_no_terminal_turn_it_off() {
        let none = |_: &str| None;
        assert!(allowed(none, true));
        assert!(!allowed(none, false));
        let opted_out = |name: &str| (name == OPT_OUT_ENV).then(|| "1".to_string());
        assert!(!allowed(opted_out, true));
        let ci = |name: &str| (name == "CI").then(|| "true".to_string());
        assert!(!allowed(ci, true));
        let empty = |_: &str| Some(String::new());
        assert!(allowed(empty, true), "an empty value is unset");
    }

    fn counting_fetch(
        count: &Arc<AtomicUsize>,
        result: Result<&'static str, &'static str>,
    ) -> impl FnOnce() -> Result<String, String> + Send + 'static {
        let count = Arc::clone(count);
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            result.map(str::to_string).map_err(str::to_string)
        }
    }

    #[test]
    fn a_disallowed_run_never_fetches_reads_or_prints() {
        let _env = DataDirTestEnv::new("update-off");
        write_cache(&Cache {
            checked_at: 1,
            latest: Some("9.9.9".into()),
        });
        let count = Arc::new(AtomicUsize::new(0));
        let check = CliCheck::start_with(false, 10 * DAY, counting_fetch(&count, Ok("9.9.9")));
        assert_eq!(check.finish("2.4.6", "x"), None);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fetches_once_a_day_and_caches_the_answer() {
        let env = DataDirTestEnv::new("update-throttle");
        let count = Arc::new(AtomicUsize::new(0));
        let now = 100 * DAY;
        let notice = CliCheck::start_with(true, now, counting_fetch(&count, Ok("v2.4.7")))
            .finish("2.4.6", "See releases");
        assert_eq!(
            notice.as_deref(),
            Some("Toolport 2.4.7 is available (you have 2.4.6). See releases")
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(env.dir.join(CACHE_FILE).is_file());
        assert_eq!(
            read_cache(),
            Some(Cache {
                checked_at: now,
                latest: Some("2.4.7".into())
            })
        );

        // Within the day: the cache answers and nothing is fetched.
        let notice = CliCheck::start_with(true, now + DAY - 1, counting_fetch(&count, Ok("9.0.0")))
            .finish("2.4.6", "a");
        assert!(notice.unwrap().contains("2.4.7"));
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // A day later it fetches again.
        let notice = CliCheck::start_with(true, now + DAY, counting_fetch(&count, Ok("2.5.0")))
            .finish("2.4.6", "a");
        assert!(notice.unwrap().contains("2.5.0"));
        assert_eq!(count.load(Ordering::SeqCst), 2);

        // Up to date: no notice.
        assert_eq!(
            CliCheck::start_with(true, now + DAY, counting_fetch(&count, Ok("x")))
                .finish("2.5.0", "a"),
            None
        );
    }

    #[test]
    fn a_failed_fetch_is_silent_keeps_the_last_answer_and_waits_a_day() {
        let _env = DataDirTestEnv::new("update-fail");
        let count = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            CliCheck::start_with(true, DAY, counting_fetch(&count, Err("offline")))
                .finish("2.4.6", "a"),
            None
        );
        assert_eq!(read_cache().unwrap().checked_at, DAY);
        assert_eq!(read_cache().unwrap().latest, None);

        write_cache(&Cache {
            checked_at: DAY,
            latest: Some("2.4.7".into()),
        });
        let notice = CliCheck::start_with(true, 3 * DAY, counting_fetch(&count, Ok("garbage")))
            .finish("2.4.6", "a");
        assert!(
            notice.unwrap().contains("2.4.7"),
            "a bad answer keeps the old one"
        );
        assert_eq!(read_cache().unwrap().latest.as_deref(), Some("2.4.7"));
        assert_eq!(read_cache().unwrap().checked_at, 3 * DAY);
    }

    #[test]
    fn a_slow_fetch_does_not_hold_the_command_past_the_timeout() {
        let _env = DataDirTestEnv::new("update-slow");
        write_cache(&Cache {
            checked_at: 0,
            latest: Some("2.4.7".into()),
        });
        let (release, gate) = mpsc::channel::<()>();
        let mut check = CliCheck::start_with(true, 10 * DAY, move || {
            let _ = gate.recv_timeout(Duration::from_secs(30));
            Ok("2.9.0".into())
        });
        let worker = check.worker.take().expect("a fetch is due");
        // The attempt is on record before the fetch answers, so a fetch cut off by
        // the command's exit is not tried again on the next run.
        assert_eq!(
            read_cache(),
            Some(Cache {
                checked_at: 10 * DAY,
                latest: Some("2.4.7".into()),
            })
        );
        let started = Instant::now();
        let notice = check.finish("2.4.6", "a");
        let waited = started.elapsed();
        // Let the fetch write its cache while this test's data dir is still in place.
        drop(release);
        worker.join().unwrap();
        assert!(
            waited < FETCH_TIMEOUT + Duration::from_millis(500),
            "{waited:?}"
        );
        // The cached answer still shows.
        assert!(notice.unwrap().contains("2.4.7"));
    }

    #[test]
    fn status_line_reads_only_the_cache() {
        let _env = DataDirTestEnv::new("update-status");
        assert_eq!(status_line("2.4.6"), None);
        write_cache(&Cache {
            checked_at: 0,
            latest: Some("2.4.6".into()),
        });
        assert_eq!(status_line("2.4.6"), None);
        write_cache(&Cache {
            checked_at: 0,
            latest: Some("2.4.7".into()),
        });
        let line = status_line("2.4.6").unwrap();
        assert!(line.starts_with("Toolport 2.4.7 is available (this gateway runs 2.4.6)"));
        // A very old cache is still only read, never refreshed.
        assert_eq!(read_cache().unwrap().checked_at, 0);
    }

    #[test]
    fn only_the_cli_starts_a_check() {
        // The gateway, its daemon and the stdio adapters may read the cache, never fetch.
        let serving = [
            include_str!("bin/toolport-gateway.rs"),
            include_str!("daemon.rs"),
            include_str!("stdio_adapter.rs"),
            include_str!("http_bridge.rs"),
            include_str!("router.rs"),
        ];
        for source in serving {
            for forbidden in ["CliCheck", "fetch_latest", "MANIFEST_URL"] {
                assert!(!source.contains(forbidden), "{forbidden}");
            }
        }
        let cli = include_str!("cli/mod.rs");
        assert!(cli.contains("update_notice::CliCheck::start("));
    }

    #[test]
    fn advice_follows_the_install() {
        let npm =
            std::path::Path::new("/usr/lib/node_modules/@toolport/cli-linux-x64/bin/toolport");
        assert!(standalone_advice(Some(npm)).contains("npm install -g @toolport/cli@latest"));
        let cargo = std::path::Path::new("/home/u/.cargo/bin/toolport");
        assert!(standalone_advice(Some(cargo)).contains("cargo install"));
        assert!(standalone_advice(None).contains(RELEASES_URL));
    }
}
