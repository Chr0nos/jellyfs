//! Data blocks: aligned, LRU under a byte budget, shared in-flight downloads,
//! read-ahead.
//!
//! A file is split into blocks of `block_size` bytes; block `i` covers
//! `[i * block_size, (i + 1) * block_size)`, the last one clamped to the file.
//! Each block is one `Range` request. A block being downloaded is a shared
//! future: a second reader waits on it instead of requesting it again. A
//! failed block is not cached; its error goes to every waiter.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, join_all};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tracing::debug;

use crate::cli::ReadEndpoint;
use crate::jellyfin::model::MediaKind;
use crate::jellyfin::{ApiError, JellyfinClient};

/// `(inode, block index)`.
pub type BlockKey = (u64, u64);

#[derive(Debug, Clone)]
pub enum BlockError {
    Api(Arc<ApiError>),
    /// The download was cancelled (read-ahead of a released handle).
    Cancelled,
    /// The download task failed unexpectedly.
    Internal,
}

impl BlockError {
    pub fn errno(&self) -> i32 {
        match self {
            BlockError::Api(e) => e.errno(),
            BlockError::Cancelled | BlockError::Internal => libc::EIO,
        }
    }
}

impl std::fmt::Display for BlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockError::Api(e) => f.write_str(&e.chain()),
            BlockError::Cancelled => f.write_str("block download cancelled"),
            BlockError::Internal => f.write_str("block download task failed"),
        }
    }
}

type BlockResult = Result<Bytes, BlockError>;
type InFlight = Shared<BoxFuture<'static, BlockResult>>;

/// Which file a block belongs to.
#[derive(Debug, Clone)]
pub struct FileSource {
    pub ino: u64,
    pub item_id: String,
    pub media_source_id: String,
    pub size: u64,
    pub media: MediaKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// A read the kernel is waiting for: waits for a download slot.
    Kernel,
    /// Read-ahead: only uses a slot left free for kernel reads, else skipped.
    ReadAhead,
}

#[derive(Default)]
struct State {
    blocks: HashMap<BlockKey, (Bytes, u64)>,
    /// LRU order: tick → key.
    lru: BTreeMap<u64, BlockKey>,
    tick: u64,
    used: u64,
    inflight: HashMap<BlockKey, InFlight>,
}

impl State {
    fn touch(&mut self, key: BlockKey) -> Option<Bytes> {
        let tick = self.tick + 1;
        let (data, old) = self.blocks.get_mut(&key)?;
        let data = data.clone();
        let old = std::mem::replace(old, tick);
        self.tick = tick;
        self.lru.remove(&old);
        self.lru.insert(tick, key);
        Some(data)
    }

    fn insert(&mut self, key: BlockKey, data: Bytes, budget: u64) {
        let len = data.len() as u64;
        if len > budget {
            return;
        }
        if let Some((old, tick)) = self.blocks.remove(&key) {
            self.used -= old.len() as u64;
            self.lru.remove(&tick);
        }
        while self.used + len > budget {
            let Some((_, victim)) = self.lru.pop_first() else {
                break;
            };
            if let Some((old, _)) = self.blocks.remove(&victim) {
                self.used -= old.len() as u64;
            }
        }
        self.tick += 1;
        self.lru.insert(self.tick, key);
        self.blocks.insert(key, (data, self.tick));
        self.used += len;
    }
}

pub struct BlockCache {
    client: Arc<JellyfinClient>,
    route: ReadEndpoint,
    block_size: u64,
    budget: u64,
    fetch_slots: Arc<Semaphore>,
    /// Slots read-ahead must leave free for kernel reads.
    reserved_for_kernel: usize,
    rt: Handle,
    state: Mutex<State>,
}

