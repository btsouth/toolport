//! The local backup vault (envelope version 2): client backup payloads and
//! their credential copies, one AEAD-sealed file per record under
//! `<data>/backup-vault/`, so backups never fill an OS keychain (#1450).
//!
//! Only client backups live here. Server and OAuth secrets stay where every
//! running gateway reads them. With `TOOLPORT_SECRET_KEY` set the headless
//! `secrets.enc` keeps holding backups as before, and this vault is unused.
//!
//! The one root key is random and never written in the clear:
//! - Windows: wrapped with DPAPI (current user) in `<data>/backup-vault-key.dpapi`,
//!   written once with `create_new`, plus a `.bak` copy. It uses no Credential
//!   Manager slot, so it works with a full Credential Manager.
//! - Linux and macOS: one base64 line in the OS keychain under this install's
//!   `client-backup-<install hash>` account, which a single-install purge
//!   removes with the rest of the install's backups.
//!
//! Each record names the key it was sealed with (`keyId`) and binds its
//! version, account, key name and key id as associated data, so a record
//! cannot be moved to another name, and a lost or different key reads as
//! missing: nothing is overwritten or deleted because of it.
use crate::secrets::BackupSecretError as State;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(crate) type Key = [u8; 32];

/// The keychain item name of the root key (Linux, macOS).
pub(crate) const KEY_NAME: &str = "__backup_vault_key_v2__";
/// The records folder, in the data folder.
pub(crate) const DIR_NAME: &str = "backup-vault";
/// The DPAPI-wrapped root key file (Windows), in the data folder.
pub(crate) const KEY_FILE: &str = "backup-vault-key.dpapi";
const KEY_FILE_PREFIX: &str = "toolport-backup-key-v2:";
const RECORD_VERSION: u64 = 2;
const NONCE_LEN: usize = 24;

