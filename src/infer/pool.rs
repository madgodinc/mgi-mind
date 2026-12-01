//! A small fixed pool of ONNX sessions for one model.
//!
//! A single `Mutex<Session>` (the pre-2.8 shape of `embedder.rs`/`reranker.rs`)
//! turns every concurrent caller into a queue of one, even when the box has
//! many idle cores: tokenization and the ONNX `run()` call all happen while
//! holding the same lock. A pool of N sessions, each with its own small
//! `intra_op` thread count, lets N requests actually run in parallel instead
//! of serializing on a single global mutex.

use anyhow::{Result, anyhow};
use ort::session::Session;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

pub struct SessionPool {
    slots: Vec<Arc<Mutex<Session>>>,
    free: Arc<(Mutex<Vec<usize>>, Condvar)>,
}

/// An exclusive hold on one pooled session; returns it to the pool on drop.
/// Acquire only from a blocking context (e.g. inside `spawn_blocking`) — it
/// parks the calling thread on a condvar while every slot is busy.
pub struct PoolGuard<'a> {
    pool: &'a SessionPool,
    idx: usize,
}

impl SessionPool {
    /// Build `size` independent sessions for the model at `model_path`.
    /// `intra_threads = None` leaves ONNX Runtime's own default untouched —
    /// used by the size-1 default engine so `mcp`/`serve-http` keep their
    /// exact pre-pool behaviour. `Some(n)` pins `intra_op` threads per
    /// session, which is what the shared compute service wants: several
    /// small sessions beat one session with all cores and a global lock.
    pub fn new(model_path: &Path, size: usize, intra_threads: Option<usize>) -> Result<Self> {
        let size = size.max(1);
        if !model_path.exists() {
            anyhow::bail!(
                "Model not found at {}. Run `mgimind doctor --fix` to download it.",
                model_path.display()
            );
        }
        crate::embedder::require_ort()?;
        let mut slots = Vec::with_capacity(size);
        for _ in 0..size {
            slots.push(Arc::new(Mutex::new(build_session(model_path, intra_threads)?)));
        }
        let free = Arc::new((Mutex::new((0..size).collect()), Condvar::new()));
        Ok(Self { slots, free })
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Block until a session is free, then hand out an exclusive guard.
    pub fn acquire(&self) -> PoolGuard<'_> {
        let (lock, cvar) = &*self.free;
        let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
        while free.is_empty() {
            free = cvar.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        let idx = free.pop().expect("checked non-empty above");
        PoolGuard { pool: self, idx }
    }
}

impl PoolGuard<'_> {
    pub fn session(&self) -> &Mutex<Session> {
        &self.pool.slots[self.idx]
    }
}

impl Drop for PoolGuard<'_> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.pool.free;
        lock.lock().unwrap_or_else(|e| e.into_inner()).push(self.idx);
        cvar.notify_one();
    }
}

fn build_session(model_path: &Path, intra_threads: Option<usize>) -> Result<Session> {
    // Each builder step returns `ort::Error<SessionBuilder>`, which is not
    // Send+Sync, so a bare `?` into `anyhow::Error` fails to compile —
    // map_err every step (same pattern as the pre-pool embedder.rs/reranker.rs).
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("session builder: {e}"))?
        .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow!("opt level: {e}"))?;
    if let Some(n) = intra_threads {
        builder = builder
            .with_intra_threads(n.max(1))
            .map_err(|e| anyhow!("intra threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow!("inter threads: {e}"))?;
    }
    let session = builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("load ONNX model: {e}"))?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_path_errors_before_touching_ort() {
        match SessionPool::new(Path::new("/no/such/model.onnx"), 2, Some(2)) {
            Err(e) => assert!(e.to_string().contains("Model not found")),
            Ok(_) => panic!("expected an error for a missing model path"),
        }
    }
}
