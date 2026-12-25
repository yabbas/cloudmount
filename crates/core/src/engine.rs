//! Remote byte fetching: HTTP range requests, a shared block cache with
//! in-flight de-duplication, and sequential read-ahead for streaming.
//!
//! A remote file is never downloaded as a whole. Every read maps to one or
//! more fixed-size blocks (`block_size`, default 2 MiB); each block is a
//! single `Range: bytes=a-b` request, cached in memory (LRU, size-bounded).
//! When reads arrive sequentially (video playback, Explorer copy), the next
//! `readahead` blocks are requested in the background.

use crate::error::{Error, Result};
use crate::source::RandomRead;
use async_trait::async_trait;
use bytes::Bytes;
use moka::future::Cache;
use parking_lot::Mutex;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::Semaphore;

/// A concrete URL (plus headers) a file can be range-read from right now.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// How long the URL can be reused before resolving again.
    pub valid_for: Option<Duration>,
}

/// Produces a direct URL for a remote file (unlocking AllDebrid links,
/// attaching OAuth tokens, following GitHub asset redirects, ...).
#[async_trait]
pub trait Resolver: Send + Sync {
    async fn resolve(&self) -> Result<Resolved>;
}

pub struct EngineOptions {
    pub block_size: u64,
    pub cache_bytes: u64,
    pub readahead: u32,
    pub max_connections: usize,
}

pub struct Engine {
    rt: Runtime,
    pub client: reqwest::Client,
    blocks: Cache<(u64, u64), Bytes>,
    block_size: u64,
    readahead: u32,
    permits: Arc<Semaphore>,
    pub stats: Stats,
}

#[derive(Default)]
pub struct Stats {
    pub http_requests: AtomicU64,
    pub bytes_fetched: AtomicU64,
}

impl Engine {
    pub fn new(opts: EngineOptions) -> anyhow::Result<Arc<Self>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("cloudmount-io")
            .build()?;
        let client = reqwest::Client::builder()
            .user_agent(concat!("cloudmount/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(opts.max_connections)
            .build()?;
        let blocks = Cache::builder()
            .weigher(|_k: &(u64, u64), v: &Bytes| v.len().max(1).min(u32::MAX as usize) as u32)
            .max_capacity(opts.cache_bytes)
            .build();
        Ok(Arc::new(Self {
            rt,
            client,
            blocks,
            block_size: opts.block_size.max(64 * 1024),
            readahead: opts.readahead,
            permits: Arc::new(Semaphore::new(opts.max_connections.max(1))),
            stats: Stats::default(),
        }))
    }

    pub fn handle(&self) -> &Handle {
        self.rt.handle()
    }

    /// Run a future to completion from a non-async thread.
    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        debug_assert!(
            Handle::try_current().is_err(),
            "Vfs/Engine sync API called from inside the tokio runtime"
        );
        self.rt.block_on(f)
    }

    pub fn block_size(&self) -> u64 {
        self.block_size
    }
}

/// A remote file addressed via a `Resolver`. Shared by all open handles of
/// the same file so URL resolution happens once.
pub struct HttpFile {
    pub key: u64,
    pub size: u64,
    resolver: Arc<dyn Resolver>,
    current: tokio::sync::Mutex<Option<(Resolved, Instant)>>,
}

impl HttpFile {
    pub fn new(key: u64, size: u64, resolver: Arc<dyn Resolver>) -> Self {
        Self {
            key,
            size,
            resolver,
            current: tokio::sync::Mutex::new(None),
        }
    }

    async fn resolved(&self, force: bool) -> Result<Resolved> {
        let mut cur = self.current.lock().await;
        if !force && let Some((r, at)) = cur.as_ref() {
            let fresh = r.valid_for.map(|v| at.elapsed() < v).unwrap_or(true);
            if fresh {
                return Ok(r.clone());
            }
        }
        let r = self.resolver.resolve().await?;
        *cur = Some((r.clone(), Instant::now()));
        Ok(r)
    }

    /// Fetch bytes `[start, end)` with a single range request (with retries
    /// and one re-resolve on auth/expiry errors).
    async fn fetch(&self, engine: &Engine, start: u64, end: u64) -> Result<Bytes> {
        let _permit = engine.permits.acquire().await.map_err(Error::remote)?;
        let mut force = false;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let r = self.resolved(force).await?;
            let mut req = engine.client.get(&r.url).header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", start, end - 1),
            );
            for (k, v) in &r.headers {
                req = req.header(k, v);
            }
            engine.stats.http_requests.fetch_add(1, Ordering::Relaxed);
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if attempt < 4 => {
                    tracing::warn!("range fetch failed ({e}), retrying");
                    tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status().as_u16();
            match status {
                206 => {
                    let body = resp.bytes().await?;
                    engine
                        .stats
                        .bytes_fetched
                        .fetch_add(body.len() as u64, Ordering::Relaxed);
                    return Ok(body);
                }
                200 if start == 0 => {
                    // Server ignored Range. Take the prefix we need and stop.
                    let mut out = Vec::with_capacity((end - start) as usize);
                    let mut resp = resp;
                    while let Some(chunk) = resp.chunk().await? {
                        out.extend_from_slice(&chunk);
                        if out.len() as u64 >= end {
                            break;
                        }
                    }
                    out.truncate(end as usize);
                    engine
                        .stats
                        .bytes_fetched
                        .fetch_add(out.len() as u64, Ordering::Relaxed);
                    return Ok(Bytes::from(out));
                }
                200 => {
                    return Err(Error::Unsupported(
                        "server does not support HTTP range requests".into(),
                    ));
                }
                416 => return Ok(Bytes::new()),
                401 | 403 | 404 | 410 if !force => {
                    // Expired unlock link / token: resolve again once.
                    force = true;
                    continue;
                }
                429 | 500..=599 if attempt < 5 => {
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(attempt as u64);
                    tokio::time::sleep(Duration::from_secs(wait.min(30))).await;
                    continue;
                }
                _ => {
                    let text = resp.text().await.unwrap_or_default();
                    return Err(Error::remote(format!(
                        "HTTP {status} for range {start}-{end}: {}",
                        text.chars().take(200).collect::<String>()
                    )));
                }
            }
        }
    }
}

