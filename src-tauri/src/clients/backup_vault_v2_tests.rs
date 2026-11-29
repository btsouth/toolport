//! The local backup vault (envelope version 2) through `backup_storage`.
use super::*;
use crate::clients::backup_local::testing::{forget_keys, with_provider, FakeKeychain};
use std::rc::Rc;

const SECRET: &str = "sk-v2-vault-fixture-secret";
const LATER: &str = "sk-v2-imported-later-secret";

fn config(values: &[(&str, &str)]) -> String {
    let env: serde_json::Map<String, serde_json::Value> = values
        .iter()
        .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
        .collect();
    serde_json::json!({"mcpServers": {"a": {"command": "a", "env": env}}}).to_string()
}

struct Fixture {
    keychain: Rc<FakeKeychain>,
    dir: PathBuf,
    source: PathBuf,
}

/// The isolated file vault holds server secrets (v1 storage); the local vault
/// is active over a fake keychain.
fn v2(test: impl FnOnce(&Fixture)) {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        let dir = data.join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let fixture = Fixture {
            keychain: Rc::new(FakeKeychain::default()),
            dir,
            source: data.join("native/mcp.json"),
        };
        with_provider(fixture.keychain.clone(), || test(&fixture));
        clear();
        reset_missing();
    });
}

fn account() -> String {
    install_account(&crate::registry::conduit_dir().unwrap())
}

fn records() -> Vec<String> {
    let dir = crate::registry::conduit_dir()
        .unwrap()
        .join(backup_local::DIR_NAME);
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| backup_local::record_file_name(name))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn v2_envelopes_seal_locally_with_keyed_hashes_and_round_trip() {
    v2(|f| {
        let text = config(&[("API_KEY", SECRET)]);
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        assert_eq!(saved.toolport_backup_version, 2);
        assert!(encoded.starts_with("{\"toolportBackupVersion\":2,"));
        let id = saved.key_id.clone().unwrap();
        // Keyed hashes: nothing on disk is a plain SHA-256 of a secret.
        assert_ne!(saved.hash, crate::registry::sha256_hex(&text));
        assert_eq!(saved.value_hashes.len(), 1);
        assert_ne!(saved.value_hashes[0], crate::registry::sha256_hex(SECRET));
        assert!(!saved.key.contains(&crate::registry::sha256_hex(&text)));
        assert!(!encoded.contains(SECRET));
        // Payload and copy live in the local vault, none in the keychain.
        assert_eq!(records().len(), 2);
        assert_eq!(
            crate::secrets::backup_secret_status(&saved.account, &saved.key),
            Ok(None)
        );
        for record in records() {
            let raw = std::fs::read_to_string(
                crate::registry::conduit_dir()
                    .unwrap()
                    .join(backup_local::DIR_NAME)
                    .join(&record),
            )
            .unwrap();
            assert!(!raw.contains(SECRET) && raw.contains(&id));
        }
        assert_eq!(decode(&encoded).unwrap(), text);
        assert_eq!(read_exact(&path, &f.source).unwrap(), text);
        assert_eq!(
            source_path(&path).unwrap().as_deref(),
            Some(&*f.source.to_string_lossy())
        );
        let values = recovery_values(&path).unwrap();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].secret.as_deref(), Some(SECRET));
        // Another process: the key is read back from the keychain once.
        forget_keys();
        let loads = f.keychain.loads.get();
        assert_eq!(decode(&encoded).unwrap(), text);
        assert_eq!(decode(&encoded).unwrap(), text);
        assert_eq!(f.keychain.loads.get(), loads + 1);
        // Discard removes every record, with the keyring locked too.
        forget_keys();
        f.keychain
            .state
            .set(Some(crate::secrets::BackupSecretError::Locked));
        backup_vault::noninteractive(|| release_for_discard(&path)).unwrap();
        assert!(records().is_empty());
    });
}

/// Toolport 2.4.3 reads only `toolportBackupVersion: 1` and refuses anything
/// else carrying the version key as a damaged wrapper, which it skips in
/// `protect_existing` and never reads as config bytes.
#[test]
fn an_older_toolport_skips_v2_envelopes_instead_of_asking_for_their_vault() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let encoded =
            encode_backup(&path, &config(&[("API_KEY", SECRET)]), false, &f.source).unwrap();
        clear();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["toolportBackupVersion"], 2);
        // 2.4.3's envelope(): version must be exactly 1.
        assert_ne!(value["toolportBackupVersion"].as_u64(), Some(1));
        assert!(damaged_wrapper(&encoded));
        // A version 2 envelope that lost its key id is refused the same way.
        let mut no_id = value.clone();
        no_id.as_object_mut().unwrap().remove("keyId");
        assert!(envelope(&no_id.to_string()).is_none());
        assert!(damaged_wrapper(&wrapper_json(&no_id).unwrap()));
    });
}

