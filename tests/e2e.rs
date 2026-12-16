//! End-to-end tests: mount the real binary against a fake Jellyfin server and
//! use ordinary tools on the mount. Need /dev/fuse and fusermount3:
//! `cargo test --features e2e --test e2e`.
#![cfg(feature = "e2e")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const FILE_LEN: u64 = 50 * 1024 * 1024;
const READ_TIMEOUT_SECS: u64 = 5;

fn file_byte(i: u64) -> u8 {
    let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (i >> 7);
    (x >> 24) as u8
}

fn file_slice(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(file_byte).collect()
}

struct RangeFile;

impl Respond for RangeFile {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let range = req
            .headers
            .get("range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let Some((a, b)) = range.trim_start_matches("bytes=").split_once('-') else {
            return ResponseTemplate::new(200).set_body_bytes(file_slice(0, 1023));
        };
        let start: u64 = a.parse().unwrap();
        let end = b
            .parse::<u64>()
            .map_or(FILE_LEN - 1, |e| e.min(FILE_LEN - 1));
        ResponseTemplate::new(206)
            .insert_header(
                "content-range",
                format!("bytes {start}-{end}/{FILE_LEN}").as_str(),
            )
            .set_body_bytes(file_slice(start, end))
    }
}

async fn fake_server() -> MockServer {
    // Not from wiremock's pool: dropping a pooled server keeps it listening.
    let server = MockServer::builder().start().await;
    let json = |v: serde_json::Value| ResponseTemplate::new(200).set_body_json(v);
    Mock::given(method("GET"))
        .and(path("/System/Info/Public"))
        .respond_with(json(
            serde_json::json!({"Version": "12.4.0", "ServerName": "fake"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .respond_with(json(
            serde_json::json!({"AccessToken": "tok", "User": {"Id": "u1"}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/Sessions/Logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(json(serde_json::json!({"Items": [
            {"Id": "lib", "Name": "Movies", "CollectionType": "movies", "IsFolder": true}
        ], "TotalRecordCount": 1})))
        .mount(&server)
        .await;
    let movie = |with_sources: bool| {
        let mut m = serde_json::json!({
            "Id": "m1", "Name": "Dune", "Type": "Movie", "ProductionYear": 2021,
            "LocationType": "FileSystem", "MediaType": "Video", "IsFolder": false
        });
        if with_sources {
            m["MediaSources"] = serde_json::json!([
                {"Id": "s1", "Protocol": "File", "Path": "/m/dune.mkv", "Size": FILE_LEN}
            ]);
        }
        serde_json::json!({"Items": [m], "TotalRecordCount": 1})
    };
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        .respond_with(json(movie(false)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("ids", "m1"))
        .respond_with(json(movie(true)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Videos/m1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    server
}

/// A running `jellyfs mount`; unmounts and stops it on drop.
struct Mounted {
    child: Child,
    dir: tempfile::TempDir,
    _state: tempfile::TempDir,
}

impl Mounted {
    fn start(server_uri: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let pw = state.path().join("pw");
        std::fs::write(&pw, "secret\n").unwrap();
        std::fs::set_permissions(
            &pw,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .unwrap();
        let mnt = dir.path().join("mnt");
        std::fs::create_dir(&mnt).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_jellyfs"))
            .args(["mount", "--server", server_uri, "--username", "alice"])
            .arg("--password-file")
            .arg(&pw)
            .args([
                "--read-timeout",
                &READ_TIMEOUT_SECS.to_string(),
                "--retries",
                "1",
            ])
            .args(["--block-size", "1M", "--cache-size", "16M"])
            .arg(&mnt)
            .env("XDG_STATE_HOME", state.path())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let m = Self {
            child,
            dir,
            _state: state,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !m.mnt().join("Movies").exists() {
            assert!(Instant::now() < deadline, "mount did not come up");
            std::thread::sleep(Duration::from_millis(100));
        }
        m
    }

    fn mnt(&self) -> PathBuf {
        self.dir.path().join("mnt")
    }

    fn file(&self) -> PathBuf {
        self.mnt().join("Movies/Dune (2021)/Dune (2021).mkv")
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("fusermount3")
            .arg("-u")
            .arg(self.mnt())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
    }
}

/// Run a shell command off the async runtime (the fake server needs it).
async fn sh(cmd: String) -> Output {
    tokio::task::spawn_blocking(move || Command::new("sh").arg("-c").arg(cmd).output().unwrap())
        .await
        .unwrap()
}

fn q(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mount_list_read_seek_and_refuse_writes() {
    let server = fake_server().await;
    let m = tokio::task::spawn_blocking({
        let uri = server.uri();
        move || Mounted::start(&uri)
    })
    .await
    .unwrap();

    // ls -R returns the expected tree.
    let out = sh(format!("ls -R {}", q(&m.mnt()))).await;
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{listing}");
    for name in ["Movies", "Dune (2021)", "Dune (2021).mkv"] {
        assert!(listing.contains(name), "{name} missing from:\n{listing}");
    }

    // SHA-256 of the file read with cat equals that of the served file.
    let out = sh(format!("cat {} | sha256sum", q(&m.file()))).await;
    let got = String::from_utf8_lossy(&out.stdout)[..64].to_string();
    let expected: String = Sha256::digest(file_slice(0, FILE_LEN - 1))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(got, expected);

    // dd with a seek returns the right bytes.
    let out = sh(format!(
        "dd if={} bs=1M skip=40 count=1 status=none",
        q(&m.file())
    ))
    .await;
    assert!(
        out.stdout == file_slice(40 << 20, (41 << 20) - 1),
        "dd bytes differ"
    );

    // Writes fail with "Read-only file system".
    let dir = m.mnt().join("Movies");
    for cmd in [
        format!("touch {}", q(&dir.join("new"))),
        format!("rm {}", q(&m.file())),
        format!("echo x > {}", q(&m.file())),
        format!("mkdir {}", q(&dir.join("d"))),
    ] {
        let out = sh(format!("{{ {cmd}; }} 2>&1")).await;
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            !out.status.success() && text.contains("Read-only file system"),
            "{cmd}: {text}"
        );
    }
    drop(m);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_down_fails_fast_and_unmounts() {
    let server = fake_server().await;
    let m = tokio::task::spawn_blocking({
        let uri = server.uri();
        move || Mounted::start(&uri)
    })
    .await
    .unwrap();
    // Load the listing (and the file node) while the server is up.
    let out = sh(format!("ls -l {}", q(&m.file()))).await;
    assert!(out.status.success());

    drop(server);
    let start = Instant::now();
    let out = sh(format!(
        "dd if={} bs=1M skip=20 count=1 status=none",
        q(&m.file())
    ))
    .await;
    let took = start.elapsed();
    assert!(!out.status.success(), "read succeeded with the server down");
    assert!(
        took < Duration::from_secs(READ_TIMEOUT_SECS + 5),
        "read took {took:?}"
    );

    // The mount can still be unmounted, and the process exits.
    let mnt = m.mnt();
    let status = tokio::task::spawn_blocking(move || {
        Command::new("fusermount3")
            .arg("-u")
            .arg(&mnt)
            .status()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(status.success());
    drop(m);
}
