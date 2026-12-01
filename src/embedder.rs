use anyhow::{Context, Result};
use std::path::Path;

use crate::config::MindConfig;
use crate::integrity;

// NOTE on the CUDA execution provider: the pre-2.8 single-session `session()`
// registered `CUDAExecutionProvider` here when built with the `cuda` feature
// and `MGIMIND_USE_CUDA=1`. `infer::pool::SessionPool` (the engine behind the
// default size-1 wrapper below) does not yet carry that opt-in — GPU serving
// is step 5 of the shared-compute plan ("GPU later only"), unchanged by this
// refactor's scope. CPU behaviour (the default for every current build) is
// identical to before.

/// Embed a search query - applies the model's query prefix (e5 needs "query: ";
/// MiniLM uses none). Audit #21.
pub async fn embed_query(config: &MindConfig, text: &str) -> Result<Vec<f32>> {
    embed_prefixed(config, &config.query_prefix, text).await
}

/// Embed a stored document - applies the passage prefix (e5 needs "passage: ").
pub async fn embed_passage(config: &MindConfig, text: &str) -> Result<Vec<f32>> {
    embed_prefixed(config, &config.passage_prefix, text).await
}

/// Embed many documents in ONE padded ONNX pass (audit #2). The reranker already
/// batches `[N, seq]`; the embedder did not, so a long note of N chunks meant N
/// sequential model runs. This runs them as a single `[N, max_len]` batch -
/// the throughput win for `add` of long content (and bulk import). The passage
/// prefix is applied per text, exactly like `embed_passage`.
pub async fn embed_passages(config: &MindConfig, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let prefixed: Vec<String> = if config.passage_prefix.is_empty() {
        texts.to_vec()
    } else {
        texts
            .iter()
            .map(|t| format!("{}{t}", config.passage_prefix))
            .collect()
    };
    embed_batch(config, &prefixed).await
}

async fn embed_prefixed(config: &MindConfig, prefix: &str, text: &str) -> Result<Vec<f32>> {
    if prefix.is_empty() {
        embed(config, text).await
    } else {
        embed(config, &format!("{prefix}{text}")).await
    }
}

/// Embed one already-prefixed text. Thin wrapper over the default size-1
/// `infer::EmbedEngine` (step 2.8 of the shared-compute refactor): behaviour
/// is unchanged (one session, ONNX Runtime's own default threads), but the
/// blocking ONNX call now runs on `spawn_blocking` instead of inline in this
/// async fn, so a slow embed no longer stalls a tokio worker thread.
pub async fn embed(config: &MindConfig, text: &str) -> Result<Vec<f32>> {
    let config = config.clone();
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        let engine = crate::infer::default_embed_engine(&config)?;
        let mut out = engine.embed_batch(std::slice::from_ref(&text))?;
        out.pop()
            .ok_or_else(|| anyhow::anyhow!("embed produced no vector"))
    })
    .await
    .map_err(|e| anyhow::anyhow!("embed task panicked: {e}"))?
}

/// Embed a batch of already-prefixed texts in a single padded ONNX pass (audit
/// #2). Thin wrapper over `infer::EmbedEngine::embed_batch` — identical math
/// to before, run through `spawn_blocking`.
async fn embed_batch(config: &MindConfig, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    let config = config.clone();
    let texts = texts.to_vec();
    tokio::task::spawn_blocking(move || {
        let engine = crate::infer::default_embed_engine(&config)?;
        engine.embed_batch(&texts)
    })
    .await
    .map_err(|e| anyhow::anyhow!("embed task panicked: {e}"))?
}

pub fn is_model_downloaded(config: &MindConfig) -> bool {
    let model_dir = crate::config::models_dir().join(&config.model_name);
    if !(model_dir.join("model.onnx").exists() && model_dir.join("tokenizer.json").exists()) {
        return false;
    }
    // Variant marker: the file is "downloaded" only if it matches the requested
    // variant. Without this a user who flips MGIMIND_MODEL_VARIANT cpu→gpu (or
    // back) would keep the wrong file because `model.onnx` already exists.
    let want = ModelVariant::from_env();
    match read_variant_marker(&model_dir) {
        Some(have) if have == want => true,
        // No marker (legacy install) → assume CPU. If the user asked for GPU,
        // doctor will re-download.
        None => want == ModelVariant::Cpu,
        Some(_) => false,
    }
}

