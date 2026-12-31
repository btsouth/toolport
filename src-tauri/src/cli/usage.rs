//! `toolport usage`: a local, offline token and cache profiler across coding agents.
//!
//! Reads Claude Code transcripts (`<profile>/projects/**/*.jsonl`), Codex rollouts
//! (`<codex home>/sessions/**/*.jsonl`), OpenCode's SQLite and legacy JSON storage, and
//! Toolport's own `audit.jsonl`. Each transcript is streamed line by line on a worker pool
//! and reduced to a small [`FileSummary`]; summaries are cached by path, size and
//! modification time, so a repeat run only reads what changed.
//!
//! Attribution is residency, not volume: a tool result of T tokens that stays in context for
//! N more model turns costs T x N input tokens, which is what the bill and the context window
//! actually see. A compaction (context dropping by half or more, or an explicit compaction
//! record) ends every residency.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::format::{self, Align, Severity, Style};
use super::{Args, CliError, Ctx, EXIT_OK};

/// Bump when [`FileSummary`], the parsers or the prices in [`price`] change meaning, so old
/// cache entries are ignored. Entries hold costs already worked out for the rolling windows.
const CACHE_VERSION: u32 = 8;
/// A session with this many calls to one MCP server is a burst: a Code Mode candidate.
pub const BURST_CALLS: u64 = 9;
/// An image that stays in context this many turns is lingering.
const LINGER_TURNS: u64 = 20;
/// Characters per token for text estimates. Close for English and code; images are sized
/// from their dimensions instead.
const CHARS_PER_TOKEN: u64 = 4;
/// A cache rewrite smaller than this is ordinary prefix growth, not a miss.
const MISS_MIN_TOKENS: u64 = 4096;

// ---------------------------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Client {
    Claude,
    Codex,
    Opencode,
}

impl Client {
    pub fn label(self) -> &'static str {
        match self {
            Client::Claude => "Claude Code",
            Client::Codex => "Codex",
            Client::Opencode => "OpenCode",
        }
    }
}

/// Where transcripts live. Built from Toolport's client discovery in production and by hand in
/// tests.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
    pub opencode: Vec<PathBuf>,
    pub audit: Option<PathBuf>,
}

impl Sources {
    /// Every Claude Code profile and Codex home Toolport knows about: `CLAUDE_CONFIG_DIR`,
    /// `~/.claude`, `~/.claude2`-style profiles, `CODEX_HOME`, and homes other tools point
    /// agents at (T3 Code instances), the same set the Clients and Skills pages list.
    pub fn discover(clients: &[crate::clients::DetectedClient]) -> Self {
        let mut sources = Sources {
            audit: crate::audit::audit_path(),
            ..Default::default()
        };
        let home = crate::clients::home();
        if let Some(env) = crate::skills::Env::current() {
            let mut claude = env.claude_profiles.clone();
            claude.push(env.claude.clone());
            for dir in claude {
                push_unique(&mut sources.claude, dir);
            }
            push_unique(&mut sources.codex, env.codex.clone());
        }
        for client in clients {
            let kind = client.id.split('@').next().unwrap_or(&client.id);
            let path = Path::new(&client.config_path);
            let Some(parent) = path.parent().filter(|_| path.is_absolute()) else {
                continue;
            };
            match kind {
                "claude-code" => {
                    let dir = if home
                        .as_ref()
                        .is_some_and(|h| path == h.join(".claude.json"))
                    {
                        home.as_ref().unwrap().join(".claude")
                    } else {
                        parent.to_path_buf()
                    };
                    push_unique(&mut sources.claude, dir);
                }
                "codex" => push_unique(&mut sources.codex, parent.to_path_buf()),
                _ => {}
            }
        }
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home.as_ref().map(|h| h.join(".local").join("share")));
        if let Some(data) = data {
            push_unique(&mut sources.opencode, data.join("opencode"));
        }
        sources.claude.retain(|d| d.join("projects").is_dir());
        sources
            .codex
            .retain(|d| d.join("sessions").is_dir() || d.join("archived_sessions").is_dir());
        sources.opencode.retain(|d| d.is_dir());
        sources
    }
}

fn push_unique(list: &mut Vec<PathBuf>, dir: PathBuf) {
    let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    if !list
        .iter()
        .any(|d| std::fs::canonicalize(d).unwrap_or_else(|_| d.clone()) == canon)
    {
        list.push(dir);
    }
}

/// Canonicalize existing directories and group linked worktrees under the common repository.
fn project_path(directory: &Path) -> Option<String> {
    use std::path::Component;

    if !directory.is_absolute() {
        return None;
    }
    let path = std::fs::canonicalize(directory).unwrap_or_else(|_| {
        let mut path = PathBuf::new();
        for component in directory.components() {
            match component {
                Component::ParentDir if path.file_name().is_some() => {
                    path.pop();
                }
                Component::ParentDir | Component::CurDir => {}
                _ => path.push(component),
            }
        }
        path
    });
    let root = path
        .is_dir()
        .then(|| path.ancestors().find(|p| p.join(".git").exists()))
        .flatten();
    let Some(root) = root else {
        return Some(project_path_string(&path));
    };
    let git_file = root.join(".git");
    let main = git_file
        .is_file()
        .then(|| std::fs::read_to_string(git_file).ok())
        .flatten()
        .and_then(|text| {
            let gitdir = root.join(text.trim().strip_prefix("gitdir: ")?);
            let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
            let common = std::fs::canonicalize(gitdir.join(common.trim())).ok()?;
            common
                .parent()
                .filter(|_| common.file_name().is_some_and(|name| name == ".git"))
                .map(Path::to_path_buf)
        });
    Some(project_path_string(main.as_deref().unwrap_or(root)))
}

fn project_path_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    // Windows canonicalization returns extended-length paths, which would not
    // match the normal home prefix used by home_relative.
    #[cfg(windows)]
    match path.components().next() {
        Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::VerbatimDisk(_) => return text[4..].to_string(),
            std::path::Prefix::VerbatimUNC(_, _) => return format!(r"\\{}", &text[8..]),
            _ => {}
        },
        _ => {}
    }
    text.into_owned()
}

/// Claude's Unix project folder encoding is lossy. Prefer the longest matching
/// on-disk component at each level so a repository named "my-app" keeps its name.
fn claude_project_directory(path: &Path) -> Option<PathBuf> {
    let project = path.ancestors().find(|p| {
        p.parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "projects")
    })?;
    let mut encoded = project.file_name()?.to_str()?.strip_prefix('-')?;
    let mut dir = PathBuf::from("/");
    while !encoded.is_empty() {
        let matching = std::iter::once(encoded)
            .chain(encoded.rmatch_indices('-').map(|(i, _)| &encoded[..i]))
            .find(|component| !component.is_empty() && dir.join(component).is_dir());
        let Some(component) = matching else {
            dir.push(encoded.replace('-', "/").trim_start_matches('/'));
            break;
        };
        dir.push(component);
        encoded = encoded.get(component.len() + 1..).unwrap_or("");
    }
    Some(dir)
}

/// One unit of parsing and caching: a transcript file, or an OpenCode session folder.
/// For a folder, `size`, `mtime_ms` and `files` cover the message files inside it, so a
/// message rewritten in place invalidates the cached summary.
#[derive(Debug, Clone)]
struct Unit {
    client: Client,
    root: PathBuf,
    path: PathBuf,
    size: u64,
    mtime_ms: u64,
    files: u64,
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn walk_jsonl(
    dir: &Path,
    since_ms: u64,
    depth: usize,
    skip_workflow_journals: bool,
    out: &mut Vec<(PathBuf, u64, u64)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if depth > 0 {
                walk_jsonl(&path, since_ms, depth - 1, skip_workflow_journals, out);
            }
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            // Skip Claude workflow journal files under `subagents/workflows/<wf>/journal.jsonl`.
            if skip_workflow_journals && is_claude_workflow_journal(&path) {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let m = mtime_ms(&meta);
                if m >= since_ms {
                    out.push((path, meta.len(), m));
                }
            }
        }
    }
}

fn is_claude_workflow_journal(path: &Path) -> bool {
    if !path.file_name().is_some_and(|n| n == "journal.jsonl") {
        return false;
    }
    let Some(wf_dir) = path.parent() else {
        return false;
    };
    let Some(workflows_dir) = wf_dir.parent() else {
        return false;
    };
    let Some(subagents_dir) = workflows_dir.parent() else {
        return false;
    };
    workflows_dir.file_name().is_some_and(|n| n == "workflows")
        && subagents_dir.file_name().is_some_and(|n| n == "subagents")
}

fn units(
    sources: &Sources,
    filter: &BTreeSet<Client>,
    since_ms: u64,
    sqlite_ids: &BTreeMap<PathBuf, BTreeSet<String>>,
) -> Vec<Unit> {
    let mut out = Vec::new();
    let mut add = |client: Client, root: &Path, dir: PathBuf, depth: usize| {
        let mut files = Vec::new();
        walk_jsonl(&dir, since_ms, depth, client == Client::Claude, &mut files);
        for (path, size, mtime_ms) in files {
            out.push(Unit {
                client,
                root: root.to_path_buf(),
                path,
                size,
                mtime_ms,
                files: 1,
            });
        }
    };
    if filter.contains(&Client::Claude) {
        for root in &sources.claude {
            add(Client::Claude, root, root.join("projects"), 8);
        }
    }
    if filter.contains(&Client::Codex) {
        for root in &sources.codex {
            add(Client::Codex, root, root.join("sessions"), 5);
            add(Client::Codex, root, root.join("archived_sessions"), 5);
        }
    }
    if filter.contains(&Client::Opencode) {
        for root in &sources.opencode {
            let messages = root.join("storage").join("message");
            for entry in std::fs::read_dir(&messages).into_iter().flatten().flatten() {
                if sqlite_ids.get(root).is_some_and(|ids| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|id| ids.contains(id))
                }) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_dir() {
                    continue;
                }
                // Editing a message in place leaves the folder's own time alone (and NTFS
                // flushes folder timestamps lazily); the newest message, total size and
                // count catch edits, additions and removals deterministically.
                let (mut files, mut size, mut newest) = (0, 0, 0);
                for file in std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let Ok(m) = file.metadata() else { continue };
                    if m.is_file() {
                        files += 1;
                        size += m.len();
                        newest = newest.max(mtime_ms(&m));
                    }
                }
                if files == 0 || newest < since_ms {
                    continue;
                }
                out.push(Unit {
                    client: Client::Opencode,
                    root: root.clone(),
                    path: entry.path(),
                    size,
                    mtime_ms: newest,
                    files,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Per-file summary
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub turns: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl Tokens {
    fn add(&mut self, other: &Tokens) {
        self.turns += other.turns;
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write_5m += other.cache_write_5m;
        self.cache_write_1h += other.cache_write_1h;
    }
    fn context(&self) -> u64 {
        self.input + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }
}

const BUCKET_MS: u64 = 900_000;
const FIVE_HOURS_MS: u64 = 18_000_000;
const DAY_MS: u64 = 86_400_000;
const WEEK_MS: u64 = 7 * DAY_MS;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WindowUsage {
    pub turns: u64,
    pub total_tokens: u64,
    pub uncached_tokens: u64,
    pub list_price_usd: Option<f64>,
}

impl WindowUsage {
    fn add(&mut self, other: &Self) {
        self.turns += other.turns;
        self.total_tokens += other.total_tokens;
        self.uncached_tokens += other.uncached_tokens;
        if let Some(cost) = other.list_price_usd {
            *self.list_price_usd.get_or_insert(0.0) += cost;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct WindowSample(u64, u64, u64, Option<f64>);

impl WindowSample {
    fn add(&mut self, other: &Self) {
        self.0 += other.0;
        self.1 += other.1;
        self.2 += other.2;
        if let Some(cost) = other.3 {
            *self.3.get_or_insert(0.0) += cost;
        }
    }

    fn usage(&self) -> WindowUsage {
        WindowUsage {
            turns: self.0,
            total_tokens: self.1,
            uncached_tokens: self.2,
            list_price_usd: self.3,
        }
    }
}

/// UTC bucket -> millisecond offset -> usage. Keep the offsets so the first and last
/// buckets can be split exactly when the report time changes between cache hits.
type UsageBuckets = BTreeMap<u32, BTreeMap<u32, WindowSample>>;

/// What one transcript contributes. Small, serializable and free of content: counts, token
/// figures, tool categories and MCP server names only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileSummary {
    pub first_ms: u64,
    pub last_ms: u64,
    pub turns: u64,
    pub models: BTreeMap<String, Tokens>,
    /// Sum of the context each main-thread model turn carried.
    pub context_sum: u64,
    pub context_max: u64,
    /// Residency of the startup floor (the first turn's context: system prompt, tool
    /// definitions, rules files, the first message).
    pub floor_sum: u64,
    pub floor: u64,
    /// Residency in token-turns per source category.
    pub resident: BTreeMap<String, u64>,
    /// Tokens produced per category (each result counted once).
    pub produced: BTreeMap<String, u64>,
    pub tool_calls: BTreeMap<String, u64>,
    pub mcp_calls: BTreeMap<String, u64>,
    /// Allowlisted shell command counts and produced tokens, keyed by `"<bucket>\u{1f}<cmd>"`.
    #[serde(default)]
    pub shell_commands: BTreeMap<String, (u64, u64)>,
    pub images: u64,
    pub image_tokens: u64,
    pub images_lingering: u64,
    pub image_linger_turns: u64,
    pub dup_reads: u64,
    pub dup_read_tokens: u64,
    pub misses_idle: u64,
    pub misses_idle_tokens: u64,
    pub misses_break: u64,
    pub misses_break_tokens: u64,
    pub compactions: u64,
    pub malformed_lines: u64,
    /// A subagent transcript: its own context, but not a user session.
    #[serde(default)]
    pub subagent: bool,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    buckets: UsageBuckets,
}

impl FileSummary {
    fn model_usage(&mut self, model: &str, ts: u64, tokens: &Tokens) {
        self.models
            .entry(model.to_string())
            .or_default()
            .add(tokens);
        if ts != 0 {
            self.buckets
                .entry((ts / BUCKET_MS) as u32)
                .or_default()
                .entry((ts % BUCKET_MS) as u32)
                .or_default()
                .add(&WindowSample(
                    tokens.turns,
                    tokens.context() + tokens.output,
                    tokens.input + tokens.output,
                    cost(model, tokens),
                ));
        }
    }

    /// Add another summary of the same transcript (another day of it).
    fn merge(&mut self, o: FileSummary) {
        fn add_map(into: &mut BTreeMap<String, u64>, from: BTreeMap<String, u64>) {
            for (k, v) in from {
                *into.entry(k).or_default() += v;
            }
        }
        if o.first_ms != 0 && (self.first_ms == 0 || o.first_ms < self.first_ms) {
            self.first_ms = o.first_ms;
        }
        self.last_ms = self.last_ms.max(o.last_ms);
        self.turns += o.turns;
        for (model, t) in o.models {
            self.models.entry(model).or_default().add(&t);
        }
        self.context_sum += o.context_sum;
        self.context_max = self.context_max.max(o.context_max);
        self.floor_sum += o.floor_sum;
        self.floor = self.floor.max(o.floor);
        add_map(&mut self.resident, o.resident);
        add_map(&mut self.produced, o.produced);
        add_map(&mut self.tool_calls, o.tool_calls);
        add_map(&mut self.mcp_calls, o.mcp_calls);
        for (k, (calls, tok)) in o.shell_commands {
            let e = self.shell_commands.entry(k).or_default();
            e.0 += calls;
            e.1 += tok;
        }
        self.images += o.images;
        self.image_tokens += o.image_tokens;
        self.images_lingering += o.images_lingering;
        self.image_linger_turns += o.image_linger_turns;
        self.dup_reads += o.dup_reads;
        self.dup_read_tokens += o.dup_read_tokens;
        self.misses_idle += o.misses_idle;
        self.misses_idle_tokens += o.misses_idle_tokens;
        self.misses_break += o.misses_break;
        self.misses_break_tokens += o.misses_break_tokens;
        self.compactions += o.compactions;
        self.malformed_lines += o.malformed_lines;
        self.subagent |= o.subagent;
        self.project = self.project.take().or(o.project);
        for (bucket, samples) in o.buckets {
            let target = self.buckets.entry(bucket).or_default();
            for (offset, usage) in samples {
                target.entry(offset).or_default().add(&usage);
            }
        }
    }
}

/// One transcript's summary per UTC day its records fall on, so a `--days` window counts
/// the turns inside it, not every turn of a file that was touched inside it.
pub type DaySummaries = Vec<(u32, FileSummary)>;

/// Builds [`DaySummaries`] while a transcript is read. Records without a timestamp count
/// toward the day of the record before them.
struct Days {
    map: BTreeMap<u32, FileSummary>,
    day: u32,
    subagent: bool,
    project: Option<String>,
}

impl Days {
    fn new(subagent: bool) -> Self {
        Days {
            map: BTreeMap::new(),
            day: 0,
            subagent,
            project: None,
        }
    }

    fn at(&mut self, ts: u64) -> &mut FileSummary {
        if ts > 0 {
            self.day = (ts / DAY_MS) as u32;
        }
        let subagent = self.subagent;
        self.map.entry(self.day).or_insert_with(|| FileSummary {
            subagent,
            ..Default::default()
        })
    }

    fn finish(mut self) -> DaySummaries {
        // Anything before the first timestamp belongs to the first day that has one.
        if let Some(early) = self.map.remove(&0) {
            match self.map.values_mut().next() {
                Some(first) => first.merge(early),
                None => {
                    self.map.insert(0, early);
                }
            }
        }
        if self.project.is_some() {
            for summary in self.map.values_mut() {
                summary.project.clone_from(&self.project);
            }
        }
        self.map.into_iter().collect()
    }
}

/// The part of a transcript inside the window starting at `since_ms`, by whole UTC days.
/// A transcript without timestamps (day 0) is kept whole; its file time already matched.
pub fn in_window(days: &DaySummaries, since_ms: u64) -> FileSummary {
    let first = (since_ms / DAY_MS) as u32;
    merge_days(
        days.iter()
            .filter(|(day, _)| *day == 0 || *day >= first)
            .cloned(),
        since_ms,
    )
}

fn merge_days(days: impl IntoIterator<Item = (u32, FileSummary)>, since_ms: u64) -> FileSummary {
    let first = (since_ms / DAY_MS) as u32;
    let mut out = FileSummary::default();
    for (day, s) in days {
        if day == 0 || day >= first {
            out.merge(s);
        }
    }
    out
}

/// Running state for one context stream while its transcript is read.
#[derive(Default)]
struct Stream {
    turns: u64,
    prev_ctx: u64,
    prev_ts: u64,
    last_write_1h: bool,
    floor: u64,
    /// Set by a compaction: the next turn's context is the new floor.
    refloor: bool,
    live: BTreeMap<String, u64>,
    images: Vec<(u64, u64)>,
}

impl Stream {
    /// One model request. `ctx` is its full input (uncached + cache read + cache write).
    fn turn(&mut self, s: &mut FileSummary, ts: u64, ctx: u64, read: u64, write: u64, w1h: bool) {
        if ctx == 0 {
            return;
        }
        let compacted = self.prev_ctx > 20_000 && ctx * 2 < self.prev_ctx;
        if compacted {
            self.compact(s);
        } else if self.turns > 0 && read * 2 < self.prev_ctx && write > MISS_MIN_TOKENS {
            let ttl = if self.last_write_1h {
                3_600_000
            } else {
                300_000
            };
            if ts > 0 && self.prev_ts > 0 && ts.saturating_sub(self.prev_ts) > ttl {
                s.misses_idle += 1;
                s.misses_idle_tokens += write;
            } else {
                s.misses_break += 1;
                s.misses_break_tokens += write;
            }
        }
        if write > 0 {
            self.last_write_1h = w1h;
        }
        if self.turns == 0 {
            self.floor = ctx;
            s.floor = s.floor.max(ctx);
        } else if self.refloor {
            // After a compaction the summary replaces the history; growth from here on is
            // what later tools and messages add, not part of the old floor.
            self.floor = ctx;
        }
        self.refloor = false;
        let floor = self.floor.min(ctx);
        s.floor_sum += floor;
        let live: u64 = self.live.values().sum();
        let room = ctx - floor;
        let scale = if live > room && live > 0 {
            room as f64 / live as f64
        } else {
            1.0
        };
        for (cat, tokens) in &self.live {
            *s.resident.entry(cat.clone()).or_default() += (*tokens as f64 * scale) as u64;
        }
        s.context_sum += ctx;
        s.context_max = s.context_max.max(ctx);
        s.turns += 1;
        self.turns += 1;
        self.prev_ctx = ctx;
        if ts > 0 {
            self.prev_ts = ts;
        }
    }

    fn result(&mut self, s: &mut FileSummary, cat: &str, tokens: u64) {
        if tokens == 0 {
            return;
        }
        *self.live.entry(cat.to_string()).or_default() += tokens;
        *s.produced.entry(cat.to_string()).or_default() += tokens;
    }

    fn image(&mut self, s: &mut FileSummary, tokens: u64) {
        s.images += 1;
        s.image_tokens += tokens;
        self.images.push((tokens, self.turns));
        self.result(s, "image", tokens);
    }

    fn compact(&mut self, s: &mut FileSummary) {
        s.compactions += 1;
        self.finish_images(s);
        self.live.clear();
        self.refloor = true;
    }

    fn finish_images(&mut self, s: &mut FileSummary) {
        for (_, start) in self.images.drain(..) {
            let turns = self.turns.saturating_sub(start);
            if turns >= LINGER_TURNS {
                s.images_lingering += 1;
                s.image_linger_turns += turns;
            }
        }
    }

    fn finish(mut self, s: &mut FileSummary) {
        self.finish_images(s);
    }
}

fn stamp(s: &mut FileSummary, ts: u64) {
    if ts == 0 {
        return;
    }
    if s.first_ms == 0 || ts < s.first_ms {
        s.first_ms = ts;
    }
    s.last_ms = s.last_ms.max(ts);
}

/// `2026-11-20T05:16:35.011Z` (or with an offset) to epoch milliseconds.
pub fn parse_iso_ms(text: &str) -> u64 {
    let b = text.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' {
        return 0;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { text.get(r)?.parse().ok() };
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (
        num(0..4),
        num(5..7),
        num(8..10),
        num(11..13),
        num(14..16),
        num(17..19),
    ) else {
        return 0;
    };
    let mut ms = 0i64;
    let mut rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &frac[digits.len()..];
        let padded = format!("{digits:0<3}");
        ms = padded[..3].parse().unwrap_or(0);
    }
    let mut offset = 0i64;
    if let Some(sign @ ('+' | '-')) = rest.chars().next() {
        let parts: Vec<&str> = rest[1..].split(':').collect();
        let oh: i64 = parts
            .first()
            .and_then(|p| p.get(..2)?.parse().ok())
            .unwrap_or(0);
        let om: i64 = parts
            .get(1)
            .and_then(|p| p.parse().ok())
            .or_else(|| parts.first().and_then(|p| p.get(2..4)?.parse().ok()))
            .unwrap_or(0);
        offset = (oh * 60 + om) * 60_000 * if sign == '+' { 1 } else { -1 };
    }
    // Howard Hinnant's days_from_civil.
    let y = if mo <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total = ((days * 24 + h) * 60 + mi) * 60_000 + se * 1000 + ms - offset;
    total.max(0) as u64
}

fn text_tokens(raw_len: usize) -> u64 {
    (raw_len as u64).div_ceil(CHARS_PER_TOKEN)
}

/// Image size in tokens from its pixel dimensions, the way Claude bills vision input:
/// (width x height) / 750 after scaling the long edge to at most 1568 px. Unknown formats count
/// as a typical screenshot.
pub fn image_tokens(base64_data: &str) -> u64 {
    use base64::Engine as _;
    let head: Vec<u8> = base64_data
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .take(48 * 1024)
        .collect();
    let head = &head[..head.len() / 4 * 4];
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(head)
        .unwrap_or_default();
    match image_size(&bytes) {
        Some((w, h)) if w > 0 && h > 0 => {
            let (mut w, mut h) = (w as f64, h as f64);
            let long = w.max(h);
            if long > 1568.0 {
                w *= 1568.0 / long;
                h *= 1568.0 / long;
            }
            // Claude also caps area near 1.15 megapixels.
            let area = (w * h).min(1_150_000.0);
            ((area / 750.0).ceil() as u64).max(1)
        }
        _ => 1_200,
    }
}

fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le16 = |i: usize| Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        let le24 = |i: usize| {
            Some(u32::from_le_bytes([
                *b.get(i)?,
                *b.get(i + 1)?,
                *b.get(i + 2)?,
                0,
            ]))
        };
        return match &b[12..16] {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let v = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

/// `mcp__server__tool` to `server`, normalized for comparing with configured names.
pub fn mcp_server_of(tool: &str) -> Option<String> {
    let rest = tool.strip_prefix("mcp__")?;
    let (server, _) = rest.split_once("__")?;
    (!server.is_empty()).then(|| normalize_server(server))
}

/// Lowercase, with every run of other characters as one `_`, the way clients form tool names.
pub fn normalize_server(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !out.is_empty() {
                out.push('_');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// The source category a Claude Code tool's result is filed under.
fn claude_category(name: &str, input: Option<&RawValue>) -> String {
    if name == "mcp__toolport__toolport_call_tool" {
        #[derive(Deserialize)]
        struct Call<'a> {
            #[serde(borrow)]
            name: Option<std::borrow::Cow<'a, str>>,
        }
        if let Some(inner) = input
            .and_then(|i| serde_json::from_str::<Call>(i.get()).ok())
            .and_then(|c| c.name)
        {
            if let Some((server, _)) = inner.split_once("__") {
                return format!("mcp:{}", normalize_server(server));
            }
        }
        return "mcp:toolport".into();
    }
    if let Some(server) = mcp_server_of(name) {
        return format!("mcp:{server}");
    }
    match name {
        "Bash" | "BashOutput" | "KillShell" | "PowerShell" => "bash",
        "Read" | "NotebookRead" => "read",
        "Grep" | "Glob" | "LS" | "ToolSearch" => "search",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edit",
        "WebFetch" | "WebSearch" => "web",
        "Task" | "Agent" => "subagent",
        _ => "other",
    }
    .to_string()
}

/// Classification of one shell command: a fixed bucket plus an allowlisted, path-free label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShellClass {
    bucket: &'static str,
    command: Option<&'static str>,
}

fn shell_label(bucket: &str) -> &'static str {
    match bucket {
        "read" => "File reads & search",
        "git" => "Git & GitHub",
        "test" => "Tests & verification",
        "build" => "Builds, lint & typecheck",
        "script" => "Scripts & data tools",
        "net" => "Network & packages",
        _ => "Other commands",
    }
}

fn shell_category_key(bucket: &str) -> String {
    format!("bash:{bucket}")
}

fn record_shell_command(
    s: &mut FileSummary,
    category: &str,
    cmd: Option<&'static str>,
    tokens: u64,
) {
    let Some(bucket) = category.strip_prefix("bash:") else {
        return;
    };
    let Some(cmd) = cmd else {
        return;
    };
    let entry = s
        .shell_commands
        .entry(format!("{bucket}\u{1f}{cmd}"))
        .or_default();
    entry.0 += 1;
    entry.1 += tokens;
}

/// Parse an unquoted heredoc marker starting at `bytes[pos..]` (where `bytes[pos..pos+2] == b"<<"`).
/// Returns `Some((strip_tabs, delimiter, next_index))` if this is a real heredoc (not `<<<`).
fn parse_heredoc_marker(cmd: &str, pos: usize) -> Option<(bool, String, usize)> {
    let bytes = cmd.as_bytes();
    if pos + 2 > bytes.len() || &bytes[pos..pos + 2] != b"<<" {
        return None;
    }
    // `<<<` is a here-string, not a heredoc.
    if bytes.get(pos + 2) == Some(&b'<') {
        return None;
    }
    let mut i = pos + 2;
    let strip_tabs = if bytes.get(i) == Some(&b'-') {
        i += 1;
        true
    } else {
        false
    };
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let mut delim = String::new();
    let mut quote: Option<char> = None;
    let mut iter = cmd[i..].char_indices();
    let mut consumed = 0usize;
    while let Some((off, c)) = iter.next() {
        if let Some(q) = quote {
            consumed = off + c.len_utf8();
            if c == q {
                quote = None;
            } else {
                delim.push(c);
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
            consumed = off + c.len_utf8();
        } else if c == '\\' {
            if let Some((next_off, next_c)) = iter.next() {
                delim.push(next_c);
                consumed = next_off + next_c.len_utf8();
            } else {
                consumed = off + c.len_utf8();
            }
        } else if c.is_ascii_whitespace() || matches!(c, ';' | '&' | '|' | ')' | '>' | '<') {
            break;
        } else {
            delim.push(c);
            consumed = off + c.len_utf8();
        }
    }
    i += consumed;
    if delim.is_empty() {
        return None;
    }
    Some((strip_tabs, delim, i))
}

/// Split a shell command into top-level `&&` / `||` / `;` / newline segments without breaking
/// quoted strings, parenthesized subshells, or heredoc bodies.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let bytes = cmd.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut heredocs: Vec<(bool, String)> = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && quote == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = b;
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
            }
            b'#' if i == start
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b'{'
                ) =>
            {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'<' => {
                if let Some((strip_tabs, delim, next)) = parse_heredoc_marker(cmd, i) {
                    heredocs.push((strip_tabs, delim));
                    i = next;
                } else {
                    i += 2;
                }
            }
            b'(' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'\n' if depth == 0 => {
                out.push(&cmd[start..i]);
                i += 1;
                // Skip any pending heredoc bodies before resuming segment scanning.
                for (strip_tabs, delim) in heredocs.drain(..) {
                    while i < bytes.len() {
                        let line_end = bytes[i..]
                            .iter()
                            .position(|&ch| ch == b'\n')
                            .map(|p| i + p)
                            .unwrap_or(bytes.len());
                        let line = &cmd[i..line_end]
                            .strip_suffix('\r')
                            .unwrap_or(&cmd[i..line_end]);
                        let candidate = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line
                        };
                        i = if line_end < bytes.len() {
                            line_end + 1
                        } else {
                            bytes.len()
                        };
                        if candidate == delim {
                            break;
                        }
                    }
                }
                start = i;
            }
            b';' if depth == 0 => {
                out.push(&cmd[start..i]);
                i += 1;
                start = i;
            }
            b'&' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                out.push(&cmd[start..i]);
                i += 2;
                start = i;
            }
            b'|' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'|' => {
                out.push(&cmd[start..i]);
                i += 2;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < cmd.len() {
        out.push(&cmd[start..]);
    }
    out
}

/// Tokenize the first pipeline stage of one segment (stops at top-level `|`, `<`, `>`, `#`).
fn tokenize_first_stage(seg: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = seg.chars().peekable();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_token = true;
            }
            '\\' => {
                in_token = true;
                match chars.peek().copied() {
                    Some(next)
                        if next.is_whitespace()
                            || matches!(next, '"' | '\'' | '|' | '<' | '>' | '\\' | ';') =>
                    {
                        cur.push(chars.next().unwrap());
                    }
                    _ => cur.push('\\'),
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                    if tokens.len() >= 16 {
                        break;
                    }
                }
            }
            '|' | '<' | '>' => {
                // Keep numeric fd prefix out of tokens (e.g. `2>&1`).
                if in_token && !cur.chars().all(|ch| ch.is_ascii_digit()) {
                    tokens.push(std::mem::take(&mut cur));
                }
                break;
            }
            '#' if !in_token => break,
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token && tokens.len() < 16 {
        tokens.push(cur);
    }
    tokens
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn base_command_name(tok: &str) -> String {
    let tail = tok.rsplit(['/', '\\']).next().unwrap_or(tok);
    let lower = tail.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower)
        .to_string()
}

fn is_setup_builtin(cmd: &str) -> bool {
    matches!(
        cmd,
        "cd" | "pushd"
            | "popd"
            | "export"
            | "set"
            | "unset"
            | "source"
            | "."
            | "umask"
            | "shopt"
            | "ulimit"
            | "true"
            | ":"
            | "mkdir"
            | "rm"
            | "touch"
            | "trap"
            | "local"
            | "declare"
            | "typeset"
    )
}

fn classify_segment(seg: &str, depth: u8) -> Option<ShellClass> {
    if depth > 4 {
        return None;
    }
    let mut trimmed = seg.trim();
    // Unwrap enclosing subshell parens like `(cd x && cargo test)`.
    while trimmed.starts_with('(') && trimmed.ends_with(')') && trimmed.len() >= 2 {
        let inner = &trimmed[1..trimmed.len() - 1];
        if !inner.is_empty() && inner.contains("&&") || inner.contains(';') || inner.contains('\n')
        {
            return Some(classify_shell_command_depth(inner, depth + 1));
        }
        trimmed = inner.trim();
    }
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let tokens = tokenize_first_stage(trimmed);
    classify_tokens(&tokens, depth)
}

fn is_shell_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "(" | "coproc"
    )
}

