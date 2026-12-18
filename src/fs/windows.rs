//! [`JellyFsWindows`]: a WinFsp filesystem over the shared [`Core`].
//!
//! WinFsp calls in from its own dispatcher threads, which may block: each
//! callback answers from the metadata cache when it can, otherwise runs the
//! async core operation with [`Handle::block_on`] (the core applies the
//! per-operation deadline). Paths come whole (`\Films\Dune (2021)\…`) and are
//! resolved from the root, case-insensitively.
//!
//! The volume is read-only: WinFsp refuses every write before it reaches us.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use tokio::runtime::Handle;
use tracing::{debug, trace, warn};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{PCWSTR, w};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr};

use super::{Core, filetime, read_range};
use crate::meta_cache::Node;
use crate::tree::{EntryKind, ROOT_INO};

// NTSTATUS values returned to Windows.
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003A_u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BA_u32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2_u32 as i32;
const STATUS_UNEXPECTED_IO_ERROR: i32 = 0xC000_00E9_u32 as i32;
const STATUS_END_OF_FILE: i32 = 0xC000_0011_u32 as i32;
const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// Owner and group Administrators; full access for SYSTEM and
/// Administrators, read and execute for everyone.
const SDDL: PCWSTR = w!("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;WD)");

/// The WinFsp DLL of this architecture, in WinFsp's `bin` folder.
const WINFSP_DLL: &str = if cfg!(target_arch = "aarch64") {
    "winfsp-a64.dll"
} else if cfg!(target_arch = "x86") {
    "winfsp-x86.dll"
} else {
    "winfsp-x64.dll"
};

fn status(errno: i32) -> FspError {
    FspError::NTSTATUS(match errno {
        libc::ENOENT => STATUS_OBJECT_NAME_NOT_FOUND,
        libc::ENOTDIR => STATUS_OBJECT_PATH_NOT_FOUND,
        libc::EACCES => STATUS_ACCESS_DENIED,
        libc::EISDIR => STATUS_FILE_IS_A_DIRECTORY,
        libc::EROFS => STATUS_MEDIA_WRITE_PROTECTED,
        _ => STATUS_UNEXPECTED_IO_ERROR,
    })
}

/// One open handle: a file (with its read-ahead state) or a folder (with the
/// listing WinFsp pages through).
pub struct OpenNode {
    ino: u64,
    fh: Option<u64>,
    dir: DirBuffer,
}

pub struct JellyFsWindows {
    core: Arc<Core>,
    rt: Handle,
    security: Vec<u8>,
}

impl JellyFsWindows {
    fn resolve(&self, name: &U16CStr) -> Result<(u64, Node), FspError> {
        let path = name.to_string_lossy();
        self.rt.block_on(self.core.resolve(&path)).map_err(status)
    }

    fn fill(&self, ino: u64, node: &Node, fi: &mut FileInfo) {
        let t = filetime(self.core.mtime(node));
        let (attributes, size) = match &node.kind {
            EntryKind::Dir(_) => (FILE_ATTRIBUTE_DIRECTORY, 0),
            EntryKind::File(f) => (FILE_ATTRIBUTE_READONLY, f.size),
        };
        fi.file_attributes = attributes;
        fi.reparse_tag = 0;
        fi.file_size = size;
        fi.allocation_size = size.div_ceil(4096) * 4096;
        fi.creation_time = t;
        fi.last_access_time = t;
        fi.last_write_time = t;
        fi.change_time = t;
        fi.index_number = ino;
        fi.hard_links = 0;
        fi.ea_size = 0;
    }

    fn attributes(node: &Node) -> u32 {
        if node.is_dir() {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_READONLY
        }
    }

    /// Add `name` → `ino` to a directory listing being built.
    fn add_entry(
        &self,
        lock: &winfsp::filesystem::DirBufferLock<'_>,
        name: &str,
        ino: u64,
    ) -> Result<(), FspError> {
        let Some(node) = self.core.meta.node(ino) else {
            return Ok(());
        };
        let mut info: DirInfo = DirInfo::new();
        info.set_name(name)?;
        self.fill(ino, &node, info.file_info_mut());
        lock.write(&mut info)
    }
}