#[test]
fn version_1_envelopes_keep_reading_from_the_keychain_and_upgrade_on_rewrite() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        let dir = data.join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        register("a", "API_KEY", SECRET);
        // Written by the current release: version 1 in the keychain store.
        let v1 = encode(&path, &text).unwrap();
        clear();
        std::fs::write(&path, &v1).unwrap();
        let old = envelope(&v1).unwrap();
        assert_eq!(old.toolport_backup_version, 1);
        assert!(v1.contains(LATER), "not imported yet");
        let keychain = Rc::new(FakeKeychain::default());
        with_provider(keychain, || {
            assert_eq!(decode(&v1).unwrap(), text);
            assert_eq!(
                recovery_values(&path).unwrap()[0].secret.as_deref(),
                Some(SECRET)
            );
            // A later import rewrites it: now version 2, with the version 1
            // generation remembered for release from the keychain.
            register("a", "OTHER_TOKEN", LATER);
            protect_existing().unwrap();
            clear();
            let raw = std::fs::read_to_string(&path).unwrap();
            let new = envelope(&raw).unwrap();
            assert_eq!(new.toolport_backup_version, 2);
            assert!(!raw.contains(LATER) && !raw.contains(SECRET));
            assert_eq!(decode(&raw).unwrap(), text);
            assert!(new.generations.is_empty());
            assert!(new
                .legacy_generations
                .iter()
                .any(|(key, _)| key == &old.key));
            assert!(crate::secrets::backup_secret_status(&old.account, &old.key)
                .unwrap()
                .is_some());
            release(&path).unwrap();
            assert!(records().is_empty());
            assert_eq!(
                crate::secrets::backup_secret_status(&old.account, &old.key),
                Ok(None)
            );
            assert_eq!(
                crate::secrets::backup_secret_status(
                    &old.account,
                    &format!("{}-credential-0", old.key)
                ),
                Ok(None)
            );
        });
        clear();
        reset_missing();
    });
}

/// H1/H4: a backup whose fallback holds none of the new credentials is
/// skipped without one vault read or write, even with its payload gone.
#[test]
fn protect_existing_never_touches_a_fully_protected_envelope() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let encoded =
            encode_backup(&path, &config(&[("API_KEY", SECRET)]), false, &f.source).unwrap();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        // The payload is there but no key is cached (a new process): still
        // no key read and no vault read.
        forget_keys();
        let loads = f.keychain.loads.get();
        let ((), reads) = crate::secrets::tests::vault_reads_during(|| {
            protect_existing().unwrap();
        });
        assert!(
            !reads.iter().any(|read| read.starts_with(&saved.account)),
            "{reads:?}"
        );
        assert_eq!(f.keychain.loads.get(), loads, "no backup key read");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
        // The key really was not cached: the first read loads it.
        assert_eq!(decode(&encoded).unwrap(), config(&[("API_KEY", SECRET)]));
        assert_eq!(f.keychain.loads.get(), loads + 1);
        // The payload is gone (another client's orphan, a lost key...).
        backup_vault::delete_local(&saved.account, &saved.key).unwrap();
        forget_keys();
        let loads = f.keychain.loads.get();
        let ((), reads) = crate::secrets::tests::vault_reads_during(|| {
            protect_existing().unwrap();
        });
        clear();
        assert!(
            !reads.iter().any(|read| read.starts_with(&saved.account)),
            "{reads:?}"
        );
        assert_eq!(f.keychain.loads.get(), loads, "no backup key read");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
    });
}

/// C3: an envelope whose payload is gone while a new credential sits in its
/// fallback in plain text gets that value redacted in place; the file keeps
/// its envelope and status, and connect goes on.
#[test]
fn a_missing_payload_never_leaves_a_new_credential_in_plain_text() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        set_dismissed(&path, true).unwrap();
        set_discard_phase(&path, DiscardPhase::Started).unwrap();
        let before = envelope(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(before.fallback.contains(LATER));
        backup_vault::delete_local(&before.account, &before.key).unwrap();
        register("a", "OTHER_TOKEN", LATER);
        // The same value under a second name: redacted once, listed once.
        register("b", "OTHER_TOKEN", LATER);
        protect_existing().unwrap();
        clear();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(LATER) && !raw.contains(SECRET));
        let after = envelope(&raw).unwrap();
        assert_eq!(after.key, before.key);
        assert_eq!(after.hash, before.hash);
        assert_eq!(after.references.len(), 2);
        assert_eq!(after.references[1].key, "OTHER_TOKEN");
        assert_eq!(after.value_hashes.len(), 2);
        assert_eq!(after.recovery_dismissed, Some(true));
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["discardPhase"], "started");
        assert!(raw.starts_with("{\"toolportBackupVersion\":2,"));
        // The exact payload is rebuilt from the copy and the server's entry.
        crate::secrets::set_secret("a", "OTHER_TOKEN", LATER).unwrap();
        assert_eq!(read_exact(&path, &f.source).unwrap(), text);
        // Run again: nothing new is in the fallback, so nothing changes.
        register("a", "OTHER_TOKEN", LATER);
        protect_existing().unwrap();
        clear();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    });
}

