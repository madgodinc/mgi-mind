use anyhow::{Context, Result};
use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

fn default_vector_size() -> u64 {
    384
}

fn default_pooling() -> String {
    // MiniLM uses mean pooling; XLM-R models (e.g. bge-m3) use CLS pooling.
    "mean".to_string()
}

fn default_doubt_drift_mode() -> String {
    "shadow".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MindConfig {
    pub version: String,
    pub data_dir: PathBuf,
    pub model_name: String,
    pub qdrant_port: u16,
    /// Qdrant's REST/HTTP port, for the snapshot API (`backup`/`restore`) and
    /// the `doctor` network-footprint report - everything else talks gRPC.
    /// `None` (the common case) derives it as `qdrant_port - 1`, Qdrant's own
    /// default pairing (6333/6334, and still true of a relocated pair like
    /// 6343/6344): the two ports are independent settings on the Qdrant side,
    /// not a guaranteed offset, so a server that does not follow its own
    /// convention sets this explicitly instead of being guessed at.
    #[serde(default)]
    pub qdrant_http_port: Option<u16>,
    /// Embedding dimension. Stored so a model swap can be detected (audit #11).
    #[serde(default = "default_vector_size")]
    pub vector_size: u64,
    /// Optional Qdrant API key. When set, the bundled server is started with it
    /// and the client authenticates (audit #7). `None` = local-only, no auth.
    #[serde(default)]
    pub qdrant_api_key: Option<String>,
    /// Pooling strategy for the embedding model: "mean" (MiniLM / sentence-
    /// transformers) or "cls" (XLM-R models like bge-m3). Audit #21.
    #[serde(default = "default_pooling")]
    pub pooling: String,
    /// Whether the ONNX model expects a `token_type_ids` input. True for BERT-
    /// family (MiniLM); false for XLM-R (e5 / bge-m3). Audit #21.
    #[serde(default = "default_true")]
    pub uses_token_type_ids: bool,
    /// Prefix prepended to search queries before embedding. e5 models require
    /// "query: "; MiniLM uses "" (no prefix). Audit #21.
    #[serde(default)]
    pub query_prefix: String,
    /// Prefix prepended to stored documents before embedding. e5 models require
    /// "passage: "; MiniLM uses "". Audit #21.
    #[serde(default)]
    pub passage_prefix: String,
    /// Enable cross-encoder reranking (audit #22). ON by default - `bge-reranker-base`
    /// is strong on English (the target audience) and improves precision there.
    /// (It does degrade Russian ranking; if RU mattered, use a stronger multilingual
    /// reranker or turn this off.)
    #[serde(default = "default_true")]
    pub rerank_enabled: bool,
    /// Reranker model name (dir under models/). Audit #22.
    #[serde(default = "default_rerank_model")]
    pub rerank_model: String,
    /// How many dense candidates to fetch and rerank before returning `limit`.
    #[serde(default = "default_rerank_top_k")]
    pub rerank_top_k: usize,
    /// How the doubt window's context-drift check behaves. `"shadow"` (the
    /// default) measures drift on every fact query and records it for
    /// calibration without changing any fact's state; `"enforce"` also applies
    /// the doubt-window counter, and requires `doubt_drift_threshold` to be
    /// set; `"off"` skips the check entirely.
    ///
    /// It ships in shadow because the threshold cannot be guessed. The
    /// constant it replaces (0.4, chosen in 384-dim MiniLM space) never fired
    /// once in 79800 real pairs on a 768-dim multilingual-e5 store. Run
    /// `mgimind calibrate` after some normal use and it proposes a threshold
    /// from the drift this install actually produced.
    #[serde(default = "default_doubt_drift_mode")]
    pub doubt_drift_mode: String,
    /// Centered-cosine drift above which a fact query counts as "surfaced out
    /// of context". `None` until calibration proposes one; enforce mode without
    /// it is a configuration error rather than a silent fallback to a guess.
    #[serde(default)]
    pub doubt_drift_threshold: Option<f32>,
    /// v1.5 Phase 6: install profile selecting per-mode confidence-score
    /// anchors. Default `chat-only` matches the legacy single-user behaviour
    /// — existing configs that pre-date v1.5 deserialise unchanged.
    #[serde(default)]
    pub install_mode: crate::install_mode::InstallMode,
    /// v2.0: per-author write ceiling on serve-http, writes per rolling 60s.
    /// A runaway multi-agent loop writing through /memory/add skips the ingest
    /// relevance gate and floods the shared pool; this caps it per author. The
    /// default is generous (a human or a sane agent never reaches it); 0 disables
    /// the gate. Pre-v2.0 configs lack the field and take the default.
    #[serde(default = "default_write_quota_per_min")]
    pub write_quota_per_min: u32,
    /// Shared-compute plan (2026-10-18): which embedder/reranker backend this
    /// install uses. `"local"` (the only backend this version implements) is
    /// the current default-engine-of-size-1 behaviour (embedder.rs/
    /// reranker.rs over `infer::EmbedEngine`/`RerankEngine`), unchanged for
    /// every existing install. Reserved for a future `"remote:<url>"` value
    /// that points this mgimind at a shared `serve-compute` instance (the
    /// plan's "optional later opt-in" for Mad's own brain / aurora-mind /
    /// creepi-brain) — not implemented by this field yet, so a non-"local"
    /// value has no effect today.
    #[serde(default = "default_embed_backend")]
    pub embed_backend: String,
}

fn default_embed_backend() -> String {
    "local".to_string()
}

fn default_write_quota_per_min() -> u32 {
    600
}

fn default_rerank_model() -> String {
    "bge-reranker-base".to_string()
}

fn default_rerank_top_k() -> usize {
    20
}

impl Default for MindConfig {
    fn default() -> Self {
        // Default to multilingual-e5-base (audit #21): far better RU/EN retrieval
        // than the English-only MiniLM, practical on CPU (768-dim, ~278M, runs
        // quantized). e5 needs mean pooling, no token_type_ids, and query/passage
        // prefixes. Existing MiniLM configs keep their own values via serde.
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            data_dir: mind_home(),
            model_name: "multilingual-e5-base".to_string(),
            qdrant_port: 6334,
            qdrant_http_port: None,
            vector_size: 768,
            qdrant_api_key: None,
            pooling: "mean".to_string(),
            uses_token_type_ids: false,
            query_prefix: "query: ".to_string(),
            passage_prefix: "passage: ".to_string(),
            rerank_enabled: true,
            rerank_model: default_rerank_model(),
            rerank_top_k: default_rerank_top_k(),
            doubt_drift_mode: default_doubt_drift_mode(),
            doubt_drift_threshold: None,
            install_mode: crate::install_mode::InstallMode::default(),
            write_quota_per_min: default_write_quota_per_min(),
            embed_backend: default_embed_backend(),
        }
    }
}

