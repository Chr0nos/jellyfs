//! [`JellyFsLinux`]: `impl fuser::Filesystem` over the shared [`Core`].
//!
//! Callbacks never block on the network: when the answer is in the metadata
//! cache they reply at once, otherwise they move the `Reply*` into a tokio
//! task, which replies when the data arrives or when the per-operation
//! deadline (`--read-timeout`) passes. Every reply object gets exactly one
//! reply, errors included.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::Arc;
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
use tracing::trace;

use super::{Core, FILE_BLKSIZE, read_range};
use crate::meta_cache::{Child, Node};
use crate::tree::{EntryKind, ROOT_INO};

/// The FUSE frontend: [`fuser::Filesystem`] callbacks adapting [`Core`] to
/// the kernel's FUSE interface.
pub struct JellyFsLinux {
    core: Arc<Core>,
    rt: Handle,
    destroyed: Arc<Notify>,
}

impl JellyFsLinux {
    /// Build the frontend from `core`; async work runs on the tokio `rt`
    /// handle, and `destroyed` is notified when the kernel ends the session.
    pub fn new(core: Core, rt: Handle, destroyed: Arc<Notify>) -> Self {
        Self {
            core: Arc::new(core),
            rt,
            destroyed,
        }
    }
}

/// The attributes reported for `ino`: read-only bits, all timestamps taken
/// from the node's modification time.
fn attr(core: &Core, ino: u64, node: &Node) -> FileAttr {
    let t = core.mtime(node);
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
        uid: core.cfg().uid,
        gid: core.cfg().gid,
        rdev: 0,
        blksize,
        flags: 0,
    }
}

/// How long the kernel may cache the entries and attributes it is given.
fn ttl(core: &Core) -> Duration {
    core.meta.ttl()
}

/// Reply to a lookup with `res`'s entry, or its `errno`.
fn reply_lookup(core: &Core, res: Result<(u64, Node), i32>, reply: ReplyEntry) {
    match res {
        Ok((ino, node)) => reply.entry(&ttl(core), &attr(core, ino, &node), Generation(0)),
        Err(e) => reply.error(Errno::from_i32(e)),
    }
}

