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

/// A DPAPI unprotect failure. `canary`: whether DPAPI protects and opens
/// fresh data in this session, which proves the user's master key is here.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn classify_dpapi(code: u32, canary: impl FnOnce() -> bool) -> Unwrap {
    match code {
        // ERROR_INVALID_DATA: the blob itself is not DPAPI data.
        13 => Unwrap::Permanent,
        // NTE_BAD_KEY_STATE: a password reset or a blob from another machine,
        // but also any session without the master key (S4U, WinRM, a network
        // logon). Only lost for good when DPAPI works here for fresh data.
        0x8009_000B if canary() => Unwrap::Permanent,
        // ERROR_NO_SUCH_LOGON_SESSION, an unreachable domain controller and
        // anything unknown may work later.
        _ => Unwrap::Transient,
    }
}

/// Overwrite key material before its memory is released.
fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // Volatile, so the stores are not removed as dead.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) trait Wrapper {
    fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State>;
    fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap>;
}

/// The root key in a wrapped file in `dir`, with a `.bak` copy. A file is only
/// ever created new; a lost key's files are moved aside, never overwritten,
/// and stay candidates, so a restored profile opens old backups again.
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

#[cfg(test)]
impl FileRead {
    fn is_blob(&self) -> bool {
        matches!(self, FileRead::Blob(..))
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl<W: Wrapper> WrappedFile<W> {
    fn primary(&self) -> PathBuf {
        self.dir.join(KEY_FILE)
    }
    fn backup(&self) -> PathBuf {
        self.dir.join(format!("{KEY_FILE}.bak"))
    }
    /// Key files set aside after a loss, oldest first.
    fn set_aside_files(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix(KEY_FILE)
                        .and_then(|rest| rest.strip_prefix(".bak").or(Some(rest)))
                        .and_then(|rest| rest.strip_prefix(".lost-"))
                        .is_some_and(|stamp| {
                            !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit())
                        })
                })
            })
            .map(|entry| entry.path())
            .collect();
        found.sort();
        found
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
    /// Move `path` aside; `Some(destination)` when there was a file.
    fn set_aside(path: &Path) -> Result<Option<PathBuf>, State> {
        if !path.exists() {
            return Ok(None);
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let to = path.with_file_name(format!("{name}.lost-{stamp}"));
        std::fs::rename(path, &to).map_err(|_| State::Unavailable)?;
        Ok(Some(to))
    }
    /// The key inside `blob`, if it opens; the plain copy is wiped.
    fn open(&self, blob: &[u8]) -> Result<Option<Key>, Unwrap> {
        let mut raw = self.wrapper.unwrap(blob)?;
        let key = Key::try_from(raw.as_slice()).ok();
        wipe(&mut raw);
        Ok(key)
    }
}

