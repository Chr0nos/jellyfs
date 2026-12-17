//! `impl fuser::Filesystem`.
//!
//! Callbacks never block on the network: when the answer is in the metadata
//! cache they reply at once, otherwise they move the `Reply*` into a tokio
//! task, which replies when the data arrives or when the per-operation
//! deadline (`--read-timeout`) passes. Every reply object gets exactly one
//! reply, errors included.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, BsdFileFlags, CopyFileRangeFlags, Errno, FileAttr, FileHandle, FileType,
    Filesystem, FopenFlags, Generation, INodeNo, KernelConfig, LockOwner, OpenAccMode, OpenFlags,
    Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyLseek, ReplyOpen, ReplyStatfs, ReplyStatx, ReplyWrite, ReplyXattr, Request, StatxMask,
    TimeOrNow, WriteFlags,
};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tracing::{debug, trace, warn};

use crate::block_cache::{BlockCache, FileSource, SeqState};
use crate::meta_cache::{Child, MetaCache, MetaError, Node};
use crate::tree::{EntryKind, ROOT_INO};

/// `st_blksize` reported for files.
pub const FILE_BLKSIZE: u32 = 131_072;

#[derive(Debug, Clone)]
pub struct FsConfig {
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

/// Per-open-file state (read-ahead tracking comes with the block cache).
#[derive(Debug, Default)]
struct OpenFile {
    seq: SeqState,
    /// Read-ahead downloads started for this handle, cancelled on release.
    readahead: Vec<AbortHandle>,
}

pub struct Inner {
    pub meta: MetaCache,
    pub blocks: Arc<BlockCache>,
    cfg: FsConfig,
    handles: Mutex<HashMap<u64, OpenFile>>,
    next_fh: AtomicU64,
}

pub struct JellyFs {
    inner: Arc<Inner>,
    rt: Handle,
    destroyed: Arc<Notify>,
}

impl JellyFs {
    /// `destroyed` is notified when the kernel ends the session (unmount).
    pub fn new(
        meta: MetaCache,
        blocks: Arc<BlockCache>,
        cfg: FsConfig,
        rt: Handle,
        destroyed: Arc<Notify>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                meta,
                blocks,
                cfg,
                handles: Mutex::new(HashMap::new()),
                next_fh: AtomicU64::new(1),
            }),
            rt,
            destroyed,
        }
    }
}

