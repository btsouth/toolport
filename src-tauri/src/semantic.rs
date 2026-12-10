//! Optional semantic re-ranking for tool search.
//!
//! The lexical ranker (in the gateway) matches keywords, so a paraphrased need
//! ("charge a card") can rank a keyword-stuffed but wrong tool above the right one,
//! or miss it entirely. This module blends in embedding cosine similarity so intent,
//! not just shared words, drives the ranking.
//!
//! Design constraints (see docs/specs/semantic-search.md):
//!   - No bundled model / no binary bloat: embeddings come from an OpenAI-compatible
//!     `/v1/embeddings` endpoint the user already runs (LM Studio, Ollama) or a cloud
//!     one. Blocking `ureq`, matching the gateway's style.
//!   - Off by default. When off, or on any failure, the caller uses pure lexical
//!     ranking, so this can never make search worse than today.
//!   - Tool embeddings are cached on disk by content hash, so a catalog embeds once.
//!     The file is read again only when its size or modified time changes.
use crate::http_client::{RequestHeaderExt as _, ResponseResultExt as _};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Resolved semantic-search settings (from the registry, see `registry::Registry`).
#[derive(Debug, Clone)]
pub struct SemanticConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub model: String,
    /// Weight of the semantic score vs lexical, 0.0 (pure lexical) .. 1.0 (pure semantic).
    pub blend: f32,
}

impl SemanticConfig {
    pub fn is_active(&self) -> bool {
        self.enabled && !self.endpoint.is_empty() && !self.model.is_empty()
    }

    /// Build from registry settings, with env overrides so a benchmark (or a single
    /// client) can toggle semantic search without editing the registry:
    ///   TOOLPORT_SEMANTIC=on|off (legacy CONDUIT_*), TOOLPORT_EMBED_ENDPOINT,
    ///   TOOLPORT_EMBED_MODEL, TOOLPORT_EMBED_BLEND. (API key: TOOLPORT_EMBED_KEY.)
    pub fn resolve(enabled: bool, endpoint: String, model: String, blend: f32) -> Self {
        let env = |new_k: &str, legacy_k: &str| crate::brand::env_var(new_k, legacy_k);
        let enabled = match env("TOOLPORT_SEMANTIC", "CONDUIT_SEMANTIC") {
            Some(v) => matches!(v.to_ascii_lowercase().as_str(), "on" | "1" | "true" | "yes"),
            None => enabled,
        };
        SemanticConfig {
            enabled,
            endpoint: env("TOOLPORT_EMBED_ENDPOINT", "CONDUIT_EMBED_ENDPOINT").unwrap_or(endpoint),
            model: env("TOOLPORT_EMBED_MODEL", "CONDUIT_EMBED_MODEL").unwrap_or(model),
            blend: env("TOOLPORT_EMBED_BLEND", "CONDUIT_EMBED_BLEND")
                .and_then(|v| v.parse().ok())
                .unwrap_or(blend),
        }
    }
}

/// The text we embed for a tool: server, name, and description. Mirrors what the
/// lexical ranker reads, so both score the same signal.
pub fn tool_document(tool: &Value) -> String {
    let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let server = name.split("__").next().unwrap_or("");
    format!("{server} {name}: {desc}")
}

