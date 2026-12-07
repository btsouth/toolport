//! The host daemon's own record: panics, stderr, and how the last run ended.
//!
//! The daemon is spawned detached, so before this its stderr went nowhere and a
//! crash left only a stale descriptor. Now `daemon.log` in the data directory
//! takes its stderr and every panic with its location, capped at
//! [`MAX_LOG_BYTES`] with one previous file kept as `daemon.log.1`. Each daemon
//! run also leaves a marker in `daemon-runs/` that only a clean exit removes. The
//! next daemon to start finds a marker whose process is gone, records why in
//! `last-daemon-exit.json` for the app, and shows one line in `toolport_status`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::child_ledger::ProcessId;

pub const LOG_FILE: &str = "daemon.log";
/// Where the next daemon records an unclean end it found, for the app to read.
pub const LAST_EXIT_FILE: &str = "last-daemon-exit.json";
const RUNS_DIR: &str = "daemon-runs";
/// One megabyte of panics and stderr is weeks of a quiet daemon and enough
/// context for a noisy one; the previous file doubles it.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE)
}

/// Move a full log aside, replacing the previous one. The caller holds the
/// `daemon.log` lock; the rename also replaces `daemon.log.1`, so it takes that
/// file's lock too (always after `daemon.log`'s; the scrub holds one at a time),
/// and never renames over a file the scrub is masking.
fn rotate_if_full(dir: &Path) {
    let path = log_path(dir);
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() >= MAX_LOG_BYTES) {
        let previous = dir.join(format!("{LOG_FILE}.1"));
        if let Ok(_previous) = crate::registry::lock_at(&previous) {
            let _ = std::fs::rename(&path, previous);
        }
    }
}

/// `daemon.log`, rotated if full and opened for append, with its lock: the one
/// the secret scrub holds while it masks the file. `None` when the lock or the
/// file is unavailable; no caller writes without both.
fn open_for_append(dir: &Path) -> Option<(crate::registry::FileLock, std::fs::File)> {
    let _ = std::fs::create_dir_all(dir);
    let lock = crate::registry::lock_at(&log_path(dir)).ok()?;
    rotate_if_full(dir);
    let file = crate::registry::open_append_private(&log_path(dir)).ok()?;
    Some((lock, file))
}

/// The file a newly spawned daemon writes its stderr to. Rotated before each
/// start, so the cap holds across runs. The daemon writes it as its stderr
/// handle, without this lock; the scrub masks it in place for that reason.
pub fn stderr_file(dir: &Path) -> Option<std::fs::File> {
    let (_lock, mut file) = open_for_append(dir)?;
    // A daemon that was killed leaves its last line unfinished: the relay
    // still held the end of it. The new daemon starts on a line of its own
    // instead of continuing that one (#1468).
    if ends_mid_line(&log_path(dir)) {
        let _ = file.write_all(b"\n");
    }
    Some(file)
}

/// Append one line stamped with the time and this process id. Redacted under
/// the log's lock, so a secret learned while a scrub masks the file is caught.
///
/// The relay writes stderr into the same file without this lock and may stop
/// mid-line (a held tail, a chunk without its end), so the line starts on a
/// line of its own and is written whole, in one append.
pub fn append(dir: &Path, line: &str) {
    if let Some((_lock, mut file)) = open_for_append(dir) {
        let line = crate::secret_redact::redact_log_text(line);
        let lead = if ends_mid_line(&log_path(dir)) {
            "\n"
        } else {
            ""
        };
        let _ = file.write_all(
            format!("{lead}{} pid={} {line}\n", now_ms(), std::process::id()).as_bytes(),
        );
    }
}

/// Whether the log at `path` is not empty and its last byte is not a line end.
/// The append handle cannot read, so the file is opened again to look.
fn ends_mid_line(path: &Path) -> bool {
    use std::io::{Read as _, Seek as _};
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut last = [0u8; 1];
    file.seek(std::io::SeekFrom::End(-1)).is_ok()
        && file.read(&mut last).is_ok_and(|n| n == 1)
        && last[0] != b'\n'
}

/// The relay threads that carry this process's stderr into `daemon.log`.
static STDERR_RELAY: Mutex<Option<Relay>> = Mutex::new(None);

/// A pause long enough for the old timed flush of an unterminated line (kept
/// for tests: text is now written as soon as it cannot be part of a secret).
#[cfg(test)]
const PARTIAL_FLUSH_AFTER: std::time::Duration = std::time::Duration::from_millis(200);
const RELAY_THREADS: [&str; 2] = ["toolport-stderr-read", "toolport-stderr-redact"];

enum RelayMsg {
    Data(Vec<u8>),
    /// Write everything received so far, partial line included, then ack.
    Sync(std::sync::mpsc::Sender<()>),
}

struct Relay {
    done: std::sync::mpsc::Receiver<()>,
    to_writer: std::sync::mpsc::SyncSender<RelayMsg>,
    /// True while the reader holds bytes it has read but not yet handed on.
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set once `flush_stderr_relay` stops waiting and begins draining; stops
    /// both relay threads so they never split the pipe or flush a held prefix.
    discarding: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// An owned duplicate of the pipe's read end for `pipe_unread` and
    /// `discard_relay_input`, kept independent of the reader thread's handle.
    read: Option<std::sync::Arc<std::fs::File>>,
    /// The pipe's write end that stands in as this process's stderr handle.
    #[cfg(windows)]
    write: usize,
}

