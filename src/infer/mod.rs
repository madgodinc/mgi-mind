//! Shared inference engines for the embedder and reranker.
//!
//! `embedder.rs` and `reranker.rs` used to own a single `OnceCell<Mutex<Session>>`
//! each: one global lock taken before tokenizing, serializing every caller
//! regardless of CPU headroom, and run directly inside the async fn (no
//! `spawn_blocking`), so a single embed call could stall the whole tokio
//! runtime. This module is the real engine; `embedder.rs`/`reranker.rs` are now
//! thin wrappers around a default engine of pool size 1, so `mcp`/`serve-http`
//! see the exact same behaviour as before (one session, ONNX Runtime's own
//! default thread settings) while the shared compute service (`compute.rs`)
//! builds a bigger pool with pinned per-session threads and cross-request
//! micro-batching (`batcher`).

pub mod batcher;
pub mod pool;

use anyhow::{Result, anyhow};
use once_cell::sync::OnceCell;
use ort::value::Value;

use crate::config::MindConfig;
use pool::SessionPool;

/// BERT-family/XLM-R position-embedding cap (also enforced upstream in
/// `embedder.rs`/`reranker.rs`'s former shape) — longer inputs overflow the
/// position table with an ONNX "invalid expand shape".
const MAX_SEQ_LEN: usize = 512;
/// XLM-RoBERTa pad token id (bge-reranker-base is XLM-R based).
const XLMR_PAD_ID: i64 = 1;

/// A pool of embedding sessions sharing one tokenizer.
pub struct EmbedEngine {
    pool: SessionPool,
    tokenizer: tokenizers::Tokenizer,
    pooling_cls: bool,
    uses_token_type_ids: bool,
    vector_size: usize,
}

impl EmbedEngine {
    /// `intra_threads = None` leaves ONNX Runtime's own default untouched
    /// (the pre-pool behaviour); `Some(n)` pins `intra_op` threads per session
    /// — what the compute service wants for several small, parallel sessions.
    pub fn new(config: &MindConfig, pool_size: usize, intra_threads: Option<usize>) -> Result<Self> {
        let model_dir = crate::config::models_dir().join(&config.model_name);
        let tokenizer = tokenizers::Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| anyhow!("Failed to load tokenizer: {e}"))?;
        let pool = SessionPool::new(&model_dir.join("model.onnx"), pool_size, intra_threads)?;
        Ok(Self {
            pool,
            tokenizer,
            pooling_cls: config.pooling == "cls",
            uses_token_type_ids: config.uses_token_type_ids,
            vector_size: config.vector_size as usize,
        })
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    /// Tokenize (outside any session lock) then run one padded `[N, max_len]`
    /// ONNX pass on a pooled session, L2-normalized output per row. Blocking —
    /// call from `spawn_blocking` or another blocking context, never directly
    /// inside an async fn body.
    pub fn embed_batch(&self, prefixed: &[String]) -> Result<Vec<Vec<f32>>> {
        if prefixed.is_empty() {
            return Ok(Vec::new());
        }
        let mut encodings = Vec::with_capacity(prefixed.len());
        for t in prefixed {
            encodings.push(
                self.tokenizer
                    .encode(t.as_str(), true)
                    .map_err(|e| anyhow!("Tokenization failed: {e}"))?,
            );
        }
        let n = encodings.len();
        let max_len = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(1)
            .clamp(1, MAX_SEQ_LEN);

        let mut ids = vec![0i64; n * max_len];
        let mut mask = vec![0i64; n * max_len];
        let mut types = vec![0i64; n * max_len];
        for (i, enc) in encodings.iter().enumerate() {
            let eids = enc.get_ids();
            let emask = enc.get_attention_mask();
            let etypes = enc.get_type_ids();
            let len = eids.len().min(max_len);
            for j in 0..len {
                ids[i * max_len + j] = eids[j] as i64;
                mask[i * max_len + j] = emask[j] as i64;
                types[i * max_len + j] = etypes[j] as i64;
            }
        }

        // Session lock acquired only here, after all tokenization is done.
        let guard = self.pool.acquire();
        let mut session = guard
            .session()
            .lock()
            .map_err(|e| anyhow!("Session lock poisoned: {e}"))?;

        let ids_value =
            Value::from_array(([n, max_len], ids)).map_err(|e| anyhow!("input_ids tensor: {e}"))?;
        let mask_value = Value::from_array(([n, max_len], mask.clone()))
            .map_err(|e| anyhow!("attention_mask tensor: {e}"))?;
        use ort::session::SessionInputValue;
        let mut inputs: Vec<(std::borrow::Cow<'_, str>, SessionInputValue<'_>)> = vec![
            (std::borrow::Cow::from("input_ids"), ids_value.into()),
            (std::borrow::Cow::from("attention_mask"), mask_value.into()),
        ];
        if self.uses_token_type_ids {
            let type_value = Value::from_array(([n, max_len], types))
                .map_err(|e| anyhow!("token_type_ids tensor: {e}"))?;
            inputs.push((std::borrow::Cow::from("token_type_ids"), type_value.into()));
        }

        let outputs = session
            .run(inputs)
            .map_err(|e| anyhow!("Inference failed: {e}"))?;
        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("Failed to extract output tensor: {e}"))?;
        let hidden = if shape.len() == 3 {
            shape[2] as usize
        } else {
            self.vector_size
        };

        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let row = &data[i * max_len * hidden..(i + 1) * max_len * hidden];
            let row_mask = &mask[i * max_len..(i + 1) * max_len];
            let mut pooled = if self.pooling_cls {
                cls_pool(row, hidden)
            } else {
                mean_pool(row, row_mask, max_len, hidden)
            };
            l2_normalize(&mut pooled);
            out.push(pooled);
        }
        Ok(out)
    }
}