/// Reply with `ino`'s listing (`.` and `..` first, then `children`), paged
/// from `offset`; stops early when the kernel's buffer is full.
fn reply_readdir(
    core: &Core,
    ino: u64,
    children: &[Child],
    offset: u64,
    mut reply: ReplyDirectory,
) {
    let parent = core.meta.node(ino).map(|n| n.parent).unwrap_or(ROOT_INO);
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

impl Filesystem for JellyFsLinux {
    /// Cap the kernel read-ahead at the configured block size; if that is
    /// rejected, keep whatever the kernel proposed.
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let Err(max) = config.set_max_readahead(self.core.cfg().block_size) {
            let _ = config.set_max_readahead(max);
        }
        Ok(())
    }

    /// Signal that the kernel ended the session (unmount), waking the
    /// daemon's shutdown wait.
    fn destroy(&self) {
        self.destroyed.notify_one();
    }

    /// `parent`'s child called `name`: answered from the metadata cache
    /// when present, otherwise a spawned task replies when the listing
    /// load finishes (or times out). Non-UTF-8 names get `ENOENT`.
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        trace!(parent = parent.0, ?name, "lookup");
        let Some(name) = name.to_str().map(str::to_owned) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if let Some(res) = self.core.meta.cached_lookup(parent.0, &name) {
            reply_lookup(&self.core, res.map_err(|e| e.errno()), reply);
            return;
        }
        let core = self.core.clone();
        self.rt.spawn(async move {
            let res = core.lookup(parent.0, &name).await;
            reply_lookup(&core, res, reply);
        });
    }

    /// Attributes from the metadata cache only — never the network;
    /// `ENOENT` when the inode is unknown.
    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        trace!(ino = ino.0, "getattr");
        match self.core.meta.node(ino.0) {
            Some(node) => reply.attr(&ttl(&self.core), &attr(&self.core, ino.0, &node)),
            None => reply.error(Errno::ENOENT),
        }
    }

    /// Directory listing of `ino` from `offset` onward: cached children
    /// answer at once, otherwise a spawned task replies once the listing
    /// is loaded.
    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        trace!(ino = ino.0, offset, "readdir");
        if let Some(res) = self.core.meta.cached_children(ino.0) {
            match res {
                Ok(children) => reply_readdir(&self.core, ino.0, &children, offset, reply),
                Err(e) => reply.error(Errno::from_i32(e.errno())),
            }
            return;
        }
        let core = self.core.clone();
        self.rt.spawn(async move {
            match core.children(ino.0).await {
                Ok(children) => reply_readdir(&core, ino.0, &children, offset, reply),
                Err(e) => reply.error(Errno::from_i32(e)),
            }
        });
    }

    /// Read-only opens only: write modes and `O_TRUNC` get `EROFS`,
    /// unknown inodes `ENOENT`, directories `EISDIR`. Successful opens
    /// keep the kernel's attribute cache warm (`FOPEN_KEEP_CACHE`).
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
        match self.core.meta.node(ino.0) {
            None => reply.error(Errno::ENOENT),
            Some(n) if n.is_dir() => reply.error(Errno::EISDIR),
            Some(_) => {
                let fh = self.core.open_handle();
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE);
            }
        }
    }

    /// `size` bytes at `offset` of `ino`: reads straight from the block
    /// cache when everything is cached, schedules read-ahead for the rest
    /// and otherwise fetches in a spawned task within the deadline. Past
    /// the end of the file, replies with empty data.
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
        let src = match self.core.file_source(ino.0) {
            Ok(src) => src,
            Err(e) => return reply.error(Errno::from_i32(e)),
        };
        let Some((start, end)) = read_range(offset, size, src.size) else {
            return reply.data(&[]);
        };
        self.core.schedule_readahead(fh.0, &src, start, end);
        // Fast path: every block already cached, reply without a task.
        if let Some(data) = self.core.blocks.read_cached(&src, start, end) {
            reply.data(&data);
            return;
        }
        let core = self.core.clone();
        self.rt.spawn(async move {
            match core.read(&src, start, end).await {
                Ok(bytes) => reply.data(&bytes),
                Err(e) => reply.error(Errno::from_i32(e)),
            }
        });
    }

    /// Last close of a handle: drops its state and cancels its read-ahead
    /// downloads.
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
        self.core.release(fh.0);
        reply.ok();
    }

    /// Called on every close(2): nothing to write back on a read-only
    /// filesystem, so it always succeeds.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    /// Refused with `ENOSYS` so the kernel serves statx(2) permanently
    /// from getattr instead.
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

    /// `NO_XATTR`: this filesystem has no extended attributes.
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

    /// An empty attribute list: reports its size (0) when `size` is 0,
    /// otherwise replies with no data.
    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    /// `ENOENT` for unknown inodes, `EROFS` for write checks (`W_OK`),
    /// OK otherwise — the permission bits themselves are enforced by the
    /// kernel (`default_permissions`).
    fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        if self.core.meta.node(ino.0).is_none() {
            reply.error(Errno::ENOENT);
        } else if mask.contains(AccessFlags::W_OK) {
            reply.error(Errno::EROFS);
        } else {
            reply.ok();
        }
    }

    /// `SEEK_DATA` answers with `offset` and `SEEK_HOLE` with the file
    /// size: files have no holes. `ENXIO` past the end, `EINVAL` for a
    /// negative offset or an unknown whence, `EISDIR`/`ENOENT` for
    /// directories and unknown inodes.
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
        let size = match self.core.meta.node(ino.0) {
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

    /// No-op: nothing to synchronize on a read-only filesystem.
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

    /// No-op: nothing to synchronize on a read-only filesystem.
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

    /// No-op: nothing to synchronize on a read-only filesystem.
    fn syncfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyEmpty) {
        reply.ok();
    }

    /// Fake volume statistics: total and free space are zero, the cached
    /// node count is reported as the free-file count, and the usual 4 KiB
    /// block/fragment sizes are advertised.
    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let files = self.core.meta.node_count() as u64;
        reply.statfs(0, 0, 0, files, 0, 4096, 255, 4096);
    }

    // --- every write operation: read-only filesystem ---

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
    fn unlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    /// Refused: the filesystem is read-only.
    fn rmdir(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::EROFS);
    }

    /// Refused: the filesystem is read-only.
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

    /// Refused: the filesystem is read-only.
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