fn doc_hash(model: &str, doc: &str) -> String {
    let mut h = Sha256::new();
    h.update(model.as_bytes()); // model in the key: different models -> different vectors
    h.update([0u8]);
    h.update(doc.as_bytes());
    let bytes = h.finalize();
    let mut s = String::with_capacity(32);
    for b in &bytes[..16] {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn cache_path() -> Option<PathBuf> {
    Some(crate::registry::conduit_dir()?.join("embeddings.json"))
}

/// The cache file's size and modified time; `None` when it does not exist.
type Stamp = Option<(u64, SystemTime)>;

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// The embeddings file as last read or written by this process.
struct Loaded {
    path: PathBuf,
    stamp: Stamp,
    vectors: HashMap<String, Vec<f32>>,
}

fn loaded() -> &'static Mutex<Option<Loaded>> {
    static LOADED: OnceLock<Mutex<Option<Loaded>>> = OnceLock::new();
    LOADED.get_or_init(|| Mutex::new(None))
}

/// The vectors in the cache file at `path`, read from disk only when this process
/// has not seen the file at its current size and modified time. A different path
/// (another data directory) or an edit from outside reads it again.
fn current<'a>(slot: &'a mut Option<Loaded>, path: &Path) -> &'a mut HashMap<String, Vec<f32>> {
    let now = stamp(path);
    let fresh = slot
        .as_ref()
        .is_some_and(|loaded| loaded.path == path && loaded.stamp == now && now.is_some());
    if !fresh {
        let (vectors, loaded_stamp) = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(vectors) => (vectors, now),
                Err(_) => (HashMap::new(), now),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (HashMap::new(), None),
            // A transient read error must not stamp an empty map as fresh for this file.
            Err(_) => (HashMap::new(), None),
        };
        *slot = Some(Loaded {
            path: path.to_path_buf(),
            stamp: loaded_stamp,
            vectors,
        });
    }
    &mut slot.as_mut().expect("loaded above").vectors
}

/// The shared embeddings client. The SSRF screen runs in its resolver on every new
/// connection, so one agent (and its connection pool) serves every request.
fn embedding_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    // Reuse the gateway's connect-time SSRF resolver so DNS rebinding or a redirect
    // cannot send the tool catalog (or CONDUIT_EMBED_KEY) to cloud metadata. Private
    // and loopback addresses remain allowed because local Ollama/LM Studio endpoints
    // are a supported configuration. Keep the short timeout so any failure falls back
    // promptly to the pure-lexical ranker.
    AGENT.get_or_init(|| {
        crate::downstream::guarded_agent_with_timeout(false, std::time::Duration::from_secs(10))
    })
}

/// Cosine similarity of two vectors. 0.0 on a length mismatch or zero vector, so a
/// bad embedding degrades to "no semantic signal" rather than poisoning the ranking.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// POST a batch of texts to the embeddings endpoint; returns one vector per input,
/// in order. None on any transport/parse error (caller falls back to lexical).
fn embed_batch(cfg: &SemanticConfig, inputs: &[String]) -> Option<Vec<Vec<f32>>> {
    if inputs.is_empty() {
        return Some(Vec::new());
    }
    let mut req = embedding_agent()
        .post(&cfg.endpoint)
        .set_header("Content-Type", "application/json");
    if let Some(key) = crate::brand::env_var("TOOLPORT_EMBED_KEY", "CONDUIT_EMBED_KEY") {
        if !key.is_empty() {
            req = req.set_header("Authorization", &format!("Bearer {key}"));
        }
    }
    let resp: Value = req
        .send_json(json!({ "model": cfg.model, "input": inputs }))
        .retain_status_body()
        .ok()?
        .into_body()
        .with_config()
        .limit(u64::MAX)
        .read_json()
        .ok()?;
    let data = resp.get("data")?.as_array()?;
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let v: Vec<f32> = item
            .get("embedding")?
            .as_array()?
            .iter()
            .filter_map(|n| n.as_f64().map(|f| f as f32))
            .collect();
        if v.is_empty() {
            return None;
        }
        out.push(v);
    }
    (out.len() == inputs.len()).then_some(out)
}

/// Embed a single string (e.g. the query).
pub fn embed_query(cfg: &SemanticConfig, text: &str) -> Option<Vec<f32>> {
    embed_batch(cfg, std::slice::from_ref(&text.to_string()))?
        .into_iter()
        .next()
}

