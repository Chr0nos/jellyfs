//! End-to-end test on Windows: mount the real binary with WinFsp against a
//! fake Jellyfin server and use the ordinary file APIs on the mount. Needs
//! WinFsp installed: `cargo test --features e2e --test e2e_windows`.
#![cfg(all(feature = "e2e", windows))]

mod common;

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{FILE_LEN, fake_server, file_slice};
use sha2::{Digest, Sha256};

/// A running `jellyfs mount` on a folder WinFsp creates; stopped on drop.
struct Mounted {
    child: Child,
    dir: tempfile::TempDir,
}

impl Mounted {
    fn start(server_uri: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pw = dir.path().join("pw");
        std::fs::write(&pw, "secret\n").unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_jellyfs"))
            .args(["mount", "--server", server_uri, "--username", "alice"])
            .arg("--password-file")
            .arg(&pw)
            .args(["--read-timeout", "5", "--retries", "1"])
            .args(["--block-size", "1M", "--cache-size", "16M"])
            .arg(dir.path().join("mnt"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut m = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !m.mnt().join("Movies").exists() {
            if let Ok(Some(status)) = m.child.try_wait() {
                panic!("jellyfs exited before mounting: {status}");
            }
            assert!(Instant::now() < deadline, "mount did not come up");
            std::thread::sleep(Duration::from_millis(200));
        }
        m
    }

    fn mnt(&self) -> PathBuf {
        self.dir.path().join("mnt")
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // WinFsp removes the mount when the process ends.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mount_list_read_and_refuse_writes() {
    // `:` is not allowed in Windows names: the mount shows a full-width `：`.
    let server = fake_server("Dune: Part One").await;
    let m = tokio::task::spawn_blocking({
        let uri = server.uri();
        move || Mounted::start(&uri)
    })
    .await
    .unwrap();
    let mnt = m.mnt();

    tokio::task::spawn_blocking(move || {
        let names = |p: PathBuf| -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&p)
                .unwrap_or_else(|e| panic!("cannot list {}: {e}", p.display()))
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(names(mnt.clone()), ["Movies"]);
        let folder = "Dune\u{FF1A} Part One (2021)";
        assert_eq!(names(mnt.join("Movies")), [folder]);
        let file = mnt
            .join("Movies")
            .join(folder)
            .join(format!("{folder}.mkv"));
        assert_eq!(std::fs::metadata(&file).unwrap().len(), FILE_LEN);
        assert!(std::fs::metadata(&file).unwrap().permissions().readonly());

        // The whole file reads back with the served bytes.
        let mut all = Vec::with_capacity(FILE_LEN as usize);
        std::fs::File::open(&file)
            .unwrap()
            .read_to_end(&mut all)
            .unwrap();
        assert_eq!(all.len() as u64, FILE_LEN);
        assert_eq!(
            Sha256::digest(&all),
            Sha256::digest(file_slice(0, FILE_LEN - 1)),
            "file bytes differ"
        );

        // Names match regardless of case; a seek reads the right bytes.
        let upper = mnt
            .join("MOVIES")
            .join(folder.to_uppercase())
            .join(format!("{}.MKV", folder.to_lowercase()));
        let mut f = std::fs::File::open(&upper).unwrap();
        f.seek(SeekFrom::Start(40 << 20)).unwrap();
        let mut block = vec![0u8; 1 << 20];
        f.read_exact(&mut block).unwrap();
        assert!(
            block == file_slice(40 << 20, (41 << 20) - 1),
            "seek bytes differ"
        );

        // Writes are refused.
        let movies = mnt.join("Movies");
        assert!(std::fs::write(movies.join("new.txt"), b"x").is_err());
        assert!(std::fs::create_dir(movies.join("d")).is_err());
        assert!(std::fs::remove_file(&file).is_err());
        assert!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&file)
                .is_err()
        );
    })
    .await
    .unwrap();
    drop(m);
}
