//! The mounted filesystem: a platform-neutral [`Core`] (metadata lookups, open
//! handles, reads with read-ahead, all within the per-operation deadline) and
//! one frontend per platform that adapts it to the kernel interface:
//! [`linux::JellyFsLinux`] (FUSE, via fuser) and [`windows::JellyFsWindows`]
//! (WinFsp).
//!
//! Errors are `errno` values (`libc::E*`); each frontend maps them to its own
//! error type.

#[cfg(unix)]
pub mod linux;
#[cfg(windows)]
pub mod windows;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use tokio::task::AbortHandle;
use tracing::{debug, warn};

use crate::block_cache::{BlockCache, FileSource, SeqState};
use crate::meta_cache::{Child, MetaCache, MetaError, Node};
use crate::tree::{EntryKind, ROOT_INO};

/// `st_blksize` reported for files.
pub const FILE_BLKSIZE: u32 = 131_072;

#[derive(Debug, Clone)]
pub struct FsConfig {
    /// Owner reported for every node (unused on Windows).
    pub uid: u32,
    pub gid: u32,
    /// Fallback time for nodes without `DateCreated`.
    pub mount_time: SystemTime,
    /// Overall deadline of one operation.
    pub op_timeout: Duration,
    /// Block size of the data cache, used as the kernel read-ahead.
    pub block_size: u32,
    /// Blocks fetched ahead on sequential reads.
    pub readahead: u64,
}

/// Per-open-file state.
#[derive(Debug, Default)]
struct OpenFile {
    seq: SeqState,
    /// Read-ahead downloads started for this handle, cancelled on release.
    readahead: Vec<AbortHandle>,
}

/// What every frontend shares: the caches, the open handles and the
/// operations built on them.
pub struct Core {
    pub meta: MetaCache,
    pub blocks: Arc<BlockCache>,
    cfg: FsConfig,
    handles: Mutex<HashMap<u64, OpenFile>>,
    next_fh: AtomicU64,
}

impl Core {
    pub fn new(meta: MetaCache, blocks: Arc<BlockCache>, cfg: FsConfig) -> Self {
        Self {
            meta,
            blocks,
            cfg,
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
        }
    }

    pub fn cfg(&self) -> &FsConfig {
        &self.cfg
    }

    /// Modification time of a node (the mount time when unknown).
    pub fn mtime(&self, node: &Node) -> SystemTime {
        node.mtime.unwrap_or(self.cfg.mount_time)
    }

    /// Load `ino`'s listing within the operation deadline.
    pub async fn ensure_loaded(&self, ino: u64) -> Result<(), i32> {
        match tokio::time::timeout(self.cfg.op_timeout, self.meta.ensure_loaded(ino)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                log_meta_error(ino, &e);
                Err(e.errno())
            }
            Err(_) => {
                warn!(ino, "folder load timed out");
                Err(libc::EIO)
            }
        }
    }

    /// `parent`'s child called `name`, loading the listing if needed.
    pub async fn lookup(&self, parent: u64, name: &str) -> Result<(u64, Node), i32> {
        if let Some(res) = self.meta.cached_lookup(parent, name) {
            return res.map_err(|e| e.errno());
        }
        self.ensure_loaded(parent).await?;
        self.meta
            .cached_lookup(parent, name)
            .unwrap_or(Err(MetaError::NotFound))
            .map_err(|e| e.errno())
    }

    /// `ino`'s children, loading the listing if needed.
    pub async fn children(&self, ino: u64) -> Result<Arc<Vec<Child>>, i32> {
        if let Some(res) = self.meta.cached_children(ino) {
            return res.map_err(|e| e.errno());
        }
        self.ensure_loaded(ino).await?;
        match self.meta.cached_children(ino) {
            Some(res) => res.map_err(|e| e.errno()),
            None => Err(libc::EIO),
        }
    }

    /// The node at `path` (components separated by `\` or `/`, from the
    /// root), loading each folder on the way.
    pub async fn resolve(&self, path: &str) -> Result<(u64, Node), i32> {
        let mut ino = ROOT_INO;
        let mut node = self.meta.node(ROOT_INO).ok_or(libc::ENOENT)?;
        for name in path.split(['\\', '/']).filter(|c| !c.is_empty()) {
            (ino, node) = self.lookup(ino, name).await?;
        }
        Ok((ino, node))
    }

    /// Register a new open file and return its handle.
    pub fn open_handle(&self) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut h) = self.handles.lock() {
            h.insert(fh, OpenFile::default());
        }
        fh
    }

    /// Forget a handle and cancel its read-ahead downloads.
    pub fn release(&self, fh: u64) {
        let state = self.handles.lock().ok().and_then(|mut h| h.remove(&fh));
        for task in state.map(|s| s.readahead).unwrap_or_default() {
            task.abort();
        }
    }

    /// What a read of `ino` needs: `ENOENT` if unknown, `EISDIR` for folders.
    pub fn file_source(&self, ino: u64) -> Result<FileSource, i32> {
        match self.meta.node(ino) {
            None => Err(libc::ENOENT),
            Some(Node {
                kind: EntryKind::File(f),
                ..
            }) => Ok(FileSource {
                ino,
                item_id: f.item_id,
                media_source_id: f.media_source_id,
                size: f.size,
                media: f.media,
            }),
            Some(_) => Err(libc::EISDIR),
        }
    }

    /// Update the handle's sequential-read state and start read-ahead.
    pub fn schedule_readahead(&self, fh: u64, src: &FileSource, start: u64, end: u64) {
        let blocks = self.blocks.blocks_of(start, end);
        let count = self.blocks.block_count(src.size);
        let plan = match self.handles.lock() {
            Ok(mut h) => match h.get_mut(&fh) {
                Some(of) => of
                    .seq
                    .on_read(blocks.start, blocks.end - 1, count, self.cfg.readahead),
                None => return,
            },
            Err(_) => return,
        };
        if plan.is_empty() {
            return;
        }
        let started = self.blocks.prefetch(src, plan);
        if let Ok(mut h) = self.handles.lock()
            && let Some(of) = h.get_mut(&fh)
        {
            of.readahead.retain(|t| !t.is_finished());
            of.readahead.extend(started);
        }
    }

    /// Bytes `start..=end` of `src`, within the operation deadline. A file
    /// gone from the server invalidates its folder's listing.
    pub async fn read(&self, src: &FileSource, start: u64, end: u64) -> Result<Bytes, i32> {
        let ino = src.ino;
        match tokio::time::timeout(self.cfg.op_timeout, self.blocks.read(src, start, end)).await {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(e)) => {
                warn!(ino, start, end, error = %e, "read failed");
                if e.errno() == libc::ENOENT {
                    self.meta.invalidate_parent_of(ino);
                }
                Err(e.errno())
            }
            Err(_) => {
                warn!(ino, start, end, "read timed out");
                Err(libc::EIO)
            }
        }
    }
}

