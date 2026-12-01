//! Shared compute service: `mgimind serve-compute`.
//!
//! Stateless text-in, vectors/scores-out HTTP server for the shared-compute
//! plan (`docs/design/shared-compute-2026-10-18.md`, Mad's decision
//! 2026-10-18): one brain-compute instance on tyan serves embed/rerank to
//! every user's own `mgi-gateway`, while each user's actual memory data
//! stays on their own PC. This module never touches storage or qdrant — it
//! reads only `model_name`/`rerank_model`/`query_prefix`/`passage_prefix`
//! from config.json and never calls into `crate::storage`.
//!
//! Auth: `X-Compute-Key: <token>` checked against a key read once at startup
//! from a file (mode 600 in production, loopback bind, reachable only by
//! mgi-gateway). Routes: `GET /health`, `GET /v1/mind/info`,
//! `POST /v1/mind/embed`, `POST /v1/mind/rerank`, `GET /metrics`.

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

use crate::config::MindConfig;
use crate::infer::batcher::{BatchConfig, Batcher};
use crate::infer::{EmbedEngine, RerankEngine};

// ----- limits (plan: docs/design/shared-compute-2026-10-18.md) --------------

const MAX_TEXTS_PER_REQUEST: usize = 64;
const MAX_PASSAGES_PER_REQUEST: usize = 32;
const MAX_TEXT_CHARS: usize = 2000;
const RERANK_MAX_TOKENS: usize = 256;

const EMBED_LIVE_WAIT: Duration = Duration::from_millis(800);
const RERANK_LIVE_WAIT: Duration = Duration::from_millis(1500);
const BULK_WAIT: Duration = Duration::from_secs(30);

/// Live lane: small batches, short window — latency over throughput.
const LIVE_BATCH: BatchConfig = BatchConfig {
    max_items: 32,
    max_weight: 64_000, // ~16k tokens at a rough 4 chars/token
    window: Duration::from_millis(4),
    queue_capacity: 256,
};
/// Bulk lane: bigger batches, longer window, and (via a size-1 engine pool)
/// at most one worker in flight — throughput for background re-embeds
/// without ever taking a session away from the live lane.
const BULK_BATCH: BatchConfig = BatchConfig {
    max_items: 64,
    max_weight: 128_000,
    window: Duration::from_millis(50),
    // Each HTTP request occupies up to MAX_TEXTS_PER_REQUEST queue slots by
    // itself (every text/passage is its own batcher item); 64 was barely one
    // max-size request and caused spurious "queue full" errors under a
    // realistic handful of concurrent bulk requests (found live, 2026-10-18).
    // Bulk is explicitly the throughput lane, so it gets a deep queue.
    queue_capacity: 1024,
};

// ----- latency tracking for /metrics -----------------------------------

struct LatencyRing {
    samples: Mutex<VecDeque<f64>>,
}

impl LatencyRing {
    fn new() -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(257)),
        }
    }

    fn record(&self, ms: f64) {
        let mut s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        if s.len() >= 256 {
            s.pop_front();
        }
        s.push_back(ms);
    }

    fn percentiles(&self) -> (f64, f64) {
        let s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        if s.is_empty() {
            return (0.0, 0.0);
        }
        let mut sorted: Vec<f64> = s.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = sorted[sorted.len() / 2];
        let p95 = sorted[((sorted.len() as f64 * 0.95) as usize).min(sorted.len() - 1)];
        (p50, p95)
    }
}

struct Metrics {
    embed: LatencyRing,
    rerank: LatencyRing,
    embed_requests: std::sync::atomic::AtomicU64,
    rerank_requests: std::sync::atomic::AtomicU64,
    embed_rejected: std::sync::atomic::AtomicU64,
    rerank_rejected: std::sync::atomic::AtomicU64,
}

impl Metrics {
    fn new() -> Self {
        Self {
            embed: LatencyRing::new(),
            rerank: LatencyRing::new(),
            embed_requests: Default::default(),
            rerank_requests: Default::default(),
            embed_rejected: Default::default(),
            rerank_rejected: Default::default(),
        }
    }
}

// ----- app state ---------------------------------------------------------