/// Route this process's stderr through the secret redactor before it reaches
/// wherever it pointed (the daemon's `daemon.log`).
///
/// The daemon's stderr is a file the OS writes directly, so every `eprintln!`
/// and panic report, and the stderr of any child that inherits it, would land on
/// disk unredacted. Stderr becomes a pipe (fd 2 on Unix; on Windows both the
/// process's standard error handle, which Rust reads on every write and hands to
/// children, and the C runtime's fd 2). One thread reads it; another replaces
/// resolved secret values and writes to the original destination as one
/// stream ([`RelayOut`]): text is written as soon as it cannot be part of a
/// secret, and only the matcher's live prefix (at most the longest registered
/// form) is held until the stream shows whether the rest follows. The panic
/// hook, termination signals, console close events and explicit exits drain the
/// relay first, which writes a held tail under the end-of-stream rule. A failed write is dropped, never propagated, so stderr itself
/// can never fail.
pub fn install_stderr_redactor() {
    use std::io::Read as _;
    use std::sync::atomic::Ordering;

    let mut guard = STDERR_RELAY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_some() {
        return;
    }
    let Some(redirect) = redirect_stderr() else {
        return;
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    // Bounded: when stderr's destination stops reading, the writer blocks, the
    // queue fills, the reader stops reading and the pipe fills, so writers are
    // slowed the way they were before the relay existed.
    let (to_writer, from_reader) = std::sync::mpsc::sync_channel::<RelayMsg>(RELAY_QUEUE_CHUNKS);
    let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let discarding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read_dup = redirect.reader.try_clone().ok().map(std::sync::Arc::new);
    let (mut reader, original) = (redirect.reader, redirect.original);
    let writer_discarding = std::sync::Arc::clone(&discarding);
    let spawned = std::thread::Builder::new()
        .name(RELAY_THREADS[1].into())
        .spawn(move || relay_writer(from_reader, original, done_tx, writer_discarding));
    if spawned.is_err() {
        return;
    }
    let reader_tx = to_writer.clone();
    let reader_busy = std::sync::Arc::clone(&busy);
    let reader_discarding = std::sync::Arc::clone(&discarding);
    let spawned = std::thread::Builder::new()
        .name(RELAY_THREADS[0].into())
        .spawn(move || {
            let mut buf = vec![0u8; 8192];
            loop {
                if reader_discarding.load(Ordering::SeqCst) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if reader_discarding.load(Ordering::SeqCst) {
                            break;
                        }
                        reader_busy.store(true, Ordering::SeqCst);
                        let sent = reader_tx.send(RelayMsg::Data(buf[..n].to_vec()));
                        reader_busy.store(false, Ordering::SeqCst);
                        if sent.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    if spawned.is_ok() {
        *guard = Some(Relay {
            done: done_rx,
            to_writer,
            busy,
            discarding,
            read: read_dup,
            #[cfg(windows)]
            write: redirect.write,
        });
        drop(guard);
        install_exit_signal_flush();
    }
}

/// The relay's output side: everything read is one [`Stream::lines`] stream,
/// so a secret wrapped over any number of lines or written in any number of
/// chunks is matched whole, and only the matcher's live prefix is ever held.
///
/// When the destination is the data directory's `daemon.log` (the daemon's
/// stderr), the relay keeps it under [`MAX_LOG_BYTES`] while it runs, not only
/// at the next start: a noisy daemon once grew it to gigabytes in one run, and
/// the scrub and the next start both choked on the result (issue #1437).
///
/// [`Stream::lines`]: crate::secret_redact::Stream::lines
struct RelayOut {
    /// `None` only after a rotation could not reopen the log; reopened on the
    /// next write.
    out: Option<std::fs::File>,
    stream: crate::secret_redact::Stream,
    /// The bytes of a character not complete yet.
    partial_char: Vec<u8>,
    rotate: Rotation,
    discarding: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// What [`RelayOut`] tracks to rotate `daemon.log` as it grows.
struct Rotation {
    /// The data directory whose `daemon.log` the relay writes, once known.
    /// Looked up when the output first reaches the cap ([`daemon_log_dir`]),
    /// so a relay started before the daemon names its directory still finds
    /// it, and one writing anywhere else (a terminal, a pipe) never rotates.
    dir: Option<PathBuf>,
    /// Bytes in the file as last seen, plus what the relay wrote since.
    written: u64,
    /// The size at which to try again after a rotation that could not run (a
    /// lock held elsewhere, a failed rename), so a busy lock is not retried on
    /// every write.
    retry_at: u64,
    /// When to try again to open the log after a reopen failed; output is
    /// dropped until then rather than retried on every write.
    reopen_at: Option<std::time::Instant>,
}

/// How much more the relay writes before it tries a rotation again that
/// could not run.
const ROTATE_RETRY_BYTES: u64 = 64 * 1024;

/// How long the relay waits before it tries again to open a log it could not.
const REOPEN_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// The size at which a line that never ends is cut by a rotation anyway. Below
/// it the relay rotates only at a line end, so no line (and no secret learned
/// after it was written, which the scrub masks file by file) is split between
/// `daemon.log.1` and `daemon.log`.
const MID_LINE_ROTATE_BYTES: u64 = 2 * MAX_LOG_BYTES;

impl RelayOut {
    fn new_with(
        out: std::fs::File,
        discarding: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        // A pipe or a terminal has no length; it is never rotated anyway.
        let written = out.metadata().map(|m| m.len()).unwrap_or(0);
        Self {
            out: Some(out),
            stream: crate::secret_redact::Stream::lines(),
            partial_char: Vec::new(),
            rotate: Rotation {
                dir: None,
                written,
                retry_at: 0,
                reopen_at: None,
            },
            discarding,
        }
    }

    #[cfg(test)]
    fn new(out: std::fs::File) -> Self {
        Self::new_with(
            out,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    /// A relay into `dir`'s `daemon.log` (already opened as `out`).
    #[cfg(test)]
    fn rotating(out: std::fs::File, dir: PathBuf) -> Self {
        let mut relay = Self::new(out);
        relay.rotate.dir = Some(dir);
        relay
    }

    fn data(&mut self, bytes: &[u8]) {
        self.partial_char.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.partial_char) {
            Ok(text) => text.len(),
            // An unfinished character at the end waits for its last bytes.
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => {
                let text = String::from_utf8_lossy(&self.partial_char).into_owned();
                self.partial_char.clear();
                let ready = self.stream.push(&text);
                self.write(ready.as_bytes());
                return;
            }
        };
        let text = std::str::from_utf8(&self.partial_char[..valid]).expect("checked above");
        let ready = self.stream.push(text);
        self.partial_char.drain(..valid);
        self.write(ready.as_bytes());
    }

    /// The end of what was written so far (a sync or the end of the pipe).
    fn drain(&mut self) {
        if !self.partial_char.is_empty() {
            let text = String::from_utf8_lossy(&self.partial_char).into_owned();
            self.partial_char.clear();
            let ready = self.stream.push(&text);
            self.write(ready.as_bytes());
        }
        let rest = self.stream.finish();
        self.write(rest.as_bytes());
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(out) = &mut self.out {
            let _ = out.flush();
        }
    }

    /// Write `bytes` (dropped on failure: stderr never fails), rotating the
    /// log once it is at the cap and only at a line end: the lines up to the
    /// last `\n` are written, the log rotated if due, and the rest written to
    /// the new file. A line that runs on past [`MID_LINE_ROTATE_BYTES`] is cut.
    fn write(&mut self, bytes: &[u8]) {
        if self.discarding.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let ends = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let (lines, rest) = bytes.split_at(ends);
        if !lines.is_empty() {
            if !self.put(lines) {
                return;
            }
            self.rotate_if_due(MAX_LOG_BYTES);
        }
        if !rest.is_empty() && self.put(rest) {
            self.rotate_if_due(MID_LINE_ROTATE_BYTES);
        }
    }

    /// Write `bytes` to the log and count them; false if they were dropped.
    fn put(&mut self, bytes: &[u8]) -> bool {
        if self.out.is_none() {
            self.reopen();
        }
        let Some(out) = &mut self.out else {
            return false;
        };
        if out.write_all(bytes).is_err() {
            return false;
        }
        self.rotate.written += bytes.len() as u64;
        true
    }

    /// Rotate the log if it holds at least `cap` bytes (and a rotation that
    /// could not run is due again).
    fn rotate_if_due(&mut self, cap: u64) {
        let rotation = &mut self.rotate;
        if rotation.written < cap || rotation.written < rotation.retry_at {
            return;
        }
        let Some(out) = &self.out else {
            return;
        };
        if rotation.dir.is_none() {
            rotation.dir = daemon_log_dir(out);
        }
        if rotation.dir.is_none() {
            rotation.retry_at = rotation.written.saturating_add(ROTATE_RETRY_BYTES);
            return;
        }
        self.rotate_now();
    }

    /// Move a full `daemon.log` aside and carry on in a new one, under both
    /// log locks as [`rotate_if_full`] takes them, but never waiting for one:
    /// a scrub masking either file would otherwise stall every stderr writer
    /// in the daemon. A lock held elsewhere or a failed rename is retried
    /// after [`ROTATE_RETRY_BYTES`] more.
    ///
    /// The relay's handle is closed before the rename and the log reopened
    /// after it, so the rename never runs against an open handle of ours
    /// (Windows allows it only for handles opened to share deletion, and a
    /// handle kept open would go on writing into `daemon.log.1`).
    fn rotate_now(&mut self) {
        let rotation = &mut self.rotate;
        let Some(dir) = rotation.dir.clone() else {
            return;
        };
        let path = log_path(&dir);
        let previous = dir.join(format!("{LOG_FILE}.1"));
        let retry = |rotation: &mut Rotation| {
            rotation.retry_at = rotation.written.saturating_add(ROTATE_RETRY_BYTES);
        };
        let Ok(_lock) = crate::registry::lock_once_at(&path) else {
            retry(rotation);
            return;
        };
        // Someone else may have rotated it already (a daemon starting, an
        // `append`): then the relay only moves on to the current file.
        let ours = self
            .out
            .as_ref()
            .is_some_and(|out| is_log_of(out, &log_path(&dir)));
        let full = std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG_BYTES);
        if ours && full {
            let Ok(_previous) = crate::registry::lock_once_at(&previous) else {
                retry(rotation);
                return;
            };
            // Closed, not synced: the rename moves the file, its data with it.
            self.out = None;
            let renamed = std::fs::rename(&path, &previous).is_ok();
            self.reopen_locked();
            if !renamed {
                retry(&mut self.rotate);
            }
            return;
        }
        if !ours {
            self.out = None;
        }
        self.reopen_locked();
    }

    /// Open `daemon.log` again, taking its lock, unless a failed attempt was
    /// too recent.
    fn reopen(&mut self) {
        let Some(dir) = &self.rotate.dir else {
            return;
        };
        if self
            .rotate
            .reopen_at
            .is_some_and(|at| std::time::Instant::now() < at)
        {
            return;
        }
        if let Ok(_lock) = crate::registry::lock_once_at(&log_path(dir)) {
            self.reopen_locked();
        }
        if self.out.is_none() {
            self.rotate.reopen_at = Some(std::time::Instant::now() + REOPEN_RETRY);
        }
    }

    /// Open `daemon.log` for append (the caller holds its lock) unless the
    /// relay still has it open, and count what it holds.
    fn reopen_locked(&mut self) {
        let rotation = &mut self.rotate;
        let Some(dir) = &rotation.dir else {
            return;
        };
        if self.out.is_none() {
            self.out = crate::registry::open_append_private(&log_path(dir)).ok();
        }
        if let Some(out) = &self.out {
            rotation.reopen_at = None;
            rotation.written = out.metadata().map(|m| m.len()).unwrap_or(0);
            // A threshold set for the file before is no use for this one (a
            // failed rename sets its own after this returns).
            rotation.retry_at = 0;
        }
    }
}

/// The data directory this process runs the daemon for ([`begin_run`]).
static DAEMON_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The daemon's data directory, if `out` is its `daemon.log` or was until a
/// rotation made it `daemon.log.1`: then the relay rotates it as it grows, or
/// moves on to the current `daemon.log` ([`RelayOut::rotate_now`]). Someone
/// else (a daemon start, an [`append`]) may rotate the log before the relay
/// first looks.
fn daemon_log_dir(out: &std::fs::File) -> Option<PathBuf> {
    let dir = DAEMON_DIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    let previous = dir.join(format!("{LOG_FILE}.1"));
    (is_log_of(out, &log_path(&dir)) || is_log_of(out, &previous)).then_some(dir)
}

/// Whether `out` is the file `path` names now.
fn is_log_of(out: &std::fs::File, path: &Path) -> bool {
    let Ok(current) = std::fs::File::open(path) else {
        return false;
    };
    let id = crate::scrub_io::file_id(out).ok();
    id.is_some() && id == crate::scrub_io::file_id(&current).ok()
}

fn relay_writer(
    from_reader: std::sync::mpsc::Receiver<RelayMsg>,
    out: std::fs::File,
    done: std::sync::mpsc::Sender<()>,
    discarding: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut out = RelayOut::new_with(out, std::sync::Arc::clone(&discarding));
    for msg in from_reader {
        if discarding.load(std::sync::atomic::Ordering::SeqCst) {
            if let RelayMsg::Sync(ack) = msg {
                let _ = ack.send(());
            }
            break;
        }
        match msg {
            RelayMsg::Data(bytes) => {
                out.data(&bytes);
                out.flush();
            }
            RelayMsg::Sync(ack) => {
                out.drain();
                let _ = ack.send(());
            }
        }
    }
    if !discarding.load(std::sync::atomic::Ordering::SeqCst) {
        out.drain();
    }
    let _ = done.send(());
}

/// Write out everything this process has put on stderr so far, partial line
/// included, within `budget`. For the moments just before a process may end
/// without running destructors: a panic, a termination signal, a console
/// close. A no-op on the relay's own threads and when no relay is installed.
pub fn sync_stderr_relay(budget: std::time::Duration) {
    use std::sync::atomic::Ordering;
    if std::thread::current()
        .name()
        .is_some_and(|name| RELAY_THREADS.contains(&name))
    {
        return;
    }
    let Some((to_writer, busy, read)) = STDERR_RELAY.try_lock().ok().and_then(|guard| {
        guard.as_ref().map(|r| {
            (
                r.to_writer.clone(),
                std::sync::Arc::clone(&r.busy),
                r.read.clone(),
            )
        })
    }) else {
        return;
    };
    let deadline = std::time::Instant::now() + budget;
    // Rust's stderr is unbuffered, so there is nothing to flush, and flushing
    // takes its lock: a thread holding it in a write blocked on a full pipe
    // would hold the sync past its budget. The C runtime's buffered streams
    // are flushed off this thread for the same reason, within the budget.
    #[cfg(windows)]
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        if std::thread::Builder::new()
            .name("toolport-crt-flush".into())
            .spawn(move || {
                crt_flush();
                let _ = done_tx.send(());
            })
            .is_ok()
        {
            let _ =
                done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
        }
    }
    // Wait until the reader has taken every written byte out of the pipe and
    // handed it on; then the sync request queues behind all of it.
    while std::time::Instant::now() < deadline {
        if pipe_unread(read.as_deref()) == 0 && !busy.load(Ordering::SeqCst) {
            std::thread::sleep(SYNC_QUIET);
            if pipe_unread(read.as_deref()) == 0 && !busy.load(Ordering::SeqCst) {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // The queue is bounded: a writer stuck on its destination must not hold
    // a sync (a panic, a signal, an exit) past its budget.
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    let mut msg = RelayMsg::Sync(ack_tx);
    loop {
        match to_writer.try_send(msg) {
            Ok(()) => {
                let _ = ack_rx
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
                return;
            }
            Err(std::sync::mpsc::TrySendError::Full(back))
                if std::time::Instant::now() < deadline =>
            {
                msg = back;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(_) => return,
        }
    }
}

/// Chunks (each at most one 8 KiB read) the relay queues for its writer.
const RELAY_QUEUE_CHUNKS: usize = 64;

/// How long the pipe must look drained (and the reader idle) before a sync
/// request is queued behind what it read.
#[cfg(not(windows))]
const SYNC_QUIET: std::time::Duration = std::time::Duration::from_millis(2);
#[cfg(windows)]
const SYNC_QUIET: std::time::Duration = std::time::Duration::from_millis(20);

#[cfg(unix)]
fn pipe_unread(read: Option<&std::fs::File>) -> usize {
    use std::os::fd::AsRawFd as _;
    let Some(file) = read else {
        return 0;
    };
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD on our owned duplicate of the relay pipe's read fd.
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), libc::FIONREAD, &mut n) } == 0;
    if ok {
        n.max(0) as usize
    } else {
        0
    }
}

/// Unknown on Windows: `PeekNamedPipe` waits behind the reader's synchronous
/// `ReadFile` on the same pipe, so it cannot be asked. The reader takes bytes
/// as soon as they are written; [`SYNC_QUIET`] gives it the time to.
#[cfg(windows)]
fn pipe_unread(_read: Option<&std::fs::File>) -> usize {
    0
}

#[cfg(not(any(unix, windows)))]
fn pipe_unread(_read: Option<&std::fs::File>) -> usize {
    0
}

/// Termination signals that would otherwise end the process at once drain the
/// relay first, then end it the default way. Only signals still at their
/// default disposition are taken, so a process with its own handlers keeps
/// them.
#[cfg(unix)]
fn install_exit_signal_flush() {
    use std::sync::atomic::{AtomicI32, Ordering};
    static PIPE_W: AtomicI32 = AtomicI32::new(-1);
    extern "C" fn on_signal(sig: libc::c_int) {
        let byte = sig as u8;
        // SAFETY: write(2) is async-signal-safe; the fd stays open for the process.
        unsafe {
            libc::write(
                PIPE_W.load(Ordering::Relaxed),
                (&byte as *const u8).cast(),
                1,
            );
        }
    }
    if PIPE_W.load(Ordering::SeqCst) >= 0 {
        return;
    }
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain fd and signal syscalls on fds this function owns.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
    }
    PIPE_W.store(fds[1], Ordering::SeqCst);
    let read_fd = fds[0];
    let spawned = std::thread::Builder::new()
        .name("toolport-stderr-signal".into())
        .spawn(move || loop {
            let mut byte = 0u8;
            // SAFETY: reads one byte from this thread's own pipe end.
            let n = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) };
            if n != 1 {
                return;
            }
            sync_stderr_relay(std::time::Duration::from_millis(500));
            // SAFETY: restores the default action and re-raises the same signal.
            unsafe {
                libc::signal(byte as libc::c_int, libc::SIG_DFL);
                libc::raise(byte as libc::c_int);
            }
        });
    if spawned.is_err() {
        return;
    }
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: reads the current action, and installs ours only over the default.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0
                || old.sa_sigaction != libc::SIG_DFL
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

/// A console close, Ctrl+C or logoff drains the relay, then lets the next
/// handler (or the default, which ends the process) run.
#[cfg(windows)]
fn install_exit_signal_flush() {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn on_ctrl(_kind: u32) -> BOOL {
        sync_stderr_relay(std::time::Duration::from_millis(500));
        0
    }
    // SAFETY: registers a handler that only drains the relay.
    unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn install_exit_signal_flush() {}

struct Redirect {
    reader: std::fs::File,
    original: std::fs::File,
    #[cfg(windows)]
    write: usize,
}

#[cfg(unix)]
fn redirect_stderr() -> Option<Redirect> {
    use std::os::fd::FromRawFd as _;
    // SAFETY: plain fd syscalls; every fd is checked before use and owned by
    // exactly one `File` afterwards.
    unsafe {
        let mut fds = [0 as libc::c_int; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        let original = libc::dup(2);
        if original < 0 || libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            if original >= 0 {
                libc::close(original);
            }
            return None;
        }
        libc::close(fds[1]);
        // Children get fd 2 (the pipe), never the relay's private ends.
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(original, libc::F_SETFD, libc::FD_CLOEXEC);
        Some(Redirect {
            reader: std::fs::File::from_raw_fd(fds[0]),
            original: std::fs::File::from_raw_fd(original),
        })
    }
}

/// The C runtime keeps its own descriptor table: `fprintf(stderr, ...)` from C
/// code, and any `_write(2, ...)`, use fd 2's handle captured at startup, not the
/// process's standard error handle.
#[cfg(windows)]
mod crt {
    extern "C" {
        pub fn _open_osfhandle(osfhandle: isize, flags: i32) -> i32;
        pub fn _dup2(fd1: i32, fd2: i32) -> i32;
        pub fn _close(fd: i32) -> i32;
        pub fn fflush(stream: *mut std::ffi::c_void) -> i32;
    }
    /// `_O_WRONLY | _O_BINARY`: no CRLF translation of what is relayed.
    pub const WRITE_BINARY: i32 = 0x0001 | 0x8000;
}

#[cfg(windows)]
fn crt_flush() {
    // SAFETY: fflush(NULL) flushes every open C stdio stream.
    unsafe {
        crt::fflush(std::ptr::null_mut());
    }
}

/// Point the C runtime's fd 2 at a duplicate of `handle`. fd 2 owns the
/// duplicate (closing fd 2 closes it); the caller keeps `handle`.
#[cfg(windows)]
fn crt_point_fd2(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    #[cfg(test)]
    if tests::CRT_POINT_FAILS.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    // SAFETY: duplicates a live handle; `_open_osfhandle` takes ownership of the
    // duplicate, `_dup2` gives fd 2 its own copy, and the temporary fd is closed.
    unsafe {
        let mut dup = std::ptr::null_mut();
        let me = GetCurrentProcess();
        if DuplicateHandle(me, handle, me, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
            return false;
        }
        let fd = crt::_open_osfhandle(dup as isize, crt::WRITE_BINARY);
        if fd < 0 {
            CloseHandle(dup);
            return false;
        }
        crt_flush();
        let ok = fd == 2 || crt::_dup2(fd, 2) == 0;
        if fd != 2 {
            crt::_close(fd);
        }
        ok
    }
}

#[cfg(windows)]
fn redirect_stderr() -> Option<Redirect> {
    use std::os::windows::io::FromRawHandle as _;
    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, SetStdHandle, STD_ERROR_HANDLE};
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: Win32 handle calls; every handle is checked before use and owned by
    // exactly one `File` afterwards. The pipe ends are created non-inheritable:
    // a child that inherits stderr gets its own duplicate from `std::process`.
    unsafe {
        let mut read: HANDLE = std::ptr::null_mut();
        let mut write: HANDLE = std::ptr::null_mut();
        if CreatePipe(&mut read, &mut write, std::ptr::null(), 0) == 0 {
            return None;
        }
        let original = GetStdHandle(STD_ERROR_HANDLE);
        if original.is_null()
            || original == INVALID_HANDLE_VALUE
            || SetStdHandle(STD_ERROR_HANDLE, write) == 0
        {
            CloseHandle(read);
            CloseHandle(write);
            return None;
        }
        // The CRT's fd 2 usually wraps this very handle, and pointing fd 2 at
        // the pipe closes what it wrapped, so the relay writes through its own
        // duplicate.
        let mut kept: HANDLE = std::ptr::null_mut();
        let me = GetCurrentProcess();
        if DuplicateHandle(me, original, me, &mut kept, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
            SetStdHandle(STD_ERROR_HANDLE, original);
            CloseHandle(read);
            CloseHandle(write);
            return None;
        }
        // C code in this process (and `_write(2, ...)`) writes through the CRT's
        // fd 2, which still names the original file; point it at the pipe too.
        // Not relayed unless both are: native writes would pass in clear.
        if !crt_point_fd2(write) {
            SetStdHandle(STD_ERROR_HANDLE, original);
            CloseHandle(kept);
            CloseHandle(read);
            CloseHandle(write);
            return None;
        }
        Some(Redirect {
            reader: std::fs::File::from_raw_handle(read as _),
            original: std::fs::File::from_raw_handle(kept as _),
            write: write as usize,
        })
    }
}

#[cfg(not(any(unix, windows)))]
fn redirect_stderr() -> Option<Redirect> {
    None
}

/// Point stderr somewhere harmless and close this process's write end of the
/// relay pipe, so the relay reads end-of-file once every writer is done. True
/// once that is done.
///
/// Unix: `dup2` does not wait for a write running on fd 2, so this cannot
/// block and needs no budget.
#[cfg(unix)]
fn release_stderr(_relay: &Relay, _budget: std::time::Duration) -> bool {
    // SAFETY: swaps fd 2 for /dev/null, closing this process's pipe write end.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if null >= 0 {
            libc::dup2(null, 2);
            libc::close(null);
        }
    }
    true
}

/// Windows: flushing the C streams and repointing the CRT's fd 2 take the
/// locks a native thread holds while its C write to stderr is blocked (the
/// relay stalled on a destination nobody reads). So the release runs on its
/// own thread and is waited for only within `budget`; past it, exit goes on
/// and the stalled thread ends with the process.
#[cfg(windows)]
fn release_stderr(relay: &Relay, budget: std::time::Duration) -> bool {
    use std::os::windows::io::IntoRawHandle as _;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
    let write = relay.write;
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("toolport-stderr-release".into())
        .spawn(move || {
            // SAFETY: the NUL handle is leaked on purpose: it stays this
            // process's stderr until exit. The write end was ours alone once
            // stderr no longer names it; the CRT's fd 2 duplicate is replaced
            // (and so closed) by a NUL duplicate.
            unsafe {
                crt_flush();
                if let Ok(null) = std::fs::OpenOptions::new().write(true).open("NUL") {
                    let null = null.into_raw_handle();
                    crt_point_fd2(null as _);
                    SetStdHandle(STD_ERROR_HANDLE, null as _);
                }
                CloseHandle(write as _);
            }
            let _ = done_tx.send(());
        });
    spawned.is_ok() && done_rx.recv_timeout(budget).is_ok()
}

#[cfg(not(any(unix, windows)))]
fn release_stderr(_relay: &Relay, _budget: std::time::Duration) -> bool {
    true
}

/// Drain the stderr relay before an explicit exit, so the last lines (a fatal
/// error, a panic report) are not lost with the process. Bounded: a child still
/// holding the pipe open cannot delay exit past the budget.
pub fn flush_stderr_relay(budget: std::time::Duration) {
    let started = std::time::Instant::now();
    sync_stderr_relay(budget / 2);
    let Some(relay) = STDERR_RELAY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let released = release_stderr(&relay, budget.saturating_sub(started.elapsed()));
    drop(relay.to_writer);
    // Unreleased, the relay never reads end-of-file, so there is nothing to
    // wait for.
    let drained = released
        && relay
            .done
            .recv_timeout(budget.saturating_sub(started.elapsed()))
            .is_ok();
    if !drained {
        // The destination has stalled. A thread blocked writing into the
        // relay holds its C stream's lock, and exit flushes every C stream
        // under that lock (glibc's `exit`, the Windows C runtime's flush in
        // the release). Emptying the pipe lets that write finish and the
        // Set `discarding` before draining so the reader and writer cannot
        // split a secret across the drain boundary or flush a held prefix in
        // the clear, then empty the pipe so the blocked writer finishes and
        // releases its lock.
        relay
            .discarding
            .store(true, std::sync::atomic::Ordering::SeqCst);
        discard_relay_input(relay.read);
    }
}

/// Read and drop whatever reaches the relay pipe from now on, on a thread of
/// its own using the relay's owned duplicate of the read end so it stays valid
/// regardless of the reader thread's lifecycle.
fn discard_relay_input(read: Option<std::sync::Arc<std::fs::File>>) {
    use std::io::Read as _;
    let Some(own) = read else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("toolport-stderr-drain".into())
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match (&*own).read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
}

/// Record every panic, on any thread, with its message and location, then run
/// the previous hook so stderr still gets the usual report.
pub fn install_panic_hook(dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a non-text panic payload".to_string());
        let location = info
            .location()
            .map(|at| format!("{}:{}:{}", at.file(), at.line(), at.column()))
            .unwrap_or_else(|| "an unknown location".to_string());
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        append(
            &dir,
            &format!(
                "panic in thread '{thread}' at {location}: {}",
                message.replace('\n', " ")
            ),
        );
        previous(info);
        // A panic can end the process (abort, or the last thread) before the
        // relay writes the report it just received.
        sync_stderr_relay(std::time::Duration::from_millis(300));
    }));
}

