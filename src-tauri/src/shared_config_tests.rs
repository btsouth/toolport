//! Devin Desktop and Devin Local share one Toolport entry in one file.
use super::*;

const ORIGINAL: &str = "{\n  \"keep\": 1,\n  \"mcpServers\": {\n    \"github\": {\n      \"command\": \"gh-mcp\",\n      \"env\": {\"GITHUB_TOKEN\": \"ghp_syntheticSharedConfig000000000001\"}\n    }\n  }\n}\n";

struct Fixture {
    home: PathBuf,
    path: PathBuf,
    _paths: (clients::TestHome, clients::EnvRestore),
    _env: std::sync::MutexGuard<'static, ()>,
    _registry: std::sync::MutexGuard<'static, ()>,
}

fn test_client_home(home: &Path) -> (clients::TestHome, clients::EnvRestore) {
    (
        clients::TestHome::set(home),
        clients::EnvRestore::set("XDG_CONFIG_HOME", home),
    )
}

/// Call inside `with_isolated_vault`: a scratch data dir and synthetic vault.
fn fixture() -> Fixture {
    let registry_lock = registry::REGISTRY_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = clients::env_test_lock();
    let home = registry::conduit_dir().unwrap().join("client-home");
    let paths = test_client_home(&home);
    let path = PathBuf::from(clients::detect_client("windsurf").unwrap().config_path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, ORIGINAL).unwrap();
    registry::save(&Registry::default()).unwrap();
    Fixture {
        home,
        path,
        _paths: paths,
        _env: env,
        _registry: registry_lock,
    }
}

fn file(id: &str, name: &str) -> PathBuf {
    clients::backup_dir(id).unwrap().join(name)
}

fn receipt(id: &str, path: &Path, prefix: &str) -> PathBuf {
    let hash = registry::sha256_hex(&path.to_string_lossy());
    file(id, &format!("{prefix}-{hash}.json"))
}

fn backups(id: &str) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(clients::backup_dir(id).unwrap())
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn carrier(path: &Path) -> Option<String> {
    let root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    root["mcpServers"]["toolport"]["env"][crate::brand::CLIENT_ID]
        .as_str()
        .map(str::to_string)
}

fn connect(id: &str) -> Result<MigrateOutcome, String> {
    let review = preview_client_setup(id)?;
    let names: Vec<_> = review
        .items
        .iter()
        .filter(|item| item.unsupported.is_none())
        .map(|item| item.name.clone())
        .collect();
    migrate_client_reviewed_with(id, None, false, &names, &review.revision, |_, _, _, _| {
        Ok(Vec::new().into())
    })
}

fn shared(id: &str) -> Option<clients::SharedEntry> {
    let mut detected = clients::detect_clients();
    clients::apply_entry_states(
        &mut detected,
        &read_registry_exact().unwrap().client_managed_entries,
    );
    let client = detected.into_iter().find(|client| client.id == id).unwrap();
    client.shared
}