#[derive(Clone)]
struct AppState {
    compute_key: Arc<String>,
    embed_model_id: Arc<String>,
    rerank_model_id: Arc<String>,
    dim: usize,
    query_prefix: Arc<String>,
    passage_prefix: Arc<String>,
    embed_live: Arc<Batcher<String, Vec<f32>>>,
    embed_bulk: Arc<Batcher<String, Vec<f32>>>,
    rerank_live: Arc<Batcher<(String, String), f32>>,
    rerank_bulk: Arc<Batcher<(String, String), f32>>,
    metrics: Arc<Metrics>,
}

/// Entry point for `Commands::ServeCompute`. `host`/`port` default to
/// 127.0.0.1:8817 (the plan's fixed port); `key_path` is a file holding the
/// shared secret mgi-gateway presents as `X-Compute-Key` (mode 600 in the
/// systemd unit). Never starts qdrant, never touches `crate::storage`.
pub async fn run(config: MindConfig, host: &str, port: u16, key_path: PathBuf) -> Result<()> {
    let compute_key = std::fs::read_to_string(&key_path)
        .with_context(|| format!("reading compute key file {}", key_path.display()))?
        .trim()
        .to_string();
    if compute_key.is_empty() {
        anyhow::bail!("compute key file {} is empty", key_path.display());
    }

    // Step 0 benchmark (tyan, AVX-only Xeon E5-2689, no AVX2/FMA, 2026-10-18):
    // fp32 beat int8 at every thread count for both multilingual-e5-base and
    // bge-reranker-base — this CPU has no fast vectorized path for
    // MatMulInteger, so the quantized model is the slower one here. fp32 is
    // the model_id this service serves.
    //
    // Pool sizing: the plan's original numbers (embed 3x2, rerank 2x3, plus a
    // size-1 engine each for the bulk lane, "~2-2.5 GB") were sized for the
    // INT8 file (~280 MB/session). fp32 is ~1.1 GB/session, so that shape
    // (~7.7 GB of weights) blew through the first 4G systemd MemoryMax
    // within a minute of the first deploy attempt (confirmed live,
    // 2026-10-18: hit the cap and started swapping before serving a single
    // request). Shipped at 1 session per model to fit 4G; Mad's call after
    // seeing that tradeoff (tyan has ~164 GB free, raise capacity instead):
    // embed=2 sessions x 3 threads, rerank=2 sessions x 3 threads (12
    // threads total, within CPUQuota=1200%), MemoryMax raised to 8G
    // (MemoryHigh ~7G throttles before the hard OOM cap). The bulk lane
    // keeps its promised exclusivity to at most ONE session at a time (never
    // more) via `bulk_gate`, a mutex held for the duration of a bulk worker
    // call — with pool size 2 this guarantees a live request always has a
    // free session even while a bulk batch is running, without a separate
    // pool for bulk.
    let model_dir = crate::config::models_dir().join(&config.model_name);
    let rerank_dir = crate::config::models_dir().join(&config.rerank_model);
    let embed_model_id = format!("e5b-fp32-{}", short_hash(&model_dir.join("model.onnx"))?);
    let rerank_model_id = format!("bger-fp32-{}", short_hash(&rerank_dir.join("model.onnx"))?);

    let embed_engine = Arc::new(EmbedEngine::new(&config, 2, Some(3))?);
    let rerank_engine = Arc::new(RerankEngine::new(&config, 2, Some(3))?);
    let bulk_gate: Arc<Mutex<()>> = Arc::new(Mutex::new(()));

    let embed_live = Arc::new(Batcher::spawn(LIVE_BATCH, {
        let engine = embed_engine.clone();
        move |texts: Vec<String>| embed_vecs_to_results(engine.embed_batch(&texts), texts.len())
    }));
    let embed_bulk = Arc::new(Batcher::spawn(BULK_BATCH, {
        let engine = embed_engine.clone();
        let gate = bulk_gate.clone();
        move |texts: Vec<String>| {
            let _slot = gate.lock().unwrap_or_else(|e| e.into_inner());
            embed_vecs_to_results(engine.embed_batch(&texts), texts.len())
        }
    }));
    let rerank_live = Arc::new(Batcher::spawn(LIVE_BATCH, {
        let engine = rerank_engine.clone();
        move |pairs: Vec<(String, String)>| rerank_scores_to_results(&engine, pairs)
    }));
    let rerank_bulk = Arc::new(Batcher::spawn(BULK_BATCH, {
        let engine = rerank_engine.clone();
        let gate = bulk_gate.clone();
        move |pairs: Vec<(String, String)>| {
            let _slot = gate.lock().unwrap_or_else(|e| e.into_inner());
            rerank_scores_to_results(&engine, pairs)
        }
    }));

    let state = AppState {
        compute_key: Arc::new(compute_key),
        embed_model_id: Arc::new(embed_model_id),
        rerank_model_id: Arc::new(rerank_model_id),
        dim: config.vector_size as usize,
        query_prefix: Arc::new(config.query_prefix.clone()),
        passage_prefix: Arc::new(config.passage_prefix.clone()),
        embed_live,
        embed_bulk,
        rerank_live,
        rerank_bulk,
        metrics: Arc::new(Metrics::new()),
    };

    let embed_model_id_banner = state.embed_model_id.clone();
    let rerank_model_id_banner = state.rerank_model_id.clone();

    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/mind/info", get(info))
        .route("/v1/mind/embed", post(embed_route))
        .route("/v1/mind/rerank", post(rerank_route))
        .route("/metrics", get(metrics_route))
        .with_state(state);

    let bind = format!("{host}:{port}");
    let listener = TcpListener::bind(&bind)
        .await
        .with_context(|| format!("Failed to bind {bind}"))?;
    let addr = listener.local_addr().context("Failed to read bound port")?;

    eprintln!();
    eprintln!("  mgimind serve-compute  •  shared brain-compute service");
    eprintln!("  ─────────────────────────────────────────────────────");
    eprintln!("  url:    http://{addr}");
    eprintln!("  auth:   X-Compute-Key: <token from {}>", key_path.display());
    eprintln!("  embed:  {embed_model_id_banner}");
    eprintln!("  rerank: {rerank_model_id_banner}");
    eprintln!("  routes: GET /health /v1/mind/info /metrics  POST /v1/mind/{{embed,rerank}}");
    eprintln!("  stop:   Ctrl-C");
    eprintln!();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve-compute server error")?;
    eprintln!("  serve-compute stopped.");
    Ok(())
}