fn variant_marker_path(model_dir: &Path) -> std::path::PathBuf {
    model_dir.join(".variant")
}

fn read_variant_marker(model_dir: &Path) -> Option<ModelVariant> {
    let raw = std::fs::read_to_string(variant_marker_path(model_dir)).ok()?;
    match raw.trim() {
        "cpu" => Some(ModelVariant::Cpu),
        "gpu" => Some(ModelVariant::Gpu),
        _ => None,
    }
}

fn write_variant_marker(model_dir: &Path, variant: ModelVariant) -> Result<()> {
    let s = match variant {
        ModelVariant::Cpu => "cpu",
        ModelVariant::Gpu => "gpu",
    };
    std::fs::write(variant_marker_path(model_dir), s)?;
    Ok(())
}

/// Which weight variant `doctor --fix` downloads.
///
/// `Cpu` = INT8-quantized ONNX (small, fast on CPU, falls back to CPU on the
/// ORT CUDA EP because `MatMulInteger` is not implemented there).
/// `Gpu` = FP16 ONNX (larger; the whole graph stays on the device).
/// `Auto` = `Gpu` when the build has the `cuda` feature AND
/// `MGIMIND_USE_CUDA=1` is set at startup, else `Cpu`. This keeps zero-config
/// users on CPU/INT8 and gives the GPU recipe the right file without a manual
/// swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelVariant {
    Cpu,
    Gpu,
}

impl ModelVariant {
    /// Resolve the variant from `MGIMIND_MODEL_VARIANT` (case-insensitive,
    /// `cpu`/`gpu`/`auto`/unset). Unknown values fall back to `Cpu` with a
    /// warning so a typo does not silently switch behaviour.
    pub fn from_env() -> Self {
        let raw = std::env::var("MGIMIND_MODEL_VARIANT").ok();
        let lower = raw.as_deref().map(|s| s.trim().to_ascii_lowercase());
        match lower.as_deref() {
            Some("gpu") => ModelVariant::Gpu,
            Some("cpu") => ModelVariant::Cpu,
            None | Some("") | Some("auto") => {
                if cfg!(feature = "cuda")
                    && std::env::var("MGIMIND_USE_CUDA").ok().as_deref() == Some("1")
                {
                    ModelVariant::Gpu
                } else {
                    ModelVariant::Cpu
                }
            }
            Some(other) => {
                eprintln!(
                    "[mgimind] MGIMIND_MODEL_VARIANT={other:?} not recognised; falling back to cpu. Use cpu|gpu|auto."
                );
                ModelVariant::Cpu
            }
        }
    }
}

/// Look up the pinned checksum for the default model's files (audit #6).
/// Variant routes to the right pin: GPU = FP16, CPU = INT8. Custom models
/// have no pin (returns None → download with a warning).
fn model_file_pin(
    model_name: &str,
    variant: ModelVariant,
    local_name: &str,
) -> Option<&'static str> {
    match (model_name, variant, local_name) {
        ("multilingual-e5-base", ModelVariant::Cpu, "model.onnx") => {
            integrity::pin(integrity::MODEL_E5_BASE_ONNX)
        }
        ("multilingual-e5-base", ModelVariant::Gpu, "model.onnx") => {
            integrity::pin(integrity::MODEL_E5_BASE_ONNX_FP16)
        }
        ("multilingual-e5-base", _, "tokenizer.json") => {
            integrity::pin(integrity::MODEL_E5_BASE_TOKENIZER)
        }
        ("all-MiniLM-L6-v2", ModelVariant::Cpu, "model.onnx") => {
            integrity::pin(integrity::MODEL_MINILM_ONNX)
        }
        ("all-MiniLM-L6-v2", ModelVariant::Gpu, "model.onnx") => {
            // No pinned FP16 mirror yet; fall back to the CPU fp32 pin so the
            // file is still integrity-checked rather than blindly downloaded.
            integrity::pin(integrity::MODEL_MINILM_ONNX)
        }
        ("all-MiniLM-L6-v2", _, "tokenizer.json") => {
            integrity::pin(integrity::MODEL_MINILM_TOKENIZER)
        }
        _ => None,
    }
}

