//! Cross-request micro-batching.
//!
//! Many small embed/rerank calls arriving close together are coalesced into
//! one padded ONNX pass instead of N separate ones — the throughput win the
//! shared compute service needs under many concurrent users. Used only by
//! `compute.rs`; the default size-1 engine wrapper used by `mcp`/`serve-http`
//! does not batch across requests, so single-user behaviour is unchanged.
//!
//! A batch is collected until `max_items` or `max_weight` is reached, or
//! `window` elapses since the first item of the batch arrived — whichever
//! comes first. The bounded channel IS the backpressure: a full queue makes
//! `submit` return an error immediately (caller turns that into 503), and a
//! stuck worker makes `submit` time out after `wait_budget` (caller turns
//! that into 503 + Retry-After) rather than queuing forever.

use anyhow::{Result, anyhow};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy, Debug)]
pub struct BatchConfig {
    pub max_items: usize,
    pub max_weight: usize,
    pub window: Duration,
    pub queue_capacity: usize,
}

struct Job<I, O> {
    input: I,
    weight: usize,
    reply: oneshot::Sender<Result<O>>,
}

pub struct Batcher<I, O> {
    tx: mpsc::Sender<Job<I, O>>,
    capacity: usize,
    /// Approximate queue depth for /metrics — exact to within one in-flight
    /// send/recv race, which is fine for an observability counter.
    depth: Arc<AtomicUsize>,
}

impl<I, O> Batcher<I, O>
where
    I: Send + 'static,
    O: Send + 'static,
{
    /// Start the background worker loop. `worker` runs on a blocking thread
    /// (via `spawn_blocking`) and must return exactly one `Result` per input,
    /// in the same order — a mismatched length panics the batch (caught and
    /// turned into an error for every waiting caller, never a lost reply).
    pub fn spawn<F>(cfg: BatchConfig, worker: F) -> Self
    where
        F: Fn(Vec<I>) -> Vec<Result<O>> + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::channel::<Job<I, O>>(cfg.queue_capacity.max(1));
        let depth = Arc::new(AtomicUsize::new(0));
        let depth_bg = depth.clone();
        tokio::spawn(run_batch_loop(rx, cfg, Arc::new(worker), depth_bg));
        Self {
            tx,
            capacity: cfg.queue_capacity.max(1),
            depth,
        }
    }

    pub fn queue_capacity(&self) -> usize {
        self.capacity
    }

    pub fn queue_depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }

    /// Submit one item and wait for its batch to run, up to `wait_budget`. A
    /// full queue is immediate backpressure; a slow worker is a timeout —
    /// both map to the same "try again" error for the HTTP layer to turn
    /// into 503 + Retry-After.
    pub async fn submit(&self, input: I, weight: usize, wait_budget: Duration) -> Result<O> {
        let (reply, rx) = oneshot::channel();
        let job = Job {
            input,
            weight,
            reply,
        };
        // Count before the send is visible to the worker loop, not after: the
        // loop can dequeue and decrement the instant `try_send` succeeds, and
        // incrementing afterwards would race that decrement (usize underflow).
        self.depth.fetch_add(1, Ordering::Relaxed);
        if self.tx.try_send(job).is_err() {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(anyhow!("queue full, try again"));
        }
        match tokio::time::timeout(wait_budget, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow!("batch worker dropped the reply")),
            Err(_) => Err(anyhow!("timed out waiting for a free batch slot")),
        }
    }
}