/// Inclusive byte range to fetch for a `read(offset, size)` on a file of
/// `file_size` bytes, clamped to the file; `None` past the end.
pub fn read_range(offset: u64, size: u32, file_size: u64) -> Option<(u64, u64)> {
    if size == 0 || offset >= file_size {
        return None;
    }
    let end = offset.saturating_add(u64::from(size)).min(file_size) - 1;
    Some((offset, end))
}

/// `t` as a Windows `FILETIME`: 100 ns intervals since 1601-01-01 UTC
/// (0 for times before that).
pub fn filetime(t: SystemTime) -> u64 {
    /// 1601-01-01 to 1970-01-01, in 100 ns intervals.
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;
    let ticks = |d: Duration| u64::try_from(d.as_nanos() / 100).unwrap_or(u64::MAX);
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => UNIX_EPOCH_AS_FILETIME.saturating_add(ticks(after)),
        Err(e) => UNIX_EPOCH_AS_FILETIME.saturating_sub(ticks(e.duration())),
    }
}

fn log_meta_error(ino: u64, e: &MetaError) {
    match e {
        MetaError::Api(api) => warn!(ino, error = api.chain(), "folder load failed"),
        other => debug!(ino, error = %other, "folder load"),
    }
}

#[cfg(test)]
mod tests {
    use super::{filetime, read_range};
    use std::time::{Duration, SystemTime};

    #[test]
    fn filetimes() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(filetime(epoch), 116_444_736_000_000_000);
        // 2021-01-01T00:00:00Z
        let t = epoch + Duration::from_secs(1_609_459_200);
        assert_eq!(filetime(t), 132_539_328_000_000_000);
        assert_eq!(
            filetime(epoch + Duration::from_nanos(150)),
            116_444_736_000_000_001
        );
        // 1601-01-01T00:00:00Z, the FILETIME origin (and the earliest time
        // Windows' SystemTime can hold).
        assert_eq!(filetime(epoch - Duration::from_secs(11_644_473_600)), 0);
    }

    #[test]
    fn read_ranges() {
        assert_eq!(read_range(0, 4096, 10_000), Some((0, 4095)));
        assert_eq!(read_range(8192, 4096, 10_000), Some((8192, 9999)));
        assert_eq!(read_range(9999, 4096, 10_000), Some((9999, 9999)));
        assert_eq!(read_range(10_000, 4096, 10_000), None);
        assert_eq!(read_range(20_000, 4096, 10_000), None);
        assert_eq!(read_range(0, 4096, 0), None);
        assert_eq!(read_range(0, 0, 10), None);
        assert_eq!(
            read_range(u64::MAX - 1, 4096, u64::MAX),
            Some((u64::MAX - 1, u64::MAX - 1))
        );
    }
}
