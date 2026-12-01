//! Cross-encoder reranker (audit #22). Dense retrieval (bi-encoder cosine) is
//! fast but coarse; a cross-encoder scores each (query, passage) pair *jointly*
//! and re-orders the top-K far more accurately. Default model is
//! `bge-reranker-base` (XLM-R, multilingual incl. RU; quantized ONNX, CPU-ok).
//!
//! Best-effort: any failure (model missing, tokenize/inference error) returns an
//! error that `search` swallows, leaving the dense order untouched - reranking is
//! a quality boost, never a hard dependency.

use anyhow::{Result, anyhow};

use crate::config::MindConfig;

fn model_dir(config: &MindConfig) -> std::path::PathBuf {
    crate::config::models_dir().join(&config.rerank_model)
}

pub fn is_model_downloaded(config: &MindConfig) -> bool {
    let d = model_dir(config);
    d.join("model.onnx").exists() && d.join("tokenizer.json").exists()
}

/// Relevance score for each (query, passage) pair - higher = more relevant.
/// All pairs run in a single padded batch (one ONNX pass) so reranking K
/// candidates stays cheap on CPU. Thin wrapper over the default size-1
/// `infer::RerankEngine` (step 2.8 of the shared-compute refactor) — same
/// math as before, run through `spawn_blocking` instead of inline.
///
/// NOTE on CUDA: the pre-2.8 single-session `session()` here registered
/// `CUDAExecutionProvider` when built with the `cuda` feature and
/// `MGIMIND_USE_CUDA=1`. `infer::pool::SessionPool` does not carry that opt-in
/// yet — GPU serving is a later step of the shared-compute plan, unchanged by
/// this refactor's scope (CPU, the default for every current build, is
/// identical to before).
pub async fn scores(config: &MindConfig, query: &str, passages: &[String]) -> Result<Vec<f32>> {
    if passages.is_empty() {
        return Ok(Vec::new());
    }
    let config = config.clone();
    let query = query.to_string();
    let passages = passages.to_vec();
    tokio::task::spawn_blocking(move || {
        let engine = crate::infer::default_rerank_engine(&config)?;
        engine.scores(&query, &passages)
    })
    .await
    .map_err(|e| anyhow!("rerank task panicked: {e}"))?
}

/// Download the reranker ONNX (quantized) + tokenizer from the Xenova mirror.
pub async fn download_model(config: &MindConfig) -> Result<()> {
    let dir = model_dir(config);
    std::fs::create_dir_all(&dir)?;
    let base = match config.rerank_model.as_str() {
        "bge-reranker-base" => "https://huggingface.co/Xenova/bge-reranker-base/resolve/main",
        other => anyhow::bail!(
            "Unknown reranker model '{other}'. Place model.onnx + tokenizer.json in {} manually.",
            dir.display()
        ),
    };
    for (remote, local) in [
        ("onnx/model_quantized.onnx", "model.onnx"),
        ("tokenizer.json", "tokenizer.json"),
    ] {
        let dest = dir.join(local);
        if dest.exists() {
            eprintln!("  {local} already exists, skipping.");
            continue;
        }
        // Pinned SHA-256 for the default reranker; fail-closed (audit #6).
        let pin = match (config.rerank_model.as_str(), local) {
            ("bge-reranker-base", "model.onnx") => {
                crate::integrity::pin(crate::integrity::RERANK_BGE_BASE_ONNX)
            }
            ("bge-reranker-base", "tokenizer.json") => {
                crate::integrity::pin(crate::integrity::RERANK_BGE_BASE_TOKENIZER)
            }
            _ => None,
        };
        if pin.is_none() {
            eprintln!("  [warn] no pinned checksum for {local} - integrity not verified");
        }
        eprintln!("  Downloading reranker {local}...");
        crate::util::download_file(&format!("{base}/{remote}"), &dest, pin).await?;
    }
    eprintln!("  Reranker downloaded to {}", dir.display());
    Ok(())
}