/// HuggingFace source (base URL + (remote_path, local_name) files) for a model's
/// ONNX + tokenizer. e5 ships ONNX under the Xenova mirror (quantized = CPU-
/// friendly, FP16 = GPU-friendly); sentence-transformers models keep their own
/// `onnx/` path. Audit #21.
fn model_source(
    model_name: &str,
    variant: ModelVariant,
) -> (String, [(&'static str, &'static str); 2]) {
    match (model_name, variant) {
        ("multilingual-e5-base", ModelVariant::Cpu) => (
            "https://huggingface.co/Xenova/multilingual-e5-base/resolve/main".to_string(),
            [
                ("onnx/model_quantized.onnx", "model.onnx"),
                ("tokenizer.json", "tokenizer.json"),
            ],
        ),
        ("multilingual-e5-base", ModelVariant::Gpu) => (
            "https://huggingface.co/Xenova/multilingual-e5-base/resolve/main".to_string(),
            [
                ("onnx/model_fp16.onnx", "model.onnx"),
                ("tokenizer.json", "tokenizer.json"),
            ],
        ),
        // sentence-transformers models: no FP16 mirror; both variants take the
        // same fp32 file. `doctor` still records the variant in the variant
        // marker so a later switch re-downloads when an FP16 mirror is added.
        _ => (
            format!("https://huggingface.co/sentence-transformers/{model_name}/resolve/main"),
            [
                ("onnx/model.onnx", "model.onnx"),
                ("tokenizer.json", "tokenizer.json"),
            ],
        ),
    }
}

pub async fn download_model(config: &MindConfig) -> Result<()> {
    let model_dir = crate::config::models_dir().join(&config.model_name);
    std::fs::create_dir_all(&model_dir)?;

    let variant = ModelVariant::from_env();
    let existing = read_variant_marker(&model_dir);
    let variant_mismatch = existing.is_some() && existing != Some(variant);

    eprintln!("  variant: {variant:?} (MGIMIND_MODEL_VARIANT)");
    if variant_mismatch {
        eprintln!(
            "  variant mismatch (was {:?}, want {:?}) → re-downloading model.onnx",
            existing, variant
        );
    }

    let (base_url, files) = model_source(&config.model_name, variant);

    for (remote_path, local_name) in &files {
        let url = format!("{base_url}/{remote_path}");
        let dest = model_dir.join(local_name);

        // Force-redownload model.onnx if the on-disk variant doesn't match what
        // we want; tokenizer.json is variant-agnostic so we keep it.
        let force = variant_mismatch && *local_name == "model.onnx";
        if dest.exists() && !force {
            eprintln!("  {local_name} already exists, skipping.");
            continue;
        }
        if force {
            std::fs::remove_file(&dest).ok();
        }

        let pin = model_file_pin(&config.model_name, variant, local_name);
        if pin.is_none() {
            eprintln!(
                "  [warn] no pinned checksum for {local_name} (custom model or unmirrored variant) - integrity not verified"
            );
        }
        eprintln!("  Downloading {local_name}...");
        crate::util::download_file(&url, &dest, pin).await?;
    }

    write_variant_marker(&model_dir, variant)?;
    eprintln!("  Model downloaded to {}", model_dir.display());
    Ok(())
}

const ORT_VERSION: &str = "1.24.2";

/// Intel macOS is frozen on 1.23.0: it is the last ONNX Runtime release that
/// ships an `osx-x86_64` build (1.24 dropped Intel Mac from both the GitHub
/// assets and the PyPI wheels). The binary asks for C API 23 (see the `api-23`
/// feature on `ort` in Cargo.toml), which 1.23.0 and 1.24.2 both serve, so the
/// two versions stay interchangeable at runtime.
const ORT_VERSION_MACOS_X64: &str = "1.23.0";

fn ort_lib_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    }
}

fn ort_lib_path() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent()
        .unwrap_or(std::path::Path::new("."))
        .join(ort_lib_name())
}

/// Fails fast when ONNX Runtime cannot be found. Without it `ort`'s
/// load-dynamic falls back to the bare library name, and when that misses the
/// first session build never returns: the CLI hung at 0% CPU (tyan,
/// 2026-10-11) instead of saying what was wrong.
pub fn require_ort() -> Result<()> {
    match std::env::var_os("ORT_DYLIB_PATH") {
        Some(p) if !Path::new(&p).is_file() => anyhow::bail!(
            "ORT_DYLIB_PATH points at {}, which does not exist",
            Path::new(&p).display()
        ),
        Some(_) => Ok(()),
        None if ort_lib_path().is_file() => Ok(()),
        None => anyhow::bail!(
            "ONNX Runtime not found: put {} next to mgimind or set ORT_DYLIB_PATH to it",
            ort_lib_name()
        ),
    }
}