impl Inner {
    fn attr(&self, ino: u64, node: &Node) -> FileAttr {
        let t = node.mtime.unwrap_or(self.cfg.mount_time);
        let (kind, perm, nlink, size, blksize) = match &node.kind {
            EntryKind::Dir(_) => (FileType::Directory, 0o555, 2, 0, 4096),
            EntryKind::File(f) => (FileType::RegularFile, 0o444, 1, f.size, FILE_BLKSIZE),
        };
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind,
            perm,
            nlink,
            uid: self.cfg.uid,
            gid: self.cfg.gid,
            rdev: 0,
            blksize,
            flags: 0,
        }
    }

    fn ttl(&self) -> Duration {
        self.meta.ttl()
    }

    /// Load `ino`'s listing within the operation deadline.
    async fn ensure_loaded(&self, ino: u64) -> Result<(), Errno> {
        match tokio::time::timeout(self.cfg.op_timeout, self.meta.ensure_loaded(ino)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                log_meta_error(ino, &e);
                Err(Errno::from_i32(e.errno()))
            }
            Err(_) => {
                warn!(ino, "folder load timed out");
                Err(Errno::EIO)
            }
        }
    }

    /// Update the handle's sequential-read state and start read-ahead.
    fn schedule_readahead(&self, fh: u64, src: &FileSource, start: u64, end: u64) {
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

    fn reply_lookup(&self, res: Result<(u64, Node), MetaError>, reply: ReplyEntry) {
        match res {
            Ok((ino, node)) => reply.entry(&self.ttl(), &self.attr(ino, &node), Generation(0)),
            Err(e) => reply.error(Errno::from_i32(e.errno())),
        }
    }

    fn reply_readdir(&self, ino: u64, children: &[Child], offset: u64, mut reply: ReplyDirectory) {
        let parent = self.meta.node(ino).map(|n| n.parent).unwrap_or(ROOT_INO);
        let dots = [
            (ino, FileType::Directory, "."),
            (parent, FileType::Directory, ".."),
        ];
        let all = dots.into_iter().chain(children.iter().map(|c| {
            let kind = if c.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            (c.ino, kind, c.name.as_str())
        }));
        for (i, (child, kind, name)) in all.enumerate().skip(offset as usize) {
            if reply.add(INodeNo(child), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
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

fn log_meta_error(ino: u64, e: &MetaError) {
    match e {
        MetaError::Api(api) => warn!(ino, error = api.chain(), "folder load failed"),
        other => debug!(ino, error = %other, "folder load"),
    }
}

impl Filesystem for JellyFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let Err(max) = config.set_max_readahead(self.inner.cfg.block_size) {
            let _ = config.set_max_readahead(max);
        }
        Ok(())
    }

    fn destroy(&self) {
        self.destroyed.notify_one();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        trace!(parent = parent.0, ?name, "lookup");
        let Some(name) = name.to_str().map(str::to_owned) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if let Some(res) = self.inner.meta.cached_lookup(parent.0, &name) {
            self.inner.reply_lookup(res, reply);
            return;
        }
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            match inner.ensure_loaded(parent.0).await {
                Ok(()) => {
                    let res = inner
                        .meta
                        .cached_lookup(parent.0, &name)
                        .unwrap_or(Err(MetaError::NotFound));
                    inner.reply_lookup(res, reply);
                }
                Err(e) => reply.error(e),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        trace!(ino = ino.0, "getattr");
        match self.inner.meta.node(ino.0) {
            Some(node) => reply.attr(&self.inner.ttl(), &self.inner.attr(ino.0, &node)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        trace!(ino = ino.0, offset, "readdir");
        match self.inner.meta.cached_children(ino.0) {
            Some(Ok(children)) => {
                self.inner.reply_readdir(ino.0, &children, offset, reply);
                return;
            }
            Some(Err(e)) => {
                reply.error(Errno::from_i32(e.errno()));
                return;
            }
            None => {}
        }
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            match inner.ensure_loaded(ino.0).await {
                Ok(()) => match inner.meta.cached_children(ino.0) {
                    Some(Ok(children)) => inner.reply_readdir(ino.0, &children, offset, reply),
                    Some(Err(e)) => reply.error(Errno::from_i32(e.errno())),
                    None => reply.error(Errno::EIO),
                },
                Err(e) => reply.error(e),
            }
        });
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid_on_truncate: bool,
        reply: ReplyOpen,
    ) {
        trace!(ino = ino.0, flags = flags.0, "open");
        if flags.acc_mode() != OpenAccMode::O_RDONLY || flags.0 & libc::O_TRUNC != 0 {
            reply.error(Errno::EROFS);
            return;
        }
        match self.inner.meta.node(ino.0) {
            None => reply.error(Errno::ENOENT),
            Some(n) if n.is_dir() => reply.error(Errno::EISDIR),
            Some(_) => {
                let fh = self.inner.next_fh.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut h) = self.inner.handles.lock() {
                    h.insert(fh, OpenFile::default());
                }
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        trace!(ino = ino.0, fh = fh.0, offset, size, "read");
        let file = match self.inner.meta.node(ino.0) {
            None => return reply.error(Errno::ENOENT),
            Some(Node {
                kind: EntryKind::File(f),
                ..
            }) => f,
            Some(_) => return reply.error(Errno::EISDIR),
        };
        let Some((start, end)) = read_range(offset, size, file.size) else {
            return reply.data(&[]);
        };
        let src = FileSource {
            ino: ino.0,
            item_id: file.item_id,
            media_source_id: file.media_source_id,
            size: file.size,
            media: file.media,
        };
        self.inner.schedule_readahead(fh.0, &src, start, end);
        // Fast path: every block already cached, reply without a task.
        if let Some(data) = self.inner.blocks.read_cached(&src, start, end) {
            reply.data(&data);
            return;
        }
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let read = inner.blocks.read(&src, start, end);
            match tokio::time::timeout(inner.cfg.op_timeout, read).await {
                Ok(Ok(bytes)) => reply.data(&bytes),
                Ok(Err(e)) => {
                    warn!(ino = ino.0, offset, size, error = %e, "read failed");
                    if e.errno() == libc::ENOENT {
                        inner.meta.invalidate_parent_of(ino.0);
                    }
                    reply.error(Errno::from_i32(e.errno()));
                }
                Err(_) => {
                    warn!(ino = ino.0, offset, size, "read timed out");
                    reply.error(Errno::EIO);
                }
            }
        });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        trace!(fh = fh.0, "release");
        let state = self
            .inner
            .handles
            .lock()
            .ok()
            .and_then(|mut h| h.remove(&fh.0));
        for task in state.map(|s| s.readahead).unwrap_or_default() {
            task.abort();
        }
        reply.ok();
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // Nothing to write back on a read-only filesystem.
        reply.ok();
    }

    fn statx(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: Option<FileHandle>,
        _flags: u32,
        _mask: StatxMask,
        reply: ReplyStatx,
    ) {
        // ENOSYS is permanent: the kernel then serves statx(2) from getattr.
        reply.error(Errno::ENOSYS);
    }

    // --- extended attributes: there are none ---

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::NO_XATTR);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        // Empty list: report its size (0) when asked for it, else no data.
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        // Permission bits are enforced by the kernel (default_permissions);
        // only the read-only part is ours to answer.
        if self.inner.meta.node(ino.0).is_none() {
            reply.error(Errno::ENOENT);
        } else if mask.contains(AccessFlags::W_OK) {
            reply.error(Errno::EROFS);
        } else {
            reply.ok();
        }
    }

    fn lseek(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        // Only SEEK_DATA/SEEK_HOLE reach the filesystem: files have no holes.
        let size = match self.inner.meta.node(ino.0) {
            Some(Node {
                kind: EntryKind::File(f),
                ..
            }) => i64::try_from(f.size).unwrap_or(i64::MAX),
            Some(_) => return reply.error(Errno::EISDIR),
            None => return reply.error(Errno::ENOENT),
        };
        match whence {
            _ if offset < 0 => reply.error(Errno::EINVAL),
            _ if offset >= size => reply.error(Errno::ENXIO),
            libc::SEEK_DATA => reply.offset(offset),
            libc::SEEK_HOLE => reply.offset(size),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn syncfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let files = self.inner.meta.node_count() as u64;
        reply.statfs(0, 0, 0, files, 0, 4096, 255, 4096);
    }

    // --- every write operation: read-only filesystem ---

    fn setattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        _size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        reply.error(Errno::EROFS);
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EROFS);
    }

    fn mkdir(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EROFS);
    }

    fn unlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    fn rmdir(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EROFS);
    }

    fn rename(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _newparent: INodeNo,
        _newname: &OsStr,
        _flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EROFS);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EROFS);
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::EROFS);
    }

    fn create(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        reply.error(Errno::EROFS);
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EROFS);
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EROFS);
    }

    fn copy_file_range(
        &self,
        _req: &Request,
        _ino_in: INodeNo,
        _fh_in: FileHandle,
        _offset_in: u64,
        _ino_out: INodeNo,
        _fh_out: FileHandle,
        _offset_out: u64,
        _len: u64,
        _flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::EROFS);
    }
}

#[cfg(test)]
mod tests {
    use super::read_range;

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