/// How a previous daemon run ended, as `last-daemon-exit.json` stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviousExit {
    pub pid: u32,
    pub started_at_ms: u128,
    pub clean_shutdown: bool,
    /// The last panic that run recorded, or why none explains it.
    pub reason: String,
    pub detected_at_ms: u128,
    pub detected_by_pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunMarker {
    process: ProcessId,
    started_at_ms: u128,
}

fn marker_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(RUNS_DIR).join(format!("{pid}.json"))
}

/// The one-line note this daemon shows in `toolport_status`, if the run before
/// it ended badly.
static PREVIOUS_EXIT_NOTE: Mutex<Option<String>> = Mutex::new(None);

pub fn previous_exit_note() -> Option<String> {
    PREVIOUS_EXIT_NOTE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// How much of the end of each log [`last_panic_of`] reads. A panic is among
/// the last things a crashed daemon writes, and a log written before issue
/// #1437 was fixed can be gigabytes, so only its tail is read.
const PANIC_SCAN_BYTES: u64 = 2 * MAX_LOG_BYTES;

/// The last panic `pid` recorded in the current or previous log, from the
/// last [`PANIC_SCAN_BYTES`] of each.
fn last_panic_of(dir: &Path, pid: u32) -> Option<String> {
    let needle = format!(" pid={pid} panic ");
    // Newest first: the current log from its end, then the previous one.
    [log_path(dir), dir.join(format!("{LOG_FILE}.1"))]
        .iter()
        .filter_map(|path| log_tail(path, PANIC_SCAN_BYTES))
        .find_map(|log| {
            log.lines()
                .rev()
                .find_map(|line| line.split_once(&needle))
                .map(|(_, rest)| format!("panic {rest}"))
        })
}

/// The whole lines in the last `max` bytes of `path`: a line cut off by the
/// start of the tail is dropped.
fn log_tail(path: &Path, max: u64) -> Option<String> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max);
    // The byte before the tail too, to tell whether its first line is whole.
    let before = u64::from(start > 0);
    file.seek(std::io::SeekFrom::Start(start - before)).ok()?;
    let mut tail = Vec::new();
    file.take(max + before).read_to_end(&mut tail).ok()?;
    let whole = match tail.first() {
        Some(&b) if before == 1 && b != b'\n' => tail
            .iter()
            .position(|&b| b == b'\n')
            .map_or(tail.len(), |i| i + 1),
        _ => before as usize,
    }
    .min(tail.len());
    Some(String::from_utf8_lossy(&tail[whole..]).into_owned())
}