/// C3: a locked store keeps failing closed and changes nothing.
#[test]
fn a_locked_original_vault_still_fails_closed() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let encoded = encode_backup(
            &path,
            &config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]),
            false,
            &f.source,
        )
        .unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        forget_keys();
        f.keychain
            .state
            .set(Some(crate::secrets::BackupSecretError::Locked));
        register("a", "OTHER_TOKEN", LATER);
        let refused = backup_vault::noninteractive(protect_existing);
        clear();
        assert_eq!(refused.unwrap_err(), UNLOCK_ORIGINAL);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
    });
}

/// H3: re-encoding a full payload stops when a saved credential copy cannot
/// be read and the value cannot be recovered from the payload itself.
#[test]
fn an_unreadable_prior_copy_stops_the_rewrite() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        let copy = backup_local::record_path_for_test(
            &saved.account,
            &format!("{}-credential-0", saved.key),
        );
        std::fs::write(&copy, "{\"damaged\":true}").unwrap();
        register("a", "OTHER_TOKEN", LATER);
        // A payload that no longer matches the fallback around the marker
        // cannot give the value back: refused, file untouched.
        let changed = text
            .replace("\"a\"", "\"renamed\"")
            .replace("command", "cmd");
        let refused = encode_with(&path, &changed, Some(&f.source), Vec::new(), true);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("Could not read a saved credential copy")),
            "{refused:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
        // Other rewrites stop too, unless the marker still stands in place.
        assert!(encode_with(&path, &changed, Some(&f.source), Vec::new(), false).is_err());
        let marked = changed.replace(SECRET, &marker(&saved, 0));
        assert!(encode_with(&path, &marked, Some(&f.source), Vec::new(), false).is_ok());
        // The full payload spells the value out: it is recovered from there.
        let healed = encode_with(&path, &text, Some(&f.source), Vec::new(), true).unwrap();
        clear();
        assert!(!healed.contains(SECRET) && !healed.contains(LATER));
        assert_eq!(decode(&healed).unwrap(), text);
    });
}

/// H2: a write that fails partway leaves no record behind.
#[test]
fn a_partial_write_is_rolled_back() {
    v2(|f| {
        let text = config(&[("API_KEY", SECRET)]);
        let path = f.dir.join("1-mcp.json");
        let id = backup_local::writing_key().unwrap().unwrap();
        let hash = backup_local::mac(&id, &text).unwrap().unwrap();
        let key = format!(
            "{}-{}-{hash}",
            crate::registry::sha256_hex(&path_identity(&path)),
            crate::registry::sha256_hex(&f.source.to_string_lossy())
        );
        // The payload record cannot be written (a folder in its place).
        std::fs::create_dir_all(backup_local::record_path_for_test(&account(), &key)).unwrap();
        register("a", "API_KEY", SECRET);
        assert!(encode_backup(&path, &text, false, &f.source).is_err());
        clear();
        assert!(records().is_empty(), "{:?}", records());
        // The release of an encoded backup that never reached the disk.
        std::fs::remove_dir(backup_local::record_path_for_test(&account(), &key)).unwrap();
        register("a", "API_KEY", SECRET);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        assert_eq!(records().len(), 2);
        release_encoded(&path, &encoded).unwrap();
        assert!(records().is_empty());
    });
}

/// Linux and macOS: an empty answer from the keyring with records on disk
/// never makes a new key; the backup is kept the version 1 way instead.
#[test]
fn a_keyring_that_lost_the_key_falls_back_to_version_1_without_rekeying() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let first = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET)]);
        std::fs::write(
            &first,
            encode_backup(&first, &text, false, &f.source).unwrap(),
        )
        .unwrap();
        f.keychain.items.borrow_mut().clear();
        forget_keys();
        let second = f.dir.join("2-mcp.json");
        let encoded = encode_backup(&second, &text, false, &f.source).unwrap();
        clear();
        assert_eq!(envelope(&encoded).unwrap().toolport_backup_version, 1);
        assert_eq!(decode(&encoded).unwrap(), text);
        assert_eq!(f.keychain.creates.get(), 1);
        assert_eq!(records().len(), 2, "earlier records kept");
    });
}