/// S0 -> S1 -> S2, then either the carrier (handover, S3) or the joined
/// client leaves first, and the last one out restores the original file.
#[test]
fn shared_entry_transitions_in_both_orders_restore_everything() {
    for (a, b) in [("windsurf", "devin-cli"), ("devin-cli", "windsurf")] {
        for carrier_first in [true, false] {
            crate::secrets::tests::with_isolated_vault(|| {
                let fx = fixture();
                let p = fx.path.as_path();
                connect(a).unwrap();
                let s1 = std::fs::read_to_string(p).unwrap();
                assert!(!s1.contains("github"), "{a}: the server moved");
                assert_eq!(carrier(p).as_deref(), Some(a));
                assert!(receipt(a, p, "original").exists());
                assert!(file(a, "moved-servers.json").exists());
                assert!(
                    crate::secrets::file_vault_backups() > 0,
                    "the token is vaulted"
                );
                let current = read_registry_exact().unwrap();
                let path_text = p.to_string_lossy().into_owned();
                assert_eq!(
                    current.client_managed_entries[a].config_path.as_deref(),
                    Some(path_text.as_str())
                );
                update_registry_on_disk(&|r| {
                    r.set_client_discovery(a, Some("lazy"));
                    r.set_client_discovery(b, Some("full"));
                })
                .unwrap();

                // Join: no file write, no receipt or move record for b.
                let review = preview_client_setup(b).unwrap();
                let notice = review.shared_notice.unwrap();
                assert!(notice.contains(&clients::shared::name(a)), "{notice}");
                assert!(notice.contains("will be replaced"), "{notice}");
                assert_eq!(
                    read_registry_exact().unwrap().client_discovery_mode(b),
                    Some("full"),
                    "nothing is replaced before the confirmation"
                );
                if carrier_first {
                    connect(b).unwrap();
                } else {
                    connect_client_stdio(b, None, false).unwrap();
                }
                assert_eq!(std::fs::read_to_string(p).unwrap(), s1);
                assert!(!receipt(b, p, "original").exists());
                assert!(!file(b, "moved-servers.json").exists());
                let current = read_registry_exact().unwrap();
                assert_eq!(
                    current.client_managed_entries[b].config_path.as_deref(),
                    Some(path_text.as_str())
                );
                assert_eq!(current.client_discovery_mode(b), Some("lazy"));
                assert_eq!(
                    shared(b),
                    Some(clients::SharedEntry {
                        joined: true,
                        carrier_id: Some(a.into()),
                        with: clients::shared::name(a)
                    })
                );
                assert_eq!(
                    shared(a),
                    Some(clients::SharedEntry {
                        joined: false,
                        carrier_id: None,
                        with: clients::shared::name(b)
                    })
                );

                if carrier_first {
                    // Handover: the entry names b; a keeps its receipt and move record.
                    disconnect_client(a).unwrap();
                    assert_eq!(carrier(p).as_deref(), Some(b));
                    assert!(receipt(a, p, "original").exists());
                    assert!(file(a, "moved-servers.json").exists());
                    assert!(!receipt(b, p, "original").exists());
                    let current = read_registry_exact().unwrap();
                    assert!(!current.client_managed_entries.contains_key(a));
                    assert_eq!(current.client_discovery_mode(a), None);
                    assert_eq!(current.client_discovery_mode(b), Some("lazy"));
                    assert_eq!(shared(a), None);
                    disconnect_client(b).unwrap();
                } else {
                    disconnect_client(b).unwrap();
                    assert_eq!(std::fs::read_to_string(p).unwrap(), s1);
                    assert!(!read_registry_exact()
                        .unwrap()
                        .client_managed_entries
                        .contains_key(b));
                    disconnect_client(a).unwrap();
                }

                assert_eq!(std::fs::read_to_string(p).unwrap(), ORIGINAL, "{a} {b}");
                assert!(!receipt(a, p, "original").exists());
                assert!(receipt(a, p, "released").exists());
                assert!(!file(a, "moved-servers.json").exists());
                assert!(read_registry_exact()
                    .unwrap()
                    .client_managed_entries
                    .is_empty());
                assert_eq!(
                    crate::secrets::file_vault_backups(),
                    0,
                    "{a} {b} {carrier_first}"
                );
                assert_eq!(
                    backups(a),
                    vec![receipt(a, p, "released")
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()]
                );
                assert!(backups(b).is_empty(), "{:?}", backups(b));
            });
        }
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn records() -> Vec<String> {
    let mut ids: Vec<_> = read_registry_exact()
        .unwrap()
        .client_managed_entries
        .into_keys()
        .collect();
    ids.sort();
    ids
}

/// S2: `a` moved its server and carries the entry, `b` joined it.
fn joined(a: &str, b: &str) -> String {
    connect(a).unwrap();
    update_registry_on_disk(&|r| r.set_client_discovery(a, Some("lazy"))).unwrap();
    connect_client_stdio(b, None, false).unwrap();
    std::fs::read_to_string(
        clients::shared::derive(a, &HashMap::new())
            .unwrap()
            .unwrap()
            .path,
    )
    .unwrap()
}

fn edit_config(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut root = serde_json::from_str(&read(path)).unwrap();
    edit(&mut root);
    let text = root.to_string();
    std::fs::write(path, &text).unwrap();
    text
}

#[test]
fn shared_rewrite_requires_confirmation_for_a_customized_entry_after_handover() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        let edited = edit_config(&fx.path, |root| {
            let entry = &mut root["mcpServers"]["toolport"];
            entry["env"]["USER_ADDED"] = "keep me".into();
            entry["args"] = serde_json::json!(["--custom"]);
            entry["extra"] = serde_json::json!({"keep": true});
        });
        assert_eq!(state("windsurf"), GatewayEntryState::Customized);
        assert_eq!(
            shared("windsurf"),
            Some(clients::SharedEntry {
                joined: false,
                with: clients::shared::name("devin-cli"),
                carrier_id: None,
            })
        );
        assert_eq!(state("devin-cli"), GatewayEntryState::Customized);
        assert_eq!(
            shared("devin-cli"),
            Some(clients::SharedEntry {
                joined: true,
                with: clients::shared::name("windsurf"),
                carrier_id: Some("windsurf".into()),
            })
        );
        let result = disconnect_client("windsurf").unwrap();
        let expected = result.registry.client_managed_entry("devin-cli").unwrap();
        assert_eq!(expected.env[crate::brand::CLIENT_ID], "devin-cli");
        assert!(!expected.env.contains_key("USER_ADDED"));
        assert!(expected.args.is_empty());
        let edited = edited.replace("\"windsurf\"", "\"devin-cli\"");
        assert_eq!(read(&fx.path), edited);
        assert_eq!(state("devin-cli"), GatewayEntryState::Customized);
        let error = connect_client_stdio("devin-cli", None, false).unwrap_err();
        assert!(error.contains("Confirm the reset"), "{error}");
        assert_eq!(read(&fx.path), edited);
        let error = connect("devin-cli").unwrap_err();
        assert!(error.contains("Confirm the reset"), "{error}");
        assert_eq!(read(&fx.path), edited);
        connect_client_stdio("devin-cli", None, true).unwrap();
        assert!(!read(&fx.path).contains("USER_ADDED"));
    });
}

#[test]
fn a_managed_handover_repoints_a_recognized_old_gateway_path() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        let current = command(&fx.path).unwrap();
        let old = fx.path.with_file_name("conduit-gateway-old");
        edit_config(&fx.path, |root| {
            root["mcpServers"]["toolport"]["command"] = old.to_string_lossy().as_ref().into();
        });
        assert_eq!(state("windsurf"), GatewayEntryState::Managed);
        disconnect_client("windsurf").unwrap();
        assert_eq!(command(&fx.path).as_deref(), Some(current.as_str()));
        assert_eq!(carrier(&fx.path).as_deref(), Some("devin-cli"));
    });
}

