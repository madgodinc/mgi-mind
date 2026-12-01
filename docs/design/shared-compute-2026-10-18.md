# Shared compute brain on tyan, memory data on the user's PC (design, 2026-10-18)

Mad's decision: one shared brain compute service on tyan for all users; each user's memory data is created and stored on their own PC; only requests go to the server, through the per-user gateway; mgimind becomes properly concurrent.

## Findings
- MGI Assistant uses only /memory/{add,search,browse,archive,restore,edit,delete} and /library/{create,list} of mgimind (src-tauri/src/mind.rs, viewers.rs). No facts/KG/procedures/vault.
- Extraction LLM already runs via mgi-gateway. The sparse encoder is hashing TF (storage.rs:155-174), free, stays local.
- mgi-gateway (crates/gateway, /ai/* -> 127.0.0.1:8130) already has device-token auth via mgi-account /internal/gate count:false, per-feature buckets, semaphores, no-text logging, ONNX pool pattern (voice.rs).
- tyan GPUs are full (llama-server dsv4 + stream-intent): compute is CPU-only. 2x Xeon E5-2689, AVX only (no AVX2/FMA), 32 threads, 164 GB RAM.
- Mad's brain: /data/mind/bin/mgimind (2.7.1, store /data/mind, qdrant 6343/6344). aurora-mind 8791 and creepi-brain 8792 use ~/.local/bin/mgimind (2.4.0). NEVER replace these binaries in this work.
- Port 8817 is free.

## Where things run
- tyan: `mgimind serve-compute` on 127.0.0.1:8817 (new subcommand). Stateless: text in, vectors/scores out. No storage, no qdrant. Embedder multilingual-e5-base (same recipe as the PC: `query: `/`passage: ` prefixes, mean pooling, L2, 512 tokens, 768 dim). Reranker bge-reranker-base. Reachable only by mgi-gateway (loopback + X-Compute-Key from a file).
- PC: the store inside the Assistant process (option B): extend crates/memory Store (SQLite + DPAPI seal + in-memory vectors + trigram). Both child processes (mgimind.exe, qdrant.exe) and the 686 MB super pack go away. ~10-40 MB RAM for 10k notes, <3 ms local search, encrypted at rest.
  - embed.rs becomes a trait: LocalE5Small (light tier), RemoteMgi (super tier), optional LocalE5Base (offline pack, same vector space).
  - `model_id` column instead of `model`, `pending_embed` flag.
  - Super search: dense brute force + keyword (trigram or BM25 with local IDF), RRF fusion, remote rerank (mirrors storage.rs:2250-2314).
  - Viewer channels: a space (space.rs) with its own vector table instead of a mirror library in mind.

## Wire API (client -> https://madgodinc.net/ai/v1/mind/* -> gateway 8130 -> compute 8817)
- GET /v1/mind/info -> {embed:{model_id, dim:768, max_texts:64}, rerank:{model_id, max_passages:32}, limits}
- POST /v1/mind/embed {kind:"query"|"passage", texts:[<=64, each <=2000 chars], lane:"live"|"bulk", want_model_id?} -> {model_id, dim, vectors_b64:[f32 LE]}; 409 when want_model_id can no longer be served (client re-embeds in background).
- POST /v1/mind/rerank {query, passages:[<=32, <=2000 chars, server truncates to 256 tokens]} -> {model_id, scores:[logit]} (client applies sigmoid).
- Auth: Bearer device token (product assistant) via App::user(headers, count=false); keys.json keys work. 60 s positive token cache in the gateway.
- Buckets: tg:X:mind 240/min, concurrency 4; tg:X:mindbulk 30/min, concurrency 1. Body cap 256 KB.
- Privacy: gateway logs only `name route status ms n_texts`; compute logs counts/timings only, never text, even in errors/panics; no server-side text/vector cache; systemd sandbox (ProtectSystem=strict, PrivateTmp, LimitCORE=0, user mgi-mind, MemoryMax=4G, CPUQuota=1200%), check Caddy logging for /ai/*.
- Latency: recall p50 ~250-400 ms, p95 <=900 ms. Client timeouts embed 1.2 s, rerank 1.0 s (on rerank timeout keep fused order). Skip rerank when candidates <= k or top-1 cosine >= 0.9 with gap >= 0.05. Remember: write note first, vector later.
- Offline: keyword-only recall (Память tab says "поиск по смыслу недоступен, ищу по словам"), remember with pending_embed=1 and backfill later. Never mix vector spaces.

## mgimind concurrency
Today: embedder.rs:11 single `OnceCell<Mutex<Session>>`, lock taken before tokenising (:112-115, :231); reranker.rs:18 same (:115); no thread settings (embedder.rs:37-40, reranker.rs:45-48); blocking ONNX in async fns on tokio workers (no spawn_blocking). Process singletons (config.rs:175, storage.rs:280/523, activity.rs:58-61, access.rs:38, extractor.rs:666) stay: compute never calls storage.
Changes:
1. src/infer/{mod,pool,batcher}.rs: EmbedEngine/RerankEngine with a pool of N sessions (one per worker), intra_op 2-3, inter_op 1, sequential, allow_spinning=0. Sizing: embed 3x2 threads, rerank 2x3 threads, ~2-2.5 GB. Existing free functions in embedder.rs/reranker.rs stay as wrappers over a default engine of size 1 (mcp and serve-http unchanged).
2. Tokenise outside any lock.
3. Cross-user micro-batching for embeds: bounded queue per lane, take up to 32 seqs / 16k padded tokens / 4 ms window, length-bucketed [N,L] pass, oneshot replies.
4. Backpressure: live queue 256, waits > 800 ms (embed) / 1500 ms (rerank) -> 503 + Retry-After; bulk lane max 1 worker; /metrics with queue depth, p50/p95, batch fill.
5. GPU later only (fp16 = different model_id).
6. Step 0 benchmark on tyan: int8 vs fp32 (AVX-only CPU may make fp32 faster); the choice fixes model_id.

## Migration and versioning
- model_id: `e5b-<int8|fp32>-<sha8>`, `bger-<variant>-<sha8>`, stored per vector. Server can serve two embed model_ids during a transition. Mismatch is never an error (keyword search works while bulk re-embeds). Recalibrate store.rs SAME=0.92 / RELEVANT=0.80 per model_id.
- Existing super users (%APPDATA%\mgi-assistant\mind, qdrant): on first start of the new version start the old Mind once, read the `user` library (records exclude + only, keep kind/created/updated/archived; >=1000 rows -> mgimind export), copy dense vectors from qdrant REST if model_id matches, else re-embed via bulk; viewer facts re-embed from the sealed SQLite space; verify counts; rename old folder to mind.migrated-YYYYMMDD; delete the super pack after 14 days; on failure keep the old tier and retry next start.
- Light tier unchanged.
- Mad's brain: serve-compute ships at a NEW path /data/mind-compute/bin/mgimind; config default embed_backend:"local". Optional later opt-in: point Mad's brain / aurora-mind / creepi-brain at 8817 with local fallback, only after a soak and with the rename-swap procedure.

## Implementation order
1. Benchmark on tyan (throwaway build, scratch MGIMIND_HOME, never Mad's store).
2. mgi-mind: src/infer/*, wrappers, src/compute.rs (axum info/embed/rerank/health/metrics), ServeCompute in cli.rs, embed_backend in config.rs (default local). Tests: batched == single within 1e-5, 64 parallel tasks, 503 on full queue, compute never touches storage.
3. tyan: mgi-mind-compute.service system unit + key file (600).
4. Gateway crates/gateway/src/main.rs: /v1/mind/* routes, buckets, 60 s token cache, compute client (search_route pattern). Ignored live tests.
5. crates/memory: Embed trait + RemoteMgi (reused blocking client, keep-alive, timeouts), model_id/pending_embed, RRF, rerank hook, background backfill (store.rs:221 re-embeds synchronously on open: move to background). Vector tables in space.rs.
6. src-tauri: memory.rs open("super") -> Store with RemoteMgi; viewers.rs drops its Mind mirror; mind.rs shrinks to migration only; offline/degraded states in Память tab.
7. Migration module + tests on a fixture %APPDATA% copy (the ignored super_memory_round_trip test once wrote into the real store).
8. Staged release with migration telemetry, then pack removal.

Tests: vector parity server vs local (cos >= 0.9999), recall quality via bench.rs, 200-user load through the gateway with llama busy, privacy canary grep (journald, Caddy, service FS), failover, RAM < +50 MB over light tier.
Risks: tyan single point of failure (home link) -> keyword fallback + offline pack; CPU contention -> CPUQuota, no spinning; AVX-only perf unproven; threshold recalibration; free-embedding-API abuse -> caps/buckets/product check; version skew -> model_id + 409; +100-250 ms per recall (fine next to an LLM turn; run recall in parallel with turn prep).