impl MindConfig {
    pub fn load() -> Result<Self> {
        let path = config_path();
        if !path.exists() {
            anyhow::bail!("{}", crate::error::MindError::NotInitialized);
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config at {}", path.display()))?;
        let config: MindConfig = serde_json::from_str(&content)?;
        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        let content = serde_json::to_string_pretty(self)?;
        crate::util::atomic_write_str(&path, &content)
    }

    /// The HTTP port to use for Qdrant's REST snapshot API: the explicit
    /// override if one is set, otherwise `qdrant_port - 1` (see the field doc).
    pub fn resolved_qdrant_http_port(&self) -> u16 {
        self.qdrant_http_port
            .unwrap_or_else(|| self.qdrant_port.saturating_sub(1))
    }
}

/// Process-global config cache. The data dir / model / ports don't change within
/// a session, so re-reading and re-parsing `config.json` on every `run_*` tool
/// call is wasted disk work now that `mgimind mcp` is one long-lived process.
static CONFIG_CACHE: OnceCell<MindConfig> = OnceCell::new();

/// Load the config once per process and reuse it. Returns a cheap clone of the
/// cached value, so call sites keep owning a `MindConfig` exactly as before -
/// only the disk read + JSON parse is memoized. A fresh process (every CLI
/// invocation, and a restarted MCP server) re-reads, so edits still take effect.
pub fn load_cached() -> Result<MindConfig> {
    CONFIG_CACHE.get_or_try_init(MindConfig::load).cloned()
}

pub fn mind_home() -> PathBuf {
    // An explicit override lets power users relocate the data dir and lets tests
    // isolate it on every OS. This is the only portable way: on Windows
    // `dirs::home_dir()` resolves the real user profile and ignores $HOME, so a
    // $HOME override (which works on Unix) cannot redirect the data dir there.
    if let Some(dir) = std::env::var_os("MGIMIND_HOME") {
        return PathBuf::from(dir);
    }
    // Never panic here: in the single long-lived `mgimind mcp` process an
    // `.expect()` would unwind through the read loop and kill the whole session
    // (a silent loss of memory access for a non-technical user). Fall back to the
    // current directory if the home dir genuinely can't be resolved - combined
    // with the per-tool panic isolation in `mcp::serve`, the server stays alive.
    dirs::home_dir()
        .unwrap_or_else(|| {
            eprintln!(
                "mgimind: could not determine home directory; falling back to ./mgimind. \
                 Set MGIMIND_HOME to choose the data dir explicitly."
            );
            PathBuf::from(".")
        })
        .join("mgimind")
}

pub fn config_path() -> PathBuf {
    mind_home().join("config.json")
}

pub fn sessions_dir() -> PathBuf {
    mind_home().join("sessions")
}

pub fn models_dir() -> PathBuf {
    mind_home().join("models")
}

pub fn is_initialized() -> bool {
    config_path().exists()
}

/// Serializes unit tests that override `MGIMIND_HOME`. The env var is
/// process-global mutable state, and `cargo test` runs unit tests on multiple
/// threads by default, so two such tests can stomp each other's override
/// mid-body otherwise. Shared across modules (not one lock per file) so it
/// actually serializes every test that touches this var, regardless of which
/// module it lives in. Every test that calls
/// `std::env::set_var("MGIMIND_HOME", ...)` must hold this for its whole body.
///
/// `tokio::sync::Mutex`, not `std::sync::Mutex`: some of these tests are
/// `#[tokio::test]` and hold the guard across an `.await` (backup/restore in
/// `storage.rs`). A std mutex guard held across an await point doesn't just
/// get flagged by clippy — before this was unified, `storage.rs` worked
/// around it by keeping a SEPARATE lock for its own three backup tests, which
/// serialized them against each other but not against `access.rs` /
/// `relibrary.rs` tests setting the SAME env var — the actual cause of those
/// tests being flaky under `cargo test`'s default parallelism. One lock,
/// shared by every test that touches `MGIMIND_HOME`, closes that gap. Sync
/// tests (`#[test]`) take it with `.blocking_lock()`; async tests
/// (`#[tokio::test]`) take it with `.lock().await`.
#[cfg(test)]
pub(crate) static MGIMIND_HOME_TEST_LOCK: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));