#[test]
fn customized_handover_keeps_a_user_removed_profile_key_customized() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let profile = crate::registry::ALL_ENABLED_ACCESS;
        connect_client_stdio("windsurf", Some(profile), false).unwrap();
        connect_client_stdio("devin-cli", None, false).unwrap();
        let edited = edit_config(&fx.path, |root| {
            let env = root["mcpServers"]["toolport"]["env"]
                .as_object_mut()
                .unwrap();
            assert_eq!(env.remove(crate::brand::PROFILE).unwrap(), profile);
        });
        assert_eq!(state("windsurf"), GatewayEntryState::Customized);
        let result = disconnect_client("windsurf").unwrap();
        assert_eq!(
            read(&fx.path),
            edited.replace("\"windsurf\"", "\"devin-cli\"")
        );
        assert_eq!(
            result.registry.client_managed_entries["devin-cli"].env[crate::brand::PROFILE],
            profile,
        );
        assert_eq!(state("devin-cli"), GatewayEntryState::Customized);
    });
}

#[test]
fn customized_handover_updates_the_legacy_carrier_key_in_place() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        let edited = edit_config(&fx.path, |root| {
            let env = root["mcpServers"]["toolport"]["env"]
                .as_object_mut()
                .unwrap();
            let client_id = env.remove(crate::brand::CLIENT_ID).unwrap();
            env.insert(crate::brand::CLIENT_ID_LEGACY.into(), client_id);
        });
        disconnect_client("windsurf").unwrap();
        assert_eq!(
            read(&fx.path),
            edited.replace("\"windsurf\"", "\"devin-cli\"")
        );
        assert_eq!(group("devin-cli").carrier.as_deref(), Some("devin-cli"));
        assert_eq!(state("devin-cli"), GatewayEntryState::Customized);
    });
}

#[test]
fn a_former_carriers_connect_cannot_overwrite_the_customized_successor() {
    for discard_owner in [false, true] {
        crate::secrets::tests::with_isolated_vault(|| {
            let (owner, successor) = ("windsurf", "devin-cli");
            let fx = fixture();
            joined(owner, successor);
            disconnect_client(owner).unwrap();
            if discard_owner {
                discard(owner, &fx.path);
            }
            assert_eq!(
                group(owner).owner.as_deref(),
                (!discard_owner).then_some(owner)
            );
            let edited = edit_config(&fx.path, |root| {
                root["mcpServers"]["toolport"]["env"]["USER_ADDED"] = "keep me".into();
            });
            assert_eq!(state(owner), GatewayEntryState::Absent);
            assert_eq!(state(successor), GatewayEntryState::Customized);
            let revision = clients::setup_revision(owner).unwrap();
            let name = clients::shared::name(successor);
            let refusal = format!(
                "{name}'s Toolport entry in {} was changed or removed. Disconnect or reconnect {name} first.",
                fx.path.display(),
            );
            assert_eq!(preview_client_setup(owner).unwrap_err(), refusal);
            assert_eq!(
                connect_client_stdio(owner, None, true).unwrap_err(),
                refusal
            );
            let reviewed =
                migrate_client_reviewed_with(owner, None, true, &[], &revision, |_, _, _, _| {
                    Ok(Vec::new().into())
                });
            assert_eq!(reviewed.err().unwrap(), refusal);
            assert_eq!(read(&fx.path), edited);
            assert_eq!(records(), [successor]);
        });
    }
}

#[test]
fn join_review_discloses_the_selected_scope_when_it_differs_from_the_carriers() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let before = connect_client_stdio("windsurf", None, false)
            .unwrap()
            .registry;
        assert!(!before.client_scopes.contains_key("devin-cli"));
        let matching =
            preview_client_setup_for_profile("devin-cli", Some(&before.default_access_id()))
                .unwrap()
                .shared_notice
                .unwrap();
        assert!(!matching.contains("will be replaced"), "{matching}");
        let different = preview_client_setup_for_profile(
            "devin-cli",
            Some(crate::registry::ALL_ENABLED_ACCESS),
        )
        .unwrap()
        .shared_notice
        .unwrap();
        assert!(
            different.contains("access: All enabled servers"),
            "{different}"
        );
        assert!(
            different.contains("will be replaced by Devin Desktop"),
            "{different}"
        );
        let edited = read(&fx.path);
        let after = connect_client_stdio(
            "devin-cli",
            Some(crate::registry::ALL_ENABLED_ACCESS),
            false,
        )
        .unwrap()
        .registry;
        assert_eq!(
            after.client_scopes["devin-cli"],
            before.client_scopes["windsurf"]
        );
        assert_eq!(read(&fx.path), edited);
        disconnect_client("devin-cli").unwrap();
        connect_client_stdio("windsurf", Some(crate::registry::ALL_ENABLED_ACCESS), false).unwrap();
        let default = preview_client_setup_for_profile("devin-cli", Some(""))
            .unwrap()
            .shared_notice
            .unwrap();
        assert!(default.contains("access: Default access"), "{default}");
        assert!(default.contains("will be replaced"), "{default}");

        let (_, work) = registry::update(|registry| Ok(registry.add_profile("Work"))).unwrap();
        let named = preview_client_setup_for_profile("devin-cli", Some(&work))
            .unwrap()
            .shared_notice
            .unwrap();
        assert!(named.contains("access: Work"), "{named}");
        assert!(named.contains("will be replaced"), "{named}");
    });
}