fn classify_tokens(tokens: &[String], depth: u8) -> Option<ShellClass> {
    if depth > 4 {
        return None;
    }
    let mut i = 0usize;
    // Unwrap common command wrappers (`env`, `nohup`, `timeout`, `sudo`, `ssh`, `bash -lc`, `mise x --`, etc.).
    let mut loops = 0u8;
    while i < tokens.len() && loops < 8 {
        loops += 1;
        while i < tokens.len()
            && (is_env_assignment(&tokens[i])
                || is_shell_keyword(tokens[i].trim_start_matches(['(', '{'])))
        {
            if is_shell_keyword(&tokens[i]) || is_env_assignment(&tokens[i]) {
                i += 1;
            } else {
                break;
            }
        }
        if i >= tokens.len() {
            return None;
        }
        let raw_head = tokens[i].trim_start_matches(['(', '{']);
        if raw_head.is_empty() {
            i += 1;
            continue;
        }
        let cmd = base_command_name(raw_head);
        match cmd.as_str() {
            "env" => {
                i += 1;
                while i < tokens.len() {
                    let t = tokens[i].as_str();
                    if matches!(t, "-u" | "-C" | "-S" | "--unset" | "--chdir") {
                        i += 2;
                    } else if t.starts_with('-') || is_env_assignment(t) {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "nohup" | "time" | "command" | "exec" | "builtin" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
            }
            "sudo" | "doas" => {
                i += 1;
                while i < tokens.len() {
                    let t = tokens[i].as_str();
                    if matches!(t, "-u" | "-g" | "-C" | "-p" | "-h") {
                        i += 2;
                    } else if t.starts_with('-') || is_env_assignment(t) {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                i += 1;
                if i < tokens.len() && tokens[i] == "-n" {
                    i += 2;
                } else if i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
            }
            "timeout" => {
                i += 1;
                while i < tokens.len() {
                    let t = tokens[i].as_str();
                    if matches!(t, "-k" | "-s") {
                        i += 2;
                    } else if t.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                // Skip duration argument.
                if i < tokens.len() {
                    i += 1;
                }
            }
            "stdbuf" | "xvfb-run" => {
                i += 1;
                while i < tokens.len() {
                    let t = tokens[i].as_str();
                    if matches!(t, "-s" | "-f" | "-n" | "-e" | "-i" | "-o") {
                        i += 2;
                    } else if t.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "heavy-run" | "burst-run" => {
                if let Some(pos) = tokens[i + 1..].iter().position(|t| t == "--") {
                    i += 1 + pos + 1;
                } else {
                    break;
                }
            }
            "mise" => {
                if tokens
                    .get(i + 1)
                    .is_some_and(|sub| matches!(sub.as_str(), "x" | "exec"))
                {
                    if let Some(pos) = tokens[i + 2..].iter().position(|t| t == "--") {
                        i += 2 + pos + 1;
                        continue;
                    }
                }
                break;
            }
            "bash" | "sh" | "zsh" | "dash" | "fish" => {
                if let Some(pos) = tokens[i + 1..]
                    .iter()
                    .position(|t| matches!(t.as_str(), "-c" | "-lc" | "-cl" | "-ec" | "-ce"))
                {
                    if let Some(script) = tokens.get(i + 1 + pos + 1) {
                        return Some(classify_shell_command_depth(script, depth + 1));
                    }
                }
                break;
            }
            "pwsh" | "powershell" => {
                if let Some(pos) = tokens[i + 1..].iter().position(|t| {
                    t.eq_ignore_ascii_case("-command")
                        || t.eq_ignore_ascii_case("-c")
                        || t.eq_ignore_ascii_case("/c")
                }) {
                    let rest = &tokens[i + 1 + pos + 1..];
                    if rest.len() == 1 {
                        return Some(classify_shell_command_depth(&rest[0], depth + 1));
                    } else if !rest.is_empty() {
                        let joined = rest.join(" ");
                        return Some(classify_shell_command_depth(&joined, depth + 1));
                    }
                }
                break;
            }
            "cmd" => {
                if let Some(pos) = tokens[i + 1..]
                    .iter()
                    .position(|t| t.eq_ignore_ascii_case("/c"))
                {
                    let rest = tokens[i + 1 + pos + 1..].join(" ");
                    if !rest.is_empty() {
                        return Some(classify_shell_command_depth(&rest, depth + 1));
                    }
                }
                break;
            }
            "ssh" => {
                let mut j = i + 1;
                while j < tokens.len() {
                    let t = tokens[j].as_str();
                    if matches!(
                        t,
                        "-b" | "-c"
                            | "-D"
                            | "-E"
                            | "-e"
                            | "-F"
                            | "-I"
                            | "-i"
                            | "-J"
                            | "-L"
                            | "-l"
                            | "-m"
                            | "-O"
                            | "-o"
                            | "-p"
                            | "-Q"
                            | "-R"
                            | "-S"
                            | "-W"
                            | "-w"
                    ) {
                        j += 2;
                    } else if t.starts_with('-') {
                        j += 1;
                    } else {
                        // Host token.
                        j += 1;
                        break;
                    }
                }
                if j < tokens.len() {
                    if j + 1 == tokens.len() {
                        return Some(classify_shell_command_depth(&tokens[j], depth + 1));
                    }
                    let rest = tokens[j..].join(" ");
                    return Some(classify_shell_command_depth(&rest, depth + 1));
                }
                return Some(ShellClass {
                    bucket: "net",
                    command: Some("ssh"),
                });
            }
            _ => break,
        }
    }

    if i >= tokens.len() {
        return None;
    }

    let raw = tokens[i].trim_start_matches(['(', '{']);
    let cmd = base_command_name(raw);
    if is_setup_builtin(&cmd) {
        return None;
    }

    let args = &tokens[i + 1..];
    // `sed -i` edits a file in place with no stdout; skip it so a chained command wins.
    if cmd == "sed"
        && args.iter().any(|a| {
            a == "-i" || a.starts_with("-i") || a == "--in-place" || a.starts_with("--in-place=")
        })
    {
        return None;
    }
    let first_sub = |skip_with_arg: &[&str]| -> Option<String> {
        let mut j = 0usize;
        while j < args.len() {
            let t = args[j].as_str();
            if skip_with_arg.contains(&t) {
                j += 2;
            } else if t.starts_with('-') || (cmd == "cargo" && t.starts_with('+')) {
                j += 1;
            } else {
                return Some(t.to_ascii_lowercase());
            }
        }
        None
    };

    let classified = match cmd.as_str() {
        // File reads, dumps, and search.
        "cat" => ShellClass {
            bucket: "read",
            command: Some("cat"),
        },
        "sed" => ShellClass {
            bucket: "read",
            command: Some("sed"),
        },
        "rg" => ShellClass {
            bucket: "read",
            command: Some("rg"),
        },
        "grep" | "egrep" | "fgrep" => ShellClass {
            bucket: "read",
            command: Some("grep"),
        },
        "ag" | "ack" => ShellClass {
            bucket: "read",
            command: Some("grep"),
        },
        "find" => ShellClass {
            bucket: "read",
            command: Some("find"),
        },
        "fd" => ShellClass {
            bucket: "read",
            command: Some("fd"),
        },
        "ls" | "dir" | "get-childitem" => ShellClass {
            bucket: "read",
            command: Some("ls"),
        },
        "tree" => ShellClass {
            bucket: "read",
            command: Some("tree"),
        },
        "head" => ShellClass {
            bucket: "read",
            command: Some("head"),
        },
        "tail" => ShellClass {
            bucket: "read",
            command: Some("tail"),
        },
        "awk" | "gawk" => ShellClass {
            bucket: "read",
            command: Some("awk"),
        },
        "wc" => ShellClass {
            bucket: "read",
            command: Some("wc"),
        },
        "nl" => ShellClass {
            bucket: "read",
            command: Some("nl"),
        },
        "bat" => ShellClass {
            bucket: "read",
            command: Some("bat"),
        },
        "less" | "more" => ShellClass {
            bucket: "read",
            command: Some("less"),
        },
        "diff" => ShellClass {
            bucket: "read",
            command: Some("diff"),
        },
        "stat" => ShellClass {
            bucket: "read",
            command: Some("stat"),
        },
        "file" => ShellClass {
            bucket: "read",
            command: Some("file"),
        },
        "du" | "df" => ShellClass {
            bucket: "read",
            command: Some("du"),
        },
        "get-content" | "type" => ShellClass {
            bucket: "read",
            command: Some("cat"),
        },
        "select-string" => ShellClass {
            bucket: "read",
            command: Some("grep"),
        },

        // Git & GitHub / VCS.
        "git" => {
            let sub = first_sub(&["-C", "-c", "--git-dir", "--work-tree"]);
            let label = match sub.as_deref() {
                Some("diff") => "git diff",
                Some("log") => "git log",
                Some("show") => "git show",
                Some("status") => "git status",
                Some("blame") => "git blame",
                Some("branch") => "git branch",
                Some("fetch") => "git fetch",
                Some("pull") => "git pull",
                Some("push") => "git push",
                Some("commit") => "git commit",
                Some("checkout") => "git checkout",
                Some("switch") => "git switch",
                Some("rebase") => "git rebase",
                Some("merge") => "git merge",
                Some("stash") => "git stash",
                Some("worktree") => "git worktree",
                Some("rev-parse") => "git rev-parse",
                Some("ls-files") => "git ls-files",
                _ => "git",
            };
            ShellClass {
                bucket: "git",
                command: Some(label),
            }
        }
        "gh" => {
            let sub = first_sub(&["-R", "--repo"]);
            let label = match sub.as_deref() {
                Some("pr") => "gh pr",
                Some("issue") => "gh issue",
                Some("run") => "gh run",
                Some("workflow") => "gh workflow",
                Some("api") => "gh api",
                Some("repo") => "gh repo",
                Some("release") => "gh release",
                Some("search") => "gh search",
                _ => "gh",
            };
            ShellClass {
                bucket: "git",
                command: Some(label),
            }
        }
        "glab" => ShellClass {
            bucket: "git",
            command: Some("glab"),
        },
        "jj" => ShellClass {
            bucket: "git",
            command: Some("jj"),
        },
        "hg" => ShellClass {
            bucket: "git",
            command: Some("hg"),
        },

        // Direct test runners.
        "pytest" => ShellClass {
            bucket: "test",
            command: Some("pytest"),
        },
        "vitest" => ShellClass {
            bucket: "test",
            command: Some("vitest"),
        },
        "jest" => ShellClass {
            bucket: "test",
            command: Some("jest"),
        },
        "mocha" => ShellClass {
            bucket: "test",
            command: Some("mocha"),
        },
        "playwright" | "playwright-cli" => ShellClass {
            bucket: "test",
            command: Some("playwright"),
        },
        "rspec" => ShellClass {
            bucket: "test",
            command: Some("rspec"),
        },
        "phpunit" => ShellClass {
            bucket: "test",
            command: Some("phpunit"),
        },
        "ctest" => ShellClass {
            bucket: "test",
            command: Some("ctest"),
        },

        // Cargo / Go / Node / JS package managers.
        "cargo" => {
            match first_sub(&[
                "--manifest-path",
                "--target-dir",
                "-p",
                "--package",
                "--features",
                "-F",
                "--profile",
                "--target",
                "-j",
                "--jobs",
                "-C",
            ])
            .as_deref()
            {
                Some("test") => ShellClass {
                    bucket: "test",
                    command: Some("cargo test"),
                },
                Some("nextest") => ShellClass {
                    bucket: "test",
                    command: Some("cargo nextest"),
                },
                Some("build") => ShellClass {
                    bucket: "build",
                    command: Some("cargo build"),
                },
                Some("check") => ShellClass {
                    bucket: "build",
                    command: Some("cargo check"),
                },
                Some("clippy") => ShellClass {
                    bucket: "build",
                    command: Some("cargo clippy"),
                },
                Some("fmt") => ShellClass {
                    bucket: "build",
                    command: Some("cargo fmt"),
                },
                Some("bench") => ShellClass {
                    bucket: "build",
                    command: Some("cargo bench"),
                },
                Some("doc") => ShellClass {
                    bucket: "build",
                    command: Some("cargo doc"),
                },
                Some("install" | "add" | "fetch" | "update") => ShellClass {
                    bucket: "net",
                    command: Some("cargo install"),
                },
                _ => ShellClass {
                    bucket: "build",
                    command: Some("cargo"),
                },
            }
        }
        "go" => match first_sub(&[]).as_deref() {
            Some("test") => ShellClass {
                bucket: "test",
                command: Some("go test"),
            },
            Some("build") => ShellClass {
                bucket: "build",
                command: Some("go build"),
            },
            Some("vet") => ShellClass {
                bucket: "build",
                command: Some("go vet"),
            },
            Some("get" | "mod") => ShellClass {
                bucket: "net",
                command: Some("go mod"),
            },
            _ => ShellClass {
                bucket: "script",
                command: Some("go"),
            },
        },
        "npm" | "pnpm" | "yarn" | "bun" => classify_js_runner(&cmd, args),
        "npx" | "bunx" => classify_npx(args),

        // Direct build, lint, format, and typecheck tools.
        "tsc" => ShellClass {
            bucket: "build",
            command: Some("tsc"),
        },
        "eslint" => ShellClass {
            bucket: "build",
            command: Some("eslint"),
        },
        "prettier" => ShellClass {
            bucket: "build",
            command: Some("prettier"),
        },
        "biome" => ShellClass {
            bucket: "build",
            command: Some("biome"),
        },
        "ruff" => ShellClass {
            bucket: "build",
            command: Some("ruff"),
        },
        "mypy" => ShellClass {
            bucket: "build",
            command: Some("mypy"),
        },
        "pyright" => ShellClass {
            bucket: "build",
            command: Some("pyright"),
        },
        "flake8" => ShellClass {
            bucket: "build",
            command: Some("flake8"),
        },
        "black" => ShellClass {
            bucket: "build",
            command: Some("black"),
        },
        "rustc" => ShellClass {
            bucket: "build",
            command: Some("rustc"),
        },
        "rustfmt" => ShellClass {
            bucket: "build",
            command: Some("rustfmt"),
        },
        "gcc" | "g++" | "clang" | "clang++" => ShellClass {
            bucket: "build",
            command: Some("cc"),
        },
        "make" | "gmake" => ShellClass {
            bucket: "build",
            command: Some("make"),
        },
        "cmake" => ShellClass {
            bucket: "build",
            command: Some("cmake"),
        },
        "ninja" => ShellClass {
            bucket: "build",
            command: Some("ninja"),
        },
        "vite" => ShellClass {
            bucket: "build",
            command: Some("vite"),
        },
        "webpack" => ShellClass {
            bucket: "build",
            command: Some("webpack"),
        },
        "esbuild" | "rollup" | "tsup" => ShellClass {
            bucket: "build",
            command: Some("bundler"),
        },
        "makepkg" => ShellClass {
            bucket: "build",
            command: Some("makepkg"),
        },
        "xcodebuild" | "swift" => ShellClass {
            bucket: "build",
            command: Some("swift"),
        },
        "dotnet" => match first_sub(&[]).as_deref() {
            Some("test") => ShellClass {
                bucket: "test",
                command: Some("dotnet test"),
            },
            Some("build") => ShellClass {
                bucket: "build",
                command: Some("dotnet build"),
            },
            _ => ShellClass {
                bucket: "build",
                command: Some("dotnet"),
            },
        },
        "mvn" | "gradle" | "gradlew" => match first_sub(&[]).as_deref() {
            Some("test") => ShellClass {
                bucket: "test",
                command: Some("gradle test"),
            },
            _ => ShellClass {
                bucket: "build",
                command: Some("gradle"),
            },
        },
        "docker" | "podman" => match first_sub(&[]).as_deref() {
            Some("build" | "buildx") => ShellClass {
                bucket: "build",
                command: Some("docker build"),
            },
            Some("compose") => ShellClass {
                bucket: "build",
                command: Some("docker compose"),
            },
            _ => ShellClass {
                bucket: "net",
                command: Some("docker"),
            },
        },

        // Scripts and structured data tools.
        "python" | "python3" => ShellClass {
            bucket: "script",
            command: Some("python3"),
        },
        "node" => ShellClass {
            bucket: "script",
            command: Some("node"),
        },
        "deno" => ShellClass {
            bucket: "script",
            command: Some("deno"),
        },
        "ruby" => ShellClass {
            bucket: "script",
            command: Some("ruby"),
        },
        "perl" => ShellClass {
            bucket: "script",
            command: Some("perl"),
        },
        "php" => ShellClass {
            bucket: "script",
            command: Some("php"),
        },
        "jq" => ShellClass {
            bucket: "script",
            command: Some("jq"),
        },
        "yq" => ShellClass {
            bucket: "script",
            command: Some("yq"),
        },
        "sqlite3" => ShellClass {
            bucket: "script",
            command: Some("sqlite3"),
        },
        "psql" => ShellClass {
            bucket: "script",
            command: Some("psql"),
        },
        "mysql" => ShellClass {
            bucket: "script",
            command: Some("mysql"),
        },
        "bash" | "sh" | "zsh" | "dash" | "fish" => ShellClass {
            bucket: "script",
            command: Some("bash"),
        },
        "pwsh" | "powershell" => ShellClass {
            bucket: "script",
            command: Some("pwsh"),
        },

        // Network, remote, and package managers.
        "curl" => ShellClass {
            bucket: "net",
            command: Some("curl"),
        },
        "wget" => ShellClass {
            bucket: "net",
            command: Some("wget"),
        },
        "http" | "xh" => ShellClass {
            bucket: "net",
            command: Some("http"),
        },
        "pip" | "pip3" => ShellClass {
            bucket: "net",
            command: Some("pip"),
        },
        "uv" => ShellClass {
            bucket: "net",
            command: Some("uv"),
        },
        "brew" => ShellClass {
            bucket: "net",
            command: Some("brew"),
        },
        "pacman" => ShellClass {
            bucket: "net",
            command: Some("pacman"),
        },
        "yay" | "paru" => ShellClass {
            bucket: "net",
            command: Some("aur"),
        },
        "apt" | "apt-get" | "dnf" => ShellClass {
            bucket: "net",
            command: Some("apt"),
        },
        "winget" | "choco" | "scoop" => ShellClass {
            bucket: "net",
            command: Some("winget"),
        },
        "kubectl" => ShellClass {
            bucket: "net",
            command: Some("kubectl"),
        },
        "scp" | "rsync" => ShellClass {
            bucket: "net",
            command: Some("rsync"),
        },

        // System inspection.
        "systemctl" => ShellClass {
            bucket: "other",
            command: Some("systemctl"),
        },
        "journalctl" => ShellClass {
            bucket: "other",
            command: Some("journalctl"),
        },
        "ps" | "pgrep" => ShellClass {
            bucket: "other",
            command: Some("ps"),
        },

        _ => ShellClass {
            bucket: "other",
            command: None,
        },
    };
    Some(classified)
}

fn classify_js_runner(runner: &str, args: &[String]) -> ShellClass {
    let skip_with_arg = [
        "--prefix",
        "-C",
        "--dir",
        "--filter",
        "-F",
        "--cwd",
        "--workspace",
        "-w",
        "--config",
        "--userconfig",
    ];
    let mut non_flags: Vec<(usize, String)> = Vec::new();
    let mut j = 0usize;
    while j < args.len() {
        let t = args[j].as_str();
        if skip_with_arg.contains(&t) {
            j += 2;
        } else if t.starts_with('-') {
            j += 1;
        } else {
            non_flags.push((j, t.to_ascii_lowercase()));
            j += 1;
        }
    }
    let first = non_flags.first().map(|(idx, s)| (*idx, s.as_str()));
    let second = non_flags.get(1).map(|(_, s)| s.as_str());
    let is_test_script = |s: &str| {
        s == "test"
            || s.starts_with("test:")
            || s.starts_with("verify")
            || s.starts_with("smoke")
            || s.contains("e2e")
            || s.contains("vitest")
            || s.contains("jest")
            || s.contains("playwright")
    };
    let is_build_script = |s: &str| {
        s == "build"
            || s.starts_with("build:")
            || s.starts_with("lint")
            || s.starts_with("typecheck")
            || s.starts_with("check")
            || s.starts_with("format")
            || s == "fmt"
            || s.starts_with("bench")
    };
    match first {
        Some((_, "test" | "t")) => ShellClass {
            bucket: "test",
            command: Some(match runner {
                "pnpm" => "pnpm test",
                "yarn" => "yarn test",
                "bun" => "bun test",
                _ => "npm test",
            }),
        },
        Some((_, "install" | "ci" | "i" | "add" | "update" | "remove" | "uninstall")) => {
            ShellClass {
                bucket: "net",
                command: Some(match runner {
                    "pnpm" => "pnpm install",
                    "yarn" => "yarn install",
                    "bun" => "bun install",
                    _ => "npm install",
                }),
            }
        }
        Some((_, "run")) => match second {
            Some(s) if is_test_script(s) => ShellClass {
                bucket: "test",
                command: Some("npm run test"),
            },
            Some(s) if is_build_script(s) => ShellClass {
                bucket: "build",
                command: Some("npm run build"),
            },
            _ => ShellClass {
                bucket: "script",
                command: Some("npm run"),
            },
        },
        Some((_, s)) if is_test_script(s) => ShellClass {
            bucket: "test",
            command: Some("npm test"),
        },
        Some((_, s)) if is_build_script(s) => ShellClass {
            bucket: "build",
            command: Some("npm run build"),
        },
        Some((idx, "dlx" | "exec")) => classify_npx(&args[idx + 1..]),
        _ => ShellClass {
            bucket: "script",
            command: Some("npm"),
        },
    }
}

fn classify_npx(args: &[String]) -> ShellClass {
    let skip_with_arg = ["-p", "--package", "-c", "--call"];
    let mut j = 0usize;
    let mut tool = None;
    while j < args.len() {
        let t = args[j].as_str();
        if skip_with_arg.contains(&t) {
            j += 2;
        } else if t.starts_with('-') {
            j += 1;
        } else {
            tool = Some(t.to_ascii_lowercase());
            break;
        }
    }
    match tool.as_deref() {
        Some(t) if t.contains("vitest") => ShellClass {
            bucket: "test",
            command: Some("vitest"),
        },
        Some(t) if t.contains("jest") => ShellClass {
            bucket: "test",
            command: Some("jest"),
        },
        Some(t) if t.contains("playwright") => ShellClass {
            bucket: "test",
            command: Some("playwright"),
        },
        Some(t) if t.contains("tsc") => ShellClass {
            bucket: "build",
            command: Some("tsc"),
        },
        Some(t) if t.contains("eslint") => ShellClass {
            bucket: "build",
            command: Some("eslint"),
        },
        Some(t) if t.contains("prettier") => ShellClass {
            bucket: "build",
            command: Some("prettier"),
        },
        Some(t) if t.contains("biome") => ShellClass {
            bucket: "build",
            command: Some("biome"),
        },
        Some(t) if t.contains("vite") => ShellClass {
            bucket: "build",
            command: Some("vite"),
        },
        _ => ShellClass {
            bucket: "script",
            command: Some("npx"),
        },
    }
}

fn shell_bucket_priority(bucket: &str) -> u8 {
    match bucket {
        "test" => 6,
        "build" => 5,
        "git" => 4,
        "read" => 3,
        "script" => 2,
        "net" => 1,
        _ => 0,
    }
}

fn classify_shell_command(cmd: &str) -> ShellClass {
    classify_shell_command_depth(cmd, 0)
}

fn classify_shell_command_depth(cmd: &str, depth: u8) -> ShellClass {
    let mut fallback: Option<ShellClass> = None;
    for seg in split_shell_segments(cmd) {
        let Some(sc) = classify_segment(seg, depth) else {
            continue;
        };
        // Prefer tests/builds/git/read/script/net over generic "other" (e.g. `echo ... && cargo test`).
        if sc.bucket != "other" {
            return sc;
        }
        if fallback.is_none() {
            fallback = Some(sc);
        }
    }
    fallback.unwrap_or(ShellClass {
        bucket: "other",
        command: None,
    })
}

enum ShellCommand {
    Text(String),
    Argv(Vec<String>),
    Multiple(Vec<String>),
}

fn classify_extracted_shell(cmd: ShellCommand) -> ShellClass {
    match cmd {
        ShellCommand::Text(s) => classify_shell_command(&s),
        ShellCommand::Argv(argv) => classify_tokens(&argv, 0).unwrap_or(ShellClass {
            bucket: "other",
            command: None,
        }),
        ShellCommand::Multiple(cmds) => {
            let mut best: Option<ShellClass> = None;
            for c in cmds {
                let sc = classify_shell_command(&c);
                let better = match best {
                    None => true,
                    Some(prev) => {
                        shell_bucket_priority(sc.bucket) > shell_bucket_priority(prev.bucket)
                    }
                };
                if better {
                    best = Some(sc);
                }
            }
            best.unwrap_or(ShellClass {
                bucket: "other",
                command: None,
            })
        }
    }
}

fn extract_claude_shell_command(input: Option<&RawValue>) -> Option<String> {
    #[derive(Deserialize)]
    struct BashInput<'a> {
        #[serde(borrow)]
        command: Option<std::borrow::Cow<'a, str>>,
    }
    input
        .and_then(|i| serde_json::from_str::<BashInput>(i.get()).ok())
        .and_then(|b| b.command.map(|c| c.into_owned()))
}

fn extract_claude_bash_id(input: Option<&RawValue>) -> Option<String> {
    #[derive(Deserialize)]
    struct BashOutputInput<'a> {
        #[serde(borrow)]
        bash_id: Option<std::borrow::Cow<'a, str>>,
    }
    input
        .and_then(|i| serde_json::from_str::<BashOutputInput>(i.get()).ok())
        .and_then(|b| b.bash_id.map(|s| s.into_owned()))
}

fn extract_claude_background_id(raw: &str) -> Option<String> {
    for needle in [
        "Command running in background with ID: ",
        "command running in background with id: ",
        "Background bash ",
    ] {
        if let Some(pos) = raw.find(needle) {
            let tail = &raw[pos + needle.len()..];
            let id: String = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn extract_codex_id_field(input: Option<&str>, key: &str) -> Option<String> {
    let raw = input?;
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    match val.get(key)? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_codex_running_id(raw: &str, needle: &str) -> Option<String> {
    let pos = raw.find(needle)?;
    let tail = &raw[pos + needle.len()..];
    let id: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!id.is_empty()).then_some(id)
}

fn extract_codex_shell_command(
    name: &str,
    input: Option<&str>,
    action: Option<&CodexAction>,
) -> Option<ShellCommand> {
    if name == "local_shell" {
        if let Some(cmd) = action
            .and_then(|a| a.command.as_ref())
            .filter(|v| !v.is_empty())
        {
            return Some(ShellCommand::Argv(cmd.clone()));
        }
    }
    let raw = input?;
    if name == "exec" {
        let cmds = extract_all_js_cmd_literals(raw);
        return (!cmds.is_empty()).then_some(ShellCommand::Multiple(cmds));
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrOrVec {
        Str(String),
        Vec(Vec<String>),
    }
    #[derive(Deserialize)]
    struct CodexShellArgs {
        cmd: Option<StrOrVec>,
        command: Option<StrOrVec>,
    }
    if let Ok(args) = serde_json::from_str::<CodexShellArgs>(raw) {
        match args.cmd.or(args.command) {
            Some(StrOrVec::Str(s)) => return Some(ShellCommand::Text(s)),
            Some(StrOrVec::Vec(v)) if !v.is_empty() => return Some(ShellCommand::Argv(v)),
            _ => {}
        }
    }
    None
}

fn extract_all_js_cmd_literals(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    for needle in [
        "cmd:",
        "\"cmd\":",
        "'cmd':",
        "command:",
        "\"command\":",
        "'command':",
    ] {
        let mut rest = script;
        while let Some(pos) = rest.find(needle) {
            rest = &rest[pos + needle.len()..];
            let trimmed = rest.trim_start();
            let mut chars = trimmed.chars();
            let Some(quote) = chars.next() else {
                break;
            };
            if !matches!(quote, '"' | '\'' | '`') {
                continue;
            }
            let mut buf = String::new();
            let mut escaped = false;
            let mut closed = false;
            for c in chars {
                if escaped {
                    match c {
                        'n' => buf.push('\n'),
                        'r' => buf.push('\r'),
                        't' => buf.push('\t'),
                        other => buf.push(other),
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    closed = true;
                    break;
                } else {
                    buf.push(c);
                }
            }
            if closed && !buf.is_empty() {
                out.push(buf);
            }
        }
    }
    out
}

// --- Claude Code -------------------------------------------------------------------------

#[derive(Deserialize)]
struct ClaudeLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    compact_summary: Option<bool>,
    #[serde(borrow)]
    subtype: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    message: Option<ClaudeMessage<'a>>,
}

#[derive(Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(borrow)]
    id: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<std::borrow::Cow<'a, str>>,
    usage: Option<ClaudeUsage>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize, Default)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    cache_creation: Option<CacheCreation>,
}

#[derive(Deserialize, Default)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    id: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_use_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    #[serde(borrow)]
    source: Option<ImageSource<'a>>,
}

#[derive(Deserialize)]
struct ImageSource<'a> {
    #[serde(borrow)]
    data: Option<std::borrow::Cow<'a, str>>,
}

#[derive(Deserialize)]
struct FileInput<'a> {
    #[serde(borrow)]
    file_path: Option<std::borrow::Cow<'a, str>>,
    offset: Option<serde_json::Value>,
    limit: Option<serde_json::Value>,
}

struct PendingTool {
    category: String,
    shell_cmd: Option<&'static str>,
    read_key: Option<String>,
    duplicate: bool,
}

/// Claude Code's main thread and its sidechains are separate contexts.
#[derive(Default)]
struct ClaudeState {
    main: Stream,
    side: Stream,
    seen: HashMap<String, (u64, u64)>,
    pending: HashMap<String, PendingTool>,
    reads: HashMap<String, u64>,
    bash_ids: HashMap<String, (String, Option<&'static str>)>,
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(hay, needle).is_some()
}

fn read_lines(path: &Path, mut f: impl FnMut(&[u8])) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::with_capacity(64 * 1024);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if !line.is_empty() {
                    f(line);
                }
            }
        }
    }
}

pub fn parse_claude(path: &Path) -> DaySummaries {
    let mut days = Days::new(path.components().any(|c| c.as_os_str() == "subagents"));
    let mut st = ClaudeState::default();
    read_lines(path, |line| {
        let matched_event = contains(line, b"\"assistant\"")
            || contains(line, b"tool_result")
            || contains(line, b"compact");
        if !matched_event && !(days.project.is_none() && contains(line, b"\"cwd\"")) {
            return;
        }
        let Ok(parsed) = serde_json::from_slice::<ClaudeLine>(line) else {
            if matched_event {
                days.at(0).malformed_lines += 1;
            }
            return;
        };
        if days.project.is_none() && (days.subagent || parsed.sidechain != Some(true)) {
            days.project = parsed
                .cwd
                .as_deref()
                .and_then(|cwd| project_path(Path::new(cwd)));
        }
        if !matched_event {
            return;
        }
        let ts = parsed.timestamp.as_deref().map(parse_iso_ms).unwrap_or(0);
        claude_line(days.at(ts), &mut st, parsed);
    });
    let s = days.at(0);
    st.main.finish(s);
    st.side.finish(s);
    if days.project.is_none() {
        days.project = claude_project_directory(path)
            .as_deref()
            .and_then(project_path);
    }
    days.finish()
}

fn claude_line(s: &mut FileSummary, st: &mut ClaudeState, line: ClaudeLine) {
    let ts = line.timestamp.as_deref().map(parse_iso_ms).unwrap_or(0);
    // A subagent's own transcript is one coherent context even though it is a sidechain.
    let side = line.sidechain.unwrap_or(false) && !s.subagent;
    if line.compact_summary == Some(true) || line.subtype.as_deref() == Some("compact_boundary") {
        let stream = if side { &mut st.side } else { &mut st.main };
        if stream.turns > 0 && !stream.live.is_empty() {
            stream.compact(s);
            stream.prev_ctx = 0;
        }
        return;
    }
    let Some(message) = line.message else { return };
    match line.kind.as_deref() {
        Some("assistant") => {
            stamp(s, ts);
            if let (Some(id), Some(usage)) = (message.id.as_deref(), &message.usage) {
                let model = message.model.as_deref().unwrap_or("unknown");
                let (w5, w1) = match &usage.cache_creation {
                    Some(c) if c.ephemeral_5m_input_tokens + c.ephemeral_1h_input_tokens > 0 => {
                        (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens)
                    }
                    _ => (usage.cache_creation_input_tokens, 0),
                };
                match st.seen.get_mut(id) {
                    Some((original_ts, output)) => {
                        // Later lines of one message repeat its usage; keep the final output.
                        if usage.output_tokens > *output {
                            let extra = usage.output_tokens - *output;
                            *output = usage.output_tokens;
                            if model != "<synthetic>" {
                                s.model_usage(
                                    model,
                                    *original_ts,
                                    &Tokens {
                                        output: extra,
                                        ..Default::default()
                                    },
                                );
                            }
                        }
                    }
                    None => {
                        st.seen.insert(id.to_string(), (ts, usage.output_tokens));
                        if model != "<synthetic>" {
                            s.model_usage(
                                model,
                                ts,
                                &Tokens {
                                    turns: 1,
                                    input: usage.input_tokens,
                                    output: usage.output_tokens,
                                    cache_read: usage.cache_read_input_tokens,
                                    cache_write_5m: w5,
                                    cache_write_1h: w1,
                                },
                            );
                            let ctx = usage.input_tokens + usage.cache_read_input_tokens + w5 + w1;
                            let stream = if side { &mut st.side } else { &mut st.main };
                            if side {
                                // Sidechains interleave subagents; count their tokens, not
                                // their residency.
                                stream.turns += 1;
                            } else {
                                stream.turn(
                                    s,
                                    ts,
                                    ctx,
                                    usage.cache_read_input_tokens,
                                    w5 + w1,
                                    w1 > 0,
                                );
                            }
                        }
                    }
                }
            }
            let Some(content) = message.content else {
                return;
            };
            let Ok(blocks) = serde_json::from_str::<Vec<Block>>(content.get()) else {
                return;
            };
            for block in blocks {
                if block.kind.as_deref() != Some("tool_use") {
                    continue;
                }
                let (Some(id), Some(name)) = (block.id.as_deref(), block.name.as_deref()) else {
                    continue;
                };
                if st.pending.contains_key(id) {
                    continue;
                }
                let raw_category = claude_category(name, block.input);
                let (category, shell_cmd) = if name == "BashOutput" {
                    extract_claude_bash_id(block.input)
                        .and_then(|bid| st.bash_ids.get(&bid).cloned())
                        .unwrap_or_else(|| (shell_category_key("other"), None))
                } else if raw_category == "bash" {
                    let sc = extract_claude_shell_command(block.input)
                        .map(|cmd| classify_shell_command(&cmd))
                        .unwrap_or(ShellClass {
                            bucket: "other",
                            command: None,
                        });
                    (shell_category_key(sc.bucket), sc.command)
                } else {
                    (raw_category, None)
                };
                *s.tool_calls.entry(category.clone()).or_default() += 1;
                // On the day of the message that made the call, so a `--days` window only
                // counts the calls inside it.
                if let Some(server) = category.strip_prefix("mcp:") {
                    *s.mcp_calls.entry(server.to_string()).or_default() += 1;
                }
                let file = block
                    .input
                    .and_then(|i| serde_json::from_str::<FileInput>(i.get()).ok());
                let mut read_key = None;
                let mut duplicate = false;
                match name {
                    "Read" => {
                        if let Some(f) = &file {
                            if let Some(p) = f.file_path.as_deref() {
                                let key = format!(
                                    "{p}\u{1f}{}\u{1f}{}",
                                    f.offset.as_ref().map(|v| v.to_string()).unwrap_or_default(),
                                    f.limit.as_ref().map(|v| v.to_string()).unwrap_or_default()
                                );
                                let n = st.reads.entry(key.clone()).or_default();
                                *n += 1;
                                duplicate = *n > 1;
                                read_key = Some(key);
                            }
                        }
                    }
                    "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
                        if let Some(p) = file.as_ref().and_then(|f| f.file_path.as_deref()) {
                            let prefix = format!("{p}\u{1f}");
                            st.reads.retain(|k, _| !k.starts_with(&prefix));
                        }
                    }
                    _ => {}
                }
                st.pending.insert(
                    id.to_string(),
                    PendingTool {
                        category,
                        shell_cmd,
                        read_key,
                        duplicate,
                    },
                );
            }
        }
        Some("user") => {
            stamp(s, ts);
            let Some(content) = message.content else {
                return;
            };
            if !content.get().starts_with('[') {
                return;
            }
            let Ok(blocks) = serde_json::from_str::<Vec<Block>>(content.get()) else {
                return;
            };
            let stream = if side { &mut st.side } else { &mut st.main };
            for block in blocks {
                match block.kind.as_deref() {
                    Some("tool_result") => {
                        let pending = block
                            .tool_use_id
                            .as_deref()
                            .and_then(|id| st.pending.remove(id));
                        let category = pending
                            .as_ref()
                            .map(|p| p.category.clone())
                            .unwrap_or_else(|| "other".into());
                        let mut text = 0u64;
                        let mut bg_id = None;
                        if let Some(c) = block.content {
                            let raw = c.get();
                            if raw.starts_with('[') {
                                for inner in
                                    serde_json::from_str::<Vec<Block>>(raw).unwrap_or_default()
                                {
                                    match inner.kind.as_deref() {
                                        Some("image") => {
                                            let data = inner
                                                .source
                                                .and_then(|s| s.data)
                                                .unwrap_or_default();
                                            stream.image(s, image_tokens(&data));
                                        }
                                        _ => {
                                            if let Some(t) = inner.text {
                                                let s_raw = t.get();
                                                if bg_id.is_none() {
                                                    bg_id = extract_claude_background_id(s_raw);
                                                }
                                                text += text_tokens(s_raw.len());
                                            }
                                        }
                                    }
                                }
                            } else {
                                bg_id = extract_claude_background_id(raw);
                                text += text_tokens(raw.len());
                            }
                        }
                        if let Some(p) = &pending {
                            if p.duplicate {
                                s.dup_reads += 1;
                                s.dup_read_tokens += text;
                            }
                            if let Some(id) = bg_id {
                                if p.category.starts_with("bash:") {
                                    st.bash_ids.insert(id, (p.category.clone(), p.shell_cmd));
                                }
                            }
                            record_shell_command(s, &p.category, p.shell_cmd, text);
                            let _ = &p.read_key;
                        }
                        stream.result(s, &category, text);
                    }
                    Some("image") => {
                        let data = block.source.and_then(|s| s.data).unwrap_or_default();
                        stream.image(s, image_tokens(&data));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

// --- Codex --------------------------------------------------------------------------------

#[derive(Deserialize)]
struct CodexLine<'a> {
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct CodexPayload<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    namespace: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    call_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
    #[serde(borrow)]
    output: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<std::borrow::Cow<'a, str>>,
    info: Option<CodexInfo>,
    action: Option<CodexAction>,
}

#[derive(Deserialize)]
struct CodexAction {
    command: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct CodexInfo {
    total_token_usage: Option<CodexUsage>,
    last_token_usage: Option<CodexUsage>,
}

#[derive(Deserialize, Default, Clone)]
struct CodexUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    cache_write_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

#[derive(Deserialize)]
struct CodexOutputPart<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    #[serde(borrow)]
    image_url: Option<std::borrow::Cow<'a, str>>,
}

/// What a Codex call does, from its name, namespace and (for code mode `exec`) the tools its
/// script calls.
fn codex_category(
    name: &str,
    namespace: Option<&str>,
    input: Option<&str>,
) -> (String, Vec<String>) {
    if let Some(server) = namespace.and_then(|n| n.strip_prefix("mcp__")) {
        let server = normalize_server(server);
        return (format!("mcp:{server}"), vec![server]);
    }
    if let Some(server) = mcp_server_of(name) {
        return (format!("mcp:{server}"), vec![server]);
    }
    match name {
        "exec_command" | "shell" | "shell_command" | "local_shell" | "write_stdin" | "wait" => {
            ("bash".into(), Vec::new())
        }
        "apply_patch" => ("edit".into(), Vec::new()),
        "view_image" => ("image".into(), Vec::new()),
        "read_file" | "list_dir" | "grep_files" => ("read".into(), Vec::new()),
        "spawn_agent" | "send_message" | "followup_task" => ("subagent".into(), Vec::new()),
        "web_search" => ("web".into(), Vec::new()),
        "exec" => {
            let script = input.unwrap_or("");
            let mut servers = Vec::new();
            let mut rest = script;
            while let Some(i) = rest.find("mcp__") {
                let tail = &rest[i..];
                let end = tail
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(tail.len());
                if let Some(server) = mcp_server_of(&tail[..end]) {
                    servers.push(server);
                }
                rest = &tail[end.max(5)..];
            }
            if let Some(first) = servers.first() {
                (format!("mcp:{first}"), servers)
            } else if script.contains("exec_command") || script.contains("shell") {
                ("bash".into(), Vec::new())
            } else if script.contains("apply_patch") {
                ("edit".into(), Vec::new())
            } else {
                ("other".into(), Vec::new())
            }
        }
        _ => ("other".into(), Vec::new()),
    }
}

pub fn parse_codex(path: &Path) -> DaySummaries {
    let mut days = Days::new(false);
    let mut stream = Stream::default();
    let mut model = String::from("unknown");
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CodexCallOrigin {
        Exec,
        Shell,
        Other,
    }
    let mut last_total = None::<u64>;
    let mut calls: HashMap<String, (String, Option<&'static str>, CodexCallOrigin)> =
        HashMap::new();
    let mut cell_ids: HashMap<String, (String, Option<&'static str>)> = HashMap::new();
    let mut session_ids: HashMap<String, (String, Option<&'static str>)> = HashMap::new();
    read_lines(path, |line| {
        if !(contains(line, b"token_count")
            || contains(line, b"turn_context")
            || (days.project.is_none() && contains(line, b"\"session_meta\""))
            || contains(line, b"call")
            || contains(line, b"compacted"))
        {
            return;
        }
        let Ok(parsed) = serde_json::from_slice::<CodexLine>(line) else {
            days.at(0).malformed_lines += 1;
            return;
        };
        let ts = parsed.timestamp.as_deref().map(parse_iso_ms).unwrap_or(0);
        if parsed.kind.as_deref() == Some("compacted") {
            stream.compact(days.at(ts));
            stream.prev_ctx = 0;
            return;
        }
        let Some(payload) = parsed.payload else {
            return;
        };
        let Ok(p) = serde_json::from_str::<CodexPayload>(payload.get()) else {
            return;
        };
        if days.project.is_none()
            && matches!(
                parsed.kind.as_deref(),
                Some("session_meta" | "turn_context")
            )
        {
            days.project = p
                .cwd
                .as_deref()
                .and_then(|cwd| project_path(Path::new(cwd)));
        }
        let s = days.at(ts);
        match (parsed.kind.as_deref(), p.kind.as_deref()) {
            (Some("turn_context"), _) => {
                if let Some(m) = p.model {
                    model = m.into_owned();
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                let Some(info) = p.info else { return };
                let (Some(total), Some(last)) = (info.total_token_usage, info.last_token_usage)
                else {
                    return;
                };
                if last_total == Some(total.total_tokens) {
                    return;
                }
                last_total = Some(total.total_tokens);
                stamp(s, ts);
                let cached = last.cached_input_tokens.min(last.input_tokens);
                let write = last.cache_write_input_tokens;
                let fresh = last.input_tokens.saturating_sub(cached + write);
                s.model_usage(
                    &model,
                    ts,
                    &Tokens {
                        turns: 1,
                        input: fresh,
                        output: last.output_tokens,
                        cache_read: cached,
                        cache_write_5m: write,
                        cache_write_1h: 0,
                    },
                );
                // OpenAI caches without an explicit write; a big uncached input after a turn
                // that was cached is what a cache miss looks like there.
                stream.turn(s, ts, last.input_tokens, cached, write.max(fresh), false);
            }
            (Some("response_item"), Some(kind)) => {
                stamp(s, ts);
                match kind {
                    "function_call" | "custom_tool_call" | "local_shell_call" => {
                        let name = p.name.as_deref().unwrap_or(if kind == "local_shell_call" {
                            "local_shell"
                        } else {
                            ""
                        });
                        let input = p.input.or(p.arguments).map(|r| {
                            serde_json::from_str::<String>(r.get())
                                .unwrap_or_else(|_| r.get().to_string())
                        });
                        let (raw_category, servers) =
                            codex_category(name, p.namespace.as_deref(), input.as_deref());
                        let (category, shell_cmd) = if raw_category == "bash" {
                            if name == "wait" {
                                extract_codex_id_field(input.as_deref(), "cell_id")
                                    .and_then(|cid| cell_ids.get(&cid).cloned())
                                    .unwrap_or_else(|| (shell_category_key("other"), None))
                            } else if name == "write_stdin" {
                                extract_codex_id_field(input.as_deref(), "session_id")
                                    .and_then(|sid| session_ids.get(&sid).cloned())
                                    .unwrap_or_else(|| (shell_category_key("other"), None))
                            } else {
                                let sc = extract_codex_shell_command(
                                    name,
                                    input.as_deref(),
                                    p.action.as_ref(),
                                )
                                .map(classify_extracted_shell)
                                .unwrap_or(ShellClass {
                                    bucket: "other",
                                    command: None,
                                });
                                (shell_category_key(sc.bucket), sc.command)
                            }
                        } else {
                            (raw_category, None)
                        };
                        *s.tool_calls.entry(category.clone()).or_default() += 1;
                        for server in servers {
                            *s.mcp_calls.entry(server).or_default() += 1;
                        }
                        let origin = match name {
                            "exec" => CodexCallOrigin::Exec,
                            "exec_command" | "shell" | "shell_command" | "local_shell" => {
                                CodexCallOrigin::Shell
                            }
                            _ => CodexCallOrigin::Other,
                        };
                        if let Some(id) = p.call_id {
                            calls.insert(id.into_owned(), (category, shell_cmd, origin));
                        }
                    }
                    "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call_output" => {
                        let (category, shell_cmd, origin) = p
                            .call_id
                            .as_deref()
                            .and_then(|id| calls.remove(id))
                            .unwrap_or_else(|| ("other".into(), None, CodexCallOrigin::Other));
                        let Some(output) = p.output else { return };
                        let raw = output.get();
                        if origin == CodexCallOrigin::Exec {
                            if let Some(cid) =
                                extract_codex_running_id(raw, "Script running with cell ID ")
                            {
                                cell_ids.insert(cid, (category.clone(), shell_cmd));
                            }
                        }
                        if origin == CodexCallOrigin::Shell {
                            if let Some(sid) =
                                extract_codex_running_id(raw, "Process running with session ID ")
                            {
                                session_ids.insert(sid, (category.clone(), shell_cmd));
                            }
                        }
                        let text = if raw.starts_with('[') {
                            let mut text = 0;
                            for part in serde_json::from_str::<Vec<CodexOutputPart>>(raw)
                                .unwrap_or_default()
                            {
                                match part.kind.as_deref() {
                                    Some("input_image") => {
                                        let url = part.image_url.unwrap_or_default();
                                        let data =
                                            url.split_once("base64,").map(|(_, d)| d).unwrap_or("");
                                        stream.image(s, image_tokens(data));
                                    }
                                    _ => {
                                        text += part
                                            .text
                                            .map(|t| text_tokens(t.get().len()))
                                            .unwrap_or(0)
                                    }
                                }
                            }
                            text
                        } else {
                            text_tokens(raw.len())
                        };
                        record_shell_command(s, &category, shell_cmd, text);
                        stream.result(s, &category, text);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });
    stream.finish(days.at(0));
    days.finish()
}

// --- OpenCode ------------------------------------------------------------------------------

#[derive(Deserialize)]
struct OpencodeMessage {
    role: Option<String>,
    #[serde(rename = "providerID")]
    provider: Option<String>,
    #[serde(rename = "modelID")]
    model: Option<String>,
    time: Option<OpencodeTime>,
    tokens: Option<OpencodeTokens>,
    path: Option<OpencodePath>,
}

#[derive(Deserialize)]
struct OpencodePath {
    cwd: Option<PathBuf>,
    root: Option<PathBuf>,
}

#[derive(Deserialize)]
struct OpencodeTime {
    created: Option<u64>,
}

#[derive(Deserialize, Default)]
struct OpencodeTokens {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    reasoning: u64,
    #[serde(default)]
    cache: OpencodeCache,
}

#[derive(Deserialize, Default)]
struct OpencodeCache {
    #[serde(default)]
    read: u64,
    #[serde(default)]
    write: u64,
}

/// One OpenCode session folder of `storage/message/<session>/*.json`. Best effort: a message
/// in a shape this doesn't know is skipped.
pub fn parse_opencode(dir: &Path) -> DaySummaries {
    let mut days = Days::new(false);
    let mut malformed = 0;
    let mut messages: Vec<OpencodeMessage> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let text = std::fs::read(e.path()).ok()?;
            match serde_json::from_slice::<OpencodeMessage>(&text) {
                Ok(m) => Some(m),
                Err(_) => {
                    malformed += 1;
                    None
                }
            }
        })
        .collect();
    messages.sort_by_key(|m| m.time.as_ref().and_then(|t| t.created).unwrap_or(0));
    let mut stream = Stream::default();
    for m in messages {
        if days.project.is_none() {
            days.project = m
                .path
                .as_ref()
                .and_then(|p| opencode_project_path(p.root.as_deref(), p.cwd.as_deref()));
        }
        opencode_message(&mut days, &mut stream, m, 0);
    }
    stream.finish(days.at(0));
    days.at(0).malformed_lines += malformed;
    days.finish()
}

fn opencode_project_path(worktree: Option<&Path>, directory: Option<&Path>) -> Option<String> {
    worktree
        .filter(|path| path.parent().is_some())
        .and_then(project_path)
        .or_else(|| directory.and_then(project_path))
}

fn opencode_message(days: &mut Days, stream: &mut Stream, m: OpencodeMessage, row_ts: u64) {
    let ts = m
        .time
        .and_then(|t| t.created)
        .filter(|ts| *ts != 0)
        .unwrap_or(row_ts);
    let s = days.at(ts);
    stamp(s, ts);
    if m.role.as_deref() != Some("assistant") {
        return;
    }
    let Some(t) = m.tokens else { return };
    if t.input == 0 && t.output == 0 && t.reasoning == 0 && t.cache.read == 0 && t.cache.write == 0
    {
        return;
    }
    let model = m
        .model
        .as_deref()
        .or(m.provider.as_deref())
        .unwrap_or("unknown");
    let tokens = Tokens {
        turns: 1,
        input: t.input,
        output: t.output + t.reasoning,
        cache_read: t.cache.read,
        cache_write_5m: t.cache.write,
        cache_write_1h: 0,
    };
    s.model_usage(model, ts, &tokens);
    stream.turn(s, ts, tokens.context(), t.cache.read, t.cache.write, false);
}

#[derive(Deserialize)]
struct OpencodePart<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    tool: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    state: Option<OpencodeToolState<'a>>,
}

#[derive(Deserialize)]
struct OpencodeToolState<'a> {
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    output: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    error: Option<std::borrow::Cow<'a, str>>,
}

/// OpenCode registers native MCP tools as `<server>_<tool>`. Resolve the
/// longest configured prefix, since a server name can contain underscores.
fn opencode_mcp_names(configured: &Configured) -> Vec<(String, String)> {
    let mut names = BTreeMap::from([("toolport_".to_string(), "toolport".to_string())]);
    for (normalized, (name, clients)) in configured {
        if !clients.contains(Client::Opencode.label()) {
            continue;
        }
        let prefix: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        names.insert(format!("{prefix}_"), normalized.clone());
    }
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
    names
}

fn opencode_part(
    s: &mut FileSummary,
    stream: &mut Stream,
    data: &str,
    mcp_names: &[(String, String)],
) {
    let Ok(part) = serde_json::from_str::<OpencodePart<'_>>(data) else {
        s.malformed_lines += 1;
        return;
    };
    if part.kind.as_deref() != Some("tool") {
        return;
    }
    let tool = part.tool.as_deref().unwrap_or_default();
    let input = part.state.as_ref().and_then(|state| state.input);
    let size = part
        .state
        .as_ref()
        .and_then(|state| state.output.as_deref().or(state.error.as_deref()))
        .map_or(0, |output| text_tokens(output.len()));
    let mut command = None;
    let category = match tool {
        "bash" | "shell" => {
            let class = extract_claude_shell_command(input)
                .as_deref()
                .map(classify_shell_command);
            command = class.as_ref().and_then(|c| c.command);
            shell_category_key(class.map_or("other", |c| c.bucket))
        }
        "read" | "list" => "read".into(),
        "grep" | "glob" | "codesearch" => "search".into(),
        "edit" | "write" | "apply_patch" | "multiedit" => "edit".into(),
        "webfetch" | "websearch" => "web".into(),
        "toolport_toolport_call_tool" | "mcp__toolport__toolport_call_tool" => {
            claude_category("mcp__toolport__toolport_call_tool", input)
        }
        _ => mcp_server_of(tool)
            .or_else(|| {
                mcp_names
                    .iter()
                    .find(|(prefix, _)| tool.starts_with(prefix))
                    .map(|(_, server)| server.clone())
            })
            .map_or_else(|| "other".into(), |server| format!("mcp:{server}")),
    };
    *s.tool_calls.entry(category.clone()).or_default() += 1;
    if let Some(server) = category.strip_prefix("mcp:") {
        *s.mcp_calls.entry(server.to_string()).or_default() += 1;
    }
    record_shell_command(s, &category, command, size);
    stream.result(s, &category, size);
}

struct OpencodeSession {
    id: String,
    created: u64,
    updated: u64,
    subagent: bool,
    directory: String,
    worktree: Option<String>,
    row_count: u64,
}

fn parse_opencode_session(
    db: &Connection,
    session: &OpencodeSession,
    mcp_names: &[(String, String)],
) -> rusqlite::Result<(DaySummaries, u64)> {
    let mut days = Days::new(session.subagent);
    days.project = opencode_project_path(
        session.worktree.as_deref().map(Path::new),
        Some(Path::new(&session.directory)),
    );
    let mut stream = Stream::default();
    let mut bytes = 0;
    let mut messages = db.prepare_cached(
        "SELECT id, time_created, data FROM message WHERE session_id = ?1 ORDER BY time_created, id",
    )?;
    let mut parts =
        db.prepare_cached("SELECT time_created, data FROM part WHERE message_id = ?1")?;
    let mut messages = messages.query([&session.id])?;
    while let Some(message) = messages.next()? {
        let id: &str = message.get_ref(0)?.as_str()?;
        let ts = message.get::<_, i64>(1)?.max(0) as u64;
        let data: &str = message.get_ref(2)?.as_str()?;
        bytes += data.len() as u64;
        match serde_json::from_str::<OpencodeMessage>(data) {
            Ok(m) => opencode_message(&mut days, &mut stream, m, ts),
            Err(_) => days.at(ts).malformed_lines += 1,
        }
        let mut parts = parts.query([id])?;
        while let Some(part) = parts.next()? {
            let ts = part.get::<_, i64>(0)?.max(0) as u64;
            let data: &str = part.get_ref(1)?.as_str()?;
            bytes += data.len() as u64;
            opencode_part(days.at(ts), &mut stream, data, mcp_names);
        }
    }
    Ok((days.finish(), bytes))
}

fn open_opencode_db(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    Ok(db)
}

fn read_opencode_db(
    root: &Path,
    path: &Path,
    since_ms: u64,
    cached: Option<&OpencodeDbCache>,
    mcp_names: &[(String, String)],
    done: &mut Vec<(Unit, DaySummaries)>,
    stats: &mut RunStats,
) -> rusqlite::Result<(BTreeSet<String>, OpencodeDbCache)> {
    let mut db = open_opencode_db(path)?;
    let mut ids = BTreeSet::new();
    let mut next_cache = OpencodeDbCache {
        mcp_names: mcp_names.to_vec(),
        ..Default::default()
    };
    let cached = cached.filter(|cache| cache.mcp_names == mcp_names);
    let mut next_done = Vec::new();
    let (mut parsed, mut hits, mut bytes_read) = (0, 0, 0);
    {
        // Fingerprints and messages must come from one WAL snapshot. Dropping
        // the read-only transaction at the end of this scope releases it.
        let db = db.transaction()?;
        let mut sessions = db.prepare(
            "SELECT s.id,
                    s.time_created,
                    max(s.time_updated, COALESCE(m.max_updated, 0), COALESCE(p.max_updated, 0)) AS updated,
                    s.parent_id IS NOT NULL,
                    s.directory,
                    p_proj.worktree,
                    COALESCE(m.cnt, 0) + COALESCE(p.cnt, 0) AS row_count
             FROM session s
             LEFT JOIN project p_proj ON p_proj.id = s.project_id
             LEFT JOIN (SELECT session_id, max(time_updated) AS max_updated, count(*) AS cnt FROM message GROUP BY session_id) m ON m.session_id = s.id
             LEFT JOIN (SELECT session_id, max(time_updated) AS max_updated, count(*) AS cnt FROM part GROUP BY session_id) p ON p.session_id = s.id
             ORDER BY s.id",
        )?;
        let sessions = sessions.query_map([], |row| {
            Ok(OpencodeSession {
                id: row.get(0)?,
                created: row.get::<_, i64>(1)?.max(0) as u64,
                updated: row.get::<_, i64>(2)?.max(0) as u64,
                subagent: row.get(3)?,
                directory: row.get(4)?,
                worktree: row.get(5)?,
                row_count: row.get::<_, i64>(6)?.max(0) as u64,
            })
        })?;
        for session in sessions {
            let session = session?;
            let entry = cached.and_then(|cache| cache.sessions.get(&session.id));
            if session.created.max(session.updated) >= since_ms {
                let summary = match entry {
                    Some(e) if e.mtime == session.updated && e.files == session.row_count => {
                        hits += 1;
                        e.clone()
                    }
                    _ => {
                        let (days, bytes) = parse_opencode_session(&db, &session, mcp_names)?;
                        parsed += 1;
                        bytes_read += bytes;
                        CacheEntry {
                            size: bytes,
                            mtime: session.updated,
                            files: session.row_count,
                            days,
                        }
                    }
                };
                next_done.push((
                    Unit {
                        client: Client::Opencode,
                        root: root.to_path_buf(),
                        path: path.to_path_buf(),
                        size: summary.size,
                        mtime_ms: session.updated.max(session.created),
                        files: summary.files,
                    },
                    summary.days.clone(),
                ));
                next_cache.sessions.insert(session.id.clone(), summary);
            } else if let Some(entry) = entry {
                next_cache
                    .sessions
                    .insert(session.id.clone(), entry.clone());
            }
            ids.insert(session.id);
        }
    }
    done.extend(next_done);
    stats.cached += hits;
    stats.parsed += parsed;
    stats.bytes_read += bytes_read;
    Ok((ids, next_cache))
}

// ---------------------------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
struct CacheFile {
    version: u32,
    files: BTreeMap<String, CacheEntry>,
    #[serde(default)]
    opencode: BTreeMap<String, OpencodeDbCache>,
}

#[derive(Serialize, Deserialize, Default)]
struct OpencodeDbCache {
    mcp_names: Vec<(String, String)>,
    sessions: BTreeMap<String, CacheEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
struct CacheEntry {
    size: u64,
    mtime: u64,
    #[serde(default)]
    files: u64,
    days: DaySummaries,
}

/// The summary cache lives with other rebuildable caches (`TOOLPORT_CACHE_DIR`, else the OS
/// cache folder), never in Toolport's data folder: deleting it only costs one slower run.
fn cache_path() -> Option<PathBuf> {
    let dir = std::env::var_os("TOOLPORT_CACHE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::cache_dir().map(|d| d.join("toolport")))?;
    Some(dir.join("usage-summaries.json"))
}

fn load_cache(path: Option<&Path>) -> CacheFile {
    path.and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<CacheFile>(&b).ok())
        .filter(|c| c.version == CACHE_VERSION)
        .unwrap_or_default()
}

fn save_cache(path: Option<&Path>, cache: &CacheFile) {
    let Some(path) = path else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string(cache) {
        let _ = crate::registry::atomic_write(path, &text);
    }
}

// ---------------------------------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct AuditStats {
    pub calls: BTreeMap<String, u64>,
    pub sessions: BTreeMap<String, BTreeSet<String>>,
    pub bursts: BTreeMap<String, u64>,
    pub response_bytes: BTreeMap<String, u64>,
    pub failures: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
struct AuditRow<'a> {
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    server: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "sessionId", borrow)]
    session: Option<std::borrow::Cow<'a, str>>,
    ts: Option<u64>,
    ok: Option<bool>,
    #[serde(rename = "responseBytes")]
    response_bytes: Option<u64>,
}

/// Downstream tool calls per server from Toolport's audit log since `since_ms`.
pub fn read_audit(path: &Path, since_ms: u64) -> AuditStats {
    let mut stats = AuditStats::default();
    let mut per_session: HashMap<(String, String), u64> = HashMap::new();
    read_lines(path, |line| {
        let Ok(row) = serde_json::from_slice::<AuditRow>(line) else {
            return;
        };
        if row.kind.is_some() || row.ts.unwrap_or(0) < since_ms {
            return;
        }
        let Some(server) = row.server.as_deref().filter(|s| *s != "toolport") else {
            return;
        };
        let server = normalize_server(server);
        *stats.calls.entry(server.clone()).or_default() += 1;
        if row.ok == Some(false) {
            *stats.failures.entry(server.clone()).or_default() += 1;
        }
        if let Some(bytes) = row.response_bytes {
            *stats.response_bytes.entry(server.clone()).or_default() += bytes;
        }
        if let Some(session) = row.session {
            stats
                .sessions
                .entry(server.clone())
                .or_default()
                .insert(session.to_string());
            *per_session
                .entry((server, session.into_owned()))
                .or_default() += 1;
        }
    });
    for ((server, _), n) in per_session {
        if n >= BURST_CALLS {
            *stats.bursts.entry(server).or_default() += 1;
        }
    }
    stats
}

// ---------------------------------------------------------------------------------------------
// Pricing
// ---------------------------------------------------------------------------------------------

/// List prices in dollars per million tokens: input, output, cache read. Cache writes bill at
/// 1.25x input (5 minute) and 2x input (1 hour). Anthropic first-party rates as of 2026-12;
/// other providers have no table here and show tokens only.
pub fn price(model: &str) -> Option<(f64, f64, f64)> {
    let m = model.to_ascii_lowercase();
    let table: &[(&str, (f64, f64, f64))] = &[
        ("fable-5-2", (8.0, 40.0, 0.20)),
        ("mythos-5-2", (8.0, 40.0, 0.20)),
        ("fable-5-1", (10.0, 50.0, 0.25)),
        ("mythos-5-1", (10.0, 50.0, 0.25)),
        ("fable-5", (10.0, 50.0, 1.0)),
        ("mythos-5", (10.0, 50.0, 1.0)),
        ("opus-5-6", (4.0, 20.0, 0.20)),
        ("opus-5-5", (4.0, 20.0, 0.20)),
        ("opus-5", (5.0, 25.0, 0.50)),
        ("opus-4-8", (5.0, 25.0, 0.50)),
        ("opus-4-7", (5.0, 25.0, 0.50)),
        ("opus-4-6", (5.0, 25.0, 0.50)),
        ("opus-4-5", (5.0, 25.0, 0.50)),
        ("opus-4", (15.0, 75.0, 1.50)),
        ("sonnet-5-6", (2.0, 10.0, 0.10)),
        ("sonnet-5-5", (2.0, 10.0, 0.10)),
        ("sonnet-5", (2.0, 10.0, 0.20)),
        ("sonnet-4", (3.0, 15.0, 0.30)),
        ("haiku-5-5", (0.10, 0.50, 0.01)),
        ("haiku-4-5", (1.0, 5.0, 0.10)),
        ("haiku", (0.80, 4.0, 0.08)),
    ];
    if !m.contains("claude") && !m.contains("fable") && !m.contains("mythos") {
        return None;
    }
    table
        .iter()
        .find(|(key, _)| m.contains(key))
        .map(|(_, p)| *p)
}

pub fn cost(model: &str, t: &Tokens) -> Option<f64> {
    let (input, output, read) = price(model)?;
    let m = 1_000_000.0;
    Some(
        t.input as f64 * input / m
            + t.output as f64 * output / m
            + t.cache_read as f64 * read / m
            + t.cache_write_5m as f64 * input * 1.25 / m
            + t.cache_write_1h as f64 * input * 2.0 / m,
    )
}

// ---------------------------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    pub days: u32,
    pub since_ms: u64,
    pub sources: Vec<SourceRow>,
    pub totals: Totals,
    pub models: Vec<ModelRow>,
    pub clients: Vec<ClientRow>,
    pub resident: Vec<Share>,
    pub shell: Vec<ShellRow>,
    pub startup: Vec<super::scan::BudgetRow>,
    pub cache: CacheHealth,
    pub waste: Waste,
    pub mcp: Vec<McpRow>,
    pub unused_servers: Vec<UnusedServer>,
    pub recommendations: Vec<Recommendation>,
    pub notes: Vec<String>,
    pub stats: RunStats,
    #[serde(default)]
    pub projects: Vec<ProjectRow>,
    #[serde(default)]
    pub windows: WindowSummary,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRow {
    pub label: String,
    pub clients: BTreeSet<Client>,
    pub sessions: usize,
    pub turns: u64,
    pub tokens: u64,
    pub list_price_usd: Option<f64>,
    pub cache_read_share: f64,
    pub resident_tokens: u64,
    pub top_driver: Option<String>,
}

#[derive(Default)]
struct ProjectTotals {
    row: ProjectRow,
    cache_read: u64,
    context: u64,
    resident: BTreeMap<String, u64>,
}

impl ProjectTotals {
    fn add(&mut self, client: Client, summary: &FileSummary) {
        self.row.clients.insert(client);
        self.row.sessions += usize::from(!summary.subagent);
        for (model, tokens) in &summary.models {
            self.row.turns += tokens.turns;
            self.row.tokens += tokens.context() + tokens.output;
            self.context += tokens.context();
            self.cache_read += tokens.cache_read;
            if let Some(price) = cost(model, tokens) {
                *self.row.list_price_usd.get_or_insert(0.0) += price;
            }
        }
        for (source, tokens) in &summary.resident {
            let source = if source.starts_with("bash:") {
                "bash"
            } else {
                source
            };
            *self.resident.entry(source.to_string()).or_default() += tokens;
            self.row.resident_tokens += tokens;
        }
    }

    fn finish(mut self, path: &str) -> ProjectRow {
        self.row.label = format::home_relative(Path::new(path));
        self.row.cache_read_share = ratio(self.cache_read, self.context);
        self.row.top_driver = self
            .resident
            .iter()
            .filter(|(_, tokens)| **tokens > 0)
            .max_by_key(|(_, tokens)| *tokens)
            .map(|(source, _)| label_for(source));
        self.row
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentWindows {
    pub five_hour: WindowUsage,
    pub seven_day: WindowUsage,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeakWindow {
    pub start_ms: u64,
    pub end_ms: u64,
    pub usage: WindowUsage,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSummary {
    pub as_of_ms: u64,
    pub overall: CurrentWindows,
    pub by_client: BTreeMap<Client, CurrentWindows>,
    pub peak_five_hour: Option<PeakWindow>,
}

fn subscription_windows(
    transcripts: &[(Unit, DaySummaries)],
    clients: &BTreeSet<Client>,
    since_ms: u64,
    now_ms: u64,
) -> WindowSummary {
    let five_hour = now_ms.saturating_sub(FIVE_HOURS_MS);
    let seven_day = now_ms.saturating_sub(WEEK_MS);
    let earliest = since_ms.min(seven_day);
    let buckets = (earliest / BUCKET_MS) as u32..=(now_ms / BUCKET_MS) as u32;
    let mut report = WindowSummary {
        as_of_ms: now_ms,
        by_client: clients
            .iter()
            .map(|client| (*client, CurrentWindows::default()))
            .collect(),
        ..Default::default()
    };
    let mut history: BTreeMap<u64, WindowUsage> = BTreeMap::new();
    for (unit, days) in transcripts {
        let client = report.by_client.entry(unit.client).or_default();
        for (_, day) in days {
            for (&bucket, samples) in day.buckets.range(buckets.clone()) {
                for (&offset, sample) in samples {
                    let ts = u64::from(bucket) * BUCKET_MS + u64::from(offset);
                    if ts > now_ms {
                        continue;
                    }
                    let usage = sample.usage();
                    if ts >= seven_day {
                        client.seven_day.add(&usage);
                        report.overall.seven_day.add(&usage);
                    }
                    if ts >= five_hour {
                        client.five_hour.add(&usage);
                        report.overall.five_hour.add(&usage);
                    }
                    if ts >= since_ms {
                        history.entry(ts).or_default().add(&usage);
                    }
                }
            }
        }
    }
    report.peak_five_hour = peak_window(history, since_ms);
    report
}

/// Maximize total tokens over a trailing 5-hour block, breaking ties by turns
/// and then by earliest end. A peak ends at a turn or at the end of the first
/// eligible 5-hour block if the history starts with a shorter burst.
fn peak_window(history: BTreeMap<u64, WindowUsage>, since_ms: u64) -> Option<PeakWindow> {
    let history: Vec<_> = history.into_iter().collect();
    let (mut left, mut tokens, mut turns) = (0, 0, 0);
    let mut best: Option<((u64, u64), std::ops::RangeInclusive<usize>)> = None;
    for (right, (ts, usage)) in history.iter().enumerate() {
        tokens += usage.total_tokens;
        turns += usage.turns;
        while ts - history[left].0 > FIVE_HOURS_MS {
            tokens -= history[left].1.total_tokens;
            turns -= history[left].1.turns;
            left += 1;
        }
        let score = (tokens, turns);
        if best.as_ref().is_none_or(|(peak, _)| score > *peak) {
            best = Some((score, left..=right));
        }
    }
    let (_, range) = best?;
    let end_ms = history[*range.end()]
        .0
        .max(since_ms.saturating_add(FIVE_HOURS_MS));
    let mut usage = WindowUsage::default();
    for (_, amount) in &history[range] {
        usage.add(amount);
    }
    Some(PeakWindow {
        start_ms: end_ms.saturating_sub(FIVE_HOURS_MS),
        end_ms,
        usage,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRow {
    pub client: Client,
    pub root: String,
    pub sessions: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub sessions: usize,
    /// Subagent contexts (their turns are included in every total).
    pub subagents: usize,
    pub turns: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub mean_context: u64,
    pub max_context: u64,
    pub cache_read_share: f64,
    /// List-price equivalent for models with a price table. Not what a subscription bills.
    pub list_price_usd: Option<f64>,
    pub unpriced_turns: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRow {
    pub model: String,
    #[serde(flatten)]
    pub tokens: Tokens,
    pub list_price_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientRow {
    pub client: Client,
    pub sessions: usize,
    pub turns: u64,
    pub mean_context: u64,
    pub cache_read_share: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Share {
    pub source: String,
    pub label: String,
    /// Token-turns resident in context.
    pub tokens: u64,
    pub share: f64,
    /// Tokens these results added, each counted once.
    pub produced: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellRow {
    pub category: String,
    pub label: String,
    pub calls: u64,
    /// Token-turns resident in context.
    pub tokens: u64,
    /// Share of all turn context.
    pub share: f64,
    /// Share of shell resident context.
    pub shell_share: f64,
    /// Tokens these commands added, each counted once.
    pub produced: u64,
    /// Top normalized command prefixes in this category (never paths or arguments).
    pub top_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CacheHealth {
    pub idle_misses: u64,
    pub idle_tokens: u64,
    pub breaks: u64,
    pub break_tokens: u64,
    pub compactions: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Waste {
    pub duplicate_reads: u64,
    pub duplicate_read_tokens: u64,
    pub images: u64,
    pub image_tokens: u64,
    pub lingering_images: u64,
    pub mean_linger_turns: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRow {
    pub server: String,
    pub calls: u64,
    pub sessions: u64,
    pub bursts: u64,
    pub resident_share: f64,
    pub response_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedServer {
    pub name: String,
    pub configured_in: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recommendation {
    pub id: &'static str,
    pub severity: Severity,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunStats {
    pub files: usize,
    pub cached: usize,
    pub parsed: usize,
    pub bytes_read: u64,
    pub malformed_lines: u64,
    pub elapsed_ms: u64,
}

pub struct Options {
    pub days: u32,
    pub clients: BTreeSet<Client>,
    pub now_ms: u64,
    pub use_cache: bool,
    pub cache_path: Option<PathBuf>,
    pub progress: bool,
}

/// Servers configured somewhere this report can see calls for, by normalized name.
pub type Configured = BTreeMap<String, (String, BTreeSet<String>)>;

pub fn analyze(sources: &Sources, opts: &Options, configured: &Configured) -> UsageReport {
    let started = std::time::Instant::now();
    let since_ms = opts.now_ms.saturating_sub(u64::from(opts.days) * DAY_MS);
    let discover_since = since_ms.min(opts.now_ms.saturating_sub(WEEK_MS));
    let mut cache = if opts.use_cache {
        load_cache(opts.cache_path.as_deref())
    } else {
        CacheFile::default()
    };
    cache.version = CACHE_VERSION;
    let mut todo = Vec::new();
    let mut done: Vec<(Unit, DaySummaries)> = Vec::new();
    let mut stats = RunStats::default();
    let mut notes = Vec::new();
    let mut sqlite_ids = BTreeMap::new();
    let mut cache_changed = false;
    if opts.clients.contains(&Client::Opencode) {
        let mcp_names = opencode_mcp_names(configured);
        for root in &sources.opencode {
            let path = root.join("opencode.db");
            if matches!(path.try_exists(), Ok(false)) {
                continue;
            }
            let key = path.to_string_lossy().into_owned();
            let old = cache.opencode.get(&key);
            let parsed = stats.parsed;
            match read_opencode_db(root, &path, discover_since, old, &mcp_names, &mut done, &mut stats) {
                Ok((ids, db_cache)) => {
                    cache_changed |= stats.parsed != parsed
                        || old.is_some_and(|old| old.sessions.len() != db_cache.sessions.len());
                    sqlite_ids.insert(root.clone(), ids);
                    cache.opencode.insert(key, db_cache);
                }
                Err(error) => notes.push(format!(
                    "Could not read the OpenCode database at {}: {error}. Legacy OpenCode JSON is still included where available.",
                    format::home_relative(&path)
                )),
            }
        }
    }
    let all = units(sources, &opts.clients, discover_since, &sqlite_ids);
    let sqlite_hits = done.len();
    for unit in all {
        let key = unit.path.to_string_lossy().into_owned();
        match cache.files.get(&key) {
            Some(e) if e.size == unit.size && e.mtime == unit.mtime_ms && e.files == unit.files => {
                done.push((unit, e.days.clone()));
            }
            _ => todo.push(unit),
        }
    }
    stats.cached += done.len() - sqlite_hits;
    stats.parsed += todo.len();
    stats.bytes_read += todo.iter().map(|u| u.size).sum::<u64>();
    let parsed = parse_all(todo, opts.progress);
    for (unit, summary) in &parsed {
        cache.files.insert(
            unit.path.to_string_lossy().into_owned(),
            CacheEntry {
                size: unit.size,
                mtime: unit.mtime_ms,
                files: unit.files,
                days: summary.clone(),
            },
        );
    }
    if opts.use_cache && (cache_changed || !parsed.is_empty()) {
        // Keep entries for a year so a wider --days stays fast; drop files that are gone.
        let keep = opts.now_ms.saturating_sub(366 * DAY_MS);
        cache
            .files
            .retain(|path, e| e.mtime >= keep && Path::new(path).exists());
        cache.opencode.retain(|path, db| {
            db.sessions.retain(|_, session| session.mtime >= keep);
            Path::new(path).exists()
        });
        save_cache(opts.cache_path.as_deref(), &cache);
    }
    done.extend(parsed);
    let audit = sources
        .audit
        .as_deref()
        .filter(|p| p.is_file())
        .map(|p| read_audit(p, since_ms));
    let windows = subscription_windows(&done, &opts.clients, since_ms, opts.now_ms);
    let in_range = done
        .into_iter()
        .filter(|(unit, _)| unit.mtime_ms >= since_ms)
        .map(|(unit, days)| {
            let summaries = days.into_iter().map(|(day, mut summary)| {
                summary.buckets.clear();
                (day, summary)
            });
            (unit, merge_days(summaries, since_ms))
        })
        .collect();
    let mut report = reduce(in_range, since_ms, audit.as_ref(), configured);
    report.days = opts.days;
    report.since_ms = since_ms;
    stats.files = stats.cached + stats.parsed;
    stats.malformed_lines = report.stats.malformed_lines;
    stats.elapsed_ms = started.elapsed().as_millis() as u64;
    report.stats = stats;
    report.notes.extend(notes);
    report.windows = windows;
    report
}

fn parse_all(todo: Vec<Unit>, progress: bool) -> Vec<(Unit, DaySummaries)> {
    if todo.is_empty() {
        return Vec::new();
    }
    let total = todo.len();
    let next = AtomicUsize::new(0);
    let finished = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 16)
        .min(total);
    // Biggest first, so one large active transcript doesn't finish last on its own.
    let mut todo = todo;
    todo.sort_by_key(|a| std::cmp::Reverse(a.size));
    let show = progress && total >= 20;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(unit) = todo.get(i) else { break };
                let summary = match unit.client {
                    Client::Claude => parse_claude(&unit.path),
                    Client::Codex => parse_codex(&unit.path),
                    Client::Opencode => parse_opencode(&unit.path),
                };
                results.lock().unwrap().push((unit.clone(), summary));
                let n = finished.fetch_add(1, Ordering::Relaxed) + 1;
                if show && (n.is_multiple_of(25) || n == total) {
                    eprint!("\r  reading transcripts {n}/{total}");
                }
            });
        }
    });
    if show {
        eprint!("\r\x1b[2K");
    }
    results.into_inner().unwrap()
}

fn label_for(source: &str) -> String {
    match source {
        "floor" => "Startup floor (system, tools, rules)".into(),
        "bash" => "Bash and shell output".into(),
        "read" => "Read: files".into(),
        "image" => "Read: screenshots and images".into(),
        "search" => "Search (Grep, Glob)".into(),
        "edit" => "Edits and patches".into(),
        "web" => "Web fetch and search".into(),
        "subagent" => "Subagent results".into(),
        "other" => "Other tools".into(),
        "conversation" => "Conversation and reasoning".into(),
        s => match s.strip_prefix("mcp:") {
            Some(server) => format!("MCP: {server}"),
            None => s.to_string(),
        },
    }
}

fn reduce(
    files: Vec<(Unit, FileSummary)>,
    since_ms: u64,
    audit: Option<&AuditStats>,
    configured: &Configured,
) -> UsageReport {
    let mut r = UsageReport::default();
    let mut models: BTreeMap<String, Tokens> = BTreeMap::new();
    let mut by_client: BTreeMap<Client, (usize, u64, u64, u64, u64)> = BTreeMap::new();
    let mut by_root: BTreeMap<(Client, PathBuf), usize> = BTreeMap::new();
    let mut resident: BTreeMap<String, u64> = BTreeMap::new();
    let mut produced: BTreeMap<String, u64> = BTreeMap::new();
    let mut shell_resident: BTreeMap<String, u64> = BTreeMap::new();
    let mut shell_produced: BTreeMap<String, u64> = BTreeMap::new();
    let mut shell_calls: BTreeMap<String, u64> = BTreeMap::new();
    let mut shell_cmds: BTreeMap<String, BTreeMap<String, (u64, u64)>> = BTreeMap::new();
    let mut floor = 0u64;
    let mut context = 0u64;
    let mut linger_turns = 0u64;
    let mut transcript_mcp: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    let mut projects = BTreeMap::<String, ProjectTotals>::new();
    for (unit, s) in files {
        r.stats.malformed_lines += s.malformed_lines;
        if s.turns == 0 && s.models.is_empty() {
            continue;
        }
        if s.last_ms != 0 && s.last_ms < since_ms {
            continue;
        }
        let session = usize::from(!s.subagent);
        if let Some(project) = &s.project {
            projects
                .entry(project.clone())
                .or_default()
                .add(unit.client, &s);
        }
        r.totals.sessions += session;
        r.totals.subagents += 1 - session;
        *by_root.entry((unit.client, unit.root.clone())).or_default() += session;
        let c = by_client.entry(unit.client).or_default();
        c.0 += session;
        c.1 += s.turns;
        c.2 += s.context_sum;
        for (model, t) in &s.models {
            models.entry(model.clone()).or_default().add(t);
            c.3 += t.cache_read;
            c.4 += t.context();
        }
        for (k, v) in &s.resident {
            if let Some(bucket) = k.strip_prefix("bash:") {
                *resident.entry("bash".into()).or_default() += v;
                *shell_resident.entry(bucket.to_string()).or_default() += v;
            } else {
                *resident.entry(k.clone()).or_default() += v;
            }
        }
        for (k, v) in &s.produced {
            if let Some(bucket) = k.strip_prefix("bash:") {
                *produced.entry("bash".into()).or_default() += v;
                *shell_produced.entry(bucket.to_string()).or_default() += v;
            } else {
                *produced.entry(k.clone()).or_default() += v;
            }
        }
        for (k, v) in &s.tool_calls {
            if let Some(bucket) = k.strip_prefix("bash:") {
                *shell_calls.entry(bucket.to_string()).or_default() += v;
            }
        }
        for (k, (calls, tok)) in &s.shell_commands {
            if let Some((bucket, cmd)) = k.split_once('\u{1f}') {
                let entry = shell_cmds
                    .entry(bucket.to_string())
                    .or_default()
                    .entry(cmd.to_string())
                    .or_default();
                entry.0 += calls;
                entry.1 += tok;
            }
        }
        floor += s.floor_sum;
        context += s.context_sum;
        r.totals.turns += s.turns;
        r.totals.max_context = r.totals.max_context.max(s.context_max);
        r.cache.idle_misses += s.misses_idle;
        r.cache.idle_tokens += s.misses_idle_tokens;
        r.cache.breaks += s.misses_break;
        r.cache.break_tokens += s.misses_break_tokens;
        r.cache.compactions += s.compactions;
        r.waste.duplicate_reads += s.dup_reads;
        r.waste.duplicate_read_tokens += s.dup_read_tokens;
        r.waste.images += s.images;
        r.waste.image_tokens += s.image_tokens;
        r.waste.lingering_images += s.images_lingering;
        linger_turns += s.image_linger_turns;
        for (server, calls) in &s.mcp_calls {
            let e = transcript_mcp.entry(server.clone()).or_default();
            e.0 += calls;
            e.1 += session as u64;
            if *calls >= BURST_CALLS {
                e.2 += 1;
            }
        }
    }
    r.projects = projects
        .into_iter()
        .map(|(path, totals)| totals.finish(&path))
        .collect();
    r.projects.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| {
                b.list_price_usd
                    .unwrap_or(0.0)
                    .total_cmp(&a.list_price_usd.unwrap_or(0.0))
            })
            .then_with(|| b.resident_tokens.cmp(&a.resident_tokens))
            .then_with(|| a.label.cmp(&b.label))
    });
    r.waste.mean_linger_turns = linger_turns
        .checked_div(r.waste.lingering_images)
        .unwrap_or(0);
    r.sources = by_root
        .into_iter()
        .map(|((client, root), sessions)| SourceRow {
            client,
            root: format::home_relative(&root),
            sessions,
        })
        .collect();
    // Totals and cost.
    let mut total_cost = 0.0;
    let mut priced = false;
    for (model, t) in &models {
        r.totals.input += t.input;
        r.totals.output += t.output;
        r.totals.cache_read += t.cache_read;
        r.totals.cache_write += t.cache_write_5m + t.cache_write_1h;
        let c = cost(model, t);
        match c {
            Some(c) => {
                total_cost += c;
                priced = true;
            }
            None => r.totals.unpriced_turns += t.turns,
        }
        r.models.push(ModelRow {
            model: model.clone(),
            tokens: t.clone(),
            list_price_usd: c,
        });
    }
    r.models
        .sort_by_key(|a| std::cmp::Reverse(a.tokens.context()));
    r.totals.list_price_usd = priced.then_some(total_cost);
    let all_input = r.totals.input + r.totals.cache_read + r.totals.cache_write;
    r.totals.cache_read_share = ratio(r.totals.cache_read, all_input);
    r.totals.mean_context = context.checked_div(r.totals.turns).unwrap_or(0);
    r.clients = by_client
        .into_iter()
        .map(|(client, (sessions, turns, ctx, read, all))| ClientRow {
            client,
            sessions,
            turns,
            mean_context: ctx.checked_div(turns).unwrap_or(0),
            cache_read_share: ratio(read, all),
        })
        .collect();
    // Residency shares.
    let attributed: u64 = floor + resident.values().sum::<u64>();
    let mut shares: Vec<Share> = resident
        .iter()
        .map(|(k, v)| Share {
            source: k.clone(),
            label: label_for(k),
            tokens: *v,
            share: ratio(*v, context),
            produced: produced.get(k).copied().unwrap_or(0),
        })
        .collect();
    shares.push(Share {
        source: "floor".into(),
        label: label_for("floor"),
        tokens: floor,
        share: ratio(floor, context),
        produced: 0,
    });
    let rest = context.saturating_sub(attributed);
    shares.push(Share {
        source: "conversation".into(),
        label: label_for("conversation"),
        tokens: rest,
        share: ratio(rest, context),
        produced: 0,
    });
    shares.retain(|s| s.tokens > 0);
    shares.sort_by_key(|a| std::cmp::Reverse(a.tokens));
    r.resident = shares;
    // Shell output breakdown.
    let bash_resident = resident.get("bash").copied().unwrap_or(0);
    let bash_produced = produced.get("bash").copied().unwrap_or(0);
    let mut shell_buckets: BTreeSet<String> = BTreeSet::new();
    shell_buckets.extend(shell_resident.keys().cloned());
    shell_buckets.extend(shell_produced.keys().cloned());
    shell_buckets.extend(shell_calls.keys().cloned());
    let mut shell_rows: Vec<ShellRow> = shell_buckets
        .into_iter()
        .map(|bucket| {
            let tokens = shell_resident.get(&bucket).copied().unwrap_or(0);
            let prod = shell_produced.get(&bucket).copied().unwrap_or(0);
            let calls = shell_calls.get(&bucket).copied().unwrap_or(0);
            let mut cmds: Vec<(String, u64, u64)> = shell_cmds
                .remove(&bucket)
                .unwrap_or_default()
                .into_iter()
                .map(|(cmd, (c, t))| (cmd, t, c))
                .collect();
            cmds.sort_by(|a, b| (b.1, b.2, &a.0).cmp(&(a.1, a.2, &b.0)));
            let top_commands = cmds.into_iter().take(4).map(|(c, _, _)| c).collect();
            let shell_share = if bash_resident > 0 {
                ratio(tokens, bash_resident)
            } else {
                ratio(prod, bash_produced)
            };
            ShellRow {
                label: shell_label(&bucket).into(),
                category: bucket,
                calls,
                tokens,
                share: ratio(tokens, context),
                shell_share,
                produced: prod,
                top_commands,
            }
        })
        .filter(|row| row.tokens > 0 || row.produced > 0 || row.calls > 0)
        .collect();
    shell_rows.sort_by(|a, b| {
        (b.tokens, b.produced, b.calls, &a.category).cmp(&(
            a.tokens,
            a.produced,
            a.calls,
            &b.category,
        ))
    });
    r.shell = shell_rows;
    // MCP servers: transcript calls plus Toolport's audit log.
    let mut mcp: BTreeMap<String, McpRow> = BTreeMap::new();
    for (server, (calls, sessions, bursts)) in &transcript_mcp {
        mcp.insert(
            server.clone(),
            McpRow {
                server: server.clone(),
                calls: *calls,
                sessions: *sessions,
                bursts: *bursts,
                resident_share: ratio(
                    resident.get(&format!("mcp:{server}")).copied().unwrap_or(0),
                    context,
                ),
                response_bytes: None,
            },
        );
    }
    if let Some(a) = audit {
        for (server, calls) in &a.calls {
            let row = mcp.entry(server.clone()).or_insert_with(|| McpRow {
                server: server.clone(),
                calls: 0,
                sessions: 0,
                bursts: 0,
                resident_share: 0.0,
                response_bytes: None,
            });
            // Gateway calls appear in both; the larger count is the better one.
            row.calls = row.calls.max(*calls);
            row.sessions = row
                .sessions
                .max(a.sessions.get(server).map(|s| s.len() as u64).unwrap_or(0));
            row.bursts = row.bursts.max(a.bursts.get(server).copied().unwrap_or(0));
            row.response_bytes = a.response_bytes.get(server).copied();
        }
    }
    let mut mcp: Vec<McpRow> = mcp.into_values().collect();
    mcp.sort_by_key(|a| std::cmp::Reverse(a.calls));
    // Unused: configured where calls are visible, with sessions in the window, and no calls.
    if r.totals.sessions > 0 {
        let used: BTreeSet<&str> = mcp.iter().map(|m| m.server.as_str()).collect();
        r.unused_servers = configured
            .iter()
            .filter(|(norm, _)| !used.contains(norm.as_str()) && norm.as_str() != "toolport")
            .map(|(_, (name, clients))| UnusedServer {
                name: name.clone(),
                configured_in: clients.iter().cloned().collect(),
            })
            .collect();
    }
    r.mcp = mcp;
    r.recommendations = recommendations(&r);
    r
}

fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        a as f64 / b as f64
    }
}

fn recommendations(r: &UsageReport) -> Vec<Recommendation> {
    let mut out = Vec::new();
    let share = |source: &str| {
        r.resident
            .iter()
            .find(|s| s.source == source)
            .map(|s| s.share)
            .unwrap_or(0.0)
    };
    let bash = share("bash");
    if bash >= 0.15 {
        let top = r.shell.first().filter(|s| s.shell_share >= 0.35);
        let (title, detail) = match top {
            Some(s) => {
                let title = format!(
                    "Shell output holds {} of resident context ({} from {})",
                    format::percent(bash),
                    format::percent(s.shell_share),
                    s.label.to_lowercase()
                );
                let detail = match s.category.as_str() {
                    "read" => "Prefer built-in Read and Grep over shell cat/sed/grep, or pipe long output through head; rtk (github.com/rtk-ai/rtk) also compacts common command output.",
                    "git" => "Pass --stat or --name-only to git diff/log and --jq to gh commands so full patches and JSON blobs stay out of context; rtk (github.com/rtk-ai/rtk) also compacts git output.",
                    "test" | "build" => "Filter test and build output to failures only (tail, --quiet, or rtk at github.com/rtk-ai/rtk) so passing logs stay out of context.",
                    "script" => "Keep script stdout bounded with head, summary counts, or jq filters so large dumps stay out of context; rtk (github.com/rtk-ai/rtk) also compacts common command output.",
                    _ => "Trim it where it starts: rtk (github.com/rtk-ai/rtk) compacts common command output, and asking agents to pipe long output through head or a grep keeps logs out of context.",
                };
                (title, detail.into())
            }
            None => (
                format!("Shell output holds {} of resident context", format::percent(bash)),
                "Trim it where it starts: rtk (github.com/rtk-ai/rtk) compacts common command output, and asking agents to pipe long output through head or a grep keeps logs out of context.".into(),
            ),
        };
        out.push(Recommendation {
            id: "bash-output",
            severity: Severity::Warn,
            title,
            detail,
        });
    }
    if r.waste.lingering_images > 0 {
        out.push(Recommendation {
            id: "lingering-screenshots",
            severity: Severity::Warn,
            title: format!(
                "{} stayed in context for {} turns on average",
                format::plural(r.waste.lingering_images as usize, "screenshot", "screenshots"),
                r.waste.mean_linger_turns
            ),
            detail: "Start a fresh session after a visual check, or save screenshots to disk and Read only the one that matters.".into(),
        });
    }
    if r.cache.breaks > 0 {
        out.push(Recommendation {
            id: "cache-breaks",
            severity: Severity::Warn,
            title: format!(
                "{} rebuilt the cache mid-session ({} tokens rewritten)",
                format::plural(r.cache.breaks as usize, "turn", "turns"),
                format::compact(r.cache.break_tokens)
            ),
            detail: "Something changed the prompt prefix while the cache was still warm: a model or effort switch, a changing MCP tool list, or an edited rules file. Toolport's gateway keeps the tool list stable; run 'toolport scan' to check what each agent loads.".into(),
        });
    }
    if r.cache.idle_misses > 0 {
        out.push(Recommendation {
            id: "idle-expiry",
            severity: Severity::Info,
            title: format!(
                "{} resumed after the cache expired ({} tokens rewritten)",
                format::plural(r.cache.idle_misses as usize, "session", "sessions"),
                format::compact(r.cache.idle_tokens)
            ),
            detail: "Expected after a long pause. A fresh session with a short summary is cheaper than resuming a very large one.".into(),
        });
    }
    // Claude Code answers a repeat read of an unchanged file with a short stub, so the
    // count alone overstates it; suggest a rule only when the repeats cost real context.
    if r.waste.duplicate_reads > 0 && r.waste.duplicate_read_tokens >= 250_000 {
        out.push(Recommendation {
            id: "duplicate-reads",
            severity: Severity::Info,
            title: format!(
                "{} of unchanged files ({} tokens)",
                format::plural(r.waste.duplicate_reads as usize, "repeat read", "repeat reads"),
                format::compact(r.waste.duplicate_read_tokens)
            ),
            detail: "The same file and range was read again with no edit in between. A rules line like 'reuse earlier reads unless the file changed' helps.".into(),
        });
    }
    for m in r.mcp.iter().filter(|m| m.bursts > 0).take(3) {
        out.push(Recommendation {
            id: "code-mode",
            severity: Severity::Info,
            title: format!(
                "{} had {} of {}+ calls in one session",
                m.server,
                format::plural(m.bursts as usize, "burst", "bursts"),
                BURST_CALLS
            ),
            detail: "A Code Mode candidate: set TOOLPORT_DISCOVERY=code-mode (or clientDiscovery = \"code-mode\") so one script runs those calls and only the result enters context.".into(),
        });
    }
    if !r.unused_servers.is_empty() {
        out.push(Recommendation {
            id: "unused-servers",
            severity: Severity::Info,
            title: format!(
                "{} had no calls in {} days",
                format::plural(r.unused_servers.len(), "MCP server", "MCP servers"),
                r.days.max(1)
            ),
            detail: "Their tool definitions still load every session. Disable or remove them; 'toolport scan' shows where each one is configured.".into(),
        });
    }
    if let Some(top) = r.startup.first() {
        if top.total_tokens > 8_000 {
            out.push(Recommendation {
                id: "startup-tax",
                severity: Severity::Info,
                title: format!(
                    "{} loads {} tokens of rules and skill listings before the first prompt",
                    top.agent_name,
                    format::thousands(top.total_tokens)
                ),
                detail: "Every turn pays for them. Move rarely needed rules into skills, and turn off skills an agent never uses.".into(),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

pub fn render(r: &UsageReport, style: &Style) -> String {
    render_with_details(r, style, false, false)
}

fn render_with_details(r: &UsageReport, style: &Style, by_project: bool, windows: bool) -> String {
    let mut out = String::new();
    let clients: Vec<String> = r
        .clients
        .iter()
        .map(|c| c.client.label().to_string())
        .collect();
    out.push_str(&format!(
        "{} {}\n",
        style.bold("toolport usage"),
        style.dim(&format!(
            "· last {} days · {}",
            r.days,
            if clients.is_empty() {
                "no transcripts".to_string()
            } else {
                clients.join(", ")
            }
        ))
    ));
    if r.totals.sessions == 0 && r.totals.subagents == 0 {
        out.push_str(&format!(
            "\n  {} No agent sessions found in the last {} days.\n",
            style.mark(Severity::Info),
            r.days
        ));
        out.push_str(&format!(
            "  {}\n",
            style.dim("Looked for Claude Code (~/.claude*/projects), Codex (~/.codex/sessions) and OpenCode storage.")
        ));
        for note in &r.notes {
            out.push_str(&format!(
                "  {} {}\n",
                style.mark(Severity::Info),
                style.dim(note)
            ));
        }
        render_windows(&mut out, r, style, windows);
        return out;
    }
    let t = &r.totals;
    let cost = match t.list_price_usd {
        Some(c) => format!("{} list-price equivalent", style.bold(&format::money(c))),
        None => style.dim("no list prices for these models"),
    };
    out.push_str(&format!(
        "\n  {}  {}  {}  {}\n",
        stat(style, &format::thousands(t.sessions as u64), "sessions"),
        stat(style, &format::compact(t.turns), "model turns"),
        stat(style, &format::compact(t.mean_context), "mean context/turn"),
        stat(
            style,
            &format::percent(t.cache_read_share),
            "of input from cache"
        ),
    ));
    out.push_str(&format!("  {cost}"));
    if t.unpriced_turns > 0 && t.list_price_usd.is_some() {
        out.push_str(&style.dim(&format!(
            "  ({} turns on models without a price table are not included)",
            format::compact(t.unpriced_turns)
        )));
    }
    out.push('\n');

    render_projects(&mut out, r, style, by_project);
    render_windows(&mut out, r, style, windows);

    // Per-model table.
    out.push_str(&style.heading("Models"));
    let rows: Vec<Vec<String>> = r
        .models
        .iter()
        .take(6)
        .map(|m| {
            vec![
                m.model.clone(),
                format!("{} turns", format::compact(m.tokens.turns)),
                format!("in {}", format::compact(m.tokens.input)),
                format!("cache {}", format::compact(m.tokens.cache_read)),
                format!(
                    "write {}",
                    format::compact(m.tokens.cache_write_5m + m.tokens.cache_write_1h)
                ),
                format!("out {}", format::compact(m.tokens.output)),
                m.list_price_usd
                    .map(format::money)
                    .unwrap_or_else(|| style.dim("n/a")),
            ]
        })
        .collect();
    out.push_str(&format::table(
        &rows,
        &[
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
        ],
        2,
    ));

    // Resident context.
    out.push_str(&style.heading(&format!(
        "What stays in context  {}",
        style.dim("share of every turn's input, by source")
    )));
    let max = r
        .resident
        .iter()
        .map(|s| s.share)
        .fold(0.0, f64::max)
        .max(0.0001);
    let rows: Vec<Vec<String>> = r
        .resident
        .iter()
        .take(12)
        .map(|s| {
            let colorize = |text: &str| match s.source.as_str() {
                "floor" => style.magenta(text),
                "conversation" => style.dim(text),
                src if src.starts_with("mcp:") => style.yellow(text),
                "image" => style.red(text),
                _ => style.cyan(text),
            };
            vec![
                format::truncate(&s.label, 38),
                colorize(&style.bar(s.share / max, 24)),
                format::percent(s.share),
                style.dim(&if s.produced > 0 {
                    format!("{} added", format::compact(s.produced))
                } else {
                    String::new()
                }),
            ]
        })
        .collect();
    out.push_str(&format::table(
        &rows,
        &[Align::Left, Align::Left, Align::Right, Align::Right],
        2,
    ));

    // Shell output breakdown.
    let shell_rows: Vec<&ShellRow> = r
        .shell
        .iter()
        .filter(|s| s.tokens > 0 || s.produced > 0 || s.calls > 0)
        .collect();
    if !shell_rows.is_empty() {
        let bash_row = r.resident.iter().find(|s| s.source == "bash");
        let subtitle = match bash_row {
            Some(b) if b.tokens > 0 => {
                format!(
                    "where the {} bash residency came from",
                    format::percent(b.share)
                )
            }
            _ => "by tokens added".into(),
        };
        out.push_str(&style.heading(&format!("Shell output  {}", style.dim(&subtitle))));
        let smax = shell_rows
            .iter()
            .map(|s| s.shell_share)
            .fold(0.0, f64::max)
            .max(0.0001);
        let rows: Vec<Vec<String>> = shell_rows
            .iter()
            .map(|s| {
                let colorize = |text: &str| match s.category.as_str() {
                    "read" => style.cyan(text),
                    "git" => style.yellow(text),
                    "test" | "build" => style.magenta(text),
                    "script" => style.green(text),
                    _ => style.dim(text),
                };
                let cmds = s
                    .top_commands
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                vec![
                    format::truncate(&s.label, 26),
                    colorize(&style.bar(s.shell_share / smax, 20)),
                    format::percent(s.shell_share),
                    style.dim(&format!("{} added", format::compact(s.produced))),
                    style.dim(&format!("{} calls", format::thousands(s.calls))),
                    style.dim(&cmds),
                ]
            })
            .collect();
        out.push_str(&format::table(
            &rows,
            &[
                Align::Left,
                Align::Left,
                Align::Right,
                Align::Right,
                Align::Right,
                Align::Left,
            ],
            2,
        ));
    }

    // Startup tax.
    if !r.startup.is_empty() {
        out.push_str(&style.heading(&format!(
            "Turn-0 startup tax  {}",
            style.dim("rules and skill listings loaded before the first prompt")
        )));
        let rows: Vec<Vec<String>> = r
            .startup
            .iter()
            .take(6)
            .map(|b| {
                vec![
                    b.agent_name.clone(),
                    format!("{} tok", format::thousands(b.total_tokens)),
                    style.dim(&format!(
                        "rules {} in {} · skills {} in {}",
                        format::compact(b.rules_tokens),
                        format::plural(b.rules_files.len(), "file", "files"),
                        format::compact(b.skills_tokens),
                        b.skills_loaded
                    )),
                ]
            })
            .collect();
        out.push_str(&format::table(
            &rows,
            &[Align::Left, Align::Right, Align::Left],
            2,
        ));
    }

    // Cache health.
    out.push_str(&style.heading("Cache health"));
    let c = &r.cache;
    let healthy = c.breaks == 0;
    out.push_str(&format!(
        "  {} {} from cache · {} mid-session {} · {} idle {} · {}\n",
        style.mark(if healthy {
            Severity::Ok
        } else {
            Severity::Warn
        }),
        format::percent(r.totals.cache_read_share),
        if c.breaks > 0 {
            style.yellow(&format::thousands(c.breaks))
        } else {
            c.breaks.to_string()
        },
        if c.breaks == 1 { "break" } else { "breaks" },
        format::thousands(c.idle_misses),
        if c.idle_misses == 1 {
            "expiry"
        } else {
            "expiries"
        },
        format::plural(c.compactions as usize, "compaction", "compactions"),
    ));
    let w = &r.waste;
    if w.images > 0 || w.duplicate_reads > 0 {
        out.push_str(&format!(
            "  {} {} ({} tokens) · {} lingering · {} repeat reads ({} tokens)\n",
            style.mark(Severity::Info),
            format::plural(w.images as usize, "image", "images"),
            format::compact(w.image_tokens),
            format::thousands(w.lingering_images),
            format::thousands(w.duplicate_reads),
            format::compact(w.duplicate_read_tokens),
        ));
    }

    // MCP.
    if !r.mcp.is_empty() || !r.unused_servers.is_empty() {
        out.push_str(&style.heading("MCP servers"));
        let rows: Vec<Vec<String>> = r
            .mcp
            .iter()
            .take(10)
            .map(|m| {
                vec![
                    m.server.clone(),
                    format!("{} calls", format::thousands(m.calls)),
                    format::plural(m.sessions as usize, "session", "sessions"),
                    if m.bursts > 0 {
                        style.yellow(&format::plural(m.bursts as usize, "burst", "bursts"))
                    } else {
                        style.dim("no bursts")
                    },
                    style.dim(&format!("{} of context", format::percent(m.resident_share))),
                ]
            })
            .collect();
        out.push_str(&format::table(
            &rows,
            &[
                Align::Left,
                Align::Right,
                Align::Right,
                Align::Left,
                Align::Left,
            ],
            2,
        ));
        if !r.unused_servers.is_empty() {
            let names: Vec<&str> = r.unused_servers.iter().map(|u| u.name.as_str()).collect();
            out.push_str(&format!(
                "  {} unused: {}\n",
                style.mark(Severity::Warn),
                format::truncate(&names.join(", "), 90)
            ));
        }
    }

    // Recommendations.
    if !r.recommendations.is_empty() {
        out.push_str(&style.heading("Recommendations"));
        for rec in &r.recommendations {
            out.push_str(&format!(
                "  {} {}\n    {}\n",
                style.mark(rec.severity),
                style.bold(&rec.title),
                style.dim(&rec.detail)
            ));
        }
    }
    for note in &r.notes {
        out.push_str(&format!(
            "\n  {} {}\n",
            style.mark(Severity::Info),
            style.dim(note)
        ));
    }
    out.push_str(&format!(
        "\n{}\n",
        style.dim(&format!(
            "{} transcripts ({} cached, {} read, {}) in {} ms · estimates: text at ~4 chars/token, cost at list price",
            format::thousands(r.stats.files as u64),
            format::thousands(r.stats.cached as u64),
            format::thousands(r.stats.parsed as u64),
            format::bytes(r.stats.bytes_read),
            format::thousands(r.stats.elapsed_ms)
        ))
    ));
    out
}

fn render_projects(out: &mut String, report: &UsageReport, style: &Style, full: bool) {
    if report.projects.is_empty() {
        return;
    }
    let limit = if full { report.projects.len() } else { 8 };
    out.push_str(&style.heading("Projects"));
    let mut columns = vec![
        "Project",
        "Clients",
        "Sessions",
        "Turns",
        "Tokens",
        "List price",
    ];
    let mut align = vec![
        Align::Left,
        Align::Left,
        Align::Right,
        Align::Right,
        Align::Right,
        Align::Right,
    ];
    if full {
        columns.extend(["Cache hit", "Top resident driver"]);
        align.extend([Align::Right, Align::Left]);
    }
    let mut rows = vec![columns.into_iter().map(str::to_string).collect()];
    for project in report.projects.iter().take(limit) {
        let path: String = project
            .label
            .chars()
            .map(|c| if c.is_control() { '�' } else { c })
            .collect();
        let mut row = vec![
            path,
            project
                .clients
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(", "),
            format::thousands(project.sessions as u64),
            format::compact(project.turns),
            format::compact(project.tokens),
            display_cost(project.list_price_usd),
        ];
        if full {
            row.push(format::percent(project.cache_read_share));
            row.push(project.top_driver.as_deref().unwrap_or("n/a").into());
        }
        rows.push(row);
    }
    out.push_str(&format::table(&rows, &align, 2));
    if report.projects.len() > limit {
        out.push_str(&format!(
            "  {}\n",
            style.dim("Use --by-project to show all projects.")
        ));
    }
}

fn display_cost(price: Option<f64>) -> String {
    price.map(format::money).unwrap_or_else(|| "n/a".into())
}

fn window_label(ts: u64) -> String {
    let (year, month, day) = crate::usage_report::civil_from_days((ts / DAY_MS) as i64);
    let hour = ts / 3_600_000 % 24;
    let minute = ts / 60_000 % 60;
    let second = ts / 1000 % 60;
    format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{:03} UTC",
        ts % 1000
    )
}

fn render_windows(out: &mut String, report: &UsageReport, style: &Style, full: bool) {
    let windows = &report.windows;
    out.push_str(&style.heading("Subscription windows"));
    out.push_str(&format!(
        "  {}\n",
        style.dim("Rolling usage from local transcripts. Cost uses available list prices.")
    ));
    let mut rows = vec![vec![
        "Period".into(),
        "Turns".into(),
        "Tokens".into(),
        "Uncached input + output".into(),
        "List price".into(),
    ]];
    let mut push = |label, usage: &WindowUsage| {
        rows.push(vec![
            label,
            format::compact(usage.turns),
            format::compact(usage.total_tokens),
            format::compact(usage.uncached_tokens),
            display_cost(usage.list_price_usd),
        ]);
    };
    push("Last 5 hours".into(), &windows.overall.five_hour);
    push("Last 7 days".into(), &windows.overall.seven_day);
    if full {
        for (client, usage) in &windows.by_client {
            push(format!("{} · 5 hours", client.label()), &usage.five_hour);
            push(format!("{} · 7 days", client.label()), &usage.seven_day);
        }
        if let Some(peak) = &windows.peak_five_hour {
            push("Peak 5 hours".into(), &peak.usage);
        }
    }
    out.push_str(&format::table(
        &rows,
        &[
            Align::Left,
            Align::Right,
            Align::Right,
            Align::Right,
            Align::Right,
        ],
        2,
    ));
    if full {
        if let Some(peak) = &windows.peak_five_hour {
            out.push_str(&format!(
                "  Peak in last {} days · {} to {}\n",
                report.days,
                window_label(peak.start_ms),
                window_label(peak.end_ms)
            ));
        } else {
            out.push_str(&format!(
                "  No timestamped usage in the last {} days.\n",
                report.days
            ));
        }
    }
}

fn stat(style: &Style, value: &str, label: &str) -> String {
    format!("{} {}", style.bold(value), style.dim(label))
}

pub fn parse_clients(value: Option<&str>) -> Result<BTreeSet<Client>, CliError> {
    let all: BTreeSet<Client> = [Client::Claude, Client::Codex, Client::Opencode].into();
    match value.unwrap_or("all") {
        "all" => Ok(all),
        "claude" | "claude-code" => Ok([Client::Claude].into()),
        "codex" => Ok([Client::Codex].into()),
        "opencode" => Ok([Client::Opencode].into()),
        other => Err(CliError::new(format!("unknown client '{other}'"))
            .hint("use claude, codex, opencode or all")),
    }
}

/// Servers configured in Toolport and in the agents `--client` selected, whose calls this
/// report can see.
pub fn configured_servers(
    snapshot: &super::scan::Snapshot,
    clients: &BTreeSet<Client>,
) -> Configured {
    let mut out: Configured = BTreeMap::new();
    if let Ok(registry) = crate::registry::load() {
        for s in registry.servers.iter().filter(|s| s.enabled) {
            if crate::clients::is_gateway_server(s) {
                continue;
            }
            out.entry(normalize_server(&s.name))
                .or_insert_with(|| (s.name.clone(), BTreeSet::new()))
                .1
                .insert("Toolport".into());
        }
    }
    add_client_servers(&mut out, snapshot.present(), clients);
    out
}

/// The servers each selected agent configures. Another agent's servers are not unused just
/// because this report doesn't read that agent's transcripts.
fn add_client_servers<'a>(
    out: &mut Configured,
    detected: impl Iterator<Item = &'a crate::clients::DetectedClient>,
    clients: &BTreeSet<Client>,
) {
    for client in detected {
        let kind = match client.id.split('@').next().unwrap_or(&client.id) {
            "claude-code" => Client::Claude,
            "codex" => Client::Codex,
            "opencode" => Client::Opencode,
            _ => continue,
        };
        if !clients.contains(&kind) {
            continue;
        }
        for s in &client.servers {
            if crate::clients::detected_is_gateway(s) {
                continue;
            }
            out.entry(normalize_server(&s.name))
                .or_insert_with(|| (s.name.clone(), BTreeSet::new()))
                .1
                .insert(super::scan::display_name(client));
        }
    }
}

pub fn build(ctx: &Ctx, days: u32, clients: BTreeSet<Client>, use_cache: bool) -> UsageReport {
    let project = ctx.project_str();
    let snapshot = super::scan::Snapshot::read(project.as_deref());
    let sources = Sources::discover(&snapshot.clients);
    let configured = configured_servers(&snapshot, &clients);
    let opts = Options {
        days,
        clients,
        now_ms: super::now_ms(),
        use_cache,
        cache_path: cache_path(),
        progress: !ctx.json && std::io::IsTerminal::is_terminal(&std::io::stderr()),
    };
    let mut report = analyze(&sources, &opts, &configured);
    if let Some(inv) = &snapshot.inventory {
        report.startup = super::scan::budget(inv);
        report.recommendations = recommendations(&report);
    }
    report
}

fn render_for_args(report: &UsageReport, style: &Style, args: &Args) -> String {
    let by_project = args.has("by-project");
    let windows = args.has("windows");
    if by_project || windows {
        render_with_details(report, style, by_project, windows)
    } else {
        render(report, style)
    }
}

pub fn command(ctx: &Ctx, args: &Args) -> Result<i32, CliError> {
    let days = args.number("days", 30, 3650)?;
    let clients = parse_clients(args.value("client"))?;
    let report = build(ctx, days, clients, !args.has("no-cache"));
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        super::out(&render_for_args(&report, &ctx.style, args));
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_timestamps() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00Z"), 0);
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.5Z"), 1500);
        assert_eq!(parse_iso_ms("2026-11-24T00:00:00.000Z"), 1_795_478_400_000);
        assert_eq!(
            parse_iso_ms("2026-11-24T01:00:00+01:00"),
            parse_iso_ms("2026-11-24T00:00:00Z")
        );
        assert_eq!(parse_iso_ms("garbage"), 0);
    }

    #[test]
    fn png_and_gif_dimensions_size_images() {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&1500u32.to_be_bytes());
        png.extend_from_slice(&750u32.to_be_bytes());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        assert_eq!(image_tokens(&b64), 1500);
        let gif = [b'G', b'I', b'F', b'8', b'9', b'a', 100, 0, 75, 0];
        let b64 = base64::engine::general_purpose::STANDARD.encode(gif);
        assert_eq!(image_tokens(&b64), 10);
        assert_eq!(image_tokens("not-base64!"), 1200);
        assert_eq!(image_tokens("a🦀"), 1200);
    }

    #[test]
    fn server_names_normalize_like_tool_names() {
        assert_eq!(mcp_server_of("mcp__t3-code__send"), Some("t3_code".into()));
        assert_eq!(mcp_server_of("mcp__GitHub__x"), Some("github".into()));
        assert_eq!(mcp_server_of("Bash"), None);
        assert_eq!(normalize_server("My Server.v2"), "my_server_v2");
    }

    #[test]
    fn prices_cover_current_claude_models_only() {
        assert_eq!(price("claude-opus-5-6"), Some((4.0, 20.0, 0.20)));
        assert_eq!(price("claude-opus-5-5"), Some((4.0, 20.0, 0.20)));
        assert_eq!(price("claude-opus-5"), Some((5.0, 25.0, 0.50)));
        assert_eq!(price("claude-sonnet-5-6"), Some((2.0, 10.0, 0.10)));
        assert_eq!(price("claude-fable-5-1"), Some((10.0, 50.0, 0.25)));
        assert_eq!(price("claude-mythos-5-1"), Some((10.0, 50.0, 0.25)));
        assert_eq!(price("claude-opus-4-1-20250805"), Some((15.0, 75.0, 1.5)));
        assert_eq!(price("claude-sonnet-4-6"), Some((3.0, 15.0, 0.3)));
        assert_eq!(price("gpt-6.1-sol"), None);
        let t = Tokens {
            turns: 1,
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
        };
        let c = cost("claude-opus-5-5", &t).unwrap();
        assert!((c - (4.0 + 20.0 + 0.2 + 5.0 + 8.0)).abs() < 1e-9, "{c}");
    }

    #[test]
    fn residency_and_cache_misses() {
        let mut s = FileSummary::default();
        let mut st = Stream::default();
        st.turn(&mut s, 1_000, 30_000, 0, 30_000, false);
        st.result(&mut s, "bash", 5_000);
        st.turn(&mut s, 2_000, 36_000, 30_000, 6_000, false);
        st.turn(&mut s, 3_000, 37_000, 36_000, 1_000, false);
        // Unexplained break: cache dropped within the TTL.
        st.turn(&mut s, 4_000, 38_000, 0, 38_000, false);
        // Idle expiry: two hours later.
        st.turn(&mut s, 4_000 + 7_200_000, 39_000, 0, 39_000, false);
        // Compaction ends the bash residency.
        st.turn(&mut s, 4_100 + 7_200_000, 8_000, 0, 8_000, false);
        st.finish(&mut s);
        assert_eq!(s.turns, 6);
        assert_eq!(s.resident["bash"], 5_000 * 4);
        assert_eq!(s.misses_break, 1);
        assert_eq!(s.misses_idle, 1);
        assert_eq!(s.compactions, 1);
        assert_eq!(s.floor, 30_000);
        assert!(s.floor_sum <= s.context_sum);
    }

    /// A fresh directory for one test's fixture files, outside any real data directory.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("toolport-usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_lines(path: &Path, lines: &[serde_json::Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(path, text.join("\n") + "\n").unwrap();
    }

    fn options(clients: BTreeSet<Client>, cache_path: Option<PathBuf>) -> Options {
        Options {
            days: 30,
            clients,
            now_ms: crate::cli::now_ms(),
            use_cache: cache_path.is_some(),
            cache_path,
            progress: false,
        }
    }

    fn opencode_fixture(root: &Path) -> Connection {
        let db = Connection::open(root.join("opencode.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL, name TEXT);
             CREATE TABLE session (
                 id TEXT PRIMARY KEY, project_id TEXT, directory TEXT NOT NULL,
                 parent_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL
             );
             CREATE TABLE message (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL,
                 time_updated INTEGER NOT NULL, data TEXT NOT NULL
             );
             CREATE INDEX message_session_time_idx ON message (session_id, time_created, id);
             CREATE TABLE part (
                 id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                 time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL
             );
             CREATE INDEX part_message_idx ON part (message_id, id);
             CREATE INDEX part_session_idx ON part (session_id);",
        )
        .unwrap();
        db
    }

    fn opencode_model(input: u64) -> serde_json::Value {
        serde_json::json!({
            "role": "assistant", "providerID": "anthropic", "modelID": "claude-sonnet-4-6",
            "tokens": {"input": input, "output": 10, "reasoning": 2, "cache": {"read": 3, "write": 4}}
        })
    }

    #[test]
    fn opencode_wal_sessions_cache_and_tool_residency() {
        let root = scratch("opencode-wal");
        let db = opencode_fixture(&root);
        let mut opts = options(
            BTreeSet::from([Client::Opencode]),
            Some(root.join("cache.json")),
        );
        opts.now_ms = parse_iso_ms("2026-11-24T12:00:00Z");
        let now = opts.now_ms;
        let ts = now - 60_000;
        let checkout = root.join("repo");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        let repo = checkout.to_str().unwrap();
        db.execute("INSERT INTO project VALUES ('p', ?1, 'Name')", [repo])
            .unwrap();
        db.execute(
            "INSERT INTO session VALUES ('parent', 'p', '/ignored', NULL, ?1, ?1),
                                        ('side', 'p', '/ignored', 'parent', ?1, ?1)",
            [ts as i64],
        )
        .unwrap();
        for (id, session, offset, input) in [
            ("a", "parent", 0, 100),
            ("b", "parent", 1000, 300),
            ("c", "side", 0, 200),
        ] {
            db.execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
                rusqlite::params![
                    id,
                    session,
                    (ts + offset) as i64,
                    opencode_model(input).to_string()
                ],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO message VALUES ('bad', 'parent', ?1, ?1, 'broken JSON')",
            [(ts + 2000) as i64],
        )
        .unwrap();
        let mut user_message = opencode_model(9999);
        user_message["role"] = "user".into();
        db.execute(
            "INSERT INTO message VALUES ('user', 'parent', ?1, ?1, ?2)",
            rusqlite::params![(ts + 3000) as i64, user_message.to_string()],
        )
        .unwrap();
        for (i, tool) in [
            "bash",
            "read",
            "grep",
            "apply_patch",
            "webfetch",
            "my_server_inspect",
            "plugin_fn",
        ]
        .into_iter()
        .enumerate()
        {
            let part = serde_json::json!({
                "type":"tool", "tool":tool,
                "state":{"input":{"command":"git status --short private-argument"},
                         "output":"private-result".repeat(if tool == "bash" { 40 } else { 1 })}
            });
            db.execute(
                "INSERT INTO part VALUES (?1, 'a', 'parent', ?2, ?2, ?3)",
                rusqlite::params![format!("p{i}"), ts as i64, part.to_string()],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO part VALUES ('bad', 'a', 'parent', ?1, ?1, '{bad')",
            [ts as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO part VALUES ('text', 'a', 'parent', ?1, ?1, ?2)",
            rusqlite::params![ts as i64, r#"{"type":"text","tool":"mcp__fake__call"}"#],
        )
        .unwrap();
        // A duplicate legacy session must be skipped. Legacy-only sessions still contribute.
        for (name, input) in [("parent", 9000), ("legacy", 50)] {
            let mut message = opencode_model(input);
            message["time"] = serde_json::json!({"created": ts});
            write_lines(
                &root.join(format!("storage/message/{name}/message.json")),
                &[message],
            );
        }
        let configured = Configured::from([
            (
                "my_server".into(),
                ("my_server".into(), BTreeSet::from(["OpenCode".into()])),
            ),
            (
                "plugin".into(),
                ("plugin".into(), BTreeSet::from(["Codex".into()])),
            ),
        ]);
        let sources = Sources {
            opencode: vec![root.clone()],
            ..Default::default()
        };
        assert!(root.join("opencode.db-wal").is_file());
        let reader = open_opencode_db(&root.join("opencode.db")).unwrap();
        assert!(reader.is_readonly("main").unwrap());
        let timeout: i64 = reader
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 2000);
        drop(reader);
        {
            // A concurrent uncommitted writer must not hide the committed snapshot.
            db.execute_batch(
                "BEGIN IMMEDIATE; UPDATE message SET data = 'uncommitted' WHERE id = 'a'",
            )
            .unwrap();
            let report = analyze(&sources, &opts, &configured);
            assert!(report.notes.is_empty());
            assert_eq!((report.totals.sessions, report.totals.subagents), (2, 1));
            assert_eq!((report.totals.input, report.totals.output), (650, 48));
            assert_eq!(report.windows.overall.five_hour.total_tokens, 726);
            assert_eq!(report.stats.malformed_lines, 2);
            assert_eq!((report.stats.parsed, report.stats.cached), (3, 0));
            assert_eq!(report.projects[0].sessions, 1);
            assert_eq!(report.projects[0].turns, 3);
            assert_eq!(
                report.projects[0].top_driver.as_deref(),
                Some("Bash and shell output")
            );
            assert_eq!(report.shell[0].category, "git");
            assert_eq!(report.shell[0].top_commands, ["git status"]);
            assert_eq!(report.mcp.len(), 1);
            assert_eq!(report.mcp[0].server, "my_server");
            assert!(report.mcp[0].resident_share > 0.0);
            for category in ["read", "search", "edit", "web", "other"] {
                assert!(report
                    .resident
                    .iter()
                    .any(|row| row.source == category && row.tokens > 0));
            }
            let serialized = std::fs::read_to_string(opts.cache_path.as_ref().unwrap()).unwrap();
            assert!(!serialized.contains("private-argument"));
            assert!(!serialized.contains("private-result"));
            let cache = load_cache(opts.cache_path.as_deref());
            let db_path = root.join("opencode.db");
            let days = &cache.opencode[db_path.to_str().unwrap()].sessions["parent"].days;
            let summary = in_window(days, ts);
            assert_eq!((summary.first_ms, summary.last_ms), (ts, ts + 3000));
            db.execute_batch("ROLLBACK").unwrap();
        }
        let hit = analyze(&sources, &opts, &configured);
        assert_eq!(
            (hit.stats.parsed, hit.stats.cached, hit.stats.bytes_read),
            (0, 3, 0)
        );
        assert_eq!(hit.windows.overall.five_hour.turns, 4);

        db.execute(
            "UPDATE session SET time_updated = ?1 WHERE id = 'parent'",
            [(ts + 4000) as i64],
        )
        .unwrap();
        db.execute(
            "UPDATE message SET data = ?1 WHERE id = 'a'",
            [opencode_model(150).to_string()],
        )
        .unwrap();
        let updated = analyze(&sources, &opts, &configured);
        assert_eq!((updated.stats.parsed, updated.stats.cached), (1, 2));
        assert_eq!(updated.totals.input, 700);
        db.execute(
            "INSERT INTO message VALUES ('d', 'side', ?1, ?1, ?2)",
            rusqlite::params![(ts + 2000) as i64, opencode_model(80).to_string()],
        )
        .unwrap();
        let added = analyze(&sources, &opts, &configured);
        assert_eq!((added.stats.parsed, added.stats.cached), (1, 2));
        assert_eq!(added.totals.input, 780);
        assert_eq!(added.windows.overall.five_hour.turns, 5);

        opts.now_ms += 8 * DAY_MS;
        opts.days = 1;
        db.execute(
            "INSERT INTO session VALUES ('latest', 'p', '/ignored', NULL, ?1, ?1)",
            [opts.now_ms as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message VALUES ('e', 'latest', ?1, ?1, ?2)",
            rusqlite::params![opts.now_ms as i64, opencode_model(30).to_string()],
        )
        .unwrap();
        let narrow = analyze(&sources, &opts, &configured);
        assert_eq!(narrow.stats.parsed, 1);
        assert_eq!(narrow.totals.input, 30);
        opts.days = 30;
        let expanded = analyze(&sources, &opts, &configured);
        assert_eq!((expanded.stats.parsed, expanded.stats.cached), (0, 4));
        assert_eq!(expanded.totals.input, 810);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opencode_database_error_keeps_legacy_usage() {
        let root = scratch("opencode-broken-database");
        let ts = parse_iso_ms("2026-11-24T12:00:00Z");
        let file = root.join("opencode.db");
        std::fs::write(&file, "invalid database").unwrap();
        let mut message = opencode_model(50);
        message["time"] = serde_json::json!({"created": ts});
        write_lines(
            &root.join("storage/message/legacy/message.json"),
            &[message],
        );
        let sources = Sources {
            opencode: vec![root.clone()],
            ..Default::default()
        };
        let mut opts = options(BTreeSet::from([Client::Opencode]), None);
        opts.now_ms = ts;
        let report = analyze(&sources, &opts, &Configured::new());
        assert_eq!(report.totals.input, 50);
        assert_eq!(report.notes.len(), 1);
        assert!(report.notes[0].contains("Could not read the OpenCode database"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "invalid database");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn projects_roll_up_from_claude_codex_and_opencode() {
        let root = scratch("project-rollups");
        let repo = root.join("my-repo");
        let worktree = root.join("linked");
        let gitdir = repo.join(".git/worktrees/linked");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let claude = root.join("claude");
        let codex = root.join("codex");
        let opencode = root.join("opencode");
        std::fs::create_dir_all(&opencode).unwrap();
        let ts = "2026-11-24T10:00:00Z";
        let mut assistant = serde_json::json!({
            "type":"assistant", "timestamp":ts,
            "message":{"id":"a","model":"claude-opus-5-5", "usage":{"input_tokens":10,"output_tokens":2}}
        });
        assistant["cwd"] = serde_json::json!(worktree.join("src"));
        write_lines(
            &claude.join("projects/incorrect-name/a.jsonl"),
            &[assistant.clone()],
        );
        if cfg!(unix) {
            assistant.as_object_mut().unwrap().remove("cwd");
            let encoded = repo.to_string_lossy().replace('/', "-");
            write_lines(
                &claude.join("projects").join(encoded).join("b.jsonl"),
                &[assistant],
            );
            let missing = root.join("old/repo");
            let encoded = missing.to_string_lossy().replace('/', "-");
            let fallback = claude.join("projects").join(encoded).join("c.jsonl");
            assert_eq!(
                claude_project_directory(&fallback).as_deref(),
                Some(missing.as_path())
            );
        }
        assert_eq!(project_path(Path::new("relative/project")), None);
        let count = serde_json::json!({
            "type":"event_msg", "timestamp":ts, "payload":{"type":"token_count", "info":{
                "total_token_usage":{"total_tokens":15},
                "last_token_usage":{"input_tokens":12,"output_tokens":3,"cached_input_tokens":5}
            }}
        });
        write_lines(
            &codex.join("sessions/c.jsonl"),
            &[
                serde_json::json!({"type":"session_meta","payload":{"cwd":repo}}),
                serde_json::json!({"type":"compacted","timestamp":ts}),
                count.clone(),
            ],
        );
        let missing = root.join("missing/../unavailable");
        write_lines(
            &codex.join("sessions/d.jsonl"),
            &[
                serde_json::json!({"type":"turn_context","payload":{"cwd":missing}}),
                count,
            ],
        );
        let db = opencode_fixture(&opencode);
        let now = parse_iso_ms(ts);
        db.execute("INSERT INTO project VALUES ('p', '/', NULL)", [])
            .unwrap();
        db.execute(
            "INSERT INTO session VALUES ('s', 'p', ?1, NULL, ?2, ?2)",
            rusqlite::params![worktree.to_str().unwrap(), now as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message VALUES ('a', 's', ?1, ?1, ?2)",
            rusqlite::params![now as i64, opencode_model(10).to_string()],
        )
        .unwrap();
        let clients = BTreeSet::from([Client::Claude, Client::Codex, Client::Opencode]);
        let mut opts = options(clients.clone(), None);
        opts.now_ms = now;
        let report = analyze(
            &Sources {
                claude: vec![claude],
                codex: vec![codex],
                opencode: vec![opencode],
                audit: None,
            },
            &opts,
            &Configured::new(),
        );
        assert_eq!(report.projects.len(), 2);
        assert_eq!(report.cache.compactions, 1);
        let project = &report.projects[0];
        assert_eq!(
            project.label,
            format::home_relative(Path::new(&project_path(&repo).unwrap()))
        );
        assert_eq!(project.clients, clients);
        let claude_sessions = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(project.sessions, claude_sessions + 2);
        assert_eq!(project.turns, claude_sessions as u64 + 2);
        assert_eq!(project.tokens, claude_sessions as u64 * 12 + 15 + 29);
        assert!(
            (project.cache_read_share - 8.0 / (29 + 10 * claude_sessions) as f64).abs() < 1e-12
        );
        assert_eq!(
            report.projects[1].label,
            format::home_relative(&root.join("unavailable"))
        );
        assert_eq!(report.projects[1].list_price_usd, None);
        let windows = &report.windows;
        assert_eq!(
            windows.by_client[&Client::Claude].five_hour.total_tokens,
            claude_sessions as u64 * 12
        );
        assert_eq!(windows.by_client[&Client::Codex].five_hour.total_tokens, 30);
        assert_eq!(
            windows.by_client[&Client::Opencode].five_hour.total_tokens,
            29
        );
        assert_eq!(
            windows.overall.five_hour.total_tokens,
            claude_sessions as u64 * 12 + 59
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn subscription_windows_are_exact_inside_buckets_and_on_cache_hits() {
        let root = scratch("rolling-windows");
        let db = opencode_fixture(&root);
        let mut opts = options(
            BTreeSet::from([Client::Opencode]),
            Some(root.join("cache.json")),
        );
        opts.days = 1;
        opts.now_ms = parse_iso_ms("2026-11-24T12:06:07.125Z");
        let now = opts.now_ms;
        db.execute(
            "INSERT INTO session VALUES ('s', 'missing', '/repo', NULL, ?1, ?2)",
            [(now - WEEK_MS - 1) as i64, now as i64],
        )
        .unwrap();
        for (i, (ts, input)) in [
            (now - WEEK_MS - 1, 1000),
            (now - WEEK_MS, 10),
            (now - FIVE_HOURS_MS - 1, 100),
            (now - FIVE_HOURS_MS, 20),
            (now, 30),
            (now + 1, 1000),
        ]
        .into_iter()
        .enumerate()
        {
            db.execute(
                "INSERT INTO message VALUES (?1, 's', ?2, ?2, ?3)",
                rusqlite::params![i.to_string(), ts as i64, opencode_model(input).to_string()],
            )
            .unwrap();
        }
        let sources = Sources {
            opencode: vec![root.clone()],
            ..Default::default()
        };
        let report = analyze(&sources, &opts, &Configured::new());
        let current = &report.windows.overall;
        assert_eq!(
            (current.five_hour.turns, current.five_hour.total_tokens),
            (2, 88)
        );
        assert_eq!(current.five_hour.uncached_tokens, 74);
        assert!((current.five_hour.list_price_usd.unwrap() - 0.0005418).abs() < 1e-12);
        assert_eq!(
            (current.seven_day.turns, current.seven_day.total_tokens),
            (4, 236)
        );
        let peak = report.windows.peak_five_hour.unwrap();
        assert_eq!(peak.end_ms, now - FIVE_HOURS_MS);
        assert_eq!(peak.start_ms, now - 2 * FIVE_HOURS_MS);
        assert_eq!((peak.usage.turns, peak.usage.total_tokens), (2, 158));
        assert_eq!(
            report.windows.by_client[&Client::Opencode].five_hour,
            current.five_hour
        );
        assert_eq!(
            report.windows.by_client[&Client::Opencode].seven_day,
            current.seven_day
        );

        opts.now_ms += 1;
        let hit = analyze(&sources, &opts, &Configured::new());
        assert_eq!((hit.stats.parsed, hit.stats.cached), (0, 1));
        assert_eq!(hit.windows.overall.five_hour.total_tokens, 1068);
        assert_eq!(hit.windows.overall.seven_day.total_tokens, 1226);
        assert_eq!(
            hit.windows.by_client[&Client::Opencode]
                .seven_day
                .total_tokens,
            1226
        );
        assert_eq!(hit.windows.peak_five_hour.unwrap().end_ms, now + 1);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claude_streamed_output_stays_on_the_original_turn_in_windows() {
        let root = scratch("claude-streamed-usage");
        let file = root.join("projects/example/session.jsonl");
        let oldest = "2026-11-23T10:00:00Z";
        let turn = "2026-11-24T07:00:00Z";
        let correction = "2026-11-24T12:00:00Z";
        let assistant = |id, timestamp, input, output| {
            serde_json::json!({
                "type":"assistant", "timestamp":timestamp,
                "message":{"id":id, "model":"claude-opus-5-5",
                    "usage":{"input_tokens":input,"output_tokens":output}}
            })
        };
        write_lines(
            &file,
            &[
                assistant("old", oldest, 10, 2),
                assistant("repeat", turn, 100, 4),
                assistant("repeat", correction, 100, 20),
            ],
        );
        let parsed = parse_claude(&file);
        let merged = in_window(&parsed, parse_iso_ms(oldest));
        let ts = parse_iso_ms(turn);
        let samples = &merged.buckets[&((ts / BUCKET_MS) as u32)];
        assert_eq!(
            samples[&((ts % BUCKET_MS) as u32)].usage().total_tokens,
            120
        );
        assert_eq!(merged.buckets.len(), 2);
        let clients = BTreeSet::from([Client::Claude]);
        let mut opts = options(clients, Some(root.join("cache.json")));
        opts.now_ms = parse_iso_ms(correction);
        let sources = Sources {
            claude: vec![root.clone()],
            ..Default::default()
        };
        let output = analyze(&sources, &opts, &Configured::new());
        assert_eq!(output.windows.overall.five_hour.turns, 1);
        assert_eq!(output.windows.overall.five_hour.total_tokens, 120);
        assert_eq!(output.windows.overall.seven_day.total_tokens, 132);
        opts.now_ms += 1;
        let hit = analyze(&sources, &opts, &Configured::new());
        assert_eq!(hit.stats.cached, 1);
        assert_eq!(hit.windows.overall.five_hour.turns, 0);
        assert_eq!(hit.windows.overall.five_hour.total_tokens, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn peak_window_includes_exact_five_hour_separation_and_uses_earliest_tie() {
        let start = DAY_MS;
        let history = BTreeMap::from([
            (
                start,
                WindowUsage {
                    turns: 1,
                    total_tokens: 20,
                    ..Default::default()
                },
            ),
            (
                start + FIVE_HOURS_MS,
                WindowUsage {
                    turns: 2,
                    total_tokens: 40,
                    ..Default::default()
                },
            ),
            (
                start + 2 * FIVE_HOURS_MS,
                WindowUsage {
                    turns: 1,
                    total_tokens: 20,
                    ..Default::default()
                },
            ),
        ]);
        let peak = peak_window(history, start).unwrap();
        assert_eq!((peak.start_ms, peak.end_ms), (start, start + FIVE_HOURS_MS));
        assert_eq!((peak.usage.turns, peak.usage.total_tokens), (3, 60));
    }

    #[test]
    fn usage_flags_extend_the_default_tables() {
        let report = UsageReport {
            totals: Totals {
                sessions: 9,
                ..Default::default()
            },
            projects: (1..=9)
                .map(|i| ProjectRow {
                    label: format!("/project-{i}"),
                    clients: BTreeSet::from([Client::Claude]),
                    cache_read_share: 0.5,
                    top_driver: Some("Read: files".into()),
                    ..Default::default()
                })
                .collect(),
            windows: WindowSummary {
                by_client: BTreeMap::from([(Client::Claude, CurrentWindows::default())]),
                peak_five_hour: Some(PeakWindow {
                    start_ms: DAY_MS,
                    end_ms: DAY_MS + FIVE_HOURS_MS,
                    usage: WindowUsage::default(),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let style = Style::plain();
        let default = render(&report, &style);
        assert!(default.contains("/project-8"));
        assert!(!default.contains("/project-9"));
        assert!(default.contains("Last 5 hours"));
        assert!(default.contains("Last 7 days"));
        assert!(!default.contains("Claude Code · 5 hours"));
        let details = render_with_details(&report, &style, true, true);
        assert!(details.contains("/project-9"));
        assert!(details.contains("Top resident driver"));
        assert!(details.contains("Read: files"));
        assert!(details.contains("Claude Code · 7 days"));
        assert!(details.contains("1970-01-02 05:00:00.000 UTC"));
        let plain_args = super::super::parse(&["usage".to_string()]).unwrap();
        let plain = render_for_args(&report, &style, &plain_args);
        assert!(plain.contains("/project-8") && !plain.contains("/project-9"));
        assert!(!plain.contains("Top resident driver"));
        assert!(!plain.contains("Claude Code · 5 hours"));
        let proj_args =
            super::super::parse(&["usage".to_string(), "--by-project".to_string()]).unwrap();
        let proj_only = render_for_args(&report, &style, &proj_args);
        assert!(proj_only.contains("/project-9") && proj_only.contains("Top resident driver"));
        assert!(!proj_only.contains("Claude Code · 5 hours"));
        let win_args =
            super::super::parse(&["usage".to_string(), "--windows".to_string()]).unwrap();
        let win_only = render_for_args(&report, &style, &win_args);
        assert!(!win_only.contains("/project-9"));
        assert!(win_only.contains("Claude Code · 7 days"));
        let argv = ["--project", "/path", "usage", "--by-project", "--windows"].map(str::to_string);
        let args = super::super::parse(&argv).unwrap();
        assert!(args.has("by-project") && args.has("windows"));
        assert_eq!(args.value("project"), Some("/path"));
        assert_eq!(render_for_args(&report, &style, &args), details);
    }

    #[test]
    fn compaction_resets_the_floor() {
        let mut s = FileSummary::default();
        let mut st = Stream::default();
        st.turn(&mut s, 1_000, 30_000, 0, 30_000, false);
        st.result(&mut s, "bash", 2_000);
        st.turn(&mut s, 2_000, 32_000, 30_000, 2_000, false);
        // Compaction: the summary turn is the new floor.
        st.turn(&mut s, 3_000, 8_000, 0, 8_000, false);
        st.result(&mut s, "bash", 17_000);
        st.turn(&mut s, 4_000, 25_000, 8_000, 17_000, false);
        // An explicit boundary (Claude Code's compact_boundary) does the same.
        st.compact(&mut s);
        st.prev_ctx = 0;
        st.turn(&mut s, 5_000, 6_000, 0, 6_000, false);
        st.result(&mut s, "read", 4_000);
        st.turn(&mut s, 6_000, 10_000, 6_000, 4_000, false);
        st.finish(&mut s);
        assert_eq!(s.compactions, 2);
        // The startup floor stays the first turn's.
        assert_eq!(s.floor, 30_000);
        assert_eq!(s.floor_sum, 30_000 * 2 + 8_000 * 2 + 6_000 * 2);
        // 2k before compaction, then all 17k of growth after it, not hidden by the old floor.
        assert_eq!(s.resident["bash"], 2_000 + 17_000);
        assert_eq!(s.resident["read"], 4_000);
    }

    #[test]
    fn claude_mcp_calls_count_on_the_day_they_happened() {
        let dir = scratch("claude-mcp-days");
        let path = dir.join("s.jsonl");
        let call = |ts: Option<&str>, id: &str, tool: &str| {
            let mut line = serde_json::json!({
                "type": "assistant",
                "message": {
                    "id": id,
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 10, "cache_creation_input_tokens": 30_000, "output_tokens": 5},
                    "content": [{"type": "tool_use", "id": format!("t-{id}"), "name": tool, "input": {}}]
                }
            });
            if let Some(ts) = ts {
                line["timestamp"] = ts.into();
            }
            line
        };
        write_lines(
            &path,
            &[
                call(Some("2026-11-14T10:00:00Z"), "m1", "mcp__github__search"),
                call(Some("2026-11-24T10:00:00Z"), "m2", "mcp__github__search"),
                call(Some("2026-11-24T10:01:00Z"), "m3", "mcp__linear__list"),
                // No timestamp: the day of the record before it.
                call(None, "m4", "mcp__github__search"),
            ],
        );
        let days = parse_claude(&path);
        assert_eq!(days.len(), 2);
        let recent = in_window(&days, parse_iso_ms("2026-11-24T00:00:00Z"));
        assert_eq!(
            recent.mcp_calls,
            BTreeMap::from([("github".into(), 2), ("linear".into(), 1)])
        );
        let all = in_window(&days, parse_iso_ms("2026-11-01T00:00:00Z"));
        assert_eq!(all.mcp_calls["github"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_mcp_calls_count_on_the_day_they_happened() {
        let dir = scratch("codex-mcp-days");
        let path = dir.join("rollout.jsonl");
        let call = |ts: Option<&str>, id: &str, name: &str, namespace: Option<&str>| {
            let mut line = serde_json::json!({
                "type": "response_item",
                "payload": {"type": "function_call", "name": name, "arguments": "{}", "call_id": id}
            });
            if let Some(ts) = ts {
                line["timestamp"] = ts.into();
            }
            if let Some(ns) = namespace {
                line["payload"]["namespace"] = ns.into();
            }
            line
        };
        write_lines(
            &path,
            &[
                call(
                    Some("2026-11-14T10:00:00Z"),
                    "c1",
                    "search",
                    Some("mcp__github"),
                ),
                call(
                    Some("2026-11-24T10:00:00Z"),
                    "c2",
                    "search",
                    Some("mcp__github"),
                ),
                call(None, "c3", "mcp__linear__list", None),
            ],
        );
        let days = parse_codex(&path);
        assert_eq!(days.len(), 2);
        let recent = in_window(&days, parse_iso_ms("2026-11-24T00:00:00Z"));
        assert_eq!(
            recent.mcp_calls,
            BTreeMap::from([("github".into(), 1), ("linear".into(), 1)])
        );
        let all = in_window(&days, parse_iso_ms("2026-11-01T00:00:00Z"));
        assert_eq!(all.mcp_calls["github"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn detected(id: &str, name: &str, servers: &[&str]) -> crate::clients::DetectedClient {
        crate::clients::DetectedClient {
            id: id.into(),
            name: name.into(),
            uses_connectors: false,
            discovery: crate::clients::discovery_capabilities(id),
            config_path: format!("/fixture/{id}.json"),
            config_exists: true,
            app_present: true,
            servers: servers
                .iter()
                .map(|s| crate::clients::McpServer {
                    name: (*s).into(),
                    transport: "stdio".into(),
                    command: Some(format!("/fixture/{s}")),
                    args: Vec::new(),
                    env_keys: Vec::new(),
                    url: None,
                })
                .collect(),
            plugin_servers: Vec::new(),
            gateway_installed: false,
            entry_state: crate::clients::GatewayEntryState::Absent,
            error: None,
            claude_profile: None,
            t3_code: Vec::new(),
            shared: None,
            location_removable: false,
            location_kept_by_t3_code: false,
        }
    }

    #[test]
    fn client_filter_keeps_other_clients_servers_out_of_unused() {
        let dir = scratch("client-filter-unused");
        // One Claude Code session without MCP calls.
        write_lines(
            &dir.join("claude/projects/-work/s.jsonl"),
            &[serde_json::json!({
                "type": "assistant",
                "message": {
                    "id": "m1",
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 10, "cache_creation_input_tokens": 30_000, "output_tokens": 5},
                    "content": []
                }
            })],
        );
        let clients = [
            detected("claude-code", "Claude Code", &["alpha"]),
            detected("codex", "Codex", &["beta"]),
        ];
        let only_claude: BTreeSet<Client> = [Client::Claude].into();
        let mut configured = Configured::new();
        add_client_servers(&mut configured, clients.iter(), &only_claude);
        assert_eq!(configured.keys().collect::<Vec<_>>(), ["alpha"]);

        let sources = Sources {
            claude: vec![dir.join("claude")],
            ..Default::default()
        };
        let report = analyze(&sources, &options(only_claude, None), &configured);
        assert_eq!(report.totals.sessions, 1);
        let unused: Vec<&str> = report
            .unused_servers
            .iter()
            .map(|u| u.name.as_str())
            .collect();
        assert_eq!(unused, ["alpha"]);

        let mut every = Configured::new();
        let all: BTreeSet<Client> = [Client::Claude, Client::Codex, Client::Opencode].into();
        add_client_servers(&mut every, clients.iter(), &all);
        assert_eq!(every.keys().collect::<Vec<_>>(), ["alpha", "beta"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_cache_rereads_a_message_edited_in_place() {
        let dir = scratch("opencode-in-place");
        let root = dir.join("opencode");
        let session = root.join("storage/message/ses_1");
        std::fs::create_dir_all(&session).unwrap();
        let file = session.join("msg_1.json");
        let now = crate::cli::now_ms();
        let write = |output: u64, age_ms: u64| {
            let message = serde_json::json!({
                "role": "assistant",
                "modelID": "m",
                "time": {"created": now - 3_600_000},
                "tokens": {"input": 100, "output": output, "cache": {"read": 0, "write": 0}}
            });
            std::fs::write(&file, message.to_string()).unwrap();
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_millis(now - age_ms);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        write(5, 3_600_000);
        let sources = Sources {
            opencode: vec![root],
            ..Default::default()
        };
        let opts = options([Client::Opencode].into(), Some(dir.join("cache.json")));
        let first = analyze(&sources, &opts, &Configured::new());
        assert_eq!((first.stats.parsed, first.stats.cached), (1, 0));
        assert_eq!(first.totals.output, 5);
        let again = analyze(&sources, &opts, &Configured::new());
        assert_eq!((again.stats.parsed, again.stats.cached), (0, 1));

        // Rewritten in place with the same byte length: only the message timestamp changes.
        write(7, 1_800_000);
        let edited = analyze(&sources, &opts, &Configured::new());
        assert_eq!((edited.stats.parsed, edited.stats.cached), (1, 0));
        assert_eq!(edited.totals.output, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_classifier_unwraps_wrappers_and_never_leaks_paths() {
        let check = |cmd: &str, bucket: &str, label: Option<&str>| {
            let sc = classify_shell_command(cmd);
            assert_eq!((sc.bucket, sc.command), (bucket, label), "command: {cmd}");
        };
        check(
            "cd /home/bts/Projects/secret && cargo test --lib",
            "test",
            Some("cargo test"),
        );
        check(
            "S=/tmp/private\nrg -n foo src/ | head -n 50",
            "read",
            Some("rg"),
        );
        check(
            "RUST_LOG=debug timeout 30s npm run verify:headless",
            "test",
            Some("npm run test"),
        );
        check(
            "ssh devbox-bts \"cd /workspace/repos/app && heavy-run -- cargo clippy\"",
            "build",
            Some("cargo clippy"),
        );
        check(
            "git -C /home/bts/secret-repo diff --stat",
            "git",
            Some("git diff"),
        );
        check(
            "/home/bts/.local/bin/gh pr view 123 --json state",
            "git",
            Some("gh pr"),
        );
        check("bash -lc 'sed -n 1,80p /etc/hosts'", "read", Some("sed"));
        check("python3 - <<'PY'\nprint(1)\nPY", "script", Some("python3"));
        check("echo '=== test ===' && vitest run", "test", Some("vitest"));
        check(
            "curl -s https://example.com/secret-token",
            "net",
            Some("curl"),
        );
        // Custom/unknown binary never exposes its path or name.
        check(
            "./scripts/private-deploy-tool.sh --token=abc",
            "other",
            None,
        );
        check("C:\\tools\\git.exe status", "git", Some("git status"));
        // Heredoc bodies are not commands.
        check("tee out.txt <<EOF\ncargo test\nEOF", "other", None);
        check("tee out.txt <<-'END'\n\tgit diff\n\tEND", "other", None);
        // Shell keywords, subshells, mise wrapper, and sed -i.
        check("for f in a b; do cat \"$f\"; done", "read", Some("cat"));
        check("if true; then cargo test; fi", "test", Some("cargo test"));
        check("(cd /repo && cargo test)", "test", Some("cargo test"));
        check(
            "mise x pnpm@10.18.1 -- pnpm exec vitest run",
            "test",
            Some("vitest"),
        );
        check(
            "sed -i 's/a/b/' src/lib.rs && cargo clippy",
            "build",
            Some("cargo clippy"),
        );
        check(
            "playwright-cli -s=inbox snapshot",
            "test",
            Some("playwright"),
        );
        // Flags that take values and cargo +toolchain.
        check("npm --prefix web run test", "test", Some("npm run test"));
        check("pnpm -C app --filter web test", "test", Some("pnpm test"));
        check("pnpm --silent exec vitest", "test", Some("vitest"));
        check("cargo +nightly test", "test", Some("cargo test"));
        // Windows PowerShell -Command unwrapping.
        check(
            "powershell.exe -NoProfile -Command \"git diff\"",
            "git",
            Some("git diff"),
        );
        // Multibyte UTF-8 and unterminated quotes never panic.
        check("rg \"日本語の検索", "read", Some("rg"));
        check("cat 'unterminated 🦀", "read", Some("cat"));
        // Comments with separators or heredoc markers do not affect following commands.
        check(
            "# Previous attempt; cargo test\ngit diff",
            "git",
            Some("git diff"),
        );
        check("# fake <<EOF\ngit status", "git", Some("git status"));
    }

    #[test]
    fn codex_shell_extractors_handle_exec_command_local_shell_and_code_mode() {
        let classify = |name, input, action: Option<&CodexAction>| {
            extract_codex_shell_command(name, input, action).map(classify_extracted_shell)
        };
        assert_eq!(
            classify("exec_command", Some(r#"{"cmd":"rg foo src/"}"#), None),
            Some(ShellClass {
                bucket: "read",
                command: Some("rg")
            })
        );
        // Multiline escaped JS cmd literal decodes `\n` before splitting segments.
        assert_eq!(
            classify(
                "exec",
                Some(r#"text(await tools.exec_command({cmd:"cd /repo\ncargo test"}))"#),
                None
            ),
            Some(ShellClass {
                bucket: "test",
                command: Some("cargo test")
            })
        );
        let action = CodexAction {
            command: Some(vec!["bash".into(), "-lc".into(), "git diff".into()]),
        };
        assert_eq!(
            classify("local_shell", None, Some(&action)),
            Some(ShellClass {
                bucket: "git",
                command: Some("git diff")
            })
        );
        // Argv with `;` inside an argument must not split into a second command.
        let commit_action = CodexAction {
            command: Some(vec![
                "git".into(),
                "commit".into(),
                "-m".into(),
                "fix; cargo test".into(),
            ]),
        };
        assert_eq!(
            classify("local_shell", None, Some(&commit_action)),
            Some(ShellClass {
                bucket: "git",
                command: Some("git commit")
            })
        );
        // Multi-cmd code-mode script picks the highest-priority shell command.
        assert_eq!(
            classify(
                "exec",
                Some(
                    r#"text(await Promise.all([tools.exec_command({cmd:"ls"}), tools.exec_command({cmd:"cargo test --lib"})]))"#
                ),
                None
            ),
            Some(ShellClass {
                bucket: "test",
                command: Some("cargo test")
            })
        );
    }

    #[test]
    fn codex_wait_write_stdin_and_claude_bash_output_inherit_origin_category() {
        let dir = scratch("shell-continuation-ids");
        // Codex: exec -> cell ID -> wait, and exec_command -> session ID -> write_stdin.
        let codex_path = dir.join("codex.jsonl");
        write_lines(
            &codex_path,
            &[
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:00Z",
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "name": "exec",
                        "call_id": "c1",
                        "input": r#"text(await tools.exec_command({cmd:"cargo test --lib"}))"#
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:01Z",
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "c1",
                        "output": "Script running with cell ID 42\n"
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:05Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "wait",
                        "call_id": "c2",
                        "arguments": r#"{"cell_id":"42"}"#
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:06Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "c2",
                        "output": "x".repeat(4000)
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:07Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "exec_command",
                        "call_id": "c3",
                        "arguments": r#"{"cmd":"git diff"}"#
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:08Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "c3",
                        "output": "Process running with session ID 7\n"
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:09Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "write_stdin",
                        "call_id": "c4",
                        "arguments": r#"{"session_id":7,"chars":""}"#
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:10Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "c4",
                        "output": "y".repeat(2000)
                    }
                }),
                // An MCP tool named `wait` must stay in its MCP server category, not bash:other.
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:11Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "namespace": "mcp__jobs",
                        "name": "wait",
                        "call_id": "c5",
                        "arguments": r#"{"job_id":"j1"}"#
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-11-24T10:00:12Z",
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "c5",
                        "output": "w".repeat(1200)
                    }
                }),
            ],
        );
        let csum = in_window(&parse_codex(&codex_path), 0);
        assert!(
            csum.produced.get("bash:test").copied().unwrap_or(0) >= 1000,
            "wait output attributed to bash:test: {:?}",
            csum.produced
        );
        assert!(
            csum.produced.get("bash:git").copied().unwrap_or(0) >= 500,
            "write_stdin output attributed to bash:git: {:?}",
            csum.produced
        );
        assert!(
            csum.produced.get("mcp:jobs").copied().unwrap_or(0) >= 300,
            "MCP wait stays under mcp:jobs: {:?}",
            csum.produced
        );
        assert_eq!(csum.produced.get("bash:other").copied().unwrap_or(0), 0);

        // Claude: Bash -> background ID -> BashOutput inherits bash:test.
        let claude_path = dir.join("claude.jsonl");
        write_lines(
            &claude_path,
            &[
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-11-24T10:00:00Z",
                    "message": {
                        "id": "m1",
                        "model": "claude-opus-5-5",
                        "usage": {"input_tokens": 10, "cache_creation_input_tokens": 10_000, "output_tokens": 5},
                        "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "timestamp": "2026-11-24T10:00:01Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "Command running in background with ID: bg_99"}]
                    }
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": "2026-11-24T10:00:02Z",
                    "message": {
                        "id": "m2",
                        "model": "claude-opus-5-5",
                        "usage": {"input_tokens": 10, "cache_read_input_tokens": 10_000, "output_tokens": 5},
                        "content": [{"type": "tool_use", "id": "t2", "name": "BashOutput", "input": {"bash_id": "bg_99"}}]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "timestamp": "2026-11-24T10:00:03Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "z".repeat(4000)}]
                    }
                }),
            ],
        );
        let clsum = in_window(&parse_claude(&claude_path), 0);
        assert!(
            clsum.produced.get("bash:test").copied().unwrap_or(0) >= 1000,
            "BashOutput attributed to bash:test: {:?}",
            clsum.produced
        );
        assert_eq!(clsum.produced.get("bash:other").copied().unwrap_or(0), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_claude_workflow_subagents_are_discovered() {
        let dir = scratch("nested-workflow-subagents");
        let path =
            dir.join("claude/projects/-work/sess-1/subagents/workflows/wf_abc/agent-1.jsonl");
        let journal =
            dir.join("claude/projects/-work/sess-1/subagents/workflows/wf_abc/journal.jsonl");
        write_lines(
            &path,
            &[serde_json::json!({
                "type": "assistant",
                "isSidechain": true,
                "message": {
                    "id": "m1",
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 12, "cache_read_input_tokens": 5_000, "output_tokens": 34},
                    "content": []
                }
            })],
        );
        write_lines(&journal, &[serde_json::json!({"event": "started"})]);
        let sources = Sources {
            claude: vec![dir.join("claude")],
            ..Default::default()
        };
        let report = analyze(
            &sources,
            &options([Client::Claude].into(), None),
            &Configured::new(),
        );
        assert_eq!(report.stats.parsed, 1, "journal.jsonl is skipped");
        assert_eq!(report.totals.subagents, 1);
        assert_eq!(report.totals.turns, 1);
        assert_eq!(report.totals.cache_read, 5_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_cache_invalidates_on_in_place_message_and_part_updates() {
        let root = scratch("opencode-in-place-sql");
        let db = opencode_fixture(&root);
        let mut opts = options(
            BTreeSet::from([Client::Opencode]),
            Some(root.join("cache.json")),
        );
        opts.now_ms = parse_iso_ms("2026-11-24T12:00:00Z");
        let ts = opts.now_ms - 60_000;
        db.execute("INSERT INTO project VALUES ('p', '/', NULL)", [])
            .unwrap();
        db.execute(
            "INSERT INTO session VALUES ('s1', 'p', '/repo', NULL, ?1, ?1)",
            [ts as i64],
        )
        .unwrap();
        let zero = serde_json::json!({
            "role": "assistant", "providerID": "anthropic", "modelID": "claude-sonnet-4-6",
            "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}
        });
        db.execute(
            "INSERT INTO message VALUES ('m1', 's1', ?1, ?1, ?2)",
            rusqlite::params![ts as i64, zero.to_string()],
        )
        .unwrap();
        let part_small = serde_json::json!({
            "type": "tool", "tool": "bash",
            "state": {"input": {"command": "git status"}, "output": "clean"}
        });
        db.execute(
            "INSERT INTO part VALUES ('p1', 'm1', 's1', ?1, ?1, ?2)",
            rusqlite::params![ts as i64, part_small.to_string()],
        )
        .unwrap();
        let sources = Sources {
            opencode: vec![root.clone()],
            ..Default::default()
        };

        let first = analyze(&sources, &opts, &Configured::new());
        assert_eq!((first.stats.parsed, first.stats.cached), (1, 0));
        assert_eq!((first.totals.turns, first.totals.input), (0, 0));
        assert_eq!(first.totals.sessions, 0);
        assert!(first.models.is_empty());
        assert_eq!(first.windows.overall.five_hour.turns, 0);

        // Update only message.data and message.time_updated; session.time_updated stays untouched.
        db.execute(
            "UPDATE message SET data = ?1, time_updated = ?2 WHERE id = 'm1'",
            rusqlite::params![opencode_model(500).to_string(), (ts + 5_000) as i64],
        )
        .unwrap();
        let after_message = analyze(&sources, &opts, &Configured::new());
        assert_eq!(
            (after_message.stats.parsed, after_message.stats.cached),
            (1, 0)
        );
        assert_eq!(
            (after_message.totals.turns, after_message.totals.input),
            (1, 500)
        );
        let mut no_cache = options(BTreeSet::from([Client::Opencode]), None);
        no_cache.now_ms = opts.now_ms;
        no_cache.use_cache = false;
        let fresh = analyze(&sources, &no_cache, &Configured::new());
        assert_eq!(after_message.totals.input, fresh.totals.input);

        // Update only part.data and part.time_updated; session and message timestamps stay untouched.
        let part_big = serde_json::json!({
            "type": "tool", "tool": "bash",
            "state": {"input": {"command": "git status"}, "output": "x".repeat(4000)}
        });
        db.execute(
            "UPDATE part SET data = ?1, time_updated = ?2 WHERE id = 'p1'",
            rusqlite::params![part_big.to_string(), (ts + 10_000) as i64],
        )
        .unwrap();
        let after_part = analyze(&sources, &opts, &Configured::new());
        assert_eq!((after_part.stats.parsed, after_part.stats.cached), (1, 0));
        let bash = after_part
            .shell
            .iter()
            .find(|s| s.category == "git")
            .unwrap();
        assert!(bash.produced >= 1000, "{bash:?}");
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unpriced_large_project_ranks_above_tiny_priced_project() {
        let root = scratch("project-sort-tokens");
        let small = root.join("small-priced");
        let large = root.join("large-unpriced");
        std::fs::create_dir_all(&small).unwrap();
        std::fs::create_dir_all(&large).unwrap();
        let claude = root.join("claude");
        let ts = "2026-11-24T10:00:00Z";
        write_lines(
            &claude.join("projects/small/a.jsonl"),
            &[serde_json::json!({
                "type":"assistant", "timestamp":ts, "cwd":small,
                "message":{"id":"a","model":"claude-opus-5-5","usage":{"input_tokens":20,"output_tokens":5}}
            })],
        );
        write_lines(
            &claude.join("projects/large/b.jsonl"),
            &[serde_json::json!({
                "type":"assistant", "timestamp":ts, "cwd":large,
                "message":{"id":"b","model":"custom-local-model","usage":{"input_tokens":500_000,"output_tokens":1_000}}
            })],
        );
        let mut opts = options(BTreeSet::from([Client::Claude]), None);
        opts.now_ms = parse_iso_ms(ts);
        let report = analyze(
            &Sources {
                claude: vec![claude],
                ..Default::default()
            },
            &opts,
            &Configured::new(),
        );
        assert_eq!(report.projects.len(), 2);
        assert_eq!(
            report.projects[0].label,
            format::home_relative(Path::new(&project_path(&large).unwrap()))
        );
        assert_eq!(report.projects[0].list_price_usd, None);
        assert_eq!(
            report.projects[1].label,
            format::home_relative(Path::new(&project_path(&small).unwrap()))
        );
        assert!(report.projects[1].list_price_usd.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_opencode_json_attributes_project_from_first_valid_path() {
        let root = scratch("opencode-legacy-project");
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        let sess = root.join("storage/message/sess1");
        let mut m1 = opencode_model(40);
        m1["time"] = serde_json::json!({"created": 1_795_478_400_000u64});
        m1["path"] = serde_json::json!({"root": alpha, "cwd": alpha});
        let mut m2 = opencode_model(60);
        m2["time"] = serde_json::json!({"created": 1_795_478_410_000u64});
        m2["path"] = serde_json::json!({"root": beta, "cwd": beta});
        std::fs::create_dir_all(&sess).unwrap();
        std::fs::write(sess.join("m1.json"), m1.to_string()).unwrap();
        std::fs::write(sess.join("m2.json"), m2.to_string()).unwrap();
        let days = parse_opencode(&sess);
        let summary = in_window(&days, 0);
        assert_eq!(summary.project, project_path(&alpha));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_cache_option_neither_reads_nor_writes_cache() {
        let root = scratch("no-cache-never-writes");
        let file = root.join("claude/projects/-work/s.jsonl");
        let cache_file = root.join("never-written.json");
        write_lines(
            &file,
            &[serde_json::json!({
                "type":"assistant", "timestamp":"2026-11-24T10:00:00Z",
                "message":{"id":"a","model":"claude-opus-5-5","usage":{"input_tokens":15,"output_tokens":3}}
            })],
        );
        let mut opts = options(BTreeSet::from([Client::Claude]), Some(cache_file.clone()));
        opts.use_cache = false;
        opts.now_ms = parse_iso_ms("2026-11-24T12:00:00Z");
        let report = analyze(
            &Sources {
                claude: vec![root.join("claude")],
                ..Default::default()
            },
            &opts,
            &Configured::new(),
        );
        assert_eq!(report.totals.input, 15);
        assert!(
            !cache_file.exists(),
            "no-cache must never create cache file"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn claude_plain_user_cwd_sets_project_without_stamping_timestamps() {
        let root = scratch("claude-user-cwd");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let file = root.join("s.jsonl");
        let user_ts = "2026-11-24T08:00:00Z";
        let assistant_ts = "2026-11-24T10:00:00Z";
        write_lines(
            &file,
            &[
                serde_json::json!({
                    "type": "user",
                    "timestamp": user_ts,
                    "cwd": repo,
                    "message": {"role": "user", "content": "plain text prompt"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": assistant_ts,
                    "message": {
                        "id": "a1",
                        "model": "claude-opus-5-5",
                        "usage": {"input_tokens": 12, "output_tokens": 4}
                    }
                }),
            ],
        );
        let mut text = String::from("{\"type\":\"user\",\"cwd\":\"/truncated\",\"timest\n");
        text.push_str(&std::fs::read_to_string(&file).unwrap());
        text.push_str("not json without cwd\n");
        text.push_str("{\"type\":\"assistant\",\"timest\n");
        std::fs::write(&file, text).unwrap();
        let summary = in_window(&parse_claude(&file), 0);
        // Only the truncated assistant event counts; the cwd probe and plain junk do not.
        assert_eq!(summary.malformed_lines, 1);
        assert_eq!(summary.project, project_path(&repo));
        let expected_ts = parse_iso_ms(assistant_ts);
        assert_eq!(
            (summary.first_ms, summary.last_ms),
            (expected_ts, expected_ts)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