impl FileSystemContext for JellyFsWindows {
    type FileContext = OpenNode;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        trace!(path = %file_name.to_string_lossy(), "get_security_by_name");
        let (_, node) = self.resolve(file_name)?;
        if let Some(buf) = security_descriptor {
            if buf.len() < self.security.len() {
                return Err(FspError::NTSTATUS(STATUS_BUFFER_OVERFLOW));
            }
            // SAFETY: `buf` holds at least `self.security.len()` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.security.as_ptr(),
                    buf.as_mut_ptr().cast::<u8>(),
                    self.security.len(),
                );
            }
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.security.len() as u64,
            attributes: Self::attributes(&node),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<OpenNode> {
        trace!(path = %file_name.to_string_lossy(), "open");
        let (ino, node) = self.resolve(file_name)?;
        self.fill(ino, &node, file_info.as_mut());
        let fh = (!node.is_dir()).then(|| self.core.open_handle());
        Ok(OpenNode {
            ino,
            fh,
            dir: DirBuffer::new(),
        })
    }

    fn close(&self, context: OpenNode) {
        if let Some(fh) = context.fh {
            self.core.release(fh);
        }
    }

    fn get_file_info(&self, context: &OpenNode, file_info: &mut FileInfo) -> winfsp::Result<()> {
        let node = self
            .core
            .meta
            .node(context.ino)
            .ok_or(FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND))?;
        self.fill(context.ino, &node, file_info);
        Ok(())
    }

    fn flush(&self, context: Option<&OpenNode>, file_info: &mut FileInfo) -> winfsp::Result<()> {
        // Nothing to write back on a read-only volume.
        match context {
            Some(c) => self.get_file_info(c, file_info),
            None => Ok(()),
        }
    }

    fn read(&self, context: &OpenNode, buffer: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        let src = self.core.file_source(context.ino).map_err(status)?;
        let len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        trace!(ino = context.ino, offset, len, "read");
        let Some((start, end)) = read_range(offset, len, src.size) else {
            return Err(FspError::NTSTATUS(STATUS_END_OF_FILE));
        };
        if let Some(fh) = context.fh {
            self.core.schedule_readahead(fh, &src, start, end);
        }
        let data = match self.core.blocks.read_cached(&src, start, end) {
            Some(data) => data,
            None => self
                .rt
                .block_on(self.core.read(&src, start, end))
                .map_err(status)?,
        };
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len() as u32)
    }

    fn read_directory(
        &self,
        context: &OpenNode,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        trace!(ino = context.ino, "read_directory");
        // The listing is built on the first call (no marker) and paged from
        // the buffer by the next ones.
        if marker.is_none() {
            let children = self
                .rt
                .block_on(self.core.children(context.ino))
                .map_err(status)?;
            let lock = context.dir.acquire(true, None)?;
            if context.ino != ROOT_INO {
                let parent = self
                    .core
                    .meta
                    .node(context.ino)
                    .map_or(ROOT_INO, |n| n.parent);
                self.add_entry(&lock, ".", context.ino)?;
                self.add_entry(&lock, "..", parent)?;
            }
            for c in children.iter() {
                self.add_entry(&lock, &c.name, c.ino)?;
            }
        }
        Ok(context.dir.read(marker, buffer))
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        out_volume_info.total_size = 0;
        out_volume_info.free_size = 0;
        out_volume_info.set_volume_label("Jellyfin");
        Ok(())
    }
}

/// A live mount; dropping it unmounts.
pub struct Mount {
    host: FileSystemHost<JellyFsWindows>,
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.host.stop();
        self.host.unmount();
    }
}