pub fn is_ort_available() -> bool {
    if std::env::var("ORT_DYLIB_PATH").is_ok() {
        return true;
    }
    ort_lib_path().exists()
}

/// Extract a single member from a .tar.gz into `dest` (native, audit #19).
///
/// Refuses to extract a symlink/hardlink entry as a regular file — that would
/// silently produce a 0-byte file (tar symlinks carry no body), which then
/// hangs `dlopen` if the destination is a shared library. The caller must ask
/// for the resolved versioned path instead.
pub fn extract_member_tar_gz(archive: &Path, member: &str, dest: &Path) -> Result<()> {
    use tar::EntryType;
    let file = std::fs::File::open(archive)?;
    let dec = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().to_string();
        // Archives are not consistent about the leading "./": the ONNX Runtime
        // osx-arm64 tarball omits it, osx-x86_64 includes it. Compare on the
        // stripped form so one member string matches both.
        if path.trim_start_matches("./") == member.trim_start_matches("./") {
            let etype = entry.header().entry_type();
            if matches!(etype, EntryType::Symlink | EntryType::Link) {
                let target = entry
                    .link_name()
                    .ok()
                    .flatten()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                anyhow::bail!(
                    "Refusing to extract symlink/hardlink entry '{member}' (-> '{target}') \
                     as a regular file. Tar symlinks have no body, so copying them produces \
                     a 0-byte file that hangs dlopen. Ask for the resolved versioned \
                     filename inside the archive."
                );
            }
            let mut out = std::fs::File::create(dest)?;
            std::io::copy(&mut entry, &mut out)?;
            return Ok(());
        }
    }
    anyhow::bail!("Member {member} not found in archive {}", archive.display())
}

/// Extract a single member from a .zip into `dest` (native, audit #19).
pub fn extract_member_zip(archive: &Path, member: &str, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut entry = zip
        .by_name(member)
        .with_context(|| format!("Member {member} not found in zip"))?;
    let mut out = std::fs::File::create(dest)?;
    std::io::copy(&mut entry, &mut out)?;
    Ok(())
}