/// First 8 hex chars of the model file's blake3 hash — the `<sha8>` half of
/// `model_id` (`e5b-fp32-<sha8>` / `bger-fp32-<sha8>`), so a model-file swap
/// on disk is visible in the id a client pins against.
fn short_hash(path: &std::path::Path) -> Result<String> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading model file {} for its id hash", path.display()))?;
    let hash = blake3::hash(&bytes);
    Ok(hash.to_hex()[..8].to_string())
}

fn embed_vecs_to_results(
    result: Result<Vec<Vec<f32>>>,
    expected: usize,
) -> Vec<Result<Vec<f32>>> {
    match result {
        Ok(vecs) if vecs.len() == expected => vecs.into_iter().map(Ok).collect(),
        Ok(_) => (0..expected)
            .map(|_| Err(anyhow::anyhow!("embed batch returned a mismatched count")))
            .collect(),
        Err(e) => (0..expected).map(|_| Err(anyhow::anyhow!("{e}"))).collect(),
    }
}

fn rerank_scores_to_results(engine: &RerankEngine, pairs: Vec<(String, String)>) -> Vec<Result<f32>> {
    let n = pairs.len();
    match engine.score_pairs(&pairs, RERANK_MAX_TOKENS) {
        Ok(scores) if scores.len() == n => scores.into_iter().map(Ok).collect(),
        Ok(_) => (0..n)
            .map(|_| Err(anyhow::anyhow!("rerank batch returned a mismatched count")))
            .collect(),
        Err(e) => (0..n).map(|_| Err(anyhow::anyhow!("{e}"))).collect(),
    }
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = ctrl_c.await;
                return;
            }
        };
        tokio::select! {
            _ = ctrl_c => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

// ----- auth + small helpers ----------------------------------------------

fn check_key(state: &AppState, headers: &HeaderMap) -> Result<(), StatusCode> {
    match headers.get("x-compute-key").and_then(|v| v.to_str().ok()) {
        Some(k) if k == state.compute_key.as_str() => Ok(()),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

fn bad_request(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "ok": false, "error": msg })),
    )
        .into_response()
}