/// Load WinFsp, then mount `core` on `mountpoint`: a drive letter (`J:`) or
/// a folder that does not exist yet (WinFsp creates it). `ttl` is how long
/// Windows may cache file information.
pub fn mount(core: Core, rt: Handle, mountpoint: &Path, ttl: Duration) -> Result<Mount> {
    load_winfsp()?;
    let fs = JellyFsWindows {
        core: Arc::new(core),
        rt,
        security: security_descriptor()?,
    };
    let now = filetime(SystemTime::now());
    let ttl_ms = u32::try_from(ttl.as_millis()).unwrap_or(u32::MAX);
    let mut params = VolumeParams::new();
    params
        .filesystem_name("jellyfs")
        .sector_size(512)
        .sectors_per_allocation_unit(8)
        .max_component_length(255)
        .volume_creation_time(now)
        .volume_serial_number(now as u32)
        .file_info_timeout(ttl_ms)
        .case_sensitive_search(false)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(true)
        .read_only_volume(true)
        .post_cleanup_when_modified_only(true);
    let mut host: FileSystemHost<JellyFsWindows> =
        FileSystemHost::new(params, fs).map_err(|e| ntstatus_error("create", &e))?;
    host.mount(mountpoint.as_os_str())
        .map_err(|e| ntstatus_error("mount", &e))
        .with_context(|| format!("cannot mount on {}", mountpoint.display()))?;
    if let Err(e) = host.start() {
        host.unmount();
        return Err(ntstatus_error("start", &e));
    }
    Ok(Mount { host })
}

fn ntstatus_error(what: &str, e: &windows::core::Error) -> anyhow::Error {
    anyhow!("WinFsp {what} failed: {e} ({:#010x})", e.code().0 as u32)
}

/// The security descriptor every node reports (self-relative, from [`SDDL`]).
fn security_descriptor() -> Result<Vec<u8>> {
    let mut psd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
    let mut len = 0u32;
    // SAFETY: SDDL is a valid NUL-terminated string; psd and len are written
    // on success. The LocalAlloc'd descriptor is copied, then left allocated
    // (one per mount).
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            SDDL,
            SDDL_REVISION_1,
            &mut psd,
            Some(&mut len),
        )
        .context("cannot build the security descriptor")?;
        Ok(std::slice::from_raw_parts(psd.0.cast::<u8>(), len as usize).to_vec())
    }
}

/// Load WinFsp's DLL from its install folder (read from the registry), so the
/// delay-loaded imports resolve to it. WinFsp must be installed.
fn load_winfsp() -> Result<()> {
    let Some(dll) = winfsp_dll() else {
        bail!("WinFsp is not installed: get it from https://winfsp.dev/rel/ and try again");
    };
    let wide: Vec<u16> = dll.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }
        .with_context(|| format!("cannot load {}", dll.display()))?;
    winfsp::winfsp_init().map_err(|_| anyhow!("cannot initialize WinFsp ({WINFSP_DLL})"))?;
    Ok(())
}

/// `<InstallDir>\bin\winfsp-<arch>.dll`, from WinFsp's registry key.
fn winfsp_dll() -> Option<PathBuf> {
    for (name, key) in [
        (
            r"SOFTWARE\WOW6432Node\WinFsp",
            w!("SOFTWARE\\WOW6432Node\\WinFsp"),
        ),
        (r"SOFTWARE\WinFsp", w!("SOFTWARE\\WinFsp")),
    ] {
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: buf is valid for `size` bytes; RegGetValueW writes at most that.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                w!("InstallDir"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        match rc {
            ERROR_SUCCESS => {
                let chars = (size as usize / 2).min(buf.len());
                let dir = String::from_utf16_lossy(&buf[..chars]);
                let dir = dir.trim_end_matches('\0');
                if !dir.is_empty() {
                    return Some(PathBuf::from(dir).join("bin").join(WINFSP_DLL));
                }
                warn!(r"HKLM\{name}\InstallDir is empty");
            }
            // Only one of the two keys exists on a given install.
            ERROR_FILE_NOT_FOUND => debug!(r"HKLM\{name}\InstallDir not found"),
            _ => {
                let err = windows::core::Error::from(rc.to_hresult());
                warn!(r"cannot read HKLM\{name}\InstallDir: {err}");
            }
        }
    }
    None
}