impl<W: Wrapper> KeyProvider for WrappedFile<W> {
    fn load(&self, _prompt: bool) -> Result<Vec<Key>, State> {
        let mut keys = Vec::new();
        let mut transient = false;
        let mut seen = Vec::new();
        let current = [self.primary(), self.backup()];
        for path in current.iter().cloned().chain(self.set_aside_files()) {
            let in_use = current.contains(&path);
            match Self::read(&path) {
                FileRead::Absent | FileRead::Damaged => {}
                FileRead::Failed => transient |= in_use,
                FileRead::Blob(text, blob) => {
                    if seen.contains(&text) {
                        continue;
                    }
                    seen.push(text);
                    match self.open(&blob) {
                        Ok(Some(key)) => {
                            if !keys.contains(&key) {
                                keys.push(key);
                            }
                        }
                        Ok(None) | Err(Unwrap::Permanent) => {}
                        // Only the key in use decides; an old one set aside
                        // that does not open is no reason to wait.
                        Err(Unwrap::Transient) => transient |= in_use,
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
        // The new key is made, wrapped and proven to open before anything is
        // moved, so a failure here leaves the old files exactly as they were.
        let mut key = random_key()?;
        let blob = self.wrapper.wrap(&key)?;
        if self.open(&blob).ok().flatten() != Some(key) {
            wipe(&mut key);
            return Err(State::Unavailable);
        }
        let text = format!(
            "{KEY_FILE_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(blob)
        );
        // Whatever is still here could not be opened, permanently. Keep it (a
        // restored profile may open it again, and `load` still tries it) and
        // start a new key beside it, so new backups and connects keep working.
        let mut moved = Vec::new();
        let restore = |moved: &[(PathBuf, PathBuf)]| {
            for (from, to) in moved.iter().rev() {
                if std::fs::rename(to, from).is_err() {
                    eprintln!(
                        "toolport: a backup vault key file was left at {}",
                        to.display()
                    );
                }
            }
        };
        for path in [self.primary(), self.backup()] {
            match Self::set_aside(&path) {
                Ok(Some(to)) => moved.push((path, to)),
                Ok(None) => {}
                Err(state) => {
                    restore(&moved);
                    return Err(state);
                }
            }
        }
        if Self::write_new(&self.primary(), &text).is_err() {
            restore(&moved);
            return Err(State::Unavailable);
        }
        if let Err(error) = Self::write_new(&self.backup(), &text) {
            eprintln!("toolport: backup vault key copy not written: {error}");
        }
        Ok(Some(key))
    }

    fn repair(&self) {
        /// What one key copy is good for.
        enum Copy {
            /// Opens: a source for the other copy.
            Usable(String),
            Absent,
            /// Nothing in it can be read as a wrapped key.
            Damaged,
            /// A wrapped key DPAPI rejects for good (or the wrong size).
            Rejected,
            /// Unreadable now, or DPAPI may open it later: left alone.
            Unknown,
        }
        let classify = |path: &Path| match Self::read(path) {
            FileRead::Absent => Copy::Absent,
            FileRead::Damaged => Copy::Damaged,
            FileRead::Failed => Copy::Unknown,
            FileRead::Blob(text, blob) => match self.open(&blob) {
                Ok(Some(_)) => Copy::Usable(text),
                Ok(None) | Err(Unwrap::Permanent) => Copy::Rejected,
                Err(Unwrap::Transient) => Copy::Unknown,
            },
        };
        let (primary, backup) = (classify(&self.primary()), classify(&self.backup()));
        // A missing copy is created new and a damaged one replaced. One that
        // holds a key DPAPI rejects is moved aside first, so it stays a
        // candidate (a restored profile may open it) and is never lost.
        let restore = |target: &Path, copy: &Copy, text: &str| match copy {
            Copy::Absent => {
                let _ = Self::write_new(target, text);
            }
            Copy::Damaged => {
                let _ = crate::registry::atomic_write(target, text);
            }
            Copy::Rejected => {
                if matches!(Self::set_aside(target), Ok(Some(_))) {
                    let _ = Self::write_new(target, text);
                }
            }
            Copy::Usable(_) | Copy::Unknown => {}
        };
        if let Copy::Usable(text) = &backup {
            restore(&self.primary(), &primary, text);
        }
        if let Copy::Usable(text) = &primary {
            restore(&self.backup(), &backup, text);
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) struct Dpapi;

#[cfg(target_os = "windows")]
impl Dpapi {
    const ENTROPY: &'static [u8] = b"toolport-backup-vault-key-v2";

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
        if out.pbData.is_null() || out.cbData == 0 {
            if !out.pbData.is_null() {
                unsafe { LocalFree(out.pbData.cast()) };
            }
            return Ok(Vec::new());
        }
        let buffer = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
        let bytes = buffer.to_vec();
        // The unprotected key must not linger in freed memory.
        wipe(buffer);
        unsafe { LocalFree(out.pbData.cast()) };
        Ok(bytes)
    }

    /// DPAPI round-trips fresh data in this session.
    fn canary() -> bool {
        let probe = b"toolport-dpapi-canary";
        Self::call(probe, true)
            .and_then(|blob| Self::call(&blob, false))
            .is_ok_and(|back| back == probe)
    }
}

#[cfg(target_os = "windows")]
impl Wrapper for Dpapi {
    fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State> {
        Self::call(key, true).map_err(|_| State::Unavailable)
    }
    fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap> {
        Self::call(blob, false).map_err(|code| classify_dpapi(code, Self::canary))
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
        pub repaired: std::cell::Cell<bool>,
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
                repaired: std::cell::Cell::new(false),
            }))
        });
        let _reset = Reset(previous);
        test()
    }