/// Short public fingerprint of a root key. Never reveals the key.
pub(crate) fn key_id(key: &Key) -> String {
    let digest = Sha256::new()
        .chain_update(b"toolport-backup-vault-key-id-v2\0")
        .chain_update(key)
        .finalize();
    hex(&digest[..16])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Keyed HMAC-SHA256 of `text` under `key`, as hex. Version 2 envelopes keep
/// these instead of plain SHA-256, so a short secret cannot be guessed offline
/// from a backup file.
pub(crate) fn mac_with(key: &Key, text: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(b"toolport-backup-v2-mac\0");
    mac.update(text.as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn aad(account: &str, key: &str, key_id: &str) -> Vec<u8> {
    format!("toolport-backup-record\0v{RECORD_VERSION}\0{account}\0{key}\0{key_id}").into_bytes()
}

/// Where the root key lives. Production picks one per OS; tests use fakes.
pub(crate) trait KeyProvider {
    /// Every readable root key, never creating one. `prompt`: this may ask to
    /// unlock the store. `Ok(empty)`: no key was found (or every copy is lost).
    fn load(&self, prompt: bool) -> Result<Vec<Key>, State>;
    /// Called under the creation lock after `load` found no key. `Ok(None)`:
    /// creating one now could replace a key that existing records need, so the
    /// caller keeps backups where they were stored before.
    fn create(&self, records_exist: bool, prompt: bool) -> Result<Option<Key>, State>;
    /// Under the creation lock with a key loaded: restore a missing copy.
    fn repair(&self) {}
}

// ── Keychain root key (Linux, macOS) ──────────────────────────────────────

#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) struct Keychain;

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn parse_key_line(value: &str) -> Option<Key> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()?;
    raw.try_into().ok()
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn install_account() -> Result<String, State> {
    crate::registry::conduit_dir()
        .map(|dir| super::backup_storage::install_account(&dir))
        .ok_or(State::Unavailable)
}

impl KeyProvider for Keychain {
    fn load(&self, prompt: bool) -> Result<Vec<Key>, State> {
        let account = install_account()?;
        let values = match crate::secrets::backup_key_candidates(&account, KEY_NAME) {
            Ok(values) => values,
            // Startup and listings never ask; a user's Connect may.
            Err(State::Locked) if prompt => {
                match crate::secrets::backup_key_read_prompting(&account, KEY_NAME) {
                    Ok(value) => value.into_iter().collect(),
                    Err(_) => return Err(State::Locked),
                }
            }
            Err(state) => return Err(state),
        };
        Ok(values.iter().filter_map(|v| parse_key_line(v)).collect())
    }

    fn create(&self, records_exist: bool, prompt: bool) -> Result<Option<Key>, State> {
        // An empty answer from a wrong or reset keyring session must never
        // replace the key existing records were sealed with.
        if records_exist {
            return Ok(None);
        }
        if !prompt && crate::secrets::write_would_ask() {
            return Err(State::Locked);
        }
        let key = random_key()?;
        // 44 characters, one line: safe in an unencrypted keyring file.
        let line = base64::engine::general_purpose::STANDARD.encode(key);
        crate::secrets::set_backup_secret(&install_account()?, KEY_NAME, &line).map_err(
            |error| {
                if super::backup_vault::is_locked_error(&error) {
                    State::Locked
                } else {
                    State::Unavailable
                }
            },
        )?;
        Ok(Some(key))
    }
}

fn random_key() -> Result<Key, State> {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key).map_err(|_| State::Unavailable)?;
    Ok(key)
}

// ── Wrapped key file (Windows DPAPI) ──────────────────────────────────────

/// Why a wrapped key could not be opened.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unwrap {
    /// It never will be (a password reset, a blob from another machine).
    Permanent,
    /// It may later (no logon session over SSH, the domain controller is
    /// unreachable, anything unknown).
    Transient,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) trait Wrapper {
    fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State>;
    fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap>;
}

/// The root key in a wrapped file in `dir`, with a `.bak` copy. A file is only
/// ever created new; a lost key's files are moved aside, never overwritten.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) struct WrappedFile<W> {
    pub wrapper: W,
    pub dir: PathBuf,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
enum FileRead {
    Absent,
    Damaged,
    Failed,
    Blob(String, Vec<u8>),
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl<W: Wrapper> WrappedFile<W> {
    fn primary(&self) -> PathBuf {
        self.dir.join(KEY_FILE)
    }
    fn backup(&self) -> PathBuf {
        self.dir.join(format!("{KEY_FILE}.bak"))
    }
    fn read(path: &Path) -> FileRead {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileRead::Absent,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return FileRead::Damaged,
            Err(_) => return FileRead::Failed,
        };
        match text
            .trim()
            .strip_prefix(KEY_FILE_PREFIX)
            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
        {
            Some(blob) if !blob.is_empty() => FileRead::Blob(text, blob),
            _ => FileRead::Damaged,
        }
    }
    fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all());
        if written.is_err() {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
        written
    }
    fn set_aside(path: &Path) -> Result<(), State> {
        if !path.exists() {
            return Ok(());
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        std::fs::rename(path, path.with_file_name(format!("{name}.lost-{stamp}")))
            .map_err(|_| State::Unavailable)
    }
}

impl<W: Wrapper> KeyProvider for WrappedFile<W> {
    fn load(&self, _prompt: bool) -> Result<Vec<Key>, State> {
        let mut keys = Vec::new();
        let mut transient = false;
        let mut seen = Vec::new();
        for path in [self.primary(), self.backup()] {
            match Self::read(&path) {
                FileRead::Absent | FileRead::Damaged => {}
                FileRead::Failed => transient = true,
                FileRead::Blob(text, blob) => {
                    if seen.contains(&text) {
                        continue;
                    }
                    seen.push(text);
                    match self.wrapper.unwrap(&blob) {
                        Ok(raw) => {
                            if let Ok(key) = Key::try_from(raw.as_slice()) {
                                if !keys.contains(&key) {
                                    keys.push(key);
                                }
                            }
                        }
                        Err(Unwrap::Permanent) => {}
                        Err(Unwrap::Transient) => transient = true,
                    }
                }
            }
        }
        if keys.is_empty() && transient {
            // Maybe later: never treated as lost, so never replaced.
            return Err(State::Unavailable);
        }
        Ok(keys)
    }

    fn create(&self, _records_exist: bool, _prompt: bool) -> Result<Option<Key>, State> {
        // Whatever is still here could not be opened, permanently. Keep it (a
        // restored profile may open it again) and start a new key beside it,
        // so new backups and connects keep working. Old records keep naming
        // the old key and read as missing; nothing deletes them.
        Self::set_aside(&self.primary())?;
        Self::set_aside(&self.backup())?;
        let key = random_key()?;
        let blob = self.wrapper.wrap(&key)?;
        let text = format!(
            "{KEY_FILE_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(blob)
        );
        Self::write_new(&self.primary(), &text).map_err(|_| State::Unavailable)?;
        if let Err(error) = Self::write_new(&self.backup(), &text) {
            eprintln!("toolport: backup vault key copy not written: {error}");
        }
        Ok(Some(key))
    }

    fn repair(&self) {
        let (primary, backup) = (Self::read(&self.primary()), Self::read(&self.backup()));
        let good = |read: &FileRead| match read {
            FileRead::Blob(text, blob) => self
                .wrapper
                .unwrap(blob)
                .ok()
                .filter(|raw| raw.len() == 32)
                .map(|_| text.clone()),
            _ => None,
        };
        match (&primary, &backup) {
            (FileRead::Absent, _) => {
                if let Some(text) = good(&backup) {
                    let _ = Self::write_new(&self.primary(), &text);
                }
            }
            (_, FileRead::Absent) => {
                if let Some(text) = good(&primary) {
                    let _ = Self::write_new(&self.backup(), &text);
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) struct Dpapi;

#[cfg(target_os = "windows")]
impl Dpapi {
    const ENTROPY: &'static [u8] = b"toolport-backup-vault-key-v2";

    /// Permanent: the data can never be opened by this user here.
    pub(crate) fn classify(code: u32) -> Unwrap {
        match code {
            // ERROR_INVALID_DATA, NTE_BAD_KEY_STATE (password reset, roamed blob).
            13 | 0x8009_000B => Unwrap::Permanent,
            // ERROR_NO_SUCH_LOGON_SESSION (SSH, S4U), a DC that cannot be
            // reached, and anything unknown may work later.
            _ => Unwrap::Transient,
        }
    }

    fn call(input: &[u8], protect: bool) -> Result<Vec<u8>, u32> {
        use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
        use windows_sys::Win32::Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };
        let data = CRYPT_INTEGER_BLOB {
            cbData: input.len() as u32,
            pbData: input.as_ptr() as *mut u8,
        };
        let entropy = CRYPT_INTEGER_BLOB {
            cbData: Self::ENTROPY.len() as u32,
            pbData: Self::ENTROPY.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let description: Vec<u16> = "Toolport backup vault key"
            .encode_utf16()
            .chain([0])
            .collect();
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &data,
                    description.as_ptr(),
                    &entropy,
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &data,
                    std::ptr::null_mut(),
                    &entropy,
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            }
        };
        if ok == 0 {
            return Err(unsafe { GetLastError() });
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        unsafe { LocalFree(out.pbData.cast()) };
        Ok(bytes)
    }
}

#[cfg(target_os = "windows")]
impl Wrapper for Dpapi {
    fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State> {
        Self::call(key, true).map_err(|_| State::Unavailable)
    }
    fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap> {
        Self::call(blob, false).map_err(Self::classify)
    }
}

// ── Provider selection and key cache ──────────────────────────────────────

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    pub(crate) struct Override {
        pub provider: Rc<dyn KeyProvider>,
        pub cache: RefCell<Vec<Key>>,
    }
    thread_local! {
        pub(super) static OVERRIDE: RefCell<Option<Rc<Override>>> = const { RefCell::new(None) };
    }

    /// Runs `test` with the local vault active over `provider`, whatever
    /// `TOOLPORT_SECRET_KEY` says (the isolated test vault sets it).
    pub(crate) fn with_provider<T>(provider: Rc<dyn KeyProvider>, test: impl FnOnce() -> T) -> T {
        struct Reset(Option<Rc<Override>>);
        impl Drop for Reset {
            fn drop(&mut self) {
                OVERRIDE.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let previous = OVERRIDE.with(|slot| {
            slot.borrow_mut().replace(Rc::new(Override {
                provider,
                cache: RefCell::new(Vec::new()),
            }))
        });
        let _reset = Reset(previous);
        test()
    }

    /// Forget this thread's cached keys, as a new process would.
    pub(crate) fn forget_keys() {
        OVERRIDE.with(|slot| {
            if let Some(found) = slot.borrow().as_ref() {
                found.cache.borrow_mut().clear();
            }
        });
    }

    /// A keychain stand-in: items (duplicates allowed), an injected state and
    /// a count of every load and create.
    #[derive(Default)]
    pub(crate) struct FakeKeychain {
        pub items: RefCell<Vec<Key>>,
        pub state: std::cell::Cell<Option<State>>,
        pub prompt_unlocks: std::cell::Cell<bool>,
        pub loads: std::cell::Cell<usize>,
        pub prompted_loads: std::cell::Cell<usize>,
        pub creates: std::cell::Cell<usize>,
    }

    impl KeyProvider for FakeKeychain {
        fn load(&self, prompt: bool) -> Result<Vec<Key>, State> {
            self.loads.set(self.loads.get() + 1);
            if prompt {
                self.prompted_loads.set(self.prompted_loads.get() + 1);
            }
            match self.state.get() {
                Some(State::Locked) if prompt && self.prompt_unlocks.get() => {
                    self.state.set(None);
                }
                Some(state) => return Err(state),
                None => {}
            }
            Ok(self.items.borrow().clone())
        }
        fn create(&self, records_exist: bool, prompt: bool) -> Result<Option<Key>, State> {
            if records_exist {
                return Ok(None);
            }
            if self.state.get() == Some(State::Locked) && !prompt {
                return Err(State::Locked);
            }
            self.creates.set(self.creates.get() + 1);
            let key = random_key()?;
            self.items.borrow_mut().push(key);
            Ok(Some(key))
        }
    }

    /// A DPAPI stand-in: XOR with a per-user byte, answers scripted failures.
    pub(crate) struct FakeDpapi {
        pub user: u8,
        pub fail: Rc<std::cell::Cell<Option<Unwrap>>>,
    }

    impl Wrapper for FakeDpapi {
        fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State> {
            let mut blob = b"dpapi".to_vec();
            blob.extend(key.iter().map(|byte| byte ^ self.user));
            Ok(blob)
        }
        fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap> {
            if let Some(failure) = self.fail.get() {
                return Err(failure);
            }
            let body = blob.strip_prefix(b"dpapi").ok_or(Unwrap::Permanent)?;
            Ok(body.iter().map(|byte| byte ^ self.user).collect())
        }
    }
}

/// Whether client backups go to this vault: always, except with the headless
/// `TOOLPORT_SECRET_KEY` file vault. Tests opt in with
/// [`testing::with_provider`] and never touch a real keychain otherwise.
pub(crate) fn active() -> bool {
    #[cfg(test)]
    {
        testing::OVERRIDE.with(|slot| slot.borrow().is_some())
    }
    #[cfg(not(test))]
    {
        !crate::secrets::file_vault_active()
    }
}

#[cfg(not(test))]
fn production_provider() -> Result<Box<dyn KeyProvider>, State> {
    #[cfg(target_os = "windows")]
    {
        let dir = crate::registry::conduit_dir().ok_or(State::Unavailable)?;
        Ok(Box::new(WrappedFile {
            wrapper: Dpapi,
            dir,
        }))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(Box::new(Keychain))
    }
}

fn using_provider<T>(f: impl FnOnce(&dyn KeyProvider) -> Result<T, State>) -> Result<T, State> {
    #[cfg(test)]
    {
        let found = testing::OVERRIDE.with(|slot| slot.borrow().clone());
        match found {
            Some(found) => f(&*found.provider),
            None => Err(State::Unavailable),
        }
    }
    #[cfg(not(test))]
    {
        f(&*production_provider()?)
    }
}

#[cfg(not(test))]
static CACHE: std::sync::Mutex<Vec<(PathBuf, Vec<Key>)>> = std::sync::Mutex::new(Vec::new());

fn cached() -> Vec<Key> {
    #[cfg(test)]
    {
        testing::OVERRIDE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|found| found.cache.borrow().clone())
                .unwrap_or_default()
        })
    }
    #[cfg(not(test))]
    {
        let Some(dir) = crate::registry::conduit_dir() else {
            return Vec::new();
        };
        CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(at, _)| *at == dir)
            .map(|(_, keys)| keys.clone())
            .unwrap_or_default()
    }
}

fn remember(keys: &[Key]) {
    let merge = |into: &mut Vec<Key>| {
        for key in keys {
            if !into.contains(key) {
                into.push(*key);
            }
        }
    };
    #[cfg(test)]
    testing::OVERRIDE.with(|slot| {
        if let Some(found) = slot.borrow().as_ref() {
            merge(&mut found.cache.borrow_mut());
        }
    });
    #[cfg(not(test))]
    {
        let Some(dir) = crate::registry::conduit_dir() else {
            return;
        };
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.iter_mut().find(|(at, _)| *at == dir) {
            Some((_, found)) => merge(found),
            None => {
                let mut fresh = Vec::new();
                merge(&mut fresh);
                cache.push((dir, fresh));
            }
        }
    }
}

/// A user's action may ask to unlock the store; background work never does.
fn may_prompt() -> bool {
    !super::backup_vault::is_noninteractive() && !crate::secrets::prompts_blocked()
}

/// The key a record or envelope names. `Ok(None)`: no such key here (lost, or
/// another key), which reads as missing.
fn key_for(id: &str) -> Result<Option<Key>, State> {
    if let Some(key) = cached().into_iter().find(|key| key_id(key) == id) {
        return Ok(Some(key));
    }
    // Duplicate keychain items: every readable candidate is tried.
    let keys = using_provider(|provider| provider.load(may_prompt()))?;
    remember(&keys);
    Ok(keys.into_iter().find(|key| key_id(key) == id))
}

fn data_dir() -> Result<PathBuf, State> {
    crate::registry::conduit_dir().ok_or(State::Unavailable)
}

fn records_dir() -> Result<PathBuf, State> {
    Ok(data_dir()?.join(DIR_NAME))
}

/// Any record on disk. Unknown counts as yes, so a key is never replaced on
/// a guess.
pub(crate) fn records_exist() -> bool {
    let Ok(dir) = records_dir() else {
        return true;
    };
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .any(|entry| entry.file_name().to_str().is_some_and(record_file_name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// `<64 hex>.rec`, the only files this vault writes (besides `atomic_write`
/// temporaries).
pub(crate) fn record_file_name(name: &str) -> bool {
    name.strip_suffix(".rec")
        .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn record_path(account: &str, key: &str) -> Result<PathBuf, State> {
    let name = crate::registry::sha256_hex(&format!("{account}\0{key}"));
    Ok(records_dir()?.join(format!("{name}.rec")))
}

fn locked_message(state: State) -> String {
    match state {
        State::Locked => super::backup_vault::locked_error(),
        other => {
            format!("The backup vault key is unavailable ({other:?}). Client config unchanged.")
        }
    }
}

/// The key new records are sealed with, creating it on first use. `Ok(None)`:
/// no key can be created without risking records sealed earlier (Linux and
/// macOS only), so the caller stores this backup the version 1 way.
pub(crate) fn writing_key() -> Result<Option<String>, String> {
    if let Some(key) = cached().first() {
        return Ok(Some(key_id(key)));
    }
    let dir = data_dir().map_err(locked_message)?;
    // Fail closed: two processes must never each create a key.
    let _lock = crate::registry::lock_at(&dir.join("backup-vault-key")).map_err(|e| {
        format!("Could not lock the backup vault key: {e}. Client config unchanged.")
    })?;
    let prompt = may_prompt();
    let keys = using_provider(|provider| provider.load(prompt)).map_err(locked_message)?;
    if let Some(first) = keys.first() {
        let _ = using_provider(|provider| {
            provider.repair();
            Ok(())
        });
        remember(&keys);
        return Ok(Some(key_id(first)));
    }
    let records = records_exist();
    let Some(created) =
        using_provider(|provider| provider.create(records, prompt)).map_err(locked_message)?
    else {
        return Ok(None);
    };
    // Read back through the store before the first seal.
    let back = using_provider(|provider| provider.load(prompt)).map_err(locked_message)?;
    if !back.contains(&created) {
        return Err(
            "Could not verify the new backup vault key. Client config unchanged.".to_string(),
        );
    }
    remember(&[created]);
    remember(&back);
    Ok(Some(key_id(&created)))
}

/// Whether sealing now could need an unlock prompt: false once the key is
/// cached, and otherwise only when the backup vault key itself is locked (or
/// must be created in a store that would ask), never for an unrelated locked
/// item.
pub(crate) fn would_prompt() -> bool {
    if !cached().is_empty() {
        return false;
    }
    match using_provider(|provider| provider.load(false)) {
        Ok(keys) if !keys.is_empty() => {
            remember(&keys);
            false
        }
        // A key must be created: DPAPI never asks; a test fake never does.
        Ok(_) => {
            !cfg!(test) && cfg!(not(target_os = "windows")) && crate::secrets::write_would_ask()
        }
        Err(state) => state == State::Locked,
    }
}

/// HMAC under the key `id` names. `Ok(None)`: that key is not here.
pub(crate) fn mac(id: &str, text: &str) -> Result<Option<String>, State> {
    Ok(key_for(id)?.map(|key| mac_with(&key, text)))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    toolport_backup_record: u64,
    key_id: String,
    nonce: String,
    ciphertext: String,
}

/// One record's value. `Ok(None)`: absent, or sealed with a key that is not
/// here (missing; the record is kept). Never asks unless a user's action does.
pub(crate) fn status(account: &str, key: &str) -> Result<Option<String>, State> {
    let path = record_path(account, key)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(State::Corrupt),
        Err(_) => return Err(State::Unavailable),
    };
    let record: Record = serde_json::from_str(&text).map_err(|_| State::Corrupt)?;
    if record.toolport_backup_record != RECORD_VERSION {
        return Err(State::Corrupt);
    }
    let Some(root) = key_for(&record.key_id)? else {
        return Ok(None);
    };
    let engine = base64::engine::general_purpose::STANDARD;
    let nonce = engine.decode(&record.nonce).map_err(|_| State::Corrupt)?;
    let sealed = engine
        .decode(&record.ciphertext)
        .map_err(|_| State::Corrupt)?;
    if nonce.len() != NONCE_LEN {
        return Err(State::Corrupt);
    }
    let cipher = XChaCha20Poly1305::new_from_slice(&root).map_err(|_| State::Corrupt)?;
    let plain = cipher
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &sealed,
                aad: &aad(account, key, &record.key_id),
            },
        )
        .map_err(|_| State::Corrupt)?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| State::Corrupt)
}

/// Seal `value` as the record `account`/`key` under the key `id`.
pub(crate) fn seal(id: &str, account: &str, key: &str, value: &str) -> Result<(), String> {
    #[cfg(test)]
    if crate::secrets::tests::write_is_injected_failure(key) {
        return Err("injected secret persistence failure".into());
    }
    let root = key_for(id)
        .map_err(locked_message)?
        .ok_or_else(|| locked_message(State::Missing))?;
    let dir = records_dir().map_err(locked_message)?;
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let cipher = XChaCha20Poly1305::new_from_slice(&root).map_err(|e| e.to_string())?;
    let sealed = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: value.as_bytes(),
                aad: &aad(account, key, id),
            },
        )
        .map_err(|_| "Could not seal the client backup. Client config unchanged.".to_string())?;
    let engine = base64::engine::general_purpose::STANDARD;
    let record = serde_json::to_string(&Record {
        toolport_backup_record: RECORD_VERSION,
        key_id: id.to_string(),
        nonce: engine.encode(nonce),
        ciphertext: engine.encode(sealed),
    })
    .map_err(|e| e.to_string())?;
    // Fail closed: never write a record without the vault lock.
    let _lock = crate::registry::lock_at(&dir)
        .map_err(|e| format!("Could not lock the backup vault: {e}. Client config unchanged."))?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    crate::registry::atomic_write(&record_path(account, key).map_err(locked_message)?, &record)
}