/// The keychain provider over a real store (here the isolated file vault):
/// one 44-character line under this install's backup account.
#[test]
fn the_keychain_root_key_is_one_line_under_the_install_backup_account() {
    crate::secrets::tests::with_isolated_vault(|| {
        with_provider(Rc::new(backup_local::Keychain), || {
            let id = backup_local::writing_key().unwrap().unwrap();
            let line = crate::secrets::backup_secret_status(&account(), backup_local::KEY_NAME)
                .unwrap()
                .unwrap();
            assert_eq!(line.len(), 44);
            assert!(!line.contains('\n'));
            assert!(account().starts_with(crate::secrets::BACKUP_ACCOUNT_PREFIX));
            forget_keys();
            assert_eq!(backup_local::writing_key().unwrap().as_deref(), Some(&*id));
            // A backup file names records under this key and the item is
            // gone: no new key.
            let dir = crate::registry::conduit_dir()
                .unwrap()
                .join("backups/cursor");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("1-mcp.json");
            register("a", "API_KEY", SECRET);
            std::fs::write(
                &path,
                encode(&path, &config(&[("API_KEY", SECRET)])).unwrap(),
            )
            .unwrap();
            clear();
            crate::secrets::delete_backup_secret(&account(), backup_local::KEY_NAME).unwrap();
            forget_keys();
            assert_eq!(backup_local::writing_key(), Ok(None));
            assert_eq!(
                crate::secrets::backup_secret_status(&account(), backup_local::KEY_NAME),
                Ok(None)
            );
        });
    });
}

#[test]
fn the_orphan_sweep_spares_every_name_a_backup_file_uses() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        // No backups folder: nothing is swept.
        let called = std::cell::Cell::new(false);
        assert_eq!(
            sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, _| {
                called.set(true);
                1
            }),
            0
        );
        assert!(!called.get());
        let dir = data.join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        register("a", "API_KEY", SECRET);
        let path = dir.join("1-mcp.json");
        let first = encode(&path, &config(&[("API_KEY", SECRET)])).unwrap();
        std::fs::write(&path, &first).unwrap();
        let rewritten = encode(&path, &config(&[("API_KEY", SECRET), ("X", "1")])).unwrap();
        clear();
        std::fs::write(&path, &rewritten).unwrap();
        let old = envelope(&first).unwrap();
        let new = envelope(&rewritten).unwrap();
        let mut seen = None;
        sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |account, live| {
            seen = Some((account.to_string(), live.clone()));
            0
        });
        let (swept_account, live) = seen.unwrap();
        assert_eq!(swept_account, account());
        for name in [
            old.key.clone(),
            format!("{}-credential-0", old.key),
            new.key.clone(),
            format!("{}-credential-0", new.key),
        ] {
            assert!(live.contains(&name), "{name} must stay");
        }
        let entry = |name: &str, old: bool| (format!("{}::{name}", account()), old);
        let entries = [
            entry(&new.key, true),
            entry(&format!("{}-credential-0", old.key), true),
            entry("orphan-old", true),
            entry("orphan-young", false),
            entry(backup_local::KEY_NAME, true),
            entry("orphan-old::toolport-chunk::aaaa::0", true),
            ("client-backup-other-install::orphan-old".to_string(), true),
        ];
        assert_eq!(
            orphaned_backup_names(&account(), &live, &entries),
            vec!["orphan-old".to_string()]
        );
        // One damaged or unreadable backup file stops the sweep.
        std::fs::write(dir.join("2-mcp.json"), "{\"toolportBackupVer").unwrap();
        let called = std::cell::Cell::new(false);
        sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, _| {
            called.set(true);
            0
        });
        assert!(!called.get());
    });
}

/// A copy holding some other value under its name (an overwritten entry) is
/// never trusted: a re-encode that cannot recover the value stops.
#[test]
fn a_copy_that_fails_its_hash_counts_as_unreadable() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let dir = crate::registry::conduit_dir()
            .unwrap()
            .join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET)]);
        register("a", "API_KEY", SECRET);
        let encoded = encode(&path, &text).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        crate::secrets::set_backup_secret(
            &saved.account,
            &format!("{}-credential-0", saved.key),
            "sk-some-other-value-entirely",
        )
        .unwrap();
        let changed = text.replace("\"a\"", "\"renamed\"");
        let refused = encode_with(&path, &changed, None, Vec::new(), true);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("failed its integrity check")),
            "{refused:?}"
        );
        // Recoverable from the payload itself: the right value is used.
        let healed = encode_with(&path, &text, None, Vec::new(), true).unwrap();
        assert!(!healed.contains(SECRET));
        assert_eq!(decode(&healed).unwrap(), text);
        clear();
        reset_missing();
    });
}