#[cfg(test)]
mod tests {
    use super::MindConfig;

    #[test]
    fn old_config_without_vector_size_defaults_to_384() {
        // A v0.1 config has no vector_size / qdrant_api_key fields.
        let json = r#"{"version":"0.1.0","data_dir":"/tmp/x","model_name":"all-MiniLM-L6-v2","qdrant_port":6334}"#;
        let cfg: MindConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.vector_size, 384);
        assert!(cfg.qdrant_api_key.is_none());
    }

    #[test]
    fn config_roundtrips() {
        let cfg = MindConfig::default();
        let s = serde_json::to_string(&cfg).unwrap();
        let back: MindConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(back.vector_size, cfg.vector_size);
        assert_eq!(back.model_name, cfg.model_name);
        assert_eq!(back.pooling, cfg.pooling);
        assert_eq!(back.rerank_enabled, cfg.rerank_enabled);
    }

    #[test]
    fn default_is_e5_base_xlmr_shaped() {
        let cfg = MindConfig::default();
        assert_eq!(cfg.model_name, "multilingual-e5-base");
        assert_eq!(cfg.vector_size, 768);
        assert_eq!(cfg.pooling, "mean");
        assert!(!cfg.uses_token_type_ids, "XLM-R/e5 has no token_type_ids");
        assert_eq!(cfg.query_prefix, "query: ");
        assert_eq!(cfg.passage_prefix, "passage: ");
    }

    #[test]
    fn legacy_minilm_config_keeps_its_shape() {
        // An old MiniLM config must still load as MiniLM (mean pool, type_ids,
        // no prefixes) rather than inheriting the new e5 defaults.
        let json = r#"{"version":"0.1.0","data_dir":"/tmp/x","model_name":"all-MiniLM-L6-v2","qdrant_port":6334}"#;
        let cfg: MindConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.model_name, "all-MiniLM-L6-v2");
        assert!(cfg.uses_token_type_ids);
        assert_eq!(cfg.query_prefix, "");
    }

    /// v1.5 Phase 6: pre-v1.5 configs with no `install_mode` field must
    /// deserialise to `InstallMode::ChatOnly` (the single-user-chat
    /// default that matches legacy behaviour). Catches accidental
    /// breaking changes to the serde default.
    #[test]
    fn pre_v15_config_defaults_to_chat_only() {
        use crate::install_mode::InstallMode;
        let json = r#"{"version":"0.1.0","data_dir":"/tmp/x","model_name":"all-MiniLM-L6-v2","qdrant_port":6334}"#;
        let cfg: MindConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.install_mode, InstallMode::ChatOnly);
    }

    #[test]
    fn embed_backend_defaults_to_local_for_old_and_new_configs() {
        assert_eq!(MindConfig::default().embed_backend, "local");
        // Pre-2.8 config with no embed_backend field must still default to
        // "local" — a missing field must never read as a remote backend.
        let json = r#"{"version":"0.1.0","data_dir":"/tmp/x","model_name":"all-MiniLM-L6-v2","qdrant_port":6334}"#;
        let cfg: MindConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.embed_backend, "local");
    }

    #[test]
    fn http_port_derives_from_grpc_port_unless_overridden() {
        let mut cfg = MindConfig {
            qdrant_port: 6344,
            qdrant_http_port: None,
            ..MindConfig::default()
        };
        assert_eq!(cfg.resolved_qdrant_http_port(), 6343);

        cfg.qdrant_http_port = Some(9999);
        assert_eq!(cfg.resolved_qdrant_http_port(), 9999);
    }
}