#[test]
fn leaving_a_customized_shared_entry_keeps_the_registered_owners_recovery() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        let original = receipt("windsurf", &fx.path, "original");
        let moved = file("windsurf", "moved-servers.json");
        let saved_recovery = (read(&original), read(&moved));
        let edited = edit_config(&fx.path, |root| {
            root["mcpServers"]["toolport"]["env"]["USER_ADDED"] = "keep me".into();
        });
        assert_eq!(state("windsurf"), GatewayEntryState::Customized);
        disconnect_client("devin-cli").unwrap();
        assert_eq!(records(), ["windsurf"]);
        assert_eq!(read(&fx.path), edited);
        assert_eq!((read(&original), read(&moved)), saved_recovery);
        assert!(!receipt("windsurf", &fx.path, "released").exists());
        assert!(crate::secrets::file_vault_backups() > 0);
    });
}

#[test]
fn changing_the_config_after_review_blocks_both_join_and_rewrite() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("windsurf").unwrap();
        for handover in [false, true] {
            if handover {
                connect("devin-cli").unwrap();
                disconnect_client("windsurf").unwrap();
            }
            let review = preview_client_setup("devin-cli").unwrap();
            let edited = edit_config(&fx.path, |root| {
                root["mcpServers"]["native"] =
                    serde_json::json!({"command": if handover { "new" } else { "earlier" }});
            });
            let error = migrate_client_reviewed_with(
                "devin-cli",
                Some("@all-enabled"),
                true,
                &[],
                &review.revision,
                |_, _, _, _| panic!("stale review reached verification"),
            )
            .unwrap_err();
            assert!(error.contains("Client config changed"), "{error}");
            assert_eq!(read(&fx.path), edited);
            assert_eq!(records(), [if handover { "devin-cli" } else { "windsurf" }]);
        }
    });
}

#[test]
fn a_shared_rewrite_review_keeps_existing_servers_in_the_file() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        disconnect_client("windsurf").unwrap();
        edit_config(&fx.path, |root| {
            root["mcpServers"]["native"] = serde_json::json!({"command": "native"});
        });
        let review = preview_client_setup("devin-cli").unwrap();
        assert_eq!(review.items.len(), 1);
        assert_eq!(review.items[0].name, "native");
        assert_eq!(
            review.items[0].unsupported.as_deref(),
            Some(crate::i18n::tr("Stays in the file").as_str()),
        );
        let outcome = connect("devin-cli").unwrap();
        assert_eq!(outcome.imported, 0);
        assert!(outcome.moved.is_empty());
        let root: serde_json::Value = serde_json::from_str(&read(&fx.path)).unwrap();
        assert_eq!(root["mcpServers"]["native"]["command"], "native");
    });
}

/// The last member out restores the original and every backup credential goes.
fn assert_restored(path: &Path) {
    assert_eq!(read(path), ORIGINAL);
    assert!(records().is_empty());
    assert_eq!(crate::secrets::file_vault_backups(), 0);
}

/// An update that fails on call `fail` (1-based) and writes the others.
type Change<'a> = &'a dyn Fn(&mut Registry);

fn failing(fail: usize) -> impl Fn(Change<'_>) -> Result<Registry, String> {
    let calls = std::cell::Cell::new(0);
    move |change| {
        calls.set(calls.get() + 1);
        if calls.get() == fail {
            return Err("registry full".into());
        }
        update_registry_on_disk(change)
    }
}

fn group(id: &str) -> clients::shared::Group {
    let current = read_registry_exact().unwrap();
    clients::shared::derive(id, &current.client_managed_entries)
        .unwrap()
        .unwrap()
}

/// Turn `id`'s receipt into the tombstone a recovery Discard leaves.
fn discard(id: &str, path: &Path) {
    std::fs::remove_file(receipt(id, path, "original")).unwrap();
    let tombstone = serde_json::json!({"version":1,"format":"JsonMcpServers","configPath":path,
        "original":null,"originalHash":null,"baseline":null,"capturedAt":0,"toolportVersion":"0",
        "lastWritten":null,"lastWrittenHash":null,"createdParents":[],"exactEligible":false,
        "preexistingGateways":[],"disconnected":true});
    std::fs::write(receipt(id, path, "released"), tombstone.to_string()).unwrap();
}