/// Receipts in folders the client inventory does not list (an unknown
/// client, a forgotten `cursor@x` location) still name live entries: the
/// sweep spares them, and a damaged or newer wrapper anywhere stops it.
#[test]
fn the_orphan_sweep_reads_every_folder_under_backups() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        let mut keys = Vec::new();
        for folder in ["some-unknown-client", "cursor@x"] {
            let dir = data.join("backups").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("1-anything.json");
            register("a", "API_KEY", SECRET);
            let encoded = encode(&path, &config(&[("API_KEY", SECRET)])).unwrap();
            clear();
            std::fs::write(&path, &encoded).unwrap();
            keys.push(envelope(&encoded).unwrap().key);
        }
        let sweep = || {
            let mut seen = None;
            sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, live| {
                seen = Some(live.clone());
                0
            });
            seen
        };
        let live = sweep().expect("swept");
        for key in &keys {
            assert!(live.contains(key), "{key}");
            assert!(live.contains(&format!("{key}-credential-0")));
            let entries = [(format!("{}::{key}", account()), true)];
            assert!(orphaned_backup_names(&account(), &live, &entries).is_empty());
        }
        // A wrapper from a newer Toolport (or damaged): nothing is swept.
        let odd = data.join("backups/elsewhere");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::write(
            odd.join("x.json"),
            "{\"toolportBackupVersion\":9,\"key\":\"k\"}",
        )
        .unwrap();
        assert!(sweep().is_none());
        std::fs::write(odd.join("x.json"), "{\"toolportBackupVer").unwrap();
        assert!(sweep().is_none());
        std::fs::remove_file(odd.join("x.json")).unwrap();
        assert!(sweep().is_some());
    });
}

/// Linux and macOS: after the key is lost, a backup that falls back to
/// version 1 still lists the earlier version 2 records, so releasing it
/// removes them; records nothing names are swept, and once no backup needs
/// the old key a new one is made (the install is not kept on version 1).
#[test]
fn a_lost_key_never_leaks_records_or_pins_the_install_to_version_1() {
    v2(|f| {
        let text = config(&[("API_KEY", SECRET)]);
        let path = f.dir.join("1-mcp.json");
        register("a", "API_KEY", SECRET);
        std::fs::write(&path, encode(&path, &text).unwrap()).unwrap();
        let first = records();
        assert_eq!(first.len(), 2);
        f.keychain.items.borrow_mut().clear();
        forget_keys();
        // Rewritten at the same path with the key gone: version 1.
        let rewritten = encode(&path, &format!("{text} ")).unwrap();
        clear();
        std::fs::write(&path, &rewritten).unwrap();
        let saved = envelope(&rewritten).unwrap();
        assert_eq!(saved.toolport_backup_version, 1);
        assert!(!saved.local_generations.is_empty());
        let live = live_local_records().unwrap();
        assert!(first.iter().all(|name| live.contains(name)));
        // Releasing the version 1 file removes the version 2 records too.
        release(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(records().is_empty(), "{:?}", records());
        // An unnamed record is swept; it does not block a new key.
        let stray = crate::registry::conduit_dir()
            .unwrap()
            .join(backup_local::DIR_NAME)
            .join(format!("{}.rec", "b".repeat(64)));
        std::fs::write(&stray, "{}").unwrap();
        assert!(!backup_local::records_exist());
        assert_eq!(
            sweep_orphaned_local_records(std::time::Duration::from_secs(3600)),
            0
        );
        assert_eq!(sweep_orphaned_local_records(std::time::Duration::ZERO), 1);
        let creates = f.keychain.creates.get();
        register("a", "API_KEY", SECRET);
        let next = encode(&path, &text).unwrap();
        clear();
        assert_eq!(envelope(&next).unwrap().toolport_backup_version, 2);
        assert_eq!(f.keychain.creates.get(), creates + 1);
    });
}

/// An older envelope without value hashes keeps exact recovery after a new
/// value is redacted into it: the new value gets a copy beside the others.
#[test]
fn healing_a_legacy_envelope_keeps_its_exact_recovery() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let dir = crate::registry::conduit_dir()
            .unwrap()
            .join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        register("a", "API_KEY", SECRET);
        let mut value: serde_json::Value =
            serde_json::from_str(&encode(&path, &text).unwrap()).unwrap();
        clear();
        value.as_object_mut().unwrap().remove("valueHashes");
        std::fs::write(&path, wrapper_json(&value).unwrap()).unwrap();
        let saved = envelope(&std::fs::read_to_string(&path).unwrap()).unwrap();
        crate::secrets::delete_backup_secret(&saved.account, &saved.key).unwrap();
        register("a", "OTHER_TOKEN", LATER);
        protect_existing().unwrap();
        clear();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(LATER));
        let healed = envelope(&raw).unwrap();
        assert!(healed.value_hashes.is_empty(), "still a legacy envelope");
        assert_eq!(read_exact(&path, Path::new("/unused")).unwrap(), text);
        assert_eq!(read(&path).unwrap(), text);
        let values = recovery_values(&path).unwrap();
        assert_eq!(values.len(), 2);
        assert!(values.iter().all(|v| v.secret.is_some()), "both recover");
    });
}