fn busy(retry_after_secs: u64) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("retry-after", retry_after_secs.to_string())],
        Json(json!({ "ok": false, "error": "try again" })),
    )
        .into_response()
}

fn b64_f32_le(v: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(v.len() * 4);
    for x in v {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
}

// ----- routes --------------------------------------------------------------

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "mgimind-compute", "version": env!("CARGO_PKG_VERSION") }))
}

async fn info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(c) = check_key(&state, &headers) {
        return c.into_response();
    }
    Json(json!({
        "embed": {
            "model_id": state.embed_model_id.as_str(),
            "dim": state.dim,
            "max_texts": MAX_TEXTS_PER_REQUEST,
        },
        "rerank": {
            "model_id": state.rerank_model_id.as_str(),
            "max_passages": MAX_PASSAGES_PER_REQUEST,
        },
        "limits": {
            "max_text_chars": MAX_TEXT_CHARS,
            "embed_timeout_ms": EMBED_LIVE_WAIT.as_millis(),
            "rerank_timeout_ms": RERANK_LIVE_WAIT.as_millis(),
        },
    }))
    .into_response()
}

async fn metrics_route(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(c) = check_key(&state, &headers) {
        return c.into_response();
    }
    let (embed_p50, embed_p95) = state.metrics.embed.percentiles();
    let (rerank_p50, rerank_p95) = state.metrics.rerank.percentiles();
    Json(json!({
        "ok": true,
        "embed": {
            "requests": state.metrics.embed_requests.load(std::sync::atomic::Ordering::Relaxed),
            "rejected": state.metrics.embed_rejected.load(std::sync::atomic::Ordering::Relaxed),
            "p50_ms": embed_p50,
            "p95_ms": embed_p95,
            "live_queue_depth": state.embed_live.queue_depth(),
            "live_queue_capacity": state.embed_live.queue_capacity(),
            "bulk_queue_depth": state.embed_bulk.queue_depth(),
        },
        "rerank": {
            "requests": state.metrics.rerank_requests.load(std::sync::atomic::Ordering::Relaxed),
            "rejected": state.metrics.rerank_rejected.load(std::sync::atomic::Ordering::Relaxed),
            "p50_ms": rerank_p50,
            "p95_ms": rerank_p95,
            "live_queue_depth": state.rerank_live.queue_depth(),
            "live_queue_capacity": state.rerank_live.queue_capacity(),
            "bulk_queue_depth": state.rerank_bulk.queue_depth(),
        },
    }))
    .into_response()
}

#[derive(Deserialize)]
struct EmbedRequest {
    kind: String,
    texts: Vec<String>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    want_model_id: Option<String>,
}

fn validate_texts(texts: &[String], max_items: usize) -> Result<(), String> {
    if texts.is_empty() {
        return Err("texts must not be empty".to_string());
    }
    if texts.len() > max_items {
        return Err(format!("texts exceeds the limit of {max_items}"));
    }
    if let Some(t) = texts.iter().find(|t| t.chars().count() > MAX_TEXT_CHARS) {
        return Err(format!(
            "a text exceeds {MAX_TEXT_CHARS} chars ({} chars)",
            t.chars().count()
        ));
    }
    Ok(())
}

