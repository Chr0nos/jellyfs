//! State directory (`~/.local/state/jellyfs`): stable device id, background log.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `$XDG_STATE_HOME/jellyfs`, usually `~/.local/state/jellyfs`; on Windows
/// (no state directory there) `%LOCALAPPDATA%\jellyfs\data`.
pub fn state_dir() -> Result<PathBuf> {
    directories::ProjectDirs::from("", "", "jellyfs")
        .map(|d| {
            d.state_dir()
                .unwrap_or_else(|| d.data_local_dir())
                .to_path_buf()
        })
        .context("cannot determine the state directory (is $HOME set?)")
}

/// Read the device id stored in `dir/device_id`, or generate and store one.
pub fn load_or_create_device_id(dir: &Path) -> Result<String> {
    let path = dir.join("device_id");
    match fs::read_to_string(&path) {
        Ok(s) if is_valid_device_id(s.trim()) => return Ok(s.trim().to_string()),
        Ok(_) => tracing::warn!(path = %path.display(), "invalid device id, generating a new one"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    fs::write(&path, format!("{id}\n"))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(id)
}

#[cfg(unix)]
fn raw_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates on success
    // (we also bound the search for NUL to the buffer).
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    }
}

/// The computer name, as Windows exposes it to every process.
#[cfg(not(unix))]
fn raw_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

fn is_valid_device_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The machine's hostname, reduced to characters safe inside the
/// `Authorization` header's quoted values.
pub fn hostname() -> String {
    let clean: String = raw_hostname()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-._".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "unknown".into()
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("nested");
        let a = load_or_create_device_id(&sub).unwrap();
        let b = load_or_create_device_id(&sub).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn invalid_device_id_replaced() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("device_id"), "bad \"id\"\n").unwrap();
        let id = load_or_create_device_id(dir.path()).unwrap();
        assert!(is_valid_device_id(&id));
    }

    #[test]
    fn hostname_is_safe() {
        let h = hostname();
        assert!(!h.is_empty());
        assert!(!h.contains('"') && !h.contains(','));
    }
}