/// A version 2 envelope healed while its key is away records an empty hash
/// for the new value; once the key is back the payload rebuilds exactly.
#[test]
fn healing_without_the_key_keeps_exact_recovery_for_when_it_returns() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        std::fs::write(
            &path,
            encode_backup(&path, &text, false, &f.source).unwrap(),
        )
        .unwrap();
        clear();
        let saved = envelope(&std::fs::read_to_string(&path).unwrap()).unwrap();
        backup_vault::delete_local(&saved.account, &saved.key).unwrap();
        let key = f.keychain.items.borrow_mut().pop().unwrap();
        forget_keys();
        register("a", "OTHER_TOKEN", LATER);
        protect_existing().unwrap();
        clear();
        let healed = envelope(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(healed.value_hashes.len(), 2);
        assert_eq!(healed.value_hashes[1], "");
        assert_eq!(healed.value_hashes[0], saved.value_hashes[0]);
        // The key is back and the server still holds the new value.
        f.keychain.items.borrow_mut().push(key);
        forget_keys();
        crate::secrets::set_secret("a", "OTHER_TOKEN", LATER).unwrap();
        assert_eq!(read_exact(&path, &f.source).unwrap(), text);
        // A wrong value for it fails the whole payload's hash.
        crate::secrets::set_secret("a", "OTHER_TOKEN", "sk-wrong-value-here").unwrap();
        assert!(read_exact(&path, &f.source).is_err());
    });
}

/// Foreign binary files (e.g. `.DS_Store`, `tax.zip`) and crash-truncated
/// `.conduit-tmp` files under `backups/` do not disable the orphan sweeps,
/// whereas any symlink under `backups/` aborts the sweep so live envelopes
/// behind a linked client folder are never deleted.
#[test]
fn sweep_ignores_binary_and_temp_files_but_aborts_on_links() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        let dir = data.join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-mcp.json");
        register("a", "API_KEY", SECRET);
        let encoded = encode(&path, &config(&[("API_KEY", SECRET)])).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let live_key = envelope(&encoded).unwrap().key;

        // Non-UTF-8 binary file and a truncated atomic_write temp file.
        std::fs::write(data.join("backups/.DS_Store"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        std::fs::write(
            dir.join("1-mcp.json.123.1.conduit-tmp"),
            "{\"toolportBackupVer",
        )
        .unwrap();
        let mut seen = None;
        sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, live| {
            seen = Some(live.clone());
            0
        });
        let live = seen.expect("binary and temp siblings must not disable sweep");
        assert!(live.contains(&live_key));

        #[cfg(unix)]
        {
            let linked_target = data.join("external-backups");
            std::fs::create_dir_all(&linked_target).unwrap();
            let link = data.join("backups/linked-client");
            std::os::unix::fs::symlink(&linked_target, &link).unwrap();
            let mut ran = false;
            sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, _| {
                ran = true;
                0
            });
            assert!(!ran, "a link under backups/ must abort the sweep");
            std::fs::remove_file(&link).unwrap();
        }
    });
}

/// A future local record version with a changed schema still reads as
/// Unavailable (never Corrupt), so downgrading never triggers redaction over it.
#[test]
fn future_record_with_different_schema_reads_as_unavailable() {
    v2(|f| {
        let dir = crate::registry::conduit_dir()
            .unwrap()
            .join(backup_local::DIR_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(backup_local::record_file(&account(), "future-key"));
        std::fs::write(&file, r#"{"toolportBackupRecord":9,"newField":"v9-shape"}"#).unwrap();
        assert_eq!(
            backup_local::status(&account(), "future-key"),
            Err(crate::secrets::BackupSecretError::Unavailable)
        );
        let _ = f;
    });
}

/// Replacing a long secret with a short one keeps the short-secret status note
/// even when the old long value is scrubbed right after.
#[test]
fn scrubbing_a_retired_long_secret_keeps_short_replacement_note() {
    let _data = crate::registry::DataDirTestEnv::new("short-replacement-note");
    crate::secret_redact::register("srv-short-note", "FLAG", "1");
    crate::secret_redact::scrub_value_now("srv-short-note", "FLAG", "long-retired-secret-value")
        .unwrap();
    let notes = crate::secret_redact::status_notes();
    assert!(
        notes
            .iter()
            .any(|note| note.contains("srv-short-note/FLAG")),
        "short replacement note was cleared by retired scrub: {notes:?}"
    );
    crate::secret_redact::forget_short_value("srv-short-note", "FLAG");
}

/// A prior credential copy that is gone (not only damaged) stops a rewrite
/// that cannot recover its value, so the value never reaches the fallback.
#[test]
fn a_missing_prior_copy_stops_the_rewrite() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        backup_vault::delete_local(&saved.account, &format!("{}-credential-0", saved.key)).unwrap();
        let changed = text
            .replace("\"a\"", "\"renamed\"")
            .replace("command", "cmd");
        for strict in [true, false] {
            let refused = encode_with(&path, &changed, Some(&f.source), Vec::new(), strict);
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.contains("the saved copy is missing")),
                "{refused:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
        // The marker still stands in place: nothing to leak.
        let marked = changed.replace(SECRET, &marker(&saved, 0));
        let kept = encode_with(&path, &marked, Some(&f.source), Vec::new(), false).unwrap();
        assert!(!kept.contains(SECRET));
        // The full payload spells the value out at its marker: recovered.
        let healed = encode_with(&path, &text, Some(&f.source), Vec::new(), true).unwrap();
        clear();
        assert!(!healed.contains(SECRET));
        assert_eq!(decode(&healed).unwrap(), text);
    });
}