/// Start this daemon's run: find runs that ended without a clean exit, record
/// the latest for the app and `toolport_status`, and leave our own marker.
/// Returns the unclean end it found, if any.
pub fn begin_run(dir: &Path) -> Option<PreviousExit> {
    *DAEMON_DIR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dir.to_path_buf());
    let me = std::process::id();
    let mut found: Option<PreviousExit> = None;
    if let Ok(entries) = std::fs::read_dir(dir.join(RUNS_DIR)) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(marker) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<RunMarker>(&raw).ok())
            else {
                continue;
            };
            if marker.process.is_alive() {
                continue;
            }
            let _ = std::fs::remove_file(&path);
            if found
                .as_ref()
                .is_some_and(|newer| newer.started_at_ms >= marker.started_at_ms)
            {
                continue;
            }
            let reason = last_panic_of(dir, marker.process.pid).unwrap_or_else(|| {
                "no panic was recorded, so it was most likely killed (for example by a signal, \
                 the OOM killer or a logout)"
                    .to_string()
            });
            found = Some(PreviousExit {
                pid: marker.process.pid,
                started_at_ms: marker.started_at_ms,
                clean_shutdown: false,
                reason,
                detected_at_ms: now_ms(),
                detected_by_pid: me,
            });
        }
    }
    if let Some(exit) = &mut found {
        // The reason is copied from the log, so it is redacted like a log line,
        // under the lock the scrub rewrites this file with: a secret learned
        // while a scrub runs is still caught, and nothing is written unlocked.
        let path = dir.join(LAST_EXIT_FILE);
        let lock = crate::registry::lock_at(&path);
        exit.reason = crate::secret_redact::redact_log_text(&exit.reason).into_owned();
        if let (Ok(raw), Ok(_lock)) = (serde_json::to_string_pretty(&*exit), lock) {
            let _ = crate::registry::atomic_write(&path, &raw);
        }
        append(
            dir,
            &format!(
                "previous daemon pid={} ended without a clean shutdown: {}",
                exit.pid, exit.reason
            ),
        );
        *PREVIOUS_EXIT_NOTE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(format!(
            "The previous host daemon (pid {}) stopped without a clean shutdown: {}. \
             Details are in {LOG_FILE} in the data directory.",
            exit.pid, exit.reason
        ));
    }
    if let Some(process) = ProcessId::of(me) {
        let marker = RunMarker {
            process,
            started_at_ms: now_ms(),
        };
        let path = marker_path(dir, me);
        let _ = std::fs::create_dir_all(dir.join(RUNS_DIR));
        if let Ok(raw) = serde_json::to_string(&marker) {
            let _ = crate::registry::atomic_write(&path, &raw);
        }
    }
    append(dir, &format!("daemon start {}", env!("CARGO_PKG_VERSION")));
    found
}

/// Mark this run as ended cleanly. Call just before a deliberate exit.
pub fn end_run_cleanly(dir: &Path) {
    append(dir, "daemon clean exit");
    let _ = std::fs::remove_file(marker_path(dir, std::process::id()));
}

/// Whether what this process writes to stderr passes the secret redactor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StderrRedaction {
    /// [`install_stderr_redaction`] has not run in this process.
    NotInstalled,
    /// Redaction is wanted, but no secret is registered in this process yet, so
    /// there is nothing to redact: stderr is still the original and no relay
    /// runs. The first registration starts the relay before it returns.
    AwaitingSecret,
    /// Stderr is the relay: this process's writes, and those of every child that
    /// inherits stderr, are redacted before they reach the original destination.
    Relayed,
    /// The process had no stderr to begin with; stderr is the null device.
    NoStderr,
    /// The relay could not start, so stderr is the null device: what is written
    /// there is lost, never written unredacted.
    Silenced { reason: String },
    /// Neither the relay nor the null device could be put in place; stderr still
    /// goes where it did, unredacted.
    Unprotected { reason: String },
}

/// Also the lock the deferred start runs under, so a reader never sees
/// [`StderrRedaction::AwaitingSecret`] once a registration has started the relay.
static STDERR_REDACTION: Mutex<StderrRedaction> = Mutex::new(StderrRedaction::NotInstalled);

/// [`install_stderr_redaction`] ran in this process.
const LAZY_WANTED: u8 = 1;
/// A secret was registered in this process.
const LAZY_SEEN: u8 = 2;
/// The relay was started (or failed and stderr was silenced): nothing left to do.
const LAZY_DONE: u8 = 4;
/// Both halves set their bit with one read-modify-write on this one atomic, so
/// whichever comes second sees the other's bit and starts the relay; a store
/// and a load on two separate flags could each miss the other.
static LAZY_RELAY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Called by `secret_redact` each time a new secret value is registered. The
/// first one in a process that wants redaction starts the relay and returns
/// only once stderr is the relay (or the null device), so that secret is never
/// written unredacted. After that, and in a process that never wants redaction
/// once it has recorded one secret, every call is one atomic load.
pub fn secret_registered() {
    use std::sync::atomic::Ordering;
    let state = LAZY_RELAY.load(Ordering::Acquire);
    if state & LAZY_DONE != 0 || (state & LAZY_SEEN != 0 && state & LAZY_WANTED == 0) {
        return;
    }
    if LAZY_RELAY.fetch_or(LAZY_SEEN, Ordering::AcqRel) & LAZY_WANTED != 0 {
        // Also when another registration is starting it: this waits for it.
        start_relay();
    }
}

#[cfg(test)]
pub(crate) fn set_stderr_redaction_state_for_test(state: StderrRedaction) {
    *STDERR_REDACTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
}

/// What [`install_stderr_redaction`] achieved, for status reporting.
pub fn stderr_redaction_state() -> StderrRedaction {
    STDERR_REDACTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Route stderr through the redactor (see [`install_stderr_redactor`]) for every
/// Toolport process: each gateway mode and both desktop shells. Call it first
/// thing, before anything can write a secret to stderr.
///
/// A process with no secret has nothing to redact, so this only records that
/// redaction is wanted ([`StderrRedaction::AwaitingSecret`]); the relay's pipe
/// and threads start when the first secret is registered (at once, if one
/// already was). If the relay cannot start, stderr is pointed at the null device
/// rather than left unredacted, and [`stderr_redaction_state`] says why. Call
/// [`flush_stderr_relay`] before the process ends normally so its last lines are
/// not lost.
pub fn install_stderr_redaction() -> StderrRedaction {
    use std::sync::atomic::Ordering;
    // With no stderr at all there is nothing to relay to, and on Unix any file
    // opened later would take the free fd 2: point it at the null device now.
    if !has_stderr() {
        let mut state = STDERR_REDACTION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if LAZY_RELAY.fetch_or(LAZY_WANTED | LAZY_DONE, Ordering::AcqRel) & LAZY_DONE == 0 {
            *state = match silence_stderr() {
                Ok(()) => StderrRedaction::NoStderr,
                Err(error) => StderrRedaction::Unprotected {
                    reason: format!(
                        "stderr was closed and the null device could not replace it ({error})"
                    ),
                },
            };
        }
        return state.clone();
    }
    {
        let mut state = STDERR_REDACTION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *state == StderrRedaction::NotInstalled {
            *state = StderrRedaction::AwaitingSecret;
            // A panic that ends the process (the main thread's, or an abort)
            // must not take its own report with it. Set now rather than when the
            // relay starts: a registration may run inside a panic hook, where
            // the hook cannot be replaced. A no-op until the relay exists.
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                previous(info);
                sync_stderr_relay(std::time::Duration::from_millis(300));
            }));
        }
    }
    if LAZY_RELAY.fetch_or(LAZY_WANTED, Ordering::AcqRel) & LAZY_SEEN != 0 {
        start_relay();
    }
    stderr_redaction_state()
}

/// Start the relay once a secret exists and redaction is wanted, or fall back to
/// the null device. Idempotent; a concurrent caller waits for the first.
///
/// The switch loses and reorders nothing. On Unix, `dup2` replaces fd 2
/// atomically, and a `write(2)` resolves its descriptor once, on entry: each
/// write, even one in progress on another thread during the swap, lands whole in
/// the original file or whole in the pipe. Bytes written before the swap are
/// already in the original file; the relay writes only bytes written after it,
/// through a duplicate of the same open file (same offset), so a thread's later
/// lines always follow its earlier ones. Rust's stderr is unbuffered, so no
/// bytes wait in-process across the switch.
///
/// The swap holds Rust's stderr lock, so no Rust write is running on the
/// original when it happens. The relay shares the original's file offset, and
/// not every system serializes writes that share one (macOS does not): a write
/// still running there could overwrite the relay's first, or be overwritten.
/// On Windows, Rust fetches the standard error handle on every write, and
/// pointing the C runtime's fd 2 at the pipe closes the handle fd 2 wrapped
/// (usually that same handle) and clears the standard handle for a moment; the
/// lock keeps every Rust write wholly before or after it, and the C runtime's
/// own writes take its fd lock, which `_dup2` holds too. The lock is waited
/// for only while a write runs on the original, which never waits on the
/// relay. It is reentrant and always taken before ours, so a registering
/// thread that already holds it proceeds, and two registering threads take the
/// locks in one order. The relay's own threads take neither lock (their sync
/// uses `try_lock`), so they cannot block the start they would wait for.
fn start_relay() {
    use std::sync::atomic::Ordering;
    let _writers = std::io::stderr().lock();
    let mut state = STDERR_REDACTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if LAZY_RELAY.load(Ordering::Acquire) & LAZY_DONE != 0 {
        return;
    }
    let relayed = || {
        STDERR_RELAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    };
    if !relayed() {
        install_stderr_redactor();
    }
    *state = if relayed() {
        StderrRedaction::Relayed
    } else {
        let failure = std::io::Error::last_os_error();
        match silence_stderr() {
            Ok(()) => StderrRedaction::Silenced {
                reason: format!("the stderr redaction relay could not start ({failure})"),
            },
            Err(error) => StderrRedaction::Unprotected {
                reason: format!(
                    "the stderr redaction relay could not start ({failure}), and the null \
                     device could not replace stderr ({error})"
                ),
            },
        }
    };
    LAZY_RELAY.fetch_or(LAZY_DONE, Ordering::AcqRel);
}

#[cfg(unix)]
fn has_stderr() -> bool {
    // SAFETY: F_GETFD only reads the descriptor's flags.
    unsafe { libc::fcntl(2, libc::F_GETFD) >= 0 }
}

#[cfg(windows)]
fn has_stderr() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
    // SAFETY: reads the process's standard error handle.
    let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    !handle.is_null() && handle != INVALID_HANDLE_VALUE
}

#[cfg(not(any(unix, windows)))]
fn has_stderr() -> bool {
    true
}