async fn embed_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<EmbedRequest>,
) -> Response {
    if let Err(c) = check_key(&state, &headers) {
        return c.into_response();
    }
    state
        .metrics
        .embed_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let prefix = match req.kind.as_str() {
        "query" => &state.query_prefix,
        "passage" => &state.passage_prefix,
        other => return bad_request(&format!("unknown kind '{other}' (use 'query' or 'passage')")),
    };
    if let Err(e) = validate_texts(&req.texts, MAX_TEXTS_PER_REQUEST) {
        return bad_request(&e);
    }
    if let Some(want) = &req.want_model_id
        && want != state.embed_model_id.as_str()
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "model_id no longer served",
                "model_id": state.embed_model_id.as_str(),
            })),
        )
            .into_response();
    }

    let bulk = req.lane.as_deref() == Some("bulk");
    let (batcher, wait) = if bulk {
        (&state.embed_bulk, BULK_WAIT)
    } else {
        (&state.embed_live, EMBED_LIVE_WAIT)
    };

    let prefixed: Vec<String> = req
        .texts
        .iter()
        .map(|t| format!("{prefix}{t}"))
        .collect();

    let start = Instant::now();
    let futs = prefixed.into_iter().map(|t| {
        let weight = t.len().max(1);
        batcher.submit(t, weight, wait)
    });
    let results = futures_util::future::join_all(futs).await;
    state.metrics.embed.record(start.elapsed().as_secs_f64() * 1000.0);

    let mut vectors_b64 = Vec::with_capacity(results.len());
    for r in results {
        match r {
            Ok(v) => vectors_b64.push(b64_f32_le(&v)),
            Err(_) => {
                state
                    .metrics
                    .embed_rejected
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return busy(1);
            }
        }
    }

    Json(json!({
        "ok": true,
        "model_id": state.embed_model_id.as_str(),
        "dim": state.dim,
        "vectors_b64": vectors_b64,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct RerankRequest {
    query: String,
    passages: Vec<String>,
    #[serde(default)]
    lane: Option<String>,
}

async fn rerank_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RerankRequest>,
) -> Response {
    if let Err(c) = check_key(&state, &headers) {
        return c.into_response();
    }
    state
        .metrics
        .rerank_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    if req.query.chars().count() > MAX_TEXT_CHARS {
        return bad_request(&format!("query exceeds {MAX_TEXT_CHARS} chars"));
    }
    if let Err(e) = validate_texts(&req.passages, MAX_PASSAGES_PER_REQUEST) {
        return bad_request(&e);
    }

    let bulk = req.lane.as_deref() == Some("bulk");
    let (batcher, wait) = if bulk {
        (&state.rerank_bulk, BULK_WAIT)
    } else {
        (&state.rerank_live, RERANK_LIVE_WAIT)
    };

    let start = Instant::now();
    let futs = req.passages.iter().map(|p| {
        let weight = p.len().max(1);
        batcher.submit((req.query.clone(), p.clone()), weight, wait)
    });
    let results = futures_util::future::join_all(futs).await;
    state.metrics.rerank.record(start.elapsed().as_secs_f64() * 1000.0);

    let mut scores = Vec::with_capacity(results.len());
    for r in results {
        match r {
            Ok(s) => scores.push(s),
            Err(_) => {
                state
                    .metrics
                    .rerank_rejected
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return busy(1);
            }
        }
    }

    Json(json!({
        "ok": true,
        "model_id": state.rerank_model_id.as_str(),
        "scores": scores,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_f32_le_roundtrips() {
        let v = vec![1.0f32, -2.5, 0.0, 3.5];
        let encoded = b64_f32_le(&v);
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &encoded)
            .unwrap();
        let decoded: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(decoded, v);
    }

    #[test]
    fn validate_texts_rejects_empty_and_oversized_batch() {
        assert!(validate_texts(&[], 64).is_err());
        let too_many: Vec<String> = (0..65).map(|i| i.to_string()).collect();
        assert!(validate_texts(&too_many, 64).is_err());
        let ok = vec!["hello".to_string()];
        assert!(validate_texts(&ok, 64).is_ok());
    }

    #[test]
    fn validate_texts_rejects_oversized_text() {
        let long = vec!["x".repeat(MAX_TEXT_CHARS + 1)];
        assert!(validate_texts(&long, 64).is_err());
    }

    #[test]
    fn latency_ring_reports_percentiles() {
        let ring = LatencyRing::new();
        for ms in [10.0, 20.0, 30.0, 40.0, 50.0] {
            ring.record(ms);
        }
        let (p50, p95) = ring.percentiles();
        assert_eq!(p50, 30.0);
        assert_eq!(p95, 50.0);
    }
}