/// A later import adding a credential to the same payload stages its copies
/// under new names: the published envelope keeps its own copies until the
/// new one lands, and a failed write removes only what it staged.
#[test]
fn rewriting_the_same_payload_never_overwrites_published_copies() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET), ("OTHER_TOKEN", LATER)]);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let old = envelope(&encoded).unwrap();
        let copy = format!("{}-credential-0", old.key);
        let before = records();
        // The replacement is built but never published (a crash, a failed
        // file write): the published envelope still reads exactly.
        register("a", "OTHER_TOKEN", LATER);
        let staged = encode_with(&path, &text, Some(&f.source), Vec::new(), true).unwrap();
        clear();
        let new = envelope(&staged).unwrap();
        assert_ne!(new.key, old.key);
        assert!(new.generations.iter().any(|(key, _)| key == &old.key));
        assert_eq!(
            backup_vault::status_local(&old.account, &copy)
                .unwrap()
                .as_deref(),
            Some(SECRET)
        );
        backup_vault::delete_local(&old.account, &old.key).unwrap();
        assert_eq!(decode(&encoded).unwrap(), text, "rebuilt from its copies");
        assert!(!missing());
        release_encoded(&path, &staged).unwrap();
        std::fs::remove_file(&path).unwrap();
        // A write that fails partway leaves the published copies and removes
        // only what it staged.
        register("a", "API_KEY", SECRET);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let old = envelope(&encoded).unwrap();
        let before_failure = records();
        assert_eq!(before_failure.len(), before.len());
        register("a", "OTHER_TOKEN", LATER);
        let payload: &'static str = Box::leak(format!("{}-r1", old.key).into_boxed_str());
        let failed = crate::secrets::tests::with_failed_write(payload, || {
            encode_with(&path, &text, Some(&f.source), Vec::new(), true)
        });
        clear();
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(records(), before_failure);
        assert_eq!(
            backup_vault::status_local(&old.account, &format!("{}-credential-0", old.key))
                .unwrap()
                .as_deref(),
            Some(SECRET)
        );
        // Published: the new envelope reads exactly, preserves path provenance,
        // and owns both generations.
        register("a", "OTHER_TOKEN", LATER);
        protect_existing().unwrap();
        clear();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(SECRET) && !raw.contains(LATER));
        let published = envelope(&raw).unwrap();
        assert!(published.key.ends_with("-r1"), "{}", published.key);
        assert_eq!(
            source_path(&path).unwrap().as_deref(),
            Some(f.source.to_string_lossy().as_ref())
        );
        assert_eq!(read_exact(&path, &f.source).unwrap(), text);
        assert_eq!(decode(&raw).unwrap(), text);
        // Tampering with the revision suffix still fails provenance.
        let mut tampered: serde_json::Value = serde_json::from_str(&raw).unwrap();
        tampered["key"] = serde_json::Value::String(format!("{}-r0", old.key));
        assert!(source_path_in(&path, &tampered.to_string()).is_err());
        release(&path).unwrap();
        assert!(records().is_empty(), "{:?}", records());
    });
}