pub async fn download_ort_runtime() -> Result<()> {
    let dest = ort_lib_path();
    if dest.exists() {
        eprintln!("  ONNX Runtime already exists at {}", dest.display());
        return Ok(());
    }

    let is_x64 = cfg!(target_arch = "x86_64");
    let (version, os_name, archive_ext, lib_path_in_archive, expected) =
        if cfg!(target_os = "windows") {
            let a = if is_x64 { "win-x64" } else { "win-arm64" };
            (
                ORT_VERSION,
                format!("onnxruntime-{a}-{ORT_VERSION}"),
                "zip",
                format!("onnxruntime-{a}-{ORT_VERSION}/lib/onnxruntime.dll"),
                None,
            )
        } else if cfg!(target_os = "macos") {
            if cfg!(target_arch = "aarch64") {
                // Apple Silicon: `libonnxruntime.dylib` is a real 35 MB file in this
                // archive, so the unversioned name is safe to ask for.
                (
                    ORT_VERSION,
                    format!("onnxruntime-osx-arm64-{ORT_VERSION}"),
                    "tgz",
                    format!("onnxruntime-osx-arm64-{ORT_VERSION}/lib/libonnxruntime.dylib"),
                    None,
                )
            } else {
                // Intel: here `libonnxruntime.dylib` IS a symlink to the versioned
                // file, the same trap as the linux-aarch64 archive below. Ask for
                // the resolved name.
                let v = ORT_VERSION_MACOS_X64;
                (
                    v,
                    format!("onnxruntime-osx-x86_64-{v}"),
                    "tgz",
                    format!("onnxruntime-osx-x86_64-{v}/lib/libonnxruntime.{v}.dylib"),
                    None,
                )
            }
        } else if cfg!(target_arch = "aarch64") {
            // The archive ships `libonnxruntime.so` as a SYMLINK to the versioned
            // file (`libonnxruntime.so.1.24.2`). Extracting a tar symlink with
            // `std::io::copy(&mut entry, &mut out)` yields a **0-byte regular
            // file**, because tar symlinks have no body — only metadata in the
            // header. `dlopen` then attempts the empty file and hangs forever on
            // some platforms (Ubuntu 24.04 RunPod containers, observed
            // 2026-06-02). Pull the actual versioned file by exact name.
            (
                ORT_VERSION,
                format!("onnxruntime-linux-aarch64-{ORT_VERSION}"),
                "tgz",
                format!(
                    "onnxruntime-linux-aarch64-{ORT_VERSION}/lib/libonnxruntime.so.{ORT_VERSION}"
                ),
                None,
            )
        } else {
            (
                ORT_VERSION,
                format!("onnxruntime-linux-x64-{ORT_VERSION}"),
                "tgz",
                format!("onnxruntime-linux-x64-{ORT_VERSION}/lib/libonnxruntime.so.{ORT_VERSION}"),
                integrity::pin(integrity::ORT_LINUX_X64_1_24_2),
            )
        };

    let url = format!(
        "https://github.com/microsoft/onnxruntime/releases/download/v{version}/{os_name}.{archive_ext}"
    );

    let tmp_dir = std::env::temp_dir().join("mgimind_ort_download");
    std::fs::create_dir_all(&tmp_dir)?;
    let archive_path = tmp_dir.join(format!("ort.{archive_ext}"));

    if expected.is_none() {
        eprintln!(
            "  [warn] no pinned checksum for this platform's ONNX Runtime - integrity not verified"
        );
    }
    eprintln!("  Downloading ONNX Runtime v{version}...");
    crate::util::download_file(&url, &archive_path, expected).await?;

    eprintln!("  Extracting...");
    if archive_ext == "zip" {
        extract_member_zip(&archive_path, &lib_path_in_archive, &dest)?;
    } else {
        extract_member_tar_gz(&archive_path, &lib_path_in_archive, &dest)?;
    }

    if !dest.exists() {
        anyhow::bail!(
            "Extraction finished but library not found at {}",
            dest.display()
        );
    }
    eprintln!("  ONNX Runtime installed to {}", dest.display());

    // SAFETY: called during `doctor --fix` before any ORT usage.
    unsafe {
        std::env::set_var("ORT_DYLIB_PATH", &dest);
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // mean_pool/cls_pool/l2_normalize moved to infer::mod (shared by embed and
    // rerank engines); their unit tests now live there.

    #[test]
    fn e5_cpu_variant_picks_int8_path_and_pin() {
        let (_url, files) = model_source("multilingual-e5-base", ModelVariant::Cpu);
        assert_eq!(files[0].0, "onnx/model_quantized.onnx");
        let pin = model_file_pin("multilingual-e5-base", ModelVariant::Cpu, "model.onnx");
        assert_eq!(pin, integrity::pin(integrity::MODEL_E5_BASE_ONNX));
    }

    #[test]
    fn e5_gpu_variant_picks_fp16_path_and_pin() {
        let (_url, files) = model_source("multilingual-e5-base", ModelVariant::Gpu);
        assert_eq!(files[0].0, "onnx/model_fp16.onnx");
        let pin = model_file_pin("multilingual-e5-base", ModelVariant::Gpu, "model.onnx");
        assert_eq!(pin, integrity::pin(integrity::MODEL_E5_BASE_ONNX_FP16));
        assert!(pin.is_some(), "GPU FP16 must be pinned");
    }

    #[test]
    fn tokenizer_pin_is_variant_agnostic() {
        let cpu = model_file_pin("multilingual-e5-base", ModelVariant::Cpu, "tokenizer.json");
        let gpu = model_file_pin("multilingual-e5-base", ModelVariant::Gpu, "tokenizer.json");
        assert_eq!(cpu, gpu);
    }

    /// The ONNX Runtime osx-x86_64 tarball stores entries as `./dir/file` while
    /// osx-arm64 stores them as `dir/file`. An exact-string match found the
    /// member on Apple Silicon and silently missed it on Intel.
    #[test]
    fn tar_member_matches_across_leading_dot_slash() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar.gz");
        {
            let enc = flate2::write::GzEncoder::new(
                std::fs::File::create(&archive).unwrap(),
                Default::default(),
            );
            let mut builder = tar::Builder::new(enc);
            let payload = b"payload";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "./pkg/lib/libonnxruntime.1.23.0.dylib",
                    &payload[..],
                )
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        let dest = dir.path().join("out.dylib");
        extract_member_tar_gz(&archive, "pkg/lib/libonnxruntime.1.23.0.dylib", &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
    }
}