#[test]
fn a_failed_handover_rolls_back_and_crashes_leave_consistent_states() {
    let (a, b) = ("windsurf", "devin-cli");
    // Registry write 2 fails: the entry goes back to the carrier.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let s2 = joined(a, b);
        assert!(disconnect_shared(a, &failing(2)).is_err());
        assert_eq!(read(&fx.path), s2);
        assert_eq!(records(), [b, a]);
        assert_eq!(
            read_registry_exact().unwrap().client_discovery_mode(b),
            Some("lazy")
        );
        disconnect_client(a).unwrap();
        assert_eq!(carrier(&fx.path).as_deref(), Some(b));
        disconnect_client(b).unwrap();
        assert_restored(&fx.path);
    });
    // Crash after write 1: a still carries the entry with b's access equal.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let s2 = joined(a, b);
        update_registry_on_disk(&|r| clients::shared::copy_access(r, a, b)).unwrap();
        assert_eq!(group(b).carrier.as_deref(), Some(a));
        disconnect_client(b).unwrap();
        assert_eq!(read(&fx.path), s2);
        disconnect_client(a).unwrap();
        assert_restored(&fx.path);
    });
    // Crash after write 2: the entry names b and a derives as joined.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined(a, b);
        update_registry_on_disk(&|r| clients::shared::copy_access(r, a, b)).unwrap();
        let g = group(a);
        g.rewrite(b, g.profile.as_deref()).unwrap();
        let s3 = read(&fx.path);
        assert_eq!(shared(a).map(|s| s.joined), Some(true));
        disconnect_client(a).unwrap();
        assert_eq!(read(&fx.path), s3);
        assert_eq!(records(), [b]);
        disconnect_client(b).unwrap();
        assert_restored(&fx.path);
    });
}

#[test]
fn a_failed_registry_write_after_a_non_owner_last_out_puts_the_file_back() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let (a, b) = ("devin-cli", "windsurf");
        joined(a, b);
        disconnect_client(a).unwrap();
        let s3 = read(&fx.path);
        assert!(disconnect_shared(b, &failing(1)).is_err());
        assert_eq!(read(&fx.path), s3);
        assert_eq!(records(), [b]);
        assert!(receipt(a, &fx.path, "original").exists());
        assert!(!receipt(a, &fx.path, "released").exists());
        assert!(file(a, "moved-servers.json").exists());
        assert!(crate::secrets::file_vault_backups() > 0);
        disconnect_client(b).unwrap();
        assert_restored(&fx.path);
    });
}

#[test]
fn connect_and_disconnect_on_one_file_serialize_on_the_path_lock() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("windsurf").unwrap();
        let held = clients::shared::lock(&fx.path).unwrap();
        let home = fx.home.clone();
        let join = std::thread::spawn(move || {
            let _paths = test_client_home(&home);
            connect_client_stdio("devin-cli", None, false).map(|_| ())
        });
        std::thread::sleep(std::time::Duration::from_millis(700));
        assert_eq!(records(), ["windsurf"], "Connect waits for the path lock");
        drop(held);
        join.join().unwrap().unwrap();
        assert_eq!(records(), ["devin-cli", "windsurf"]);
        let home = fx.home.clone();
        let leave = std::thread::spawn(move || {
            let _paths = test_client_home(&home);
            disconnect_client("windsurf").map(|_| ())
        });
        let again = std::thread::spawn({
            let home = fx.home.clone();
            move || {
                let _paths = test_client_home(&home);
                connect_client_stdio("devin-cli", None, false).map(|_| ())
            }
        });
        leave.join().unwrap().unwrap();
        again.join().unwrap().unwrap();
        // Either order ends on one live receipt with the entry naming devin-cli.
        assert_eq!(carrier(&fx.path).as_deref(), Some("devin-cli"));
        assert_eq!(records(), ["devin-cli"]);
        assert!(receipt("windsurf", &fx.path, "original").exists());
        assert!(!receipt("devin-cli", &fx.path, "original").exists());
    });
}

#[test]
fn a_shared_http_entry_is_not_joined() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("windsurf").unwrap();
        update_registry_on_disk(&|r| {
            let mut record = r.client_managed_entries["windsurf"].clone();
            record.transport = "sharedHttp".into();
            r.set_client_managed_entry("windsurf", record);
        })
        .unwrap();
        let before = read(&fx.path);
        let error = connect_client_stdio("devin-cli", None, false).unwrap_err();
        assert!(error.contains("through Shared HTTP"), "{error}");
        assert!(preview_client_setup("devin-cli").is_err());
        assert_eq!(read(&fx.path), before);
        assert_eq!(records(), ["windsurf"]);
    });
}

/// Main's code path for every operation on an unsupported pair's file.
fn assert_main_path(ids: &[&str]) {
    let current = read_registry_exact().unwrap();
    for id in ids {
        assert!(clients::shared::derive(id, &current.client_managed_entries)
            .unwrap()
            .is_none());
        assert!(matches!(
            plan_shared_connect(id, &current).unwrap(),
            SharedConnect::Main
        ));
        assert!(disconnect_shared(id, &update_registry_on_disk)
            .unwrap()
            .is_none());
    }
}