async fn run_batch_loop<I, O, F>(
    mut rx: mpsc::Receiver<Job<I, O>>,
    cfg: BatchConfig,
    worker: Arc<F>,
    depth: Arc<AtomicUsize>,
) where
    I: Send + 'static,
    O: Send + 'static,
    F: Fn(Vec<I>) -> Vec<Result<O>> + Send + Sync + 'static,
{
    loop {
        let Some(first) = rx.recv().await else { break };
        depth.fetch_sub(1, Ordering::Relaxed);
        let mut inputs = vec![first.input];
        let mut weights = vec![first.weight];
        let mut replies = vec![first.reply];
        let mut total_weight = first.weight;
        let deadline = tokio::time::Instant::now() + cfg.window;

        while inputs.len() < cfg.max_items && total_weight < cfg.max_weight {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(job)) => {
                    depth.fetch_sub(1, Ordering::Relaxed);
                    total_weight += job.weight;
                    weights.push(job.weight);
                    inputs.push(job.input);
                    replies.push(job.reply);
                }
                _ => break,
            }
        }

        let n = inputs.len();
        let worker = worker.clone();
        let outcome = tokio::task::spawn_blocking(move || worker(inputs)).await;
        match outcome {
            Ok(outputs) if outputs.len() == n => {
                for (reply, out) in replies.into_iter().zip(outputs) {
                    let _ = reply.send(out);
                }
            }
            Ok(_) => {
                // Worker returned the wrong number of outputs — a bug in the
                // closure, not a request failure. Fail every waiter in the
                // batch rather than guessing which output belongs to whom.
                for reply in replies {
                    let _ = reply.send(Err(anyhow!("batch worker returned a mismatched count")));
                }
            }
            Err(e) => {
                for reply in replies {
                    let _ = reply.send(Err(anyhow!("batch worker panicked: {e}")));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batches_concurrent_submits_into_one_worker_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        let batcher: Batcher<i32, i32> = Batcher::spawn(
            BatchConfig {
                max_items: 32,
                max_weight: usize::MAX,
                window: Duration::from_millis(50),
                queue_capacity: 64,
            },
            move |items: Vec<i32>| {
                calls_bg.fetch_add(1, Ordering::Relaxed);
                items.into_iter().map(|i| Ok(i * 2)).collect()
            },
        );
        let batcher = Arc::new(batcher);
        let mut handles = Vec::new();
        for i in 0..8 {
            let b = batcher.clone();
            handles.push(tokio::spawn(async move {
                b.submit(i, 1, Duration::from_secs(1)).await.unwrap()
            }));
        }
        let mut results: Vec<i32> = Vec::new();
        for h in handles {
            results.push(h.await.unwrap());
        }
        results.sort_unstable();
        assert_eq!(results, (0..8).map(|i| i * 2).collect::<Vec<_>>());
        // 8 fast concurrent submits inside the 50ms window should land in a
        // single worker call far more often than not; assert the coalescing
        // actually happened at least once instead of one call per item.
        assert!(calls.load(Ordering::Relaxed) < 8);
    }

    #[tokio::test]
    async fn full_queue_is_immediate_backpressure() {
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let gate_rx = std::sync::Mutex::new(Some(gate_rx));
        let batcher: Arc<Batcher<i32, i32>> = Arc::new(Batcher::spawn(
            BatchConfig {
                max_items: 1,
                max_weight: usize::MAX,
                window: Duration::from_millis(5),
                queue_capacity: 1,
            },
            move |items: Vec<i32>| {
                // Block the sole worker call until the test releases it, so
                // the channel buffer stays occupied by the next job.
                if let Some(rx) = gate_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                items.into_iter().map(Ok).collect()
            },
        ));

        // job 1: picked up by the worker loop immediately and blocks there.
        let b1 = batcher.clone();
        let h1 = tokio::spawn(async move { b1.submit(1, 1, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // job 2: fits in the now-empty channel buffer (capacity 1).
        let b2 = batcher.clone();
        let h2 = tokio::spawn(async move { b2.submit(2, 1, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // job 3: the buffer is occupied by job 2 and the worker is still
        // blocked on job 1 — try_send must fail immediately, not queue.
        let err = batcher.submit(3, 1, Duration::from_millis(50)).await;
        assert!(err.is_err(), "third submit should hit backpressure");

        let _ = gate_tx.send(());
        let _ = h1.await;
        let _ = h2.await;
    }
}