async fn get_block(engine: Arc<Engine>, file: Arc<HttpFile>, idx: u64) -> Result<Bytes> {
    let bs = engine.block_size;
    let start = idx * bs;
    let end = (start + bs).min(file.size);
    if start >= end {
        return Ok(Bytes::new());
    }
    let e2 = engine.clone();
    engine
        .blocks
        .try_get_with(
            (file.key, idx),
            async move { file.fetch(&e2, start, end).await },
        )
        .await
        .map_err(|e: Arc<Error>| Error::remote(e.to_string()))
}

/// Synchronous random-access view of a remote file, through the cache.
pub struct RemoteSource {
    engine: Arc<Engine>,
    file: Arc<HttpFile>,
    /// End offset of the previous read, for sequential-access detection.
    last_end: AtomicU64,
    /// Highest block already scheduled for read-ahead.
    ahead: Mutex<u64>,
}

impl RemoteSource {
    pub fn new(engine: Arc<Engine>, file: Arc<HttpFile>) -> Self {
        Self {
            engine,
            file,
            last_end: AtomicU64::new(u64::MAX),
            ahead: Mutex::new(0),
        }
    }

    fn schedule_readahead(&self, from_block: u64) {
        let n = self.engine.readahead as u64;
        if n == 0 {
            return;
        }
        let last_block = self.file.size.saturating_sub(1) / self.engine.block_size;
        let mut ahead = self.ahead.lock();
        let start = (*ahead + 1).max(from_block + 1);
        let stop = (from_block + n).min(last_block);
        for idx in start..=stop {
            let (e, f) = (self.engine.clone(), self.file.clone());
            self.engine.handle().spawn(async move {
                if let Err(err) = get_block(e, f, idx).await {
                    tracing::debug!("read-ahead block {idx} failed: {err}");
                }
            });
        }
        if stop >= start {
            *ahead = stop;
        }
    }
}

impl RandomRead for RemoteSource {
    fn size(&self) -> u64 {
        self.file.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.file.size;
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let bs = self.engine.block_size;
        let want = (buf.len() as u64).min(size - offset) as usize;
        let first = offset / bs;
        let last = (offset + want as u64 - 1) / bs;

        let sequential = self.last_end.load(Ordering::Relaxed) == offset;
        // Random jump (e.g. seeking in a video): reset the read-ahead window.
        if !sequential {
            *self.ahead.lock() = first;
        }

        // Fetch every block this read touches, concurrently.
        let blocks: Vec<Bytes> = self
            .engine
            .block_on(async {
                // Collect first so every block task is spawned before awaiting.
                let futs: Vec<_> = (first..=last)
                    .map(|i| {
                        let h = self.engine.handle().spawn(get_block(
                            self.engine.clone(),
                            self.file.clone(),
                            i,
                        ));
                        async move { h.await.map_err(Error::remote)? }
                    })
                    .collect();
                futures_join_all(futs).await
            })
            .map_err(io::Error::from)?;

        let mut copied = 0usize;
        let mut pos = offset;
        for (i, data) in (first..=last).zip(blocks.iter()) {
            let in_off = (pos - i * bs) as usize;
            if in_off >= data.len() {
                break;
            }
            let n = (data.len() - in_off).min(want - copied);
            buf[copied..copied + n].copy_from_slice(&data[in_off..in_off + n]);
            copied += n;
            pos += n as u64;
            if copied == want {
                break;
            }
        }
        self.last_end
            .store(offset + copied as u64, Ordering::Relaxed);
        if sequential || offset == 0 {
            self.schedule_readahead(last);
        }
        Ok(copied)
    }
}

/// Tiny join_all to avoid pulling in the `futures` crate.
async fn futures_join_all<I, F, T>(futs: I) -> Result<Vec<T>>
where
    I: IntoIterator<Item = F>,
    F: std::future::Future<Output = Result<T>>,
{
    let mut out = Vec::new();
    // Tasks are already spawned, so awaiting sequentially still runs them in
    // parallel.
    for f in futs {
        out.push(f.await?);
    }
    Ok(out)
}