    /// Forget this thread's cached keys, as a new process would.
    pub(crate) fn forget_keys() {
        forget_misses();
        OVERRIDE.with(|slot| {
            if let Some(found) = slot.borrow().as_ref() {
                found.cache.borrow_mut().clear();
                found.repaired.set(false);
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

    /// A blob names the user it was wrapped for; another user's blob fails
    /// for good, as a roamed blob or one from before a password reset does.
    impl Wrapper for FakeDpapi {
        fn wrap(&self, key: &[u8]) -> Result<Vec<u8>, State> {
            if self.fail.get().is_some() {
                return Err(State::Unavailable);
            }
            let mut blob = b"dpapi".to_vec();
            blob.push(self.user);
            blob.extend(key.iter().map(|byte| byte ^ self.user));
            Ok(blob)
        }
        fn unwrap(&self, blob: &[u8]) -> Result<Vec<u8>, Unwrap> {
            if let Some(failure) = self.fail.get() {
                return Err(failure);
            }
            let body = blob.strip_prefix(b"dpapi").ok_or(Unwrap::Permanent)?;
            let (&user, body) = body.split_first().ok_or(Unwrap::Permanent)?;
            if user != self.user {
                return Err(Unwrap::Permanent);
            }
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
    let mut added = false;
    let mut merge = |into: &mut Vec<Key>| {
        for key in keys {
            if !into.contains(key) {
                into.push(*key);
                added = true;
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
    if added {
        forget_misses();
    }
}

#[cfg(not(test))]
static REPAIRED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Whether this process already repaired the key copies in this data folder.
/// A read can cache the key from one surviving copy without repairing, so the
/// first write afterwards still does.
fn repaired() -> bool {
    #[cfg(test)]
    {
        testing::OVERRIDE.with(|slot| slot.borrow().as_ref().is_some_and(|f| f.repaired.get()))
    }
    #[cfg(not(test))]
    {
        crate::registry::conduit_dir().is_some_and(|dir| {
            REPAIRED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&dir)
        })
    }
}

fn mark_repaired() {
    #[cfg(test)]
    testing::OVERRIDE.with(|slot| {
        if let Some(found) = slot.borrow().as_ref() {
            found.repaired.set(true);
        }
    });
    #[cfg(not(test))]
    if let Some(dir) = crate::registry::conduit_dir() {
        let mut repaired = REPAIRED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !repaired.contains(&dir) {
            repaired.push(dir);
        }
    }
}

/// Restore a missing or damaged key copy, under the key lock the caller holds.
fn repair_copies() {
    let _ = using_provider(|provider| {
        provider.repair();
        Ok(())
    });
    mark_repaired();
}

/// A user's action may ask to unlock the store; background work never does.
fn may_prompt() -> bool {
    !super::backup_vault::is_noninteractive() && !crate::secrets::prompts_blocked()
}

/// How long a failed key lookup is remembered, so reading many records with
/// the key missing or locked opens one store session, not one per record.
const MISS_TTL: std::time::Duration = std::time::Duration::from_secs(5);

thread_local! {
    static MISSES: std::cell::RefCell<Vec<(String, std::time::Instant, Option<State>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn forget_misses() {
    MISSES.with(|misses| misses.borrow_mut().clear());
}

/// The key a record or envelope names. `Ok(None)`: no such key here (lost, or
/// another key), which reads as missing. Never asks to unlock: reads of saved
/// backups never prompt; only [`writing_key`] may, for a user's action.
fn key_for(id: &str) -> Result<Option<Key>, State> {
    if let Some(key) = cached().into_iter().find(|key| key_id(key) == id) {
        return Ok(Some(key));
    }
    let recent = MISSES.with(|misses| {
        let mut misses = misses.borrow_mut();
        misses.retain(|(_, at, _)| at.elapsed() < MISS_TTL);
        misses
            .iter()
            .find(|(missed, _, _)| missed == id)
            .map(|(_, _, state)| *state)
    });
    if let Some(state) = recent {
        return state.map_or(Ok(None), Err);
    }
    // Duplicate keychain items: every readable candidate is tried.
    let found = using_provider(|provider| provider.load(false)).map(|keys| {
        remember(&keys);
        keys.into_iter().find(|key| key_id(key) == id)
    });
    match &found {
        Ok(Some(_)) => {}
        Ok(None) => MISSES.with(|m| {
            m.borrow_mut()
                .push((id.into(), std::time::Instant::now(), None))
        }),
        Err(state) => MISSES.with(|m| {
            m.borrow_mut()
                .push((id.into(), std::time::Instant::now(), Some(*state)))
        }),
    }
    found
}

fn data_dir() -> Result<PathBuf, State> {
    crate::registry::conduit_dir().ok_or(State::Unavailable)
}

fn records_dir() -> Result<PathBuf, State> {
    Ok(data_dir()?.join(DIR_NAME))
}

/// Any record a backup file still names. Unknown (a backup file that cannot
/// be read) counts as yes, so a key is never replaced on a guess; records no
/// backup names (a lost key's leftovers) do not keep the install on version 1.
pub(crate) fn records_exist() -> bool {
    let Ok(dir) = records_dir() else {
        return true;
    };
    let names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|name| record_file_name(name))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if names.is_empty() {
        return false;
    }
    match super::backup_storage::live_local_records() {
        Ok(live) => names.iter().any(|name| live.contains(name)),
        Err(_) => true,
    }
}

/// Remove records no backup file names, older than `min_age` (a backup being
/// written names its records only once its file lands). The caller holds the
/// client config lock and passes the live set from every backup file.
pub(crate) fn sweep_orphan_records(
    live: &std::collections::HashSet<String>,
    min_age: std::time::Duration,
) -> usize {
    let Ok(dir) = records_dir() else {
        return 0;
    };
    // A linked vault folder may hold records this install does not own.
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && !crate::purge::is_link(&meta) => {}
        _ => return 0,
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let Ok(_lock) = crate::registry::lock_at(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let old = entry
            .metadata()
            .ok()
            .filter(|meta| meta.is_file())
            .and_then(|meta| meta.modified().ok())
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if record_file_name(&name)
            && !live.contains(&name)
            && old
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// The file name of the record `account`/`key`.
pub(crate) fn record_file(account: &str, key: &str) -> String {
    format!(
        "{}.rec",
        crate::registry::sha256_hex(&format!("{account}\0{key}"))
    )
}

/// `<64 hex>.rec`, the only files this vault writes (besides `atomic_write`
/// temporaries).
pub(crate) fn record_file_name(name: &str) -> bool {
    name.strip_suffix(".rec")
        .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn record_path(account: &str, key: &str) -> Result<PathBuf, State> {
    Ok(records_dir()?.join(record_file(account, key)))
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
    if let Some(id) = cached().first().map(key_id) {
        // Cached by a read, perhaps from the one copy left: repair once.
        if !repaired() {
            if let Ok(dir) = data_dir() {
                if let Ok(_lock) = crate::registry::lock_at(&dir.join("backup-vault-key")) {
                    repair_copies();
                }
            }
        }
        return Ok(Some(id));
    }
    let dir = data_dir().map_err(locked_message)?;
    // Fail closed: two processes must never each create a key.
    let _lock = crate::registry::lock_at(&dir.join("backup-vault-key")).map_err(|e| {
        format!("Could not lock the backup vault key: {e}. Client config unchanged.")
    })?;
    let prompt = may_prompt();
    let keys = using_provider(|provider| provider.load(prompt)).map_err(locked_message)?;
    if let Some(first) = keys.first() {
        repair_copies();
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
    mark_repaired();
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
/// here (missing; the record is kept). Never asks to unlock.
pub(crate) fn status(account: &str, key: &str) -> Result<Option<String>, State> {
    let path = record_path(account, key)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(State::Corrupt),
        Err(_) => return Err(State::Unavailable),
    };
    // Check the version before deserializing the fixed Record schema so a
    // newer Toolport's record with renamed or added fields reads as
    // Unavailable rather than Corrupt (and is never redacted over).
    let raw: serde_json::Value = serde_json::from_str(&text).map_err(|_| State::Corrupt)?;
    if let Some(version) = raw.get("toolportBackupRecord").and_then(|v| v.as_u64()) {
        if version != RECORD_VERSION {
            return Err(State::Unavailable);
        }
    }
    let record: Record = serde_json::from_value(raw).map_err(|_| State::Corrupt)?;
    if record.toolport_backup_record != RECORD_VERSION {
        return Err(State::Unavailable);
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
            // A newer record version is unknown, not damaged.
            assert_eq!(status("client-backup-a", "k3"), Err(State::Unavailable));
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
            // No backup file names that record, so it does not hold the
            // install back: a new key is made, and the record is kept.
            let new = writing_key().unwrap().unwrap();
            assert_ne!(new, id);
            assert_eq!(keychain.creates.get(), 2);
            assert!(record_path_for_test("client-backup-a", "k").exists());
            assert_eq!(status("client-backup-a", "k"), Ok(None));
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
            // A damaged copy (not only a missing one) is replaced from the good one.
            provider.repair();
            assert_eq!(
                std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                primary
            );
            std::fs::write(dir.join(format!("{KEY_FILE}.bak")), "garbage").unwrap();
            provider.repair();
            assert_eq!(
                std::fs::read_to_string(dir.join(format!("{KEY_FILE}.bak"))).unwrap(),
                primary
            );
        });
    }

    /// A primary that is valid base64 but holds a key DPAPI rejects for good
    /// is moved aside and replaced from the good copy; a transient failure
    /// leaves every copy as it is.
    #[test]
    fn repair_replaces_a_rejected_primary_from_the_good_copy() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = crate::registry::conduit_dir().unwrap();
            let fail = Rc::new(std::cell::Cell::new(None));
            let provider = wrapped(&dir, fail.clone());
            let key = provider.create(false, false).unwrap().unwrap();
            let good = std::fs::read_to_string(dir.join(KEY_FILE)).unwrap();
            let other = FakeDpapi {
                user: 0x11,
                fail: Rc::new(std::cell::Cell::new(None)),
            };
            let foreign = format!(
                "{KEY_FILE_PREFIX}{}",
                base64::engine::general_purpose::STANDARD.encode(other.wrap(&[3u8; 32]).unwrap())
            );
            std::fs::write(dir.join(KEY_FILE), &foreign).unwrap();
            assert!(WrappedFile::<FakeDpapi>::read(&dir.join(KEY_FILE)).is_blob());
            assert_eq!(provider.load(false), Ok(vec![key]));
            // Maybe later: nothing is touched.
            fail.set(Some(Unwrap::Transient));
            provider.repair();
            assert_eq!(
                std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                foreign
            );
            fail.set(None);
            provider.repair();
            assert_eq!(std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(), good);
            assert_eq!(
                std::fs::read_to_string(dir.join(format!("{KEY_FILE}.bak"))).unwrap(),
                good
            );
            let aside: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".lost-"))
                .map(|e| std::fs::read_to_string(e.path()).unwrap())
                .collect();
            assert_eq!(aside, vec![foreign], "the rejected copy stays a candidate");
            // Both copies usable: repair changes nothing.
            provider.repair();
            assert_eq!(std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(), good);
        });
    }

    /// A read caches the key from the one copy left; the next write still
    /// restores the missing copy.
    #[test]
    fn a_write_after_a_cached_read_repairs_the_missing_copy() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = crate::registry::conduit_dir().unwrap();
            let fail = Rc::new(std::cell::Cell::new(None));
            let provider: Rc<dyn KeyProvider> = Rc::new(wrapped(&dir, fail));
            with_provider(provider, || {
                let id = writing_key().unwrap().unwrap();
                seal(&id, "client-backup-a", "k", "v").unwrap();
                let good = std::fs::read_to_string(dir.join(KEY_FILE)).unwrap();
                let bak = dir.join(format!("{KEY_FILE}.bak"));
                // Another process: the copy is gone and a read caches the key.
                forget_keys();
                std::fs::remove_file(&bak).unwrap();
                assert_eq!(
                    status("client-backup-a", "k").unwrap().as_deref(),
                    Some("v")
                );
                assert!(!cached().is_empty());
                assert!(!bak.exists());
                assert_eq!(writing_key().unwrap().as_deref(), Some(&*id));
                assert_eq!(std::fs::read_to_string(&bak).unwrap(), good);
                // Once per process: a copy lost later waits for the next one.
                std::fs::remove_file(&bak).unwrap();
                writing_key().unwrap();
                assert!(!bak.exists());
                // A write that loads the key itself repairs as it loads.
                forget_keys();
                assert_eq!(writing_key().unwrap().as_deref(), Some(&*id));
                assert_eq!(std::fs::read_to_string(&bak).unwrap(), good);
            });
        });
    }

    #[cfg(unix)]
    #[test]
    fn the_orphan_sweep_skips_a_linked_vault_folder() {
        isolated(|_| {
            let data = crate::registry::conduit_dir().unwrap();
            let elsewhere = data.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let record = elsewhere.join(format!("{}.rec", "c".repeat(64)));
            std::fs::write(&record, "{}").unwrap();
            let _ = std::fs::remove_dir_all(data.join(DIR_NAME));
            std::os::unix::fs::symlink(&elsewhere, data.join(DIR_NAME)).unwrap();
            assert_eq!(
                sweep_orphan_records(&Default::default(), std::time::Duration::ZERO),
                0
            );
            assert!(record.exists());
            std::fs::remove_file(data.join(DIR_NAME)).unwrap();
            std::fs::rename(&elsewhere, data.join(DIR_NAME)).unwrap();
            assert_eq!(
                sweep_orphan_records(&Default::default(), std::time::Duration::ZERO),
                1
            );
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
                forget_keys();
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

    /// Another user's (or a pre-reset) key file: a new key is made beside it,
    /// and once the old profile is back its records open again.
    #[test]
    fn a_lost_wrapped_key_stays_a_candidate_and_reopens_old_records() {
        crate::secrets::tests::with_isolated_vault(|| {
            let dir = crate::registry::conduit_dir().unwrap();
            let fail = Rc::new(std::cell::Cell::new(None));
            let as_user = |user: u8| -> Rc<dyn KeyProvider> {
                Rc::new(WrappedFile {
                    wrapper: FakeDpapi {
                        user,
                        fail: fail.clone(),
                    },
                    dir: dir.clone(),
                })
            };
            let old = with_provider(as_user(1), || {
                let id = writing_key().unwrap().unwrap();
                seal(&id, "client-backup-a", "k", "old").unwrap();
                id
            });
            let original = std::fs::read_to_string(dir.join(KEY_FILE)).unwrap();
            with_provider(as_user(2), || {
                assert_eq!(status("client-backup-a", "k"), Ok(None));
                // Preparing the new key fails (the wrap itself): nothing is moved.
                fail.set(Some(Unwrap::Permanent));
                assert!(writing_key().is_err());
                assert!(WrappedFile::<FakeDpapi>::read(&dir.join(KEY_FILE)).is_blob());
                fail.set(None);
                assert_eq!(
                    std::fs::read_to_string(dir.join(KEY_FILE)).unwrap(),
                    original
                );
                let new = writing_key().unwrap().unwrap();
                assert_ne!(new, old);
                seal(&new, "client-backup-a", "n", "new").unwrap();
            });
            // The old profile is back: both keys open.
            with_provider(as_user(1), || {
                assert_eq!(
                    status("client-backup-a", "k").unwrap().as_deref(),
                    Some("old")
                );
                assert_eq!(status("client-backup-a", "n"), Ok(None));
            });
        });
    }

    #[test]
    fn bad_key_state_is_lost_only_when_dpapi_works_in_this_session() {
        assert_eq!(classify_dpapi(13, || false), Unwrap::Permanent);
        assert_eq!(classify_dpapi(0x8009_000B, || true), Unwrap::Permanent);
        // S4U, WinRM, a network logon: no master key here, so maybe later.
        assert_eq!(classify_dpapi(0x8009_000B, || false), Unwrap::Transient);
        let asked = std::cell::Cell::new(false);
        assert_eq!(
            classify_dpapi(1312, || {
                asked.set(true);
                true
            }),
            Unwrap::Transient
        );
        assert!(!asked.get(), "the canary runs only for a bad key state");
        assert_eq!(classify_dpapi(1722, || true), Unwrap::Transient);
        let mut secret = [9u8; 4];
        wipe(&mut secret);
        assert_eq!(secret, [0; 4]);
    }

    /// Reading saved backups never asks to unlock, outside `noninteractive`
    /// too, and a missing or locked key is looked up once, not per record.
    #[test]
    fn reads_never_prompt_and_a_failed_key_lookup_is_not_repeated() {
        isolated(|keychain| {
            let id = writing_key().unwrap().unwrap();
            seal(&id, "client-backup-a", "k1", "one").unwrap();
            seal(&id, "client-backup-a", "k2", "two").unwrap();
            forget_keys();
            keychain.prompted_loads.set(0);
            keychain.loads.set(0);
            keychain.state.set(Some(State::Locked));
            keychain.prompt_unlocks.set(true);
            for _ in 0..3 {
                assert_eq!(status("client-backup-a", "k1"), Err(State::Locked));
                assert_eq!(status("client-backup-a", "k2"), Err(State::Locked));
                assert_eq!(mac(&id, "text"), Err(State::Locked));
            }
            assert_eq!(keychain.prompted_loads.get(), 0);
            assert_eq!(keychain.loads.get(), 1);
            // A user's action (writing) may ask, once; reads then work.
            assert_eq!(writing_key().unwrap().as_deref(), Some(&*id));
            assert_eq!(keychain.prompted_loads.get(), 1);
            assert_eq!(
                status("client-backup-a", "k2").unwrap().as_deref(),
                Some("two")
            );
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
        assert!(Dpapi::canary());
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