#[test]
fn unsupported_pairs_refuse_a_new_connect_and_keep_existing_ones_on_main() {
    for (first, second, var, file_name) in [
        ("pi", "omp", Some("PI_CODING_AGENT_DIR"), "mcp.json"),
        ("codex", "grok", None, "config.toml"),
    ] {
        crate::secrets::tests::with_isolated_vault(|| {
            let _fx = fixture();
            let dir = registry::conduit_dir().unwrap().join("pair");
            std::fs::create_dir_all(&dir).unwrap();
            let _vars: Vec<_> = match var {
                Some(var) => vec![clients::EnvRestore::set(var, &dir)],
                None => ["CODEX_HOME", "GROK_HOME"]
                    .map(|var| clients::EnvRestore::set(var, &dir))
                    .into(),
            };
            let path = dir.join(file_name);
            connect_client_stdio(first, None, false).unwrap();
            let before = read(&path);
            let error = connect_client_stdio(second, None, false).unwrap_err();
            assert!(error.contains("already uses"), "{error}");
            assert_eq!(read(&path), before);
            assert_eq!(records(), [first]);
            // Today's double connection (main wrote a second receipt) stays main's.
            let outcome = clients::install_gateway(second, None).unwrap();
            update_registry_on_disk(&|r| {
                r.set_client_managed_entry(second, outcome.managed.clone().unwrap())
            })
            .unwrap();
            assert_main_path(&[first, second]);
            connect_client_stdio(second, Some("default"), false).unwrap();
            disconnect_client(first).unwrap();
            disconnect_client(second).unwrap();
        });
    }
    // A saved Codex location on Grok's built-in file is refused too.
    crate::secrets::tests::with_isolated_vault(|| {
        let _fx = fixture();
        let dir = registry::conduit_dir().unwrap().join("grok");
        std::fs::create_dir_all(&dir).unwrap();
        let _grok = clients::EnvRestore::set("GROK_HOME", &dir);
        connect_client_stdio("grok", None, false).unwrap();
        let id = clients::add_client_location("codex", &dir.to_string_lossy()).unwrap();
        let error = connect_client_stdio(&id, None, false).unwrap_err();
        assert!(error.contains("already uses"), "{error}");
        assert_eq!(records(), ["grok"]);
    });
    // So is a T3 Code Codex home on Grok's file, in either order.
    for grok_first in [true, false] {
        crate::secrets::tests::with_isolated_vault(|| {
            let _fx = fixture();
            let home = registry::conduit_dir().unwrap().join("home");
            std::fs::create_dir_all(home.join(".t3/userdata")).unwrap();
            std::fs::create_dir_all(home.join(".grok")).unwrap();
            std::fs::write(
                home.join(".t3/userdata/settings.json"),
                r#"{"providerInstances": {"cx": {"driver": "codex", "config": {"homePath": "~/.grok"}}}}"#,
            )
            .unwrap();
            let _home = clients::TestHome::set(&home);
            let _grok = clients::EnvRestore::set("GROK_HOME", &home.join(".grok"));
            let t3 = clients::detect_clients_for_skills()
                .into_iter()
                .find(|client| client.id.starts_with("codex@t3-"))
                .expect("T3 Code lists the Codex home")
                .id;
            let (first, second) = if grok_first {
                ("grok", t3.as_str())
            } else {
                (t3.as_str(), "grok")
            };
            connect_client_stdio(first, None, false).unwrap();
            let path = home.join(".grok/config.toml");
            let before = read(&path);
            let error = connect_client_stdio(second, None, false).unwrap_err();
            assert!(error.contains("already uses"), "{error}");
            assert_eq!(read(&path), before);
            assert_eq!(records(), [first]);
            disconnect_client(first).unwrap();
        });
    }
}

#[test]
fn a_registry_only_unsupported_client_rules_out_the_shared_group() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let _cline = clients::EnvRestore::set("CLINE_MCP_SETTINGS_PATH", &fx.path);
        connect_client_stdio("windsurf", None, false).unwrap();
        update_registry_on_disk(&|registry| {
            let record = registry.client_managed_entries["windsurf"].clone();
            registry.set_client_managed_entry("cline", record);
        })
        .unwrap();
        assert!(!receipt("cline", &fx.path, "original").exists());
        assert_main_path(&["windsurf"]);
    });
}

#[test]
fn a_discarded_recovery_still_removes_the_entry_without_touching_others() {
    let (a, b) = ("windsurf", "devin-cli");
    let discarded = |warnings: &[String]| {
        warnings
            .iter()
            .any(|w| w.contains("recovery file was discarded"))
    };
    // One client: main kept Toolport's entry forever after a Discard.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect_client_stdio(a, None, false).unwrap();
        discard(a, &fx.path);
        let result = disconnect_client(a).unwrap();
        assert_eq!(carrier(&fx.path), None);
        assert!(discarded(&result.outcome.warnings));
    });
    // The owner discarded while b is joined: b leaves alone, then a removes it.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let s2 = joined(a, b);
        discard(a, &fx.path);
        disconnect_client(b).unwrap();
        assert_eq!(read(&fx.path), s2);
        let result = disconnect_client(a).unwrap();
        assert_eq!(carrier(&fx.path), None);
        assert!(discarded(&result.outcome.warnings));
    });
    // The carrier discarded: handover writes no receipt; b removes the entry.
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined(a, b);
        discard(a, &fx.path);
        disconnect_client(a).unwrap();
        assert_eq!(carrier(&fx.path).as_deref(), Some(b));
        assert!(!receipt(a, &fx.path, "original").exists());
        assert!(!receipt(b, &fx.path, "original").exists());
        let result = disconnect_client(b).unwrap();
        assert_eq!(carrier(&fx.path), None);
        assert!(discarded(&result.outcome.warnings));
        assert!(records().is_empty());
    });
}

