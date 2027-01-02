//! Real process/descriptor regression for an upgrade between 2.x previews.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use conduit_lib::{daemon, gateway_publish, registry, topology::CompatKey};

struct Children(Vec<Child>);
impl Drop for Children {
    fn drop(&mut self) {
        for child in &mut self.0 {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// The integration test executable doubles as a fake daemon with the real
/// descriptor and authenticated shutdown contract. No Python/compiler needed.
#[test]
fn fake_daemon_fixture() {
    let Ok(version) = std::env::var("TOOLPORT_REAPER_FIXTURE_VERSION") else {
        return;
    };
    let dir = registry::conduit_dir().unwrap();
    let compat = CompatKey::new(&version, dir.display().to_string());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let descriptor = daemon::DaemonDescriptor::new(
        listener.local_addr().unwrap().to_string(),
        "fixture-token",
        &compat,
    );
    let path = daemon::descriptor_path(&dir, &compat);
    daemon::write_descriptor(&path, &descriptor).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|chunk| chunk == b"\r\n\r\n") {
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).unwrap();
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
            assert!(request.len() < 8192);
        }
        let request = String::from_utf8(request).unwrap();
        assert!(request.contains("Bearer fixture-token"));
        let shutdown = request.starts_with(&format!("POST {} ", daemon::SHUTDOWN_IF_IDLE_PATH));
        // No mode exits: "serving" still has a client, "busy" has so many that it is
        // at its connection limit, and "unresponsive" hangs up like a wedged daemon.
        let mode = std::env::var("TOOLPORT_REAPER_FIXTURE_MODE").unwrap_or_default();
        if shutdown && mode == "unresponsive" {
            continue;
        }
        if mode == "busy" && !request.contains(daemon::IDENTITY_PATH) {
            write!(
                stream,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .unwrap();
            continue;
        }
        let shutdown = shutdown && mode != "serving";
        let body = serde_json::json!({"pid": descriptor.pid, "compat": descriptor.compat,
            "protocol": descriptor.protocol, "gatewayVersion": version,
            "purgeIdle": mode != "serving"})
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        if shutdown {
            std::fs::write(dir.join(format!("graceful-{}", descriptor.pid)), "shutdown").unwrap();
            daemon::clear_descriptor(&path);
            break;
        }
    }
}

fn spawn(exe: &Path, dir: &Path, version: &str) -> Child {
    spawn_mode(exe, dir, version, "")
}

fn spawn_mode(exe: &Path, dir: &Path, version: &str, mode: &str) -> Child {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(dir).unwrap();
    let mut child = Command::new(exe)
        .arg0("--daemon")
        .args(["--exact", "fake_daemon_fixture", "--nocapture"])
        .env("TOOLPORT_DATA_DIR", dir)
        .env("TOOLPORT_REAPER_FIXTURE_VERSION", version)
        .env("TOOLPORT_REAPER_FIXTURE_MODE", mode)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let compat = CompatKey::new(version, dir.display().to_string());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(descriptor) = daemon::read_descriptor(&daemon::descriptor_path(dir, &compat)) {
            if daemon::probe_identity(&descriptor).is_ok() {
                return child;
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "fixture exited before readiness"
        );
        assert!(Instant::now() < deadline, "fixture readiness deadline");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn reaper_stops_older_preview_gracefully_and_keeps_current_and_foreign_data_dir() {
    let data = registry::DataDirTestEnv::new("stale-daemon-reaper");
    let dir = registry::conduit_dir().unwrap();
    let exe = dir.join("bin/toolport-gateway");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let foreign = dir.join("foreign");
    let mut children = Children(vec![
        spawn(&exe, &dir, "2.0.0-preview.1"),
        spawn(&exe, &dir, env!("CARGO_PKG_VERSION")),
        spawn(&exe, &foreign, "1.24.0"),
    ]);
    let old = children.0[0].id();
    let report = gateway_publish::reap_stale(&[exe]);
    assert!(
        report.failed.is_empty() && report.remaining.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.killed.len(), 1, "{report:?}");
    assert!(
        children.0[0].wait().unwrap().success(),
        "old daemon must exit gracefully"
    );
    assert!(dir.join(format!("graceful-{old}")).exists());
    assert!(
        children.0[1].try_wait().unwrap().is_none(),
        "current daemon stopped"
    );
    assert!(
        children.0[2].try_wait().unwrap().is_none(),
        "foreign data dir stopped"
    );
    drop(children);
    drop(data);
}

#[test]
fn reaper_spares_old_daemons_with_clients_and_stops_one_that_does_not_respond() {
    let data = registry::DataDirTestEnv::new("serving-daemon-reaper");
    let dir = registry::conduit_dir().unwrap();
    let exe = dir.join("bin/toolport-gateway");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let mut children = Children(vec![
        spawn_mode(&exe, &dir, "2.0.0", "serving"),
        spawn_mode(&exe, &dir, "2.1.0", "busy"),
        spawn_mode(&exe, &dir, "2.2.0", "unresponsive"),
    ]);
    let [serving, busy, unresponsive] =
        [0, 1, 2].map(|index| format!("pid {}", children.0[index].id()));
    let report = gateway_publish::reap_stale(&[exe]);
    assert!(
        children.0[0].try_wait().unwrap().is_none(),
        "a daemon with a client was stopped: {report:?}"
    );
    assert!(
        children.0[1].try_wait().unwrap().is_none(),
        "a daemon at its connection limit was stopped: {report:?}"
    );
    assert!(
        children.0[2].try_wait().unwrap().is_some(),
        "an unresponsive daemon survived: {report:?}"
    );
    for pid in [&serving, &busy] {
        assert!(
            report.serving.iter().any(|label| label.contains(pid)),
            "{report:?}"
        );
    }
    assert!(
        report
            .killed
            .iter()
            .all(|label| label.contains(&unresponsive))
            && !report.killed.is_empty(),
        "{report:?}"
    );
    assert!(
        report.failed.is_empty() && report.remaining.is_empty(),
        "{report:?}"
    );
    drop(children);
    drop(data);
}