/// Point fd 2 at `/dev/null`. Works even with no descriptor to spare: fd 2 is
/// closed first, so the reopen takes its slot.
#[cfg(unix)]
fn silence_stderr() -> std::io::Result<()> {
    // SAFETY: plain fd syscalls on descriptors this function opens, plus fd 2.
    unsafe {
        let mut null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if null < 0 {
            libc::close(2);
            null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if null < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        if null == 2 {
            // Children inherit stderr: keep fd 2 open across exec.
            libc::fcntl(2, libc::F_SETFD, 0);
            return Ok(());
        }
        let pointed = libc::dup2(null, 2);
        let error = std::io::Error::last_os_error();
        libc::close(null);
        if pointed < 0 {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn silence_stderr() -> std::io::Result<()> {
    use std::os::windows::io::IntoRawHandle as _;
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
    let null = std::fs::OpenOptions::new()
        .write(true)
        .open("NUL")?
        .into_raw_handle();
    // SAFETY: the NUL handle is leaked on purpose: it stays this process's stderr
    // until exit, and the CRT's fd 2 gets its own duplicate.
    unsafe {
        crt_flush();
        if !crt_point_fd2(null as _) {
            return Err(std::io::Error::other(
                "the C runtime's stderr could not be pointed at the null device",
            ));
        }
        if SetStdHandle(STD_ERROR_HANDLE, null as _) == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn silence_stderr() -> std::io::Result<()> {
    Err(std::io::Error::other("unsupported platform"))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;

    static RUN_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Makes [`super::crt_point_fd2`] fail, as a failed handle duplication or
    /// descriptor creation does.
    #[cfg(windows)]
    pub(super) static CRT_POINT_FAILS: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// Child half of the CRT fd 2 test: it changes the process's stderr.
    #[cfg(windows)]
    #[test]
    fn stderr_crt_point_fails_child() {
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
        if std::env::var_os("TOOLPORT_STDERR_CRT_FAILS_CHILD").is_none() {
            return;
        }
        CRT_POINT_FAILS.store(true, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: reads the process's standard error handle.
        let before = unsafe { GetStdHandle(STD_ERROR_HANDLE) } as usize;
        let redirected = redirect_stderr().is_some();
        let kept = unsafe { GetStdHandle(STD_ERROR_HANDLE) } as usize == before;
        let silenced = silence_stderr().is_ok();
        println!("redirected={redirected} kept={kept} silenced={silenced}");
    }

    /// Failure mode: when the C runtime's fd 2 could not be pointed at the
    /// relay (or the null device), the failure was ignored: stderr reported
    /// `Relayed` while native writes still reached the original in clear.
    #[cfg(windows)]
    #[test]
    fn stderr_is_not_protected_unless_the_crt_fd_is_redirected_too() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_crt_point_fails_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_CRT_FAILS_CHILD", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(
            stdout.contains("redirected=false kept=true silenced=false"),
            "{stdout}"
        );
    }

    /// Child half of `daemon_stderr_is_redacted_before_it_reaches_the_log`: runs in
    /// its own process, because it replaces the process's stderr.
    #[test]
    fn stderr_redactor_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_REDACT_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        crate::secret_redact::register("relay-server", "RELAY_TOKEN", &secret);
        crate::secret_redact::register("relay-server", "WRAP_TOKEN", "wrapsecretpartone4729318650");
        install_stderr_redactor();
        eprintln!("upstream said: invalid token {secret}");
        // A tool that wraps long values breaks one across lines.
        eprintln!("wrapped wrapsecretpartone\n4729318650 end");
        // A child that inherits fd 2 goes through the relay too.
        #[cfg(unix)]
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("echo child echoed {secret} >&2"))
            .status();
        #[cfg(windows)]
        let _ = std::process::Command::new("cmd")
            .args(["/C", &format!("echo child echoed {secret} 1>&2")])
            .status();
        // Native writes to fd 2, bypassing Rust's stderr: libc on Unix, the C
        // runtime's descriptor table on Windows (what C code in the process uses).
        let native = format!("native fd2 wrote {secret}\n");
        #[cfg(unix)]
        // SAFETY: writes a live buffer to fd 2.
        unsafe {
            libc::write(2, native.as_ptr().cast(), native.len());
        }
        #[cfg(windows)]
        {
            extern "C" {
                fn _write(fd: i32, buf: *const std::ffi::c_void, count: u32) -> i32;
            }
            // SAFETY: writes a live buffer to the CRT's fd 2.
            unsafe {
                _write(2, native.as_ptr().cast(), native.len() as u32);
            }
        }
        eprint!("partial line without newline {secret}");
        flush_stderr_relay(std::time::Duration::from_secs(5));
    }

    /// Child half of `stderr_partials_survive_an_abrupt_end`: the process ends
    /// with `abort`, which runs no exit path, so only the timer and the panic
    /// hook can have written what it printed.
    #[test]
    fn stderr_relay_abort_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_ABORT_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        crate::secret_redact::register("relay-server", "RELAY_TOKEN", &secret);
        install_stderr_redactor();
        let dir = std::env::temp_dir().join(format!("tp-abort-child-{}", std::process::id()));
        install_panic_hook(dir.clone());
        eprint!("unterminated before a pause {secret}");
        std::thread::sleep(std::time::Duration::from_millis(800));
        let _ = std::thread::spawn(move || panic!("worker failed holding {secret}")).join();
        let _ = std::fs::remove_dir_all(&dir);
        std::process::abort();
    }

    /// Child half of `a_secret_split_across_a_pause_is_never_written_in_part`.
    #[test]
    fn stderr_relay_pause_child() {
        if std::env::var_os("TOOLPORT_STDERR_PAUSE_CHILD").is_none() {
            return;
        }
        crate::secret_redact::register("relay-server", "PAUSE_TOKEN", "sk-PauseSecret123");
        install_stderr_redactor();
        let pause = || std::thread::sleep(PARTIAL_FLUSH_AFTER * 3);
        // Split inside a line, across a pause longer than the timed flush.
        eprint!("token=sk-Pa");
        pause();
        eprintln!("useSecret123 end");
        // Split at a line break, across a pause.
        eprintln!("wrapped sk-Pause");
        pause();
        eprintln!("Secret123 tail");
        // A tail that only looked like a start is written once the stream shows
        // it is not one.
        eprint!("ordinary sk-P");
        pause();
        eprintln!("lain words");
        flush_stderr_relay(std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_secret_split_across_a_pause_is_never_written_in_part() {
        let dir = scratch("stderr-pause");
        let log = dir.join("daemon.log");
        let file = std::fs::File::create(&log).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_relay_pause_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_PAUSE_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .stderr(file)
            .status()
            .unwrap();
        assert!(status.success());
        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("token=[secret:PAUSE_TOKEN] end\n"), "{text}");
        assert!(
            text.contains("wrapped [secret:PAUSE_TOKEN]\n tail\n"),
            "{text}"
        );
        assert!(text.contains("ordinary sk-Plain words\n"), "{text}");
        for piece in ["sk-Pa", "Secret123", "useSecret"] {
            assert!(
                !text.replace("sk-Plain", "").contains(piece),
                "{piece} written: {text}"
            );
        }
    }

    #[test]
    fn stderr_partials_survive_an_abrupt_end() {
        let dir = scratch("stderr-abort");
        let log = dir.join("daemon.log");
        let secret = "abort-canary-3Kp8-SECRET";
        let file = std::fs::File::create(&log).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_relay_abort_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_ABORT_CHILD", secret)
            .stdout(std::process::Stdio::null())
            .stderr(file)
            .status()
            .unwrap();
        assert!(!status.success(), "the child aborts");
        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!text.contains(secret), "{text}");
        assert!(
            text.contains("unterminated before a pause [secret:RELAY_TOKEN]"),
            "an unterminated line is written on the timer: {text}"
        );
        assert!(
            text.contains("worker failed holding [secret:RELAY_TOKEN]"),
            "the panic report is drained before the process can end: {text}"
        );
    }

    /// The detached daemon's stderr is a file the OS writes directly; without the
    /// relay an `eprintln!` or an inheriting child would put a secret in daemon.log.
    /// Runs on every CI OS (Linux, macOS and Windows headless core groups).
    #[test]
    fn daemon_stderr_is_redacted_before_it_reaches_the_log() {
        let dir = scratch("stderr-redact");
        let log = dir.join("daemon.log");
        let secret = "relay-canary-7Hq2-SECRET";
        let file = std::fs::File::create(&log).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_redactor_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_REDACT_CHILD", secret)
            .stdout(std::process::Stdio::null())
            .stderr(file)
            .status()
            .unwrap();
        assert!(status.success());
        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!text.contains(secret), "{text}");
        assert!(
            text.contains("upstream said: invalid token [secret:RELAY_TOKEN]"),
            "{text}"
        );
        assert!(text.contains("child echoed [secret:RELAY_TOKEN]"), "{text}");
        assert!(
            text.contains("wrapped [secret:WRAP_TOKEN]\n end")
                && !text.contains("wrapsecretpartone")
                && !text.contains("4729318650"),
            "a secret broken across a line break: {text}"
        );
        assert!(
            text.contains("native fd2 wrote [secret:RELAY_TOKEN]"),
            "native fd 2 writes (the CRT's on Windows) are relayed: {text}"
        );
        assert!(
            text.contains("partial line without newline [secret:RELAY_TOKEN]"),
            "the last unterminated line is flushed, redacted: {text}"
        );
    }

    /// Child half of `a_relay_that_cannot_start_silences_stderr`: leaves room for
    /// one new descriptor, and the relay's pipe needs two.
    #[cfg(unix)]
    #[test]
    fn stderr_relay_unavailable_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_UNAVAILABLE_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        crate::secret_redact::register("relay-server", "RELAY_TOKEN", &secret);
        // SAFETY: F_GETFD probes descriptors; the limit is restored below.
        let (lowest, old) = unsafe {
            let lowest = (0..)
                .find(|fd| libc::fcntl(*fd, libc::F_GETFD) < 0)
                .unwrap();
            let mut old: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut old), 0);
            (lowest, old)
        };
        let tight = libc::rlimit {
            rlim_cur: (lowest + 1) as libc::rlim_t,
            rlim_max: old.rlim_max,
        };
        // SAFETY: lowers this child process's own soft descriptor limit.
        unsafe {
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &tight), 0);
        }
        let state = install_stderr_redaction();
        // SAFETY: restores the soft limit read above.
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &old);
        }
        eprintln!("written after a failed relay start {secret}");
        println!("state={state:?}");
        println!("recorded={:?}", stderr_redaction_state());
    }

    #[cfg(unix)]
    #[test]
    fn a_relay_that_cannot_start_silences_stderr() {
        let dir = scratch("stderr-unavailable");
        let err = dir.join("stderr.txt");
        let secret = "unavailable-canary-9Wd4-SECRET";
        let file = std::fs::File::create(&err).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_relay_unavailable_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_UNAVAILABLE_CHILD", secret)
            .stderr(file)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let text = std::fs::read_to_string(&err).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(output.status.success(), "{stdout}");
        assert!(!text.contains(secret), "{text}");
        assert!(
            !text.contains("written after a failed relay start"),
            "stderr points at the null device: {text}"
        );
        assert!(
            stdout
                .contains("state=Silenced { reason: \"the stderr redaction relay could not start"),
            "{stdout}"
        );
        assert!(stdout.contains("recorded=Silenced"), "{stdout}");
    }

    /// What fd 2 is right now: an identity to compare, and whether it is a pipe.
    #[cfg(unix)]
    fn stderr_identity() -> (u64, u64, bool) {
        // SAFETY: fstat fills a zeroed struct for fd 2.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::fstat(2, &mut st), 0);
            (
                st.st_dev as u64,
                st.st_ino as u64,
                st.st_mode & libc::S_IFMT == libc::S_IFIFO,
            )
        }
    }

    #[cfg(windows)]
    fn stderr_identity() -> (u64, u64, bool) {
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
        // SAFETY: reads the standard error handle and asks its type.
        unsafe {
            let handle = GetStdHandle(STD_ERROR_HANDLE);
            (handle as u64, 0, GetFileType(handle) == FILE_TYPE_PIPE)
        }
    }

    /// Whether any relay machinery exists in this process: the relay itself, or
    /// (on Linux, where threads can be listed) one of its threads.
    fn relay_running() -> bool {
        let relay = STDERR_RELAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        #[cfg(target_os = "linux")]
        let threads = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .flatten()
            .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
            .any(|name| name.starts_with("toolport-stderr"));
        #[cfg(not(target_os = "linux"))]
        let threads = false;
        relay || threads
    }

    /// Child half of the lazy relay tests: wants redaction with no secret known,
    /// then learns one while another thread keeps writing.
    #[test]
    fn stderr_lazy_relay_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_LAZY_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        let before = stderr_identity();
        let state = install_stderr_redaction();
        let after = stderr_identity();
        println!("state={state:?}");
        println!("recorded={:?}", stderr_redaction_state());
        println!("unchanged={} pipe={}", after == before, after.2);
        println!("relay={}", relay_running());
        let warnings = crate::secret_redact::status_notes()
            .into_iter()
            .filter(|note| note.contains("stderr"))
            .count();
        println!("stderr-warnings={warnings}");
        eprintln!("before switch 1");
        eprintln!("before switch 2");
        // One thread writes a numbered stream across the switch; every line must
        // arrive, in order.
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&progress);
        let writer = std::thread::spawn(move || {
            for i in 0..3000 {
                eprintln!("seq {i}");
                seen.store(i + 1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        while progress.load(std::sync::atomic::Ordering::SeqCst) < 500 {
            std::thread::yield_now();
        }
        crate::secret_redact::register("lazy-server", "LAZY_TOKEN", &secret);
        // Registration returned, so the relay is in place: this is redacted.
        eprintln!("after switch {secret}");
        println!(
            "registered relay={} pipe={} recorded={:?}",
            relay_running(),
            stderr_identity().2,
            stderr_redaction_state()
        );
        writer.join().unwrap();
        let native = format!("native after switch {secret}\n");
        #[cfg(unix)]
        // SAFETY: writes a live buffer to fd 2.
        unsafe {
            libc::write(2, native.as_ptr().cast(), native.len());
        }
        #[cfg(windows)]
        {
            extern "C" {
                fn _write(fd: i32, buf: *const std::ffi::c_void, count: u32) -> i32;
            }
            // SAFETY: writes a live buffer to the CRT's fd 2.
            unsafe {
                _write(2, native.as_ptr().cast(), native.len() as u32);
            }
        }
        eprintln!("last line {secret}");
        flush_stderr_relay(std::time::Duration::from_secs(5));
    }

    fn run_lazy_child(label: &str, secret: &str) -> (String, String) {
        let dir = scratch(label);
        let err = dir.join("stderr.txt");
        let file = std::fs::File::create(&err).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_lazy_relay_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_LAZY_CHILD", secret)
            .stderr(file)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let text = std::fs::read_to_string(&err).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(output.status.success(), "{stdout}\n{text}");
        (stdout, text)
    }

    /// Child half of the backpressure test: stderr is a pipe nobody reads,
    /// and a thread writes far more than any bound into it.
    #[cfg(target_os = "linux")]
    #[test]
    fn stderr_blocked_destination_child() {
        if std::env::var_os("TOOLPORT_STDERR_BLOCKED_CHILD").is_none() {
            return;
        }
        let rss_kb = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap()
        };
        let _ = install_stderr_redaction();
        crate::secret_redact::register("blocked-server", "BLOCKED", "blocked-canary-2Wn8-SECRET");
        let before = rss_kb();
        std::thread::spawn(|| {
            let line = "x".repeat(8191);
            for _ in 0..8192 {
                eprintln!("{line}");
            }
        });
        std::thread::sleep(std::time::Duration::from_secs(2));
        if std::env::var_os("TOOLPORT_STDERR_BLOCKED_SYNC").is_some() {
            // The writer above holds Rust's stderr lock in a blocked write.
            let started = std::time::Instant::now();
            sync_stderr_relay(std::time::Duration::from_millis(500));
            println!("sync-ms={}", started.elapsed().as_millis());
        }
        println!("rss-growth-kb={}", rss_kb().saturating_sub(before));
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        // The writer is blocked on stderr for good: end without draining it.
        std::process::exit(0);
    }

    /// Failure mode: when stderr's destination stops reading (an MCP client
    /// that never drains the pipe), the relay keeps reading into an unbounded
    /// queue, so a noisy process grows without limit instead of being slowed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relay_whose_destination_blocks_holds_bounded_memory() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_blocked_destination_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_BLOCKED_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = String::new();
        std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut stdout).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "{stdout}");
        let growth: u64 = stdout
            .lines()
            .find_map(|l| l.split_once("rss-growth-kb=").map(|(_, v)| v))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| panic!("{stdout}"));
        // 64 MiB was written; the queue holds at most 64 chunks of 8 KiB.
        assert!(growth < 16 * 1024, "grew {growth} KiB");
    }

    /// Failure mode: with stderr's destination stalled and another thread
    /// holding Rust's stderr lock in a blocked write, a sync (a panic, a
    /// signal, an exit) flushed stderr first and so waited on that lock for
    /// good, past its budget, and the signal was never re-raised.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sync_returns_within_its_budget_while_a_blocked_writer_holds_stderr() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_blocked_destination_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STDERR_BLOCKED_CHILD", "1")
            .env("TOOLPORT_STDERR_BLOCKED_SYNC", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = String::new();
            let _ = std::io::Read::read_to_string(&mut out, &mut stdout);
            let _ = tx.send(stdout);
        });
        let stdout = rx.recv_timeout(std::time::Duration::from_secs(20));
        let _ = child.kill();
        let _ = child.wait();
        let stdout = stdout.expect("the sync never returned");
        let ms: u64 = stdout
            .lines()
            .find_map(|l| l.split_once("sync-ms=").map(|(_, v)| v))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| panic!("{stdout}"));
        assert!(ms < 2000, "the sync took {ms} ms");
    }

    /// Child half of the in-flight-write test: a thread holds Rust's stderr
    /// lock (as a write does while it runs) while another registers a secret.
    #[cfg(unix)]
    #[test]
    fn stderr_inflight_write_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_INFLIGHT_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        let _ = install_stderr_redaction();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let lock = std::io::stderr().lock();
            held_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            drop(lock);
        });
        held_rx.recv().unwrap();
        let registrant = std::thread::spawn(move || {
            crate::secret_redact::register("inflight-server", "INFLIGHT_TOKEN", &secret);
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        println!("swapped-while-held={}", stderr_identity().2);
        go_tx.send(()).unwrap();
        holder.join().unwrap();
        registrant.join().unwrap();
        println!("swapped-after={}", stderr_identity().2);
        let line = b"relayed after release\n";
        // SAFETY: writes a live buffer to fd 2.
        unsafe {
            libc::write(2, line.as_ptr().cast(), line.len());
        }
        flush_stderr_relay(std::time::Duration::from_secs(5));
    }

    /// Failure mode: stderr is swapped while a Rust write is still running on
    /// the original. The relay shares its offset, and where writes on it are
    /// not serialized (macOS) one overwrites the other: lines written right
    /// after the switch were lost.
    #[cfg(unix)]
    #[test]
    fn the_relay_waits_for_a_write_running_on_the_original_stderr() {
        let dir = scratch("stderr-inflight");
        let err = dir.join("stderr.txt");
        let file = std::fs::File::create(&err).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_inflight_write_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                "TOOLPORT_STDERR_INFLIGHT_CHILD",
                "inflight-canary-7Qz2-SECRET",
            )
            .stderr(file)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let text = std::fs::read_to_string(&err).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(output.status.success(), "{stdout}\n{text}");
        assert!(stdout.contains("swapped-while-held=false"), "{stdout}");
        assert!(stdout.contains("swapped-after=true"), "{stdout}");
        assert!(text.contains("relayed after release\n"), "{text}");
    }

    /// Write to stderr through C stdio until the write blocks, holding that
    /// stream's lock from then on: a native library stuck in a C write.
    /// Exit flushes every C stream under its lock (glibc's `exit`, the
    /// Windows C runtime's flush), so it waits on this one.
    #[cfg(unix)]
    fn c_stderr_flood() {
        let line = [b'c'; 4096];
        // SAFETY: a stream of its own over fd 2, unbuffered, written from a
        // live buffer; it is never closed.
        unsafe {
            let stream = libc::fdopen(libc::dup(2), c"w".as_ptr());
            assert!(!stream.is_null());
            libc::setvbuf(stream, std::ptr::null_mut(), libc::_IONBF, 0);
            for _ in 0..FLOOD_LINES {
                libc::fwrite(line.as_ptr().cast(), 1, line.len(), stream);
            }
        }
    }

    /// 4 MiB per writer: far past the relay's queue and both pipes, so each
    /// writer blocks; and finite, so one that is let go finishes, as a real
    /// writer does.
    const FLOOD_LINES: usize = 1024;

    /// The same through the C runtime's own stderr stream.
    #[cfg(windows)]
    fn c_stderr_flood() {
        extern "C" {
            fn __acrt_iob_func(index: u32) -> *mut std::ffi::c_void;
            fn fwrite(
                buffer: *const std::ffi::c_void,
                size: usize,
                count: usize,
                stream: *mut std::ffi::c_void,
            ) -> usize;
        }
        let line = [b'c'; 4096];
        // SAFETY: the CRT's stderr stream, written from a live buffer.
        unsafe {
            let stream = __acrt_iob_func(2);
            for _ in 0..FLOOD_LINES {
                fwrite(line.as_ptr().cast(), 1, line.len(), stream);
            }
        }
    }

    /// Child half of the stalled-exit test: the relay is running and stderr's
    /// destination is a pipe nobody reads, so a Rust writer and a C writer are
    /// both stuck, holding their locks, when the process exits.
    #[test]
    fn stderr_stalled_exit_child() {
        let Some(secret) = std::env::var_os("TOOLPORT_STDERR_STALLED_CHILD") else {
            return;
        };
        let secret = secret.to_string_lossy().to_string();
        let _ = install_stderr_redaction();
        crate::secret_redact::register("stalled-server", "STALLED_TOKEN", &secret);
        let state = stderr_redaction_state();
        println!("state={state:?}");
        assert_eq!(state, StderrRedaction::Relayed);
        std::thread::spawn(|| {
            let line = "r".repeat(4095);
            for _ in 0..FLOOD_LINES {
                eprintln!("{line}");
            }
        });
        std::thread::spawn(c_stderr_flood);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let started = std::time::Instant::now();
        flush_stderr_relay(std::time::Duration::from_millis(500));
        println!("flushed-ms={}", started.elapsed().as_millis());
        // How every explicit exit ends (`telemetry::exit_with`).
        std::process::exit(0);
    }

    /// Failure mode: with stderr's destination stalled (a client that stopped
    /// reading it), exit waited on a C writer stuck behind it and never came:
    /// glibc's `exit` and the Windows C runtime's flush both take the lock that
    /// writer holds through its blocked write.
    #[test]
    fn exit_is_bounded_while_stderr_is_stalled() {
        use std::io::Read as _;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_stalled_exit_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                "TOOLPORT_STDERR_STALLED_CHILD",
                "stalled-canary-2Wp6-SECRET",
            )
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Held open and never read, so the relay's destination fills and stalls.
        let stalled = child.stderr.take();
        // A hang never ends; this only absorbs a slow start on a loaded runner.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let mut stdout = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut stdout);
        drop(stalled);
        assert!(stdout.contains("state=Relayed"), "{stdout}");
        assert!(
            status.is_some_and(|status| status.success()),
            "the child did not exit: {stdout}"
        );
        let flushed: u128 = stdout
            .lines()
            .find_map(|line| line.strip_prefix("flushed-ms="))
            .and_then(|ms| ms.trim().parse().ok())
            .unwrap_or_else(|| panic!("{stdout}"));
        assert!(flushed < 2_000, "the flush took {flushed} ms: {stdout}");
    }

    /// Setting `discarding` before starting the drain stops `relay_writer` from
    /// flushing a held secret prefix in the clear or writing chunks sent right
    /// before the reader stops.
    #[test]
    fn discarding_drops_held_secret_prefix_and_later_chunks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let _lock = crate::registry::data_dir_test_lock();
        let dir = scratch("discard-held-prefix");
        let _data = crate::registry::DataDirOverride::set(&dir);
        let log = log_path(&dir);
        let secret = "sk-DiscardSplitSecret99";
        crate::secret_redact::register("discard-srv", "DISCARD_TOK", secret);
        let discarding = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::sync_channel::<RelayMsg>(8);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let file = crate::registry::open_append_private(&log).unwrap();
        let writer_discarding = std::sync::Arc::clone(&discarding);
        let handle = std::thread::spawn(move || {
            relay_writer(rx, file, done_tx, writer_discarding);
        });

        tx.send(RelayMsg::Data(b"before\nlead sk-Discard".to_vec()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let current = std::fs::read_to_string(&log).unwrap_or_default();
            if current.contains("before\nlead ") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("before\nlead "),
            "relay_writer should flush text before the held prefix"
        );

        discarding.store(true, Ordering::SeqCst);
        tx.send(RelayMsg::Data(b"SplitSecret99\nfollowing line\n".to_vec()))
            .unwrap();
        drop(tx);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        handle.join().unwrap();

        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(text, "before\nlead ");
    }

    #[cfg(unix)]
    #[test]
    fn stderr_healthy_flush_child() {
        if std::env::var_os("TOOLPORT_HEALTHY_FLUSH_CHILD").is_none() {
            return;
        }
        let discarding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::sync_channel::<RelayMsg>(4);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for msg in rx {
                if let RelayMsg::Sync(ack) = msg {
                    let _ = ack.send(());
                }
            }
            let _ = done_tx.send(());
        });
        *STDERR_RELAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Relay {
            done: done_rx,
            to_writer: tx,
            busy: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            discarding: std::sync::Arc::clone(&discarding),
            read: None,
        });
        flush_stderr_relay(std::time::Duration::from_secs(5));
        assert!(
            !discarding.load(std::sync::atomic::Ordering::SeqCst),
            "healthy flush must wait for the relay to drain rather than discarding"
        );
    }

    /// Pin Unix `release_stderr`: a healthy flush must wait for the relay's
    /// drain rather than falling through to `discarding`.
    #[cfg(unix)]
    #[test]
    fn healthy_flush_waits_for_relay_before_exit() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_healthy_flush_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_HEALTHY_FLUSH_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn stderr_stalled_flush_flag_child() {
        if std::env::var_os("TOOLPORT_STALLED_FLUSH_FLAG_CHILD").is_none() {
            return;
        }
        let discarding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, _rx) = std::sync::mpsc::sync_channel::<RelayMsg>(4);
        let (_done_tx, done_rx) = std::sync::mpsc::channel();
        *STDERR_RELAY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Relay {
            done: done_rx,
            to_writer: tx,
            busy: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            discarding: std::sync::Arc::clone(&discarding),
            read: None,
        });
        flush_stderr_relay(std::time::Duration::from_millis(20));
        assert!(
            discarding.load(std::sync::atomic::Ordering::SeqCst),
            "timed-out flush must set discarding before draining"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stalled_flush_sets_discarding_flag() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_log::tests::stderr_stalled_flush_flag_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TOOLPORT_STALLED_FLUSH_FLAG_CHILD", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Failure mode: every process that wants redaction starts the relay (two
    /// threads, a pipe, a signal thread) at once, though most installs never
    /// register a secret and so have nothing to redact.
    #[test]
    fn a_process_without_secrets_keeps_its_stderr_and_starts_no_relay() {
        let (stdout, _) = run_lazy_child("stderr-lazy-idle", "lazy-canary-4Nf7-SECRET");
        assert!(stdout.contains("state=AwaitingSecret"), "{stdout}");
        assert!(stdout.contains("recorded=AwaitingSecret"), "{stdout}");
        assert!(stdout.contains("unchanged=true pipe=false"), "{stdout}");
        assert!(stdout.contains("relay=false"), "{stdout}");
        assert!(stdout.contains("stderr-warnings=0"), "{stdout}");
    }

    /// Failure mode: the relay starts after the first secret is learned, but the
    /// registration returns before stderr is swapped (the secret is written in
    /// the clear), or lines written across the swap are lost or reordered.
    #[test]
    fn the_first_secret_starts_the_relay_without_losing_or_reordering_output() {
        let secret = "lazy-canary-4Nf7-SECRET";
        let (stdout, text) = run_lazy_child("stderr-lazy-switch", secret);
        assert!(
            stdout.contains("registered relay=true pipe=true recorded=Relayed"),
            "{stdout}"
        );
        assert!(!text.contains(secret), "{text}");
        assert!(
            text.contains("after switch [secret:LAZY_TOKEN]\n"),
            "{text}"
        );
        assert!(
            text.contains("native after switch [secret:LAZY_TOKEN]\n"),
            "{text}"
        );
        assert!(text.contains("last line [secret:LAZY_TOKEN]"), "{text}");
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {text}"))
        };
        assert!(at("before switch 1\n") < at("before switch 2\n"));
        assert!(at("before switch 2\n") < at("seq 0\n"));
        assert!(at("native after switch") < at("last line"));
        let seq: Vec<usize> = text
            .lines()
            .filter_map(|line| line.strip_prefix("seq "))
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(seq, (0..3000).collect::<Vec<_>>(), "lost or reordered");
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "toolport-daemon-log-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_dead_run_without_a_clean_exit_is_reported_with_its_panic() {
        let _run = RUN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = scratch("unclean");
        let me = ProcessId::of(std::process::id()).unwrap();
        // A run whose pid is now someone else: same pid, another start time.
        let dead = ProcessId {
            pid: me.pid + 1_000_000,
            start: 1,
        };
        std::fs::create_dir_all(dir.join(RUNS_DIR)).unwrap();
        std::fs::write(
            marker_path(&dir, dead.pid),
            serde_json::to_string(&RunMarker {
                process: dead,
                started_at_ms: 5,
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            log_path(&dir),
            format!(
                "1 pid={} panic in thread 'router' at src/router.rs:1:2: boom\n",
                dead.pid
            ),
        )
        .unwrap();

        let exit = begin_run(&dir).expect("the unclean run is found");
        assert_eq!(exit.pid, dead.pid);
        assert!(!exit.clean_shutdown);
        assert!(
            exit.reason.contains("src/router.rs:1:2: boom"),
            "{}",
            exit.reason
        );
        let stored: PreviousExit =
            serde_json::from_str(&std::fs::read_to_string(dir.join(LAST_EXIT_FILE)).unwrap())
                .unwrap();
        assert_eq!(stored, exit);
        assert!(previous_exit_note().unwrap().contains("boom"));
        assert!(!marker_path(&dir, dead.pid).exists());
        assert!(marker_path(&dir, me.pid).exists());

        // A clean exit leaves nothing for the next start to report.
        end_run_cleanly(&dir);
        assert!(!marker_path(&dir, me.pid).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reused_own_pid_is_reported_and_a_live_run_is_preserved() {
        let _run = RUN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = scratch("reused-pid");
        let me = ProcessId::of(std::process::id()).unwrap();
        std::fs::create_dir_all(dir.join(RUNS_DIR)).unwrap();
        let path = marker_path(&dir, me.pid);
        std::fs::write(
            &path,
            serde_json::to_string(&RunMarker {
                process: ProcessId {
                    pid: me.pid,
                    start: me.start + 1,
                },
                started_at_ms: 5,
            })
            .unwrap(),
        )
        .unwrap();
        let exit = begin_run(&dir).expect("a stale start time is a different run");
        assert_eq!(exit.pid, me.pid);
        assert_eq!(exit.started_at_ms, 5);
        let current: RunMarker =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(current.process, me);
        assert!(
            begin_run(&dir).is_none(),
            "the live identity is not an exit"
        );
        assert!(path.exists());
        end_run_cleanly(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_log_rotates_and_keeps_one_previous_file() {
        let dir = scratch("rotate");
        std::fs::write(log_path(&dir), vec![b'x'; MAX_LOG_BYTES as usize]).unwrap();
        append(&dir, "after the cap");
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        assert!(current.contains("after the cap"));
        assert!(current.len() < 1024);
        assert_eq!(
            std::fs::metadata(dir.join(format!("{LOG_FILE}.1")))
                .unwrap()
                .len(),
            MAX_LOG_BYTES
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Failure mode: `append` redacts and writes without the log's lock, so a
    /// line written while a scrub masks `daemon.log` keeps a secret the scrub
    /// just learned.
    #[test]
    fn append_waits_for_the_scrub_lock_and_redacts_inside_it() {
        let _data_lock = crate::registry::data_dir_test_lock();
        let dir = scratch("scrub-append");
        let _data = crate::registry::DataDirOverride::set(&dir);
        let target = dir.clone();
        let text = crate::secret_redact::append_during_scrub_for_test(
            &log_path(&dir),
            ("daemon-log-lock", "TOKEN", "daemon-late-token-R7wQ4zNc"),
            move || append(&target, "relay saw daemon-late-token-R7wQ4zNc"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("relay saw "), "{text}");
        assert!(!text.contains("daemon-late-token-R7wQ4zNc"), "{text}");
    }

    /// Failure mode: rotation renames `daemon.log` over `daemon.log.1` while a
    /// scrub holds `daemon.log.1`, so the scrub masks a file that is then
    /// replaced by one it never saw.
    #[test]
    fn rotation_waits_for_both_log_locks() {
        let dir = scratch("rotate-lock");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        std::fs::write(&previous, "OLD PREVIOUS\n").unwrap();
        std::fs::write(log_path(&dir), vec![b'x'; MAX_LOG_BYTES as usize]).unwrap();
        let held = crate::registry::lock_at(&previous).unwrap();
        let target = dir.clone();
        let writer = std::thread::spawn(move || append(&target, "after the cap"));
        std::thread::sleep(std::time::Duration::from_millis(400));
        let during = std::fs::read_to_string(&previous).unwrap();
        drop(held);
        writer.join().unwrap();
        let after = std::fs::metadata(&previous).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            during == "OLD PREVIOUS\n",
            "rotated under a held lock ({} bytes)",
            during.len()
        );
        assert_eq!(after, MAX_LOG_BYTES, "rotated once the lock freed");
    }

    /// Failure mode: `last-daemon-exit.json` copies a panic line from the log and
    /// is written without the scrub's lock or redaction, so a secret in that
    /// line (learned while the file is scrubbed) stays in the clear.
    #[test]
    fn last_exit_record_waits_for_the_scrub_lock_and_is_redacted() {
        let _run = RUN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _data_lock = crate::registry::data_dir_test_lock();
        let dir = scratch("exit-lock");
        let _data = crate::registry::DataDirOverride::set(&dir);
        let me = ProcessId::of(std::process::id()).unwrap();
        let dead = ProcessId {
            pid: me.pid + 1_000_000,
            start: 1,
        };
        std::fs::create_dir_all(dir.join(RUNS_DIR)).unwrap();
        std::fs::write(
            marker_path(&dir, dead.pid),
            serde_json::to_string(&RunMarker {
                process: dead,
                started_at_ms: 5,
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            log_path(&dir),
            format!(
                "1 pid={} panic in thread 'router' at src/router.rs:1:2: bad exit-late-key-M2xP8vKs\n",
                dead.pid
            ),
        )
        .unwrap();
        let target = dir.clone();
        let text = crate::secret_redact::append_during_scrub_for_test(
            &dir.join(LAST_EXIT_FILE),
            ("daemon-exit-lock", "KEY", "exit-late-key-M2xP8vKs"),
            move || {
                begin_run(&target).expect("the unclean run is found");
            },
        );
        end_run_cleanly(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("src/router.rs:1:2: bad "), "{text}");
        assert!(!text.contains("exit-late-key-M2xP8vKs"), "{text}");
    }

    fn relay_into(dir: &Path) -> RelayOut {
        let file = crate::registry::open_append_private(&log_path(dir)).unwrap();
        RelayOut::rotating(file, dir.to_path_buf())
    }

    fn line_of(n: usize) -> String {
        format!("[warn] resource collision gitlab://project/{n:08} kept on a, refused on b\n")
    }

    /// Issue #1437: the cap was only checked when the log was opened, so one
    /// noisy daemon run grew `daemon.log` to 4.93 GB. The relay now rotates it
    /// as it writes: neither file passes the cap by more than one write, and
    /// the newest lines are in `daemon.log`.
    #[test]
    fn the_relay_rotates_daemon_log_as_it_grows() {
        let dir = scratch("relay-rotate");
        let mut relay = relay_into(&dir);
        let line_len = line_of(0).len() as u64;
        let lines = (3 * MAX_LOG_BYTES / line_len) as usize + 10;
        for n in 0..lines {
            relay.data(line_of(n).as_bytes());
        }
        relay.drain();
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        let previous = std::fs::read_to_string(dir.join(format!("{LOG_FILE}.1"))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let bound = MAX_LOG_BYTES + 4 * line_len;
        assert!(
            current.len() as u64 <= bound,
            "daemon.log {}",
            current.len()
        );
        assert!(
            previous.len() as u64 <= bound,
            "daemon.log.1 {}",
            previous.len()
        );
        assert!(
            previous.len() as u64 >= MAX_LOG_BYTES,
            "rotated only when full"
        );
        assert!(
            current.ends_with(&line_of(lines - 1)),
            "the newest line is kept"
        );
        // Nothing is lost or torn between the two files.
        let both = format!("{previous}{current}");
        let first: usize = both[both.find("project/").unwrap() + 8..][..8]
            .parse()
            .unwrap();
        for n in first..lines {
            assert!(both.contains(&line_of(n)), "line {n} is whole");
        }
        assert_eq!(both.lines().count(), lines - first);
    }

    /// A scrub masking `daemon.log.1` holds its lock; the relay must not wait
    /// for it (every stderr writer in the daemon would stall behind it), and
    /// rotates once the lock is free.
    #[test]
    fn the_relay_never_waits_for_a_held_log_lock_and_rotates_later() {
        let dir = scratch("relay-rotate-held");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        std::fs::write(&previous, "OLD PREVIOUS\n").unwrap();
        let held = crate::registry::lock_at(&previous).unwrap();
        let mut relay = relay_into(&dir);
        let line_len = line_of(0).len() as u64;
        let started = std::time::Instant::now();
        let mut n = 0;
        while std::fs::metadata(log_path(&dir)).unwrap().len() < MAX_LOG_BYTES + line_len {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        // A few more writes, each of which could have tried the held lock.
        for _ in 0..100 {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the relay waited for the held lock"
        );
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "OLD PREVIOUS\n"
        );
        drop(held);
        let retry_lines = (ROTATE_RETRY_BYTES / line_len) as usize + 2;
        for _ in 0..retry_lines {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        relay.drain();
        let previous_len = std::fs::metadata(&previous).unwrap().len();
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(previous_len >= MAX_LOG_BYTES, "rotated once the lock freed");
        assert!((current.len() as u64) < MAX_LOG_BYTES);
        assert!(current.ends_with(&line_of(n - 1)));
    }

    /// Another process rotated `daemon.log` under the relay (a daemon start
    /// renames it): the relay was left writing into `daemon.log.1`, and at
    /// the cap it moves on to the current `daemon.log` rather than renaming
    /// that one away.
    #[test]
    fn the_relay_follows_a_log_rotated_by_someone_else() {
        let dir = scratch("relay-rotate-other");
        let mut relay = relay_into(&dir);
        relay.data(b"before the rename\n");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        std::fs::rename(log_path(&dir), &previous).unwrap();
        std::fs::write(log_path(&dir), "new daemon start\n").unwrap();
        let mut n = 0;
        while std::fs::metadata(&previous).unwrap().len() < MAX_LOG_BYTES {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        relay.data(b"after the cap\n");
        relay.drain();
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(current.starts_with("new daemon start\n"), "{current:.80}");
        assert!(current.ends_with("after the cap\n"), "{current:.80}");
    }

    /// A relay whose destination is not the daemon's `daemon.log` (a
    /// terminal, a client's pipe, any other file) is never rotated.
    #[test]
    fn only_the_daemons_own_log_is_rotated() {
        let dir = scratch("relay-not-daemon-log");
        let other = dir.join("elsewhere.log");
        let file = crate::registry::open_append_private(&other).unwrap();
        assert!(!is_log_of(&file, &log_path(&dir)));
        let mut relay = RelayOut::new(file);
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..(2 * MAX_LOG_BYTES as usize / chunk.len()) {
            relay.data(&chunk);
        }
        relay.data(b"\n");
        relay.drain();
        assert!(std::fs::metadata(&other).unwrap().len() > 2 * MAX_LOG_BYTES);
        assert!(!dir.join(format!("{LOG_FILE}.1")).exists());
        let file = crate::registry::open_append_private(&log_path(&dir)).unwrap();
        assert!(is_log_of(&file, &log_path(&dir)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A killed daemon leaves its last line unfinished; the next daemon's
    /// stderr starts below it, and a log that ends cleanly gains nothing.
    #[test]
    fn a_new_daemons_stderr_never_continues_a_killed_daemons_line() {
        use std::io::Write as _;
        let dir = scratch("stderr-own-line");
        std::fs::write(log_path(&dir), "toolport: 's' failed: Peer disconnecte").unwrap();
        for line in ["toolport: watching registry\n", "toolport: next start\n"] {
            let mut stderr = stderr_file(&dir).unwrap();
            stderr.write_all(line.as_bytes()).unwrap();
        }
        let text = std::fs::read_to_string(log_path(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            text,
            "toolport: 's' failed: Peer disconnecte\ntoolport: watching registry\n\
             toolport: next start\n"
        );
    }

    /// The relay may stop mid-line; a stamped line appended then starts on a
    /// line of its own rather than inside the relay's.
    #[test]
    fn an_appended_line_never_lands_inside_a_relayed_one() {
        let dir = scratch("append-own-line");
        let mut relay = relay_into(&dir);
        relay.data(b"a line the relay has not ended");
        relay.flush();
        append(&dir, "daemon start");
        relay.data(b" yet\n");
        relay.drain();
        let text = std::fs::read_to_string(log_path(&dir)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with(" daemon start") && l.contains(" pid=")),
            "{text}"
        );
        assert!(
            text.starts_with("a line the relay has not ended\n"),
            "{text}"
        );
    }

    /// Issue #1437 left logs of gigabytes behind with an unclean run marker,
    /// and the next start read `daemon.log.1` whole to find the panic and ran
    /// out of memory before the scrub could start. Only the tail is read.
    #[test]
    fn the_last_panic_is_found_in_the_tail_of_a_huge_previous_log() {
        let dir = scratch("panic-tail");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        let pid = 4_242_424;
        let filler = line_of(0).repeat((5 * MAX_LOG_BYTES as usize) / line_of(0).len());
        std::fs::write(
            &previous,
            format!(
                "1 pid={pid} panic in thread 'old' at src/a.rs:1:1: too early\n{filler}2 pid={pid} panic in thread 'router' at src/router.rs:9:9: boom\n3 pid={pid} exiting\n"
            ),
        )
        .unwrap();
        assert!(std::fs::metadata(&previous).unwrap().len() > 4 * MAX_LOG_BYTES);
        let tail = log_tail(&previous, PANIC_SCAN_BYTES).unwrap();
        assert!(tail.len() as u64 <= PANIC_SCAN_BYTES);
        assert!(
            tail.starts_with("[warn] "),
            "a cut-off first line is dropped"
        );
        assert_eq!(
            last_panic_of(&dir, pid).as_deref(),
            Some("panic in thread 'router' at src/router.rs:9:9: boom")
        );
        assert_eq!(last_panic_of(&dir, pid + 1), None);

        // No panic at all, and one line that never ends.
        std::fs::write(&previous, &filler).unwrap();
        assert_eq!(last_panic_of(&dir, pid), None);
        std::fs::write(&previous, vec![b'x'; 5 * MAX_LOG_BYTES as usize]).unwrap();
        assert_eq!(last_panic_of(&dir, pid), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tail that starts right after a line end starts with a whole line,
    /// which is kept: here the only panic.
    #[test]
    fn a_panic_starting_exactly_at_the_tail_is_found() {
        let dir = scratch("panic-tail-edge");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        let pid = 4_242_425;
        let panic = format!("2 pid={pid} panic in thread 'router' at src/router.rs:9:9: boom\n");
        let rest = PANIC_SCAN_BYTES as usize - panic.len();
        let after = format!("{}\n", "y".repeat(rest - 1));
        let content = format!("{}\n{panic}{after}", "x".repeat(4_096));
        std::fs::write(&previous, &content).unwrap();
        let tail = log_tail(&previous, PANIC_SCAN_BYTES).unwrap();
        assert_eq!(tail.len() as u64, PANIC_SCAN_BYTES);
        assert!(tail.starts_with(&panic));
        assert_eq!(
            last_panic_of(&dir, pid).as_deref(),
            Some("panic in thread 'router' at src/router.rs:9:9: boom")
        );
        // One byte more and the panic line is cut off, so dropped.
        let tail = log_tail(&previous, PANIC_SCAN_BYTES - 1).unwrap();
        assert_eq!(tail, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The relay writes a line in pieces (whatever cannot be part of a secret
    /// yet), so a rotation at the cap could split one between `daemon.log.1`
    /// and `daemon.log`, and with it a secret the scrub learns later and
    /// masks file by file. Rotation waits for a line end.
    #[test]
    fn the_relay_never_splits_a_line_between_the_two_logs() {
        let dir = scratch("relay-rotate-lines");
        let mut relay = relay_into(&dir);
        let line_len = line_of(0).len();
        let lines = (3 * MAX_LOG_BYTES as usize / line_len) + 10;
        let all: String = (0..lines).map(line_of).collect();
        // Chunks that cut lines anywhere, the cap included.
        for chunk in all.as_bytes().chunks(13) {
            relay.data(chunk);
        }
        relay.drain();
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        let previous = std::fs::read_to_string(dir.join(format!("{LOG_FILE}.1"))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(previous.len() as u64 >= MAX_LOG_BYTES, "rotated");
        assert!(previous.ends_with('\n'), "daemon.log.1 ends at a line end");
        for (name, text) in [("daemon.log.1", &previous), ("daemon.log", &current)] {
            for line in text.split_inclusive('\n') {
                let n: usize = line
                    .strip_prefix("[warn] resource collision gitlab://project/")
                    .and_then(|rest| rest.get(..8))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or_else(|| panic!("{name} has a torn line: {line:?}"));
                assert_eq!(line, line_of(n), "{name}");
            }
        }
        assert!(current.ends_with(&line_of(lines - 1)));
    }

    /// A line that never ends is still cut once it runs far past the cap, so
    /// the log stays bounded.
    #[test]
    fn a_line_that_never_ends_is_rotated_past_its_ceiling() {
        let dir = scratch("relay-rotate-endless");
        let mut relay = relay_into(&dir);
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..(5 * MAX_LOG_BYTES as usize / chunk.len()) {
            relay.data(&chunk);
        }
        relay.drain();
        let current = std::fs::metadata(log_path(&dir)).unwrap().len();
        let previous = std::fs::metadata(dir.join(format!("{LOG_FILE}.1")))
            .unwrap()
            .len();
        let _ = std::fs::remove_dir_all(&dir);
        let bound = MID_LINE_ROTATE_BYTES + chunk.len() as u64;
        assert!(current <= bound, "daemon.log {current}");
        assert!(previous <= bound, "daemon.log.1 {previous}");
        assert!(
            previous >= MID_LINE_ROTATE_BYTES,
            "rotated mid-line at the ceiling"
        );
    }

    /// The relay learns which directory it writes from [`DAEMON_DIR`] when it
    /// first reaches the cap. If a daemon start or an `append` rotated the log
    /// before that, the relay's file is `daemon.log.1`; it used to match only
    /// `daemon.log`, so the relay never rotated and wrote into `daemon.log.1`
    /// without bound.
    #[test]
    fn the_relay_finds_its_directory_after_someone_else_rotated_the_log() {
        let _run = RUN_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let set_dir = |dir: Option<PathBuf>| {
            std::mem::replace(
                &mut *DAEMON_DIR
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                dir,
            )
        };
        let saved = set_dir(None);
        let dir = scratch("relay-dir-late");
        let file = crate::registry::open_append_private(&log_path(&dir)).unwrap();
        let mut relay = RelayOut::new(file);
        relay.data(b"before the rename\n");
        let previous = dir.join(format!("{LOG_FILE}.1"));
        std::fs::rename(log_path(&dir), &previous).unwrap();
        std::fs::write(log_path(&dir), "new daemon start\n").unwrap();
        // Past the cap with no directory known: nothing to rotate yet.
        let mut n = 0;
        while std::fs::metadata(&previous).unwrap().len() < MAX_LOG_BYTES + ROTATE_RETRY_BYTES {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        set_dir(Some(dir.clone()));
        let line_len = line_of(0).len() as u64;
        for _ in 0..(2 * ROTATE_RETRY_BYTES / line_len) as usize + 2 {
            relay.data(line_of(n).as_bytes());
            n += 1;
        }
        relay.data(b"after the cap\n");
        relay.drain();
        set_dir(saved);
        let current = std::fs::read_to_string(log_path(&dir)).unwrap();
        let previous_len = std::fs::metadata(&previous).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(current.starts_with("new daemon start\n"), "{current:.80}");
        assert!(current.ends_with("after the cap\n"), "{current:.80}");
        assert!(
            previous_len <= MAX_LOG_BYTES + 3 * ROTATE_RETRY_BYTES + line_len,
            "daemon.log.1 kept growing: {previous_len}"
        );
    }
}