#[test]
fn the_group_comes_from_facts_after_the_owner_moves_off_the_file() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        joined("windsurf", "devin-cli");
        // Both Devin apps now resolve elsewhere; the receipt and records still name P.
        let elsewhere = registry::conduit_dir().unwrap().join("moved");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let _moved = test_client_home(&elsewhere);
        assert_eq!(group("windsurf").path, fx.path);
        disconnect_client("windsurf").unwrap();
        assert_eq!(carrier(&fx.path).as_deref(), Some("devin-cli"));
        disconnect_client("devin-cli").unwrap();
        assert_restored(&fx.path);
    });
}

const NEW_GATEWAY: &str = "/opt/new/toolport-gateway";

/// The launch repair pass, with its records saved as the caller saves them.
fn repoint(gateway: &str, unread: bool) -> clients::RepointOutcome {
    let managed = read_registry_exact().unwrap().client_managed_entries;
    let outcome = clients::repoint_for_test(gateway, &managed, unread);
    update_registry_on_disk(&|r| {
        for (id, entry) in &outcome.repointed {
            r.set_client_managed_entry(id, entry.clone());
        }
    })
    .unwrap();
    outcome
}

fn command(path: &Path) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(&read(path)).unwrap();
    root["mcpServers"]["toolport"]["command"]
        .as_str()
        .map(str::to_string)
}

fn state(id: &str) -> GatewayEntryState {
    let mut detected = clients::detect_clients();
    clients::apply_entry_states(
        &mut detected,
        &read_registry_exact().unwrap().client_managed_entries,
    );
    let client = detected.into_iter().find(|client| client.id == id).unwrap();
    client.entry_state
}

#[test]
fn a_re_point_writes_the_shared_entry_once_against_the_owner() {
    let (a, b) = ("windsurf", "devin-cli");
    for handed_over in [false, true] {
        crate::secrets::tests::with_isolated_vault(|| {
            let fx = fixture();
            joined(a, b);
            if handed_over {
                disconnect_client(a).unwrap();
            }
            let carrying = if handed_over { b } else { a };
            let outcome = repoint(NEW_GATEWAY, false);
            assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
            assert!(outcome.customized.is_empty());
            let ids: Vec<_> = outcome
                .repointed
                .iter()
                .map(|(id, _)| id.as_str())
                .collect();
            assert_eq!(ids, [carrying]);
            assert_eq!(command(&fx.path).as_deref(), Some(NEW_GATEWAY));
            assert_eq!(carrier(&fx.path).as_deref(), Some(carrying));
            assert!(receipt(a, &fx.path, "original").exists());
            assert!(backups(b).is_empty(), "{:?}", backups(b));
            assert_eq!(state(carrying), GatewayEntryState::Managed);
            if !handed_over {
                assert_eq!(state(b), GatewayEntryState::Managed);
                assert_eq!(shared(b).map(|s| s.joined), Some(true));
            }
            assert!(repoint(NEW_GATEWAY, false).repointed.is_empty());
            if !handed_over {
                disconnect_client(b).unwrap();
            }
            disconnect_client(if handed_over { b } else { a }).unwrap();
            assert_restored(&fx.path);
        });
    }
}

#[test]
fn a_relocated_client_joins_the_entry_another_client_carries() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("devin-cli").unwrap();
        let s1 = read(&fx.path);
        // Windsurf's entry from an older Toolport, in the file Devin Desktop left.
        let legacy = clients::home()
            .unwrap()
            .join(".codeium/windsurf/mcp_config.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let root: serde_json::Value = serde_json::from_str(&s1).unwrap();
        let mut entry = root["mcpServers"]["toolport"].clone();
        entry["env"][crate::brand::CLIENT_ID] = "windsurf".into();
        let text = serde_json::json!({"mcpServers": {"toolport": entry}}).to_string();
        std::fs::write(&legacy, text).unwrap();
        update_registry_on_disk(&|r| {
            let mut record = r.client_managed_entries["devin-cli"].clone();
            if let Some(id) = record.env.get_mut(crate::brand::CLIENT_ID) {
                *id = "windsurf".into();
            }
            record.config_path = Some(legacy.to_string_lossy().into_owned());
            r.set_client_managed_entry("windsurf", record);
        })
        .unwrap();
        let outcome = repoint(&command(&fx.path).unwrap(), true);
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(read(&fx.path), s1);
        assert!(!legacy.exists() || !read(&legacy).contains("toolport"));
        assert!(!receipt("windsurf", &fx.path, "original").exists());
        assert_eq!(
            read_registry_exact().unwrap().client_managed_entries["windsurf"]
                .config_path
                .as_deref(),
            Some(fx.path.to_string_lossy().as_ref())
        );
        assert_eq!(
            shared("windsurf"),
            Some(clients::SharedEntry {
                joined: true,
                carrier_id: Some("devin-cli".into()),
                with: clients::shared::name("devin-cli")
            })
        );
        disconnect_client("windsurf").unwrap();
        assert_eq!(read(&fx.path), s1);
        disconnect_client("devin-cli").unwrap();
        assert_restored(&fx.path);
    });
}