/// Remove one record. Needs no key, so a Discard works with the keyring locked.
pub(crate) fn delete(account: &str, key: &str) -> Result<(), State> {
    let path = record_path(account, key)?;
    let dir = records_dir()?;
    let _lock = crate::registry::lock_at(&dir).map_err(|_| State::Unavailable)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(State::Unavailable),
    }
}

#[cfg(test)]
pub(crate) fn record_path_for_test(account: &str, key: &str) -> PathBuf {
    record_path(account, key).unwrap()
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::rc::Rc;

    fn isolated(test: impl FnOnce(Rc<FakeKeychain>)) {
        crate::secrets::tests::with_isolated_vault(|| {
            let keychain = Rc::new(FakeKeychain::default());
            with_provider(keychain.clone(), || test(keychain));
        });
    }

    #[test]
    fn a_record_round_trips_and_is_bound_to_its_account_and_key() {
        isolated(|keychain| {
            let id = writing_key().unwrap().unwrap();
            assert_eq!(keychain.creates.get(), 1);
            seal(&id, "client-backup-a", "k1", "secret payload").unwrap();
            assert_eq!(
                status("client-backup-a", "k1").unwrap().as_deref(),
                Some("secret payload")
            );
            let raw =
                std::fs::read_to_string(record_path_for_test("client-backup-a", "k1")).unwrap();
            assert!(!raw.contains("secret payload"));
            // Moved to another name: the associated data no longer matches.
            let other = record_path_for_test("client-backup-b", "k1");
            std::fs::write(&other, &raw).unwrap();
            assert_eq!(status("client-backup-b", "k1"), Err(State::Corrupt));
            let renamed = record_path_for_test("client-backup-a", "k2");
            std::fs::write(&renamed, &raw).unwrap();
            assert_eq!(status("client-backup-a", "k2"), Err(State::Corrupt));
            // Tampering with one record touches only that record.
            let mut record: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let ct = record["ciphertext"].as_str().unwrap().to_string();
            let mut bytes = base64::engine::general_purpose::STANDARD
                .decode(ct)
                .unwrap();
            bytes[0] ^= 1;
            record["ciphertext"] = base64::engine::general_purpose::STANDARD
                .encode(bytes)
                .into();
            seal(&id, "client-backup-a", "k3", "kept").unwrap();
            std::fs::write(
                record_path_for_test("client-backup-a", "k1"),
                record.to_string(),
            )
            .unwrap();
            assert_eq!(status("client-backup-a", "k1"), Err(State::Corrupt));
            assert_eq!(
                status("client-backup-a", "k3").unwrap().as_deref(),
                Some("kept")
            );
            // A forged key id in the header fails the associated data too.
            let mut forged: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(record_path_for_test("client-backup-a", "k3")).unwrap(),
            )
            .unwrap();
            forged["toolportBackupRecord"] = 3.into();
            std::fs::write(
                record_path_for_test("client-backup-a", "k3"),
                forged.to_string(),
            )
            .unwrap();
            assert_eq!(status("client-backup-a", "k3"), Err(State::Corrupt));
        });
    }

    #[test]
    fn a_record_under_another_key_reads_missing_and_is_kept() {
        isolated(|keychain| {
            let id = writing_key().unwrap().unwrap();
            seal(&id, "client-backup-a", "k", "value").unwrap();
            // The keyring answers with no key (reset, wrong session).
            keychain.items.borrow_mut().clear();
            forget_keys();
            assert_eq!(status("client-backup-a", "k"), Ok(None));
            assert!(record_path_for_test("client-backup-a", "k").exists());
            // Records exist, so no new key replaces the old one.
            assert_eq!(writing_key(), Ok(None));
            assert_eq!(keychain.creates.get(), 1);
            assert!(record_path_for_test("client-backup-a", "k").exists());
        });
    }

    #[test]
    fn duplicate_keychain_items_are_each_tried_by_key_id() {
        isolated(|keychain| {
            let id = writing_key().unwrap().unwrap();
            seal(&id, "client-backup-a", "first", "one").unwrap();
            // A second item appears (another keyring, a race elsewhere) and
            // a record is sealed with it.
            let second = random_key().unwrap();
            keychain.items.borrow_mut().insert(0, second);
            forget_keys();
            remember(&[second]);
            seal(&key_id(&second), "client-backup-a", "second", "two").unwrap();
            forget_keys();
            assert_eq!(
                status("client-backup-a", "first").unwrap().as_deref(),
                Some("one")
            );
            assert_eq!(
                status("client-backup-a", "second").unwrap().as_deref(),
                Some("two")
            );
        });
    }

    #[test]
    fn a_locked_key_defers_background_work_and_a_user_action_prompts_once() {
        isolated(|keychain| {
            writing_key().unwrap();
            forget_keys();
            keychain.prompted_loads.set(0);
            keychain.state.set(Some(State::Locked));
            keychain.prompt_unlocks.set(true);
            super::super::backup_vault::noninteractive(|| {
                assert!(would_prompt());
                assert!(super::super::backup_vault::is_locked_error(
                    &writing_key().unwrap_err()
                ));
            });
            assert_eq!(keychain.prompted_loads.get(), 0);
            // A user's Connect asks once; the key is then cached.
            let id = super::super::backup_vault::interactive(|| writing_key().unwrap().unwrap());
            assert_eq!(keychain.prompted_loads.get(), 1);
            keychain.state.set(Some(State::Locked));
            super::super::backup_vault::noninteractive(|| {
                assert!(!would_prompt());
                seal(&id, "client-backup-a", "k", "v").unwrap();
                assert_eq!(
                    status("client-backup-a", "k").unwrap().as_deref(),
                    Some("v")
                );
            });
            assert_eq!(keychain.prompted_loads.get(), 1);
            // Deleting needs no key at all.
            forget_keys();
            super::super::backup_vault::noninteractive(|| {
                assert_eq!(status("client-backup-a", "k"), Err(State::Locked));
                delete("client-backup-a", "k").unwrap();
            });
            assert!(!record_path_for_test("client-backup-a", "k").exists());
        });
    }

    #[test]
    fn writes_fail_closed_without_the_vault_lock() {
        isolated(|keychain| {
            let id = writing_key().unwrap().unwrap();
            let key = keychain.items.borrow()[0];
            let dir = crate::registry::conduit_dir().unwrap().join(DIR_NAME);
            let held = crate::registry::lock_at(&dir).unwrap();
            let refused = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        crate::registry::try_locks_once_on_this_thread();
                        let fake = Rc::new(FakeKeychain::default());
                        fake.items.borrow_mut().push(key);
                        with_provider(fake, || seal(&id, "client-backup-a", "k", "v"))
                    })
                    .join()
                    .unwrap()
            });
            assert!(refused.is_err(), "{refused:?}");
            assert!(!record_path_for_test("client-backup-a", "k").exists());
            drop(held);
            seal(&id, "client-backup-a", "k", "v").unwrap();
        });
    }

    fn wrapped(dir: &Path, fail: Rc<std::cell::Cell<Option<Unwrap>>>) -> WrappedFile<FakeDpapi> {
        WrappedFile {
            wrapper: FakeDpapi { user: 0x5a, fail },
            dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn a_wrapped_key_is_created_once_with_a_backup_copy() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = crate::registry::conduit_dir().unwrap();
            let fail = Rc::new(std::cell::Cell::new(None));
            let provider = wrapped(&dir, fail.clone());
            assert_eq!(provider.load(false), Ok(vec![]));
            let key = provider.create(false, false).unwrap().unwrap();
            let primary = std::fs::read_to_string(dir.join(KEY_FILE)).unwrap();
            let backup = std::fs::read_to_string(dir.join(format!("{KEY_FILE}.bak"))).unwrap();
            assert_eq!(primary, backup);
            assert!(!primary.contains(&base64::engine::general_purpose::STANDARD.encode(key)));
            #[cfg(unix)]
            for name in [KEY_FILE.to_string(), format!("{KEY_FILE}.bak")] {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(dir.join(&name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{name}");
            }
            assert_eq!(provider.load(false), Ok(vec![key]));
            // create_new: an existing file is never written over.
            assert!(WrappedFile::<FakeDpapi>::write_new(&dir.join(KEY_FILE), "x").is_err());
            assert_eq!(
                std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                primary
            );
            // The primary is lost or damaged: the copy still opens, and repair
            // restores the primary from it.
            std::fs::remove_file(dir.join(KEY_FILE)).unwrap();
            assert_eq!(provider.load(false), Ok(vec![key]));
            provider.repair();
            assert_eq!(
                std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                primary
            );
            std::fs::write(dir.join(KEY_FILE), "toolport-backup-key-v2:!!").unwrap();
            assert_eq!(provider.load(false), Ok(vec![key]));
        });
    }

    #[test]
    fn a_transient_dpapi_failure_never_rekeys_and_a_permanent_one_keeps_the_old_file() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = crate::registry::conduit_dir().unwrap();
            let fail = Rc::new(std::cell::Cell::new(None));
            let provider: Rc<dyn KeyProvider> = Rc::new(wrapped(&dir, fail.clone()));
            with_provider(provider, || {
                let id = writing_key().unwrap().unwrap();
                seal(&id, "client-backup-a", "k", "old").unwrap();
                let original = std::fs::read_to_string(dir.join(KEY_FILE)).unwrap();
                // No logon session over SSH: unavailable, never a new key.
                forget_keys();
                fail.set(Some(Unwrap::Transient));
                assert_eq!(status("client-backup-a", "k"), Err(State::Unavailable));
                assert!(writing_key().is_err());
                assert_eq!(
                    std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                    original
                );
                // A password reset: the old key is gone for good. Its records
                // read as missing and stay, its file is kept aside, and a new
                // key lets new backups (and connects) carry on.
                fail.set(Some(Unwrap::Permanent));
                assert_eq!(status("client-backup-a", "k"), Ok(None));
                fail.set(None);
                std::fs::write(dir.join(KEY_FILE), "toolport-backup-key-v2:AAAA").unwrap();
                std::fs::write(
                    dir.join(format!("{KEY_FILE}.bak")),
                    "toolport-backup-key-v2:AAAA",
                )
                .unwrap();
                forget_keys();
                let new_id = writing_key().unwrap().unwrap();
                assert_ne!(new_id, id);
                let aside: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.contains(".lost-"))
                    .collect();
                assert_eq!(aside.len(), 2, "{aside:?}");
                assert!(record_path_for_test("client-backup-a", "k").exists());
                assert_eq!(status("client-backup-a", "k"), Ok(None));
                seal(&new_id, "client-backup-a", "n", "new").unwrap();
                assert_eq!(
                    status("client-backup-a", "n").unwrap().as_deref(),
                    Some("new")
                );
            });
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dpapi_wraps_for_this_user_and_splits_permanent_from_transient_errors() {
        let key = [7u8; 32];
        let blob = Dpapi.wrap(&key).unwrap();
        assert!(!blob.windows(32).any(|w| w == key));
        assert_eq!(Dpapi.unwrap(&blob).unwrap(), key);
        let mut damaged = blob.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 0xff;
        assert!(Dpapi.unwrap(&damaged).is_err());
        assert_eq!(Dpapi::classify(13), Unwrap::Permanent);
        assert_eq!(Dpapi::classify(0x8009_000B), Unwrap::Permanent);
        assert_eq!(Dpapi::classify(1312), Unwrap::Transient);
        assert_eq!(Dpapi::classify(1722), Unwrap::Transient);
    }

    /// Fixed vectors: records and envelopes on disk depend on these exact
    /// derivations, so any change would strand every existing backup.
    #[test]
    fn key_ids_and_macs_keep_their_on_disk_format() {
        let key = [0x11u8; 32];
        assert_eq!(key_id(&key), KNOWN_KEY_ID);
        assert_eq!(mac_with(&key, "payload"), KNOWN_MAC);
    }
    const KNOWN_KEY_ID: &str = "a642e9d62f7dea071089f835ec5f7e92";
    const KNOWN_MAC: &str = "56c3ed4765d83e92b7d28495f07411888452e8f1e6f184131e84b4ca8823256d";

    #[test]
    fn hmac_depends_on_the_key() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        assert_ne!(mac_with(&a, "1234"), mac_with(&b, "1234"));
        assert_ne!(mac_with(&a, "1234"), crate::registry::sha256_hex("1234"));
        assert_eq!(mac_with(&a, "1234"), mac_with(&a, "1234"));
        assert_eq!(key_id(&a).len(), 32);
    }
}