/// Embeddings for each tool (keyed by tool name), using the on-disk cache and
/// embedding only the misses in one batch. Returns an empty map on failure so the
/// caller can fall back to lexical ranking.
pub fn embed_tools(cfg: &SemanticConfig, tools: &[&Value]) -> HashMap<String, Vec<f32>> {
    let path = cache_path();
    let mut result: HashMap<String, Vec<f32>> = HashMap::new();
    let mut slot = loaded().lock().unwrap_or_else(|e| e.into_inner());
    let mut no_file = HashMap::new();
    let cache = match &path {
        Some(path) => current(&mut slot, path),
        None => &mut no_file,
    };

    // Figure out which tools need embedding (cache miss).
    let mut miss_names: Vec<String> = Vec::new();
    let mut miss_docs: Vec<String> = Vec::new();
    let mut miss_hashes: Vec<String> = Vec::new();
    for t in tools {
        let name = match t.get("name").and_then(Value::as_str) {
            Some(n) => n.to_string(),
            None => continue,
        };
        let doc = tool_document(t);
        let h = doc_hash(&cfg.model, &doc);
        if let Some(v) = cache.get(&h) {
            result.insert(name, v.clone());
        } else {
            miss_names.push(name);
            miss_docs.push(doc);
            miss_hashes.push(h);
        }
    }

    // The request runs unlocked; a search waits on another only for the file.
    drop(slot);
    if !miss_docs.is_empty() {
        if let Some(vectors) = embed_batch(cfg, &miss_docs) {
            let mut slot = loaded().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(path) = &path {
                let cache = current(&mut slot, path);
                for ((name, h), v) in miss_names.iter().zip(miss_hashes.iter()).zip(vectors) {
                    cache.insert(h.clone(), v.clone());
                    result.insert(name.clone(), v);
                }
            } else {
                for (name, v) in miss_names.iter().zip(vectors) {
                    result.insert(name.clone(), v);
                }
            }
            if let (Some(path), Some(loaded)) = (&path, slot.as_mut()) {
                if let Ok(s) = serde_json::to_string(&loaded.vectors) {
                    if crate::registry::atomic_write(path, &s).is_ok() {
                        loaded.stamp = stamp(path);
                    }
                }
            }
        }
        // On embed failure we simply return what the cache already had (possibly
        // empty); the caller treats missing vectors as "no semantic signal".
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embedding_config(endpoint: String) -> SemanticConfig {
        SemanticConfig {
            enabled: true,
            endpoint,
            model: "test-model".into(),
            blend: 0.5,
        }
    }

    #[test]
    fn cosine_basic() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        // Length mismatch / empty -> 0, never panics.
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 1.0]), 0.0);
    }

    #[test]
    fn tool_document_includes_server_name_desc() {
        let t = json!({ "name": "stripe__create_charge", "description": "Charge a card." });
        let d = tool_document(&t);
        assert!(d.contains("stripe"));
        assert!(d.contains("stripe__create_charge"));
        assert!(d.contains("Charge a card."));
    }

    #[test]
    fn doc_hash_is_model_scoped_and_stable() {
        let a = doc_hash("m1", "doc");
        assert_eq!(a, doc_hash("m1", "doc"));
        assert_ne!(a, doc_hash("m2", "doc")); // different model -> different key
        assert_ne!(a, doc_hash("m1", "other"));
    }

    #[test]
    fn is_active_requires_enabled_and_config() {
        let base = SemanticConfig {
            enabled: true,
            endpoint: "http://x/v1/embeddings".into(),
            model: "m".into(),
            blend: 0.5,
        };
        assert!(base.is_active());
        assert!(!SemanticConfig {
            enabled: false,
            ..base.clone()
        }
        .is_active());
        assert!(!SemanticConfig {
            endpoint: "".into(),
            ..base.clone()
        }
        .is_active());
        assert!(!SemanticConfig {
            model: "".into(),
            ..base
        }
        .is_active());
    }

    #[test]
    fn embedding_agent_allows_local_endpoints() {
        let listener = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = listener.server_addr().to_ip().unwrap().port();
        let endpoint = format!("http://127.0.0.1:{port}/v1/embeddings");
        let server = std::thread::spawn(move || {
            let request = listener.recv().unwrap();
            let body = r#"{"data":[{"embedding":[1.0,2.0]}]}"#;
            let content_type =
                tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                    .unwrap();
            request
                .respond(tiny_http::Response::from_string(body).with_header(content_type))
                .unwrap();
        });

        assert_eq!(
            embed_query(&embedding_config(endpoint), "hello"),
            Some(vec![1.0, 2.0])
        );
        server.join().unwrap();
    }

    /// A local embeddings endpoint answering `[1.0, 2.0]` per input, and how many
    /// requests it received.
    fn counting_endpoint() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&count);
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(request.as_reader(), &mut body);
                let inputs = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v["input"].as_array().map(Vec::len))
                    .unwrap_or(0);
                let data: Vec<Value> = (0..inputs)
                    .map(|_| json!({ "embedding": [1.0, 2.0] }))
                    .collect();
                let content_type =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .unwrap();
                let _ = request.respond(
                    tiny_http::Response::from_string(json!({ "data": data }).to_string())
                        .with_header(content_type),
                );
            }
        });
        (format!("http://127.0.0.1:{port}/v1/embeddings"), count)
    }

    #[test]
    fn tool_vectors_are_kept_in_memory_per_cache_file_and_follow_outside_edits() {
        use std::sync::atomic::Ordering;
        let (endpoint, requests) = counting_endpoint();
        let cfg = embedding_config(endpoint);
        let tool = json!({ "name": "files__read", "description": "Read a file." });
        let tools = [&tool];
        let hash = doc_hash(&cfg.model, &tool_document(&tool));
        {
            let env = crate::registry::DataDirTestEnv::new("semantic-cache");
            let first = embed_tools(&cfg, &tools);
            assert_eq!(first["files__read"], vec![1.0, 2.0]);
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            let file = env.dir.join("embeddings.json");
            let on_disk: HashMap<String, Vec<f32>> =
                serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            assert_eq!(on_disk[&hash], vec![1.0, 2.0]);
            // A hit needs no request and writes nothing.
            let written = stamp(&file);
            assert_eq!(embed_tools(&cfg, &tools), first);
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            assert_eq!(stamp(&file), written);
            // An edit from outside (another gateway) is read again.
            std::fs::write(&file, json!({ hash.clone(): [3.0, 4.0, 5.0] }).to_string()).unwrap();
            assert_eq!(
                embed_tools(&cfg, &tools)["files__read"],
                vec![3.0, 4.0, 5.0]
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1);
        }
        // Another data directory starts from its own file, not this one's vectors.
        let _env = crate::registry::DataDirTestEnv::new("semantic-cache-other");
        assert_eq!(embed_tools(&cfg, &tools)["files__read"], vec![1.0, 2.0]);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cold_cache_persists_all_tools_in_first_batch() {
        use std::sync::atomic::Ordering;
        let (endpoint, requests) = counting_endpoint();
        let cfg = embedding_config(endpoint);
        let first_tool = json!({ "name": "files__read", "description": "Read a file." });
        let second_tool = json!({ "name": "files__write", "description": "Write a file." });
        let tools = [&first_tool, &second_tool];
        let _env = crate::registry::DataDirTestEnv::new("semantic-cache-cold-batch");
        let first = embed_tools(&cfg, &tools);
        assert_eq!(first.len(), 2);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // Both vectors must have been persisted on the first batch, so a second search
        // hits the cache with zero HTTP calls.
        let second = embed_tools(&cfg, &tools);
        assert_eq!(second, first);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn embedding_agent_does_not_follow_redirects() {
        use std::net::TcpListener;

        let redirect_target = TcpListener::bind("127.0.0.1:0").unwrap();
        redirect_target.set_nonblocking(true).unwrap();
        let target_url = format!("http://{}/stolen", redirect_target.local_addr().unwrap());

        let redirector = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = redirector.server_addr().to_ip().unwrap().port();
        let endpoint = format!("http://127.0.0.1:{port}/v1/embeddings");
        let server = std::thread::spawn(move || {
            let request = redirector.recv().unwrap();
            let location =
                tiny_http::Header::from_bytes(&b"Location"[..], target_url.as_bytes()).unwrap();
            request
                .respond(tiny_http::Response::empty(302).with_header(location))
                .unwrap();
        });

        assert!(embed_query(&embedding_config(endpoint), "hello").is_none());
        server.join().unwrap();
        assert!(matches!(
            redirect_target.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }
}