/// A version 2 payload that fails its AEAD check is rebuilt exactly from its
/// copies, as a missing one is; a locked store still reads as missing values.
#[test]
fn a_corrupt_v2_payload_is_rebuilt_from_its_copies() {
    v2(|f| {
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let text = config(&[("API_KEY", SECRET)]);
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        let saved = envelope(&encoded).unwrap();
        let record = backup_local::record_path_for_test(&saved.account, &saved.key);
        let mut sealed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        let engine = base64::engine::general_purpose::STANDARD;
        let mut bytes =
            base64::Engine::decode(&engine, sealed["ciphertext"].as_str().unwrap()).unwrap();
        bytes[0] ^= 1;
        sealed["ciphertext"] = base64::Engine::encode(&engine, bytes).into();
        std::fs::write(&record, sealed.to_string()).unwrap();
        assert_eq!(
            backup_vault::status_local(&saved.account, &saved.key),
            Err(crate::secrets::BackupSecretError::Corrupt)
        );
        reset_missing();
        assert_eq!(decode(&encoded).unwrap(), text);
        assert!(!missing());
        assert_eq!(read(&path).unwrap(), text);
        // Locked: fail closed to the template, never a guess.
        forget_keys();
        f.keychain
            .state
            .set(Some(crate::secrets::BackupSecretError::Locked));
        reset_missing();
        let template = decode(&encoded).unwrap();
        assert!(missing());
        assert!(!template.contains(SECRET));
        f.keychain.state.set(None);
        reset_missing();
    });
}

/// A new credential inside a bare YAML scalar cannot be redacted, so the
/// no-op skip must not hide it: the rewrite refuses it instead.
#[test]
fn a_credential_inside_a_bare_yaml_scalar_is_never_skipped() {
    v2(|f| {
        let text = format!(
            "mcpServers:\n  a:\n    command: a\n    env:\n      API_KEY: {SECRET}\n    label: prefix-{LATER}-suffix\n"
        );
        register("a", "API_KEY", SECRET);
        let path = f.dir.join("1-mcp.json");
        let encoded = encode_backup(&path, &text, false, &f.source).unwrap();
        clear();
        std::fs::write(&path, &encoded).unwrap();
        assert!(!encoded.contains(SECRET) && encoded.contains(LATER));
        assert!(!appears(&envelope(&encoded).unwrap().fallback, LATER));
        register("a", "OTHER_TOKEN", LATER);
        let refused = protect_existing();
        clear();
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("Could not protect every credential occurrence")),
            "{refused:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
        // The same with the payload gone: the in-place redaction refuses too.
        let saved = envelope(&encoded).unwrap();
        backup_vault::delete_local(&saved.account, &saved.key).unwrap();
        register("a", "OTHER_TOKEN", LATER);
        let refused = protect_existing();
        clear();
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);
    });
}

/// Sweeps read files under `backups/` with a bound, skip foreign binaries,
/// and stop on a damaged (non-text) or oversized file that may be a receipt.
#[test]
fn sweep_reads_are_bounded_and_damaged_receipts_stop_them() {
    crate::secrets::tests::with_isolated_vault(|| {
        clear();
        reset_missing();
        let data = crate::registry::conduit_dir().unwrap();
        let dir = data.join("backups/cursor");
        std::fs::create_dir_all(&dir).unwrap();
        register("a", "API_KEY", SECRET);
        let path = dir.join("1-mcp.json");
        std::fs::write(
            &path,
            encode(&path, &config(&[("API_KEY", SECRET)])).unwrap(),
        )
        .unwrap();
        clear();
        let swept = || {
            let mut ran = false;
            sweep_orphaned_keychain_backups(std::time::Duration::from_secs(1), |_, _| {
                ran = true;
                0
            });
            ran
        };
        let foreign = data.join("backups/foreign.bin");
        for bytes in [
            &b"\0\0\0\x01Bud1\xff\xfe"[..],
            b"\x89PNG\r\n\x1a\n\xff\x00",
            &[0xff, 0xfe, 0x00, 0x80, 0x7b],
        ] {
            std::fs::write(&foreign, bytes).unwrap();
            assert_eq!(receipt_text(&foreign), Ok(None));
            assert!(swept(), "{bytes:?} is not a receipt");
        }
        // A receipt with one damaged byte: not text, but plainly Toolport's.
        let mut damaged = std::fs::read(&path).unwrap();
        let at = damaged.len() / 2;
        damaged[at] = 0xff;
        std::fs::write(&foreign, &damaged).unwrap();
        assert!(receipt_text(&foreign).is_err());
        assert!(!swept(), "a damaged receipt stops the sweep");
        let mut marked = b"\xff\xfe garbage ".to_vec();
        marked.extend_from_slice(b"\"toolportBackupVersion\":2");
        std::fs::write(&foreign, &marked).unwrap();
        assert!(receipt_text(&foreign).is_err());
        std::fs::remove_file(&foreign).unwrap();
        assert!(swept());
        // Larger than the bound: a receipt-like file stops the sweep, other
        // text is skipped, and neither is read in full.
        let big = data.join("backups/big.json");
        std::fs::write(&big, std::fs::read(&path).unwrap()).unwrap();
        assert!(receipt_text_within(&big, 16).is_err());
        std::fs::write(&big, "just some large plain notes, not JSON at all").unwrap();
        assert_eq!(receipt_text_within(&big, 16), Ok(None));
        std::fs::remove_file(&big).unwrap();
    });
}