#[test]
fn disconnect_all_restores_a_shared_file_once() {
    // A readable registry: the joined member leaves before the carrier.
    for (a, b) in [("windsurf", "devin-cli"), ("devin-cli", "windsurf")] {
        crate::secrets::tests::with_isolated_vault(|| {
            let fx = fixture();
            joined(a, b);
            let results = clients::disconnect_all_for_purge(false).unwrap();
            assert!(results.iter().all(|r| r.error.is_none()), "{results:?}");
            let ids: Vec<_> = results.iter().map(|r| r.client_id.as_str()).collect();
            assert_eq!(ids, [b, a]);
            assert_restored(&fx.path);
        });
    }
    // An unreadable registry in S3: only the owner restores, and the file ends as
    // a single client's purge leaves it; the carrier is told so.
    let kinds = |id: &str| -> Vec<String> {
        let names = backups(id);
        // Timestamped backups aside: the handover wrote one more.
        let kinds = names.iter().map(|name| name.split('-').next().unwrap());
        kinds
            .filter(|kind| !kind.starts_with(|c: char| c.is_ascii_digit()))
            .map(str::to_string)
            .collect()
    };
    let (mut alone, mut alone_files) = (String::new(), Vec::new());
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("windsurf").unwrap();
        std::fs::write(registry::registry_path().unwrap(), "{ not json").unwrap();
        clients::disconnect_all_for_purge(true).unwrap();
        alone = read(&fx.path);
        alone_files = kinds("windsurf");
    });
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        let (a, b) = ("windsurf", "devin-cli");
        joined(a, b);
        disconnect_client(a).unwrap();
        std::fs::write(registry::registry_path().unwrap(), "{ not json").unwrap();
        let results = clients::disconnect_all_for_purge(true).unwrap();
        assert!(results.iter().all(|r| r.error.is_none()), "{results:?}");
        assert_eq!(results.iter().filter(|r| r.client_id == a).count(), 1);
        let carried = results.iter().find(|r| r.client_id == b).unwrap();
        assert_eq!(
            carried.warnings,
            [format!("Restored with {}.", clients::shared::name(a))]
        );
        assert_eq!(read(&fx.path), alone);
        assert_eq!(carrier(&fx.path), None);
        assert_eq!(kinds(a), alone_files);
        assert!(backups(b).is_empty(), "{:?}", backups(b));
    });
}

#[test]
fn recovery_retry_and_discard_wait_for_the_path_lock() {
    for discarding in [false, true] {
        crate::secrets::tests::with_isolated_vault(|| {
            let fx = fixture();
            connect("windsurf").unwrap();
            // A locked vault leaves the restore pending: a recovery row.
            std::env::set_var("TOOLPORT_SECRET_KEY", "locked-shared-fixture");
            let _ = disconnect_client("windsurf");
            std::env::set_var("TOOLPORT_SECRET_KEY", "publisher-synthetic-vault");
            let pending = || {
                clients::recovery::list()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.path == fx.path.to_string_lossy())
            };
            let id = pending().expect("a pending recovery").id;
            let before = read(&fx.path);
            let held = clients::shared::lock(&fx.path).unwrap();
            let home = fx.home.clone();
            let worker = std::thread::spawn(move || {
                let _paths = test_client_home(&home);
                if discarding {
                    clients::recovery::discard(&id)
                } else {
                    clients::recovery::retry(&id).map(|_| ())
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(700));
            assert_eq!(read(&fx.path), before, "it waits for the path lock");
            assert!(pending().is_some());
            drop(held);
            worker.join().unwrap().unwrap();
            assert!(pending().is_none());
            if !discarding {
                assert_eq!(read(&fx.path), ORIGINAL);
            }
        });
    }
}

#[test]
fn three_members_hand_over_in_turn_and_the_last_restores() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        clients::shared::THREE.with(|three| three.set(true));
        let _cline = clients::EnvRestore::set("CLINE_MCP_SETTINGS_PATH", &fx.path);
        let s2 = joined("windsurf", "devin-cli");
        connect_client_stdio("cline", None, false).unwrap();
        assert_eq!(read(&fx.path), s2);
        assert_eq!(records(), ["cline", "devin-cli", "windsurf"]);
        assert_eq!(shared("cline").map(|s| s.joined), Some(true));
        disconnect_client("windsurf").unwrap();
        let next = carrier(&fx.path).unwrap();
        assert!(["devin-cli", "cline"].contains(&next.as_str()), "{next}");
        disconnect_client(&next).unwrap();
        let last = carrier(&fx.path).unwrap();
        assert!(last != next && ["devin-cli", "cline"].contains(&last.as_str()));
        assert_eq!(records(), [last.as_str()]);
        disconnect_client(&last).unwrap();
        assert_restored(&fx.path);
        assert!(backups("devin-cli").is_empty() && backups("cline").is_empty());
        clients::shared::THREE.with(|three| three.set(false));
    });
}

#[test]
fn two_live_receipts_on_a_supported_pair_stay_on_main_rules() {
    crate::secrets::tests::with_isolated_vault(|| {
        let fx = fixture();
        connect("windsurf").unwrap();
        // Simulate a pre-shared double connect where both Devin clients wrote receipts.
        let outcome = clients::install_gateway("devin-cli", None).unwrap();
        update_registry_on_disk(&|r| {
            r.set_client_managed_entry("devin-cli", outcome.managed.clone().unwrap())
        })
        .unwrap();
        assert!(receipt("windsurf", &fx.path, "original").exists());
        assert!(receipt("devin-cli", &fx.path, "original").exists());
        assert_main_path(&["windsurf", "devin-cli"]);
    });
}