impl BlockCache {
    pub fn new(
        client: Arc<JellyfinClient>,
        route: ReadEndpoint,
        block_size: u64,
        budget: u64,
        max_fetches: usize,
        rt: Handle,
    ) -> Arc<Self> {
        let max_fetches = max_fetches.max(1);
        Arc::new(Self {
            client,
            route,
            block_size: block_size.max(1),
            budget,
            fetch_slots: Arc::new(Semaphore::new(max_fetches)),
            reserved_for_kernel: (max_fetches / 4).max(1).min(max_fetches - 1),
            rt,
            state: Mutex::new(State::default()),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    /// Bytes currently held in the cache.
    pub fn used_bytes(&self) -> u64 {
        self.state().used
    }

    /// Number of blocks in a file of `size` bytes.
    pub fn block_count(&self, size: u64) -> u64 {
        size.div_ceil(self.block_size)
    }

    /// Blocks touched by the inclusive byte range `start..=end`.
    pub fn blocks_of(&self, start: u64, end: u64) -> Range<u64> {
        start / self.block_size..end / self.block_size + 1
    }

    /// A cached block, marking it recently used.
    pub fn get(&self, key: BlockKey) -> Option<Bytes> {
        self.state().touch(key)
    }

    /// Whether a block is cached or being downloaded.
    pub fn is_present(&self, key: BlockKey) -> bool {
        let s = self.state();
        s.blocks.contains_key(&key) || s.inflight.contains_key(&key)
    }

    /// The bytes `start..=end` if every block they touch is cached.
    pub fn read_cached(&self, src: &FileSource, start: u64, end: u64) -> Option<Bytes> {
        let blocks = self.blocks_of(start, end);
        let first = blocks.start;
        let mut s = self.state();
        let data: Option<Vec<Bytes>> = blocks.map(|i| s.touch((src.ino, i))).collect();
        drop(s);
        Some(assemble(&data?, first, self.block_size, start, end))
    }

    /// Read `start..=end` (clamped by the caller to the file), downloading
    /// missing blocks. A block cancelled under us is requested once more.
    pub async fn read(
        self: &Arc<Self>,
        src: &FileSource,
        start: u64,
        end: u64,
    ) -> Result<Bytes, BlockError> {
        let blocks = self.blocks_of(start, end);
        let first = blocks.start;
        let futs = blocks.map(|i| {
            let this = self.clone();
            async move {
                match this.fetch(src, i, Priority::Kernel) {
                    Some((fut, _)) => match fut.await {
                        Err(BlockError::Cancelled) => match this.fetch(src, i, Priority::Kernel) {
                            Some((fut, _)) => fut.await,
                            None => Err(BlockError::Internal),
                        },
                        other => other,
                    },
                    None => Err(BlockError::Internal),
                }
            }
        });
        let data: Vec<Bytes> = join_all(futs).await.into_iter().collect::<Result<_, _>>()?;
        Ok(assemble(&data, first, self.block_size, start, end))
    }

    /// Inclusive byte range of block `index` in a file of `size` bytes.
    pub fn block_range(&self, index: u64, size: u64) -> Option<(u64, u64)> {
        let start = index.checked_mul(self.block_size)?;
        (start < size).then(|| (start, start.saturating_add(self.block_size).min(size) - 1))
    }

    /// Start (or join) the download of block `index`. Returns the shared
    /// result and an abort handle for the download task; `None` for a
    /// read-ahead when no download slot is free, or past the end of the file.
    pub fn fetch(
        self: &Arc<Self>,
        src: &FileSource,
        index: u64,
        priority: Priority,
    ) -> Option<(InFlight, Option<AbortHandle>)> {
        let key = (src.ino, index);
        let (start, end) = self.block_range(index, src.size)?;
        let mut s = self.state();
        if let Some(data) = s.touch(key) {
            return Some((futures::future::ready(Ok(data)).boxed().shared(), None));
        }
        if let Some(f) = s.inflight.get(&key) {
            return Some((f.clone(), None));
        }
        let permit = match priority {
            Priority::Kernel => None,
            Priority::ReadAhead => {
                if self.fetch_slots.available_permits() <= self.reserved_for_kernel {
                    return None;
                }
                Some(self.fetch_slots.clone().try_acquire_owned().ok()?)
            }
        };
        let this = self.clone();
        let (item, source, media) = (src.item_id.clone(), src.media_source_id.clone(), src.media);
        let task = self.rt.spawn(async move {
            let _permit = match permit {
                Some(p) => p,
                None => this
                    .fetch_slots
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| BlockError::Internal)?,
            };
            debug!(ino = key.0, block = key.1, ?priority, "fetching block");
            let res = this
                .client
                .read_range(this.route, media, &item, &source, start, end)
                .await
                .map_err(|e| BlockError::Api(Arc::new(e)));
            let mut s = this.state();
            s.inflight.remove(&key);
            if let Ok(data) = &res {
                s.insert(key, data.clone(), this.budget);
            }
            res
        });
        let abort = task.abort_handle();
        let this = self.clone();
        let fut: InFlight = async move {
            match task.await {
                Ok(r) => r,
                Err(e) => {
                    // The task never got to clean up after itself.
                    this.state().inflight.remove(&key);
                    Err(if e.is_cancelled() {
                        BlockError::Cancelled
                    } else {
                        BlockError::Internal
                    })
                }
            }
        }
        .boxed()
        .shared();
        s.inflight.insert(key, fut.clone());
        Some((fut, Some(abort)))
    }

    /// Start read-ahead downloads for `blocks` of `src`, skipping blocks that
    /// are cached or already downloading. Returns the abort handles.
    pub fn prefetch(self: &Arc<Self>, src: &FileSource, blocks: Range<u64>) -> Vec<AbortHandle> {
        let mut handles = Vec::new();
        for i in blocks {
            if self.is_present((src.ino, i)) {
                continue;
            }
            match self.fetch(src, i, Priority::ReadAhead) {
                Some((_, Some(h))) => handles.push(h),
                Some((_, None)) => {}
                None => break, // no free slot: kernel reads come first
            }
        }
        handles
    }
}

/// Bytes `start..=end` out of consecutive blocks starting at block `first`.
/// A block shorter than `block_size` ends the data early (short read).
pub fn assemble(blocks: &[Bytes], first: u64, block_size: u64, start: u64, end: u64) -> Bytes {
    if let [only] = blocks {
        let base = first * block_size;
        let from = (start.saturating_sub(base) as usize).min(only.len());
        let to = ((end + 1).saturating_sub(base) as usize).min(only.len());
        return only.slice(from..to.max(from));
    }
    let mut out = Vec::with_capacity((end + 1 - start) as usize);
    for (k, b) in blocks.iter().enumerate() {
        let base = (first + k as u64) * block_size;
        let from = (start.max(base) - base) as usize;
        let to = ((end + 1).min(base + b.len() as u64)).saturating_sub(base) as usize;
        if from < to {
            out.extend_from_slice(&b[from..to]);
        }
        if (b.len() as u64) < block_size {
            break;
        }
    }
    Bytes::from(out)
}

/// Per-open-file sequential-read detection for read-ahead.
#[derive(Debug, Default, Clone)]
pub struct SeqState {
    last_block: Option<u64>,
    streak: u32,
}

/// Sequential reads needed after a seek (or open) before reading ahead.
pub const SEQUENTIAL_READS_BEFORE_READAHEAD: u32 = 2;

impl SeqState {
    /// Record a read touching blocks `first..=last` of a file with
    /// `block_count` blocks; returns the blocks to read ahead (maybe empty).
    /// A read is sequential when it starts in the last block read or the next
    /// one; any other read is a seek and resets the streak.
    pub fn on_read(
        &mut self,
        first: u64,
        last: u64,
        block_count: u64,
        readahead: u64,
    ) -> Range<u64> {
        let sequential = matches!(self.last_block, Some(l) if first == l || first == l + 1);
        self.streak = if sequential {
            self.streak.saturating_add(1)
        } else {
            0
        };
        self.last_block = Some(last);
        if self.streak < SEQUENTIAL_READS_BEFORE_READAHEAD || readahead == 0 {
            return 0..0;
        }
        let from = (last + 1).min(block_count);
        from..(from + readahead).min(block_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(range: Range<u8>) -> Bytes {
        Bytes::from(range.collect::<Vec<u8>>())
    }

    #[test]
    fn assemble_single_and_spanning() {
        // block size 10; blocks 2 and 3 hold bytes 20..30 and 30..40 (values = offset).
        let b2 = b(20..30);
        let b3 = b(30..40);
        assert_eq!(
            &assemble(std::slice::from_ref(&b2), 2, 10, 22, 25)[..],
            &[22, 23, 24, 25]
        );
        assert_eq!(
            &assemble(&[b2.clone(), b3.clone()], 2, 10, 28, 31)[..],
            &[28, 29, 30, 31]
        );
        assert_eq!(assemble(&[b2, b3], 2, 10, 20, 39).len(), 20);
    }

    #[test]
    fn assemble_partial_last_block() {
        // File of 35 bytes, block size 10: last block 3 holds 30..35.
        let b3 = b(30..35);
        assert_eq!(
            &assemble(std::slice::from_ref(&b3), 3, 10, 32, 34)[..],
            &[32, 33, 34]
        );
        // Asking past the data yields a short read, never a panic.
        assert_eq!(&assemble(&[b3], 3, 10, 32, 39)[..], &[32, 33, 34]);
    }

    #[test]
    fn block_math() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let client = Arc::new(
            crate::jellyfin::JellyfinClient::new(crate::jellyfin::ClientConfig {
                server: reqwest::Url::parse("http://127.0.0.1:9").unwrap(),
                username: "u".into(),
                password: secrecy::SecretString::from(String::new()),
                device_name: "h".into(),
                device_id: "d".into(),
                connect_timeout: std::time::Duration::from_secs(1),
                read_timeout: std::time::Duration::from_secs(1),
                retries: 0,
            })
            .unwrap(),
        );
        let c = BlockCache::new(
            client,
            ReadEndpoint::Stream,
            10,
            100,
            8,
            rt.handle().clone(),
        );
        assert_eq!(c.blocks_of(0, 9), 0..1);
        assert_eq!(c.blocks_of(5, 14), 0..2);
        assert_eq!(c.blocks_of(10, 10), 1..2);
        assert_eq!(c.block_count(0), 0);
        assert_eq!(c.block_count(5), 1);
        assert_eq!(c.block_count(10), 1);
        assert_eq!(c.block_count(11), 2);
        assert_eq!(c.block_range(0, 5), Some((0, 4))); // file smaller than a block
        assert_eq!(c.block_range(3, 35), Some((30, 34))); // partial last block
        assert_eq!(c.block_range(4, 35), None); // past the end
        assert_eq!(c.block_range(0, 0), None); // empty file
    }

    #[test]
    fn lru_respects_budget() {
        let mut s = State::default();
        for i in 0..5u64 {
            s.insert((1, i), Bytes::from(vec![0u8; 10]), 30);
        }
        assert_eq!(s.used, 30);
        assert!(s.blocks.contains_key(&(1, 4)) && !s.blocks.contains_key(&(1, 1)));
        // Touching block 2 protects it from the next eviction.
        assert!(s.touch((1, 2)).is_some());
        s.insert((1, 5), Bytes::from(vec![0u8; 10]), 30);
        assert!(s.blocks.contains_key(&(1, 2)));
        assert!(!s.blocks.contains_key(&(1, 3)));
        // A block larger than the budget is never cached.
        s.insert((1, 9), Bytes::from(vec![0u8; 31]), 30);
        assert!(!s.blocks.contains_key(&(1, 9)));
        assert_eq!(s.used, 30);
    }

    #[test]
    fn readahead_after_two_sequential_reads() {
        let mut s = SeqState::default();
        // Open: first read is not sequential.
        assert_eq!(s.on_read(0, 0, 100, 2), 0..0);
        assert_eq!(s.on_read(0, 0, 100, 2), 0..0); // 1st sequential
        assert_eq!(s.on_read(0, 1, 100, 2), 2..4); // 2nd sequential → read ahead
        assert_eq!(s.on_read(1, 1, 100, 2), 2..4);
        assert_eq!(s.on_read(2, 2, 100, 2), 3..5);
    }

    #[test]
    fn seek_resets_readahead() {
        let mut s = SeqState::default();
        for _ in 0..3 {
            s.on_read(0, 0, 100, 2);
        }
        // Probe the end of the file (MKV index): no read-ahead.
        assert_eq!(s.on_read(99, 99, 100, 2), 0..0);
        // Seek to the middle, then play: read-ahead resumes on the 2nd sequential read.
        assert_eq!(s.on_read(50, 50, 100, 2), 0..0);
        assert_eq!(s.on_read(50, 50, 100, 2), 0..0);
        assert_eq!(s.on_read(50, 51, 100, 2), 52..54);
    }

    #[test]
    fn readahead_clamped_to_file() {
        let mut s = SeqState::default();
        for _ in 0..3 {
            s.on_read(8, 8, 10, 4);
        }
        assert_eq!(s.on_read(9, 9, 10, 4), 10..10);
        assert_eq!(s.on_read(9, 9, 10, 0), 0..0);
    }
}