/// A pool of reranker (cross-encoder) sessions sharing one tokenizer.
pub struct RerankEngine {
    pool: SessionPool,
    tokenizer: tokenizers::Tokenizer,
}

impl RerankEngine {
    pub fn new(config: &MindConfig, pool_size: usize, intra_threads: Option<usize>) -> Result<Self> {
        let model_dir = crate::config::models_dir().join(&config.rerank_model);
        let tokenizer = tokenizers::Tokenizer::from_file(model_dir.join("tokenizer.json"))
            .map_err(|e| anyhow!("rerank tokenizer: {e}"))?;
        let pool = SessionPool::new(&model_dir.join("model.onnx"), pool_size, intra_threads)?;
        Ok(Self { pool, tokenizer })
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    /// Relevance score for each (query, passage) pair — higher = more
    /// relevant. Tokenizes outside any lock, then one padded batch pass.
    /// Every pair shares the same `query` — the shape every existing caller
    /// (the default wrapper included) uses.
    pub fn scores(&self, query: &str, passages: &[String]) -> Result<Vec<f32>> {
        self.scores_capped(query, passages, MAX_SEQ_LEN)
    }

    /// Like `scores`, but caps each pair at `max_tokens` (<= the model's own
    /// 512 limit) instead of the full position-table size. The compute
    /// service caps rerank passages at 256 tokens (plan budget); existing
    /// callers keep the full 512 via `scores`.
    pub fn scores_capped(&self, query: &str, passages: &[String], max_tokens: usize) -> Result<Vec<f32>> {
        let pairs: Vec<(String, String)> = passages
            .iter()
            .map(|p| (query.to_string(), p.clone()))
            .collect();
        self.score_pairs(&pairs, max_tokens)
    }

    /// Cross-request batching needs pairs with DIFFERENT queries coalesced
    /// into one padded pass — `scores`/`scores_capped` assume one shared
    /// query, this is the general form the compute service's batcher uses.
    pub fn score_pairs(&self, pairs: &[(String, String)], max_tokens: usize) -> Result<Vec<f32>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut encodings = Vec::with_capacity(pairs.len());
        for (q, p) in pairs {
            encodings.push(
                self.tokenizer
                    .encode((q.as_str(), p.as_str()), true)
                    .map_err(|e| anyhow!("rerank tokenize: {e}"))?,
            );
        }
        let n = encodings.len();
        let max_len = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(0)
            .clamp(1, max_tokens.min(MAX_SEQ_LEN));

        let mut ids = vec![XLMR_PAD_ID; n * max_len];
        let mut mask = vec![0i64; n * max_len];
        for (i, enc) in encodings.iter().enumerate() {
            let eids = enc.get_ids();
            let emask = enc.get_attention_mask();
            for (j, (&id, &m)) in eids.iter().zip(emask.iter()).take(max_len).enumerate() {
                ids[i * max_len + j] = id as i64;
                mask[i * max_len + j] = m as i64;
            }
        }

        let guard = self.pool.acquire();
        let mut session = guard
            .session()
            .lock()
            .map_err(|e| anyhow!("rerank lock poisoned: {e}"))?;

        let ids_value =
            Value::from_array(([n, max_len], ids)).map_err(|e| anyhow!("rerank ids tensor: {e}"))?;
        let mask_value = Value::from_array(([n, max_len], mask))
            .map_err(|e| anyhow!("rerank mask tensor: {e}"))?;
        use ort::session::SessionInputValue;
        let inputs: Vec<(std::borrow::Cow<'_, str>, SessionInputValue<'_>)> = vec![
            (std::borrow::Cow::from("input_ids"), ids_value.into()),
            (std::borrow::Cow::from("attention_mask"), mask_value.into()),
        ];

        let outputs = session
            .run(inputs)
            .map_err(|e| anyhow!("rerank inference: {e}"))?;
        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("rerank output: {e}"))?;
        let labels = if shape.len() == 2 {
            (shape[1] as usize).max(1)
        } else {
            1
        };
        Ok((0..n).map(|i| data[i * labels]).collect())
    }
}

fn mean_pool(data: &[f32], attention_mask: &[i64], seq_len: usize, hidden: usize) -> Vec<f32> {
    let mut pooled = vec![0.0f32; hidden];
    let mut total_weight = 0.0f32;
    for (token_idx, &m) in attention_mask.iter().enumerate().take(seq_len) {
        let mask = m as f32;
        total_weight += mask;
        let offset = token_idx * hidden;
        for (dim, p) in pooled.iter_mut().enumerate() {
            *p += data[offset + dim] * mask;
        }
    }
    if total_weight > 0.0 {
        for v in &mut pooled {
            *v /= total_weight;
        }
    }
    pooled
}

fn cls_pool(data: &[f32], hidden: usize) -> Vec<f32> {
    data[..hidden.min(data.len())].to_vec()
}

fn l2_normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v {
            *x /= norm;
        }
    }
}

// ----- default size-1 engines -------------------------------------------
// Process-global, used by embedder.rs/reranker.rs wrappers. Pool size 1 and
// `intra_threads = None` so `mcp`/`serve-http` keep their exact pre-pool
// behaviour: one session, ONNX Runtime's own default thread settings, no
// cross-request batching.

static DEFAULT_EMBED: OnceCell<EmbedEngine> = OnceCell::new();
static DEFAULT_RERANK: OnceCell<RerankEngine> = OnceCell::new();

pub fn default_embed_engine(config: &MindConfig) -> Result<&'static EmbedEngine> {
    DEFAULT_EMBED.get_or_try_init(|| EmbedEngine::new(config, 1, None))
}

pub fn default_rerank_engine(config: &MindConfig) -> Result<&'static RerankEngine> {
    DEFAULT_RERANK.get_or_try_init(|| RerankEngine::new(config, 1, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mean_pool_ignores_masked_positions() {
        // hidden=2, seq_len=3, last token masked out.
        let data = vec![1.0, 1.0, 3.0, 3.0, 100.0, 100.0];
        let mask = [1i64, 1, 0];
        let pooled = mean_pool(&data, &mask, 3, 2);
        assert_eq!(pooled, vec![2.0, 2.0]);
    }

    #[test]
    fn mean_pool_averages_masked_tokens() {
        // 2 tokens, hidden=2; second token masked out -> result == first token.
        let data = [1.0, 2.0, 9.0, 9.0];
        let mask = [1i64, 0];
        assert_eq!(mean_pool(&data, &mask, 2, 2), vec![1.0, 2.0]);
        // both tokens active -> component-wise average.
        assert_eq!(mean_pool(&data, &[1, 1], 2, 2), vec![5.0, 5.5]);
    }

    #[test]
    fn cls_pool_takes_first_token() {
        let data = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(cls_pool(&data, 2), vec![1.0, 2.0]);
    }

    #[test]
    fn l2_normalize_unit_length() {
        let mut v = vec![3.0f32, 4.0];
        l2_normalize(&mut v);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
    }

    #[test]
    fn l2_normalize_zero_vector_stays_zero() {
        let mut v = vec![0.0f32, 0.0];
        l2_normalize(&mut v);
        assert_eq!(v, vec![0.0, 0.0]);
    }
}
