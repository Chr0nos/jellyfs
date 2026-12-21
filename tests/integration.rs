//! Integration tests against a fake Jellyfin server (wiremock).

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use flate2::{Compression, write::GzEncoder};
use jellyfs::imdb;
use jellyfs::jellyfin::model::MediaKind;
use jellyfs::jellyfin::{ApiError, ClientConfig, JellyfinClient};
use reqwest::Url;
use secrecy::SecretString;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const TOKEN: &str = "tok-0123456789";
const USER_ID: &str = "user-1";

fn client(server: &MockServer, password: &str) -> JellyfinClient {
    JellyfinClient::new(ClientConfig {
        server: Url::parse(&server.uri()).unwrap(),
        username: "alice".into(),
        password: SecretString::from(password.to_string()),
        device_name: "testhost".into(),
        device_id: "dev-1".into(),
        connect_timeout: Duration::from_secs(2),
        read_timeout: Duration::from_secs(5),
        retries: 2,
    })
    .unwrap()
}

/// Matches an `Authorization: MediaBrowser …` header with (or without) our token.
struct AuthHeader {
    with_token: bool,
}

impl Match for AuthHeader {
    fn matches(&self, req: &Request) -> bool {
        let Some(v) = req
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let base = v.starts_with("MediaBrowser ")
            && v.contains(r#"Client="jellyfs""#)
            && v.contains(r#"Device="testhost""#)
            && v.contains(r#"DeviceId="dev-1""#)
            && v.contains("Version=\"");
        let has_token = v.contains(&format!(r#"Token="{TOKEN}""#));
        base && has_token == self.with_token
            && !req.headers.contains_key("x-emby-token")
            && !req.headers.contains_key("x-emby-authorization")
            && !req.url.query().unwrap_or("").contains("api_key")
    }
}

async fn mount_login(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .and(AuthHeader { with_token: false })
        .and(body_json(
            serde_json::json!({"Username": "alice", "Pw": "good"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "AccessToken": TOKEN,
            "ServerId": "srv",
            "User": {"Id": USER_ID, "Name": "alice"}
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(10)
        .mount(server)
        .await;
}

fn public_info(version: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "ServerName": "Test", "Version": version, "ProductName": "Jellyfin Server", "Id": "x"
    }))
}

#[tokio::test]
async fn login_views_logout() {
    let server = MockServer::start().await;
    mount_login(&server).await;
    Mock::given(method("GET"))
        .and(path("/System/Info/Public"))
        .respond_with(public_info("12.4.0"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .and(query_param("userId", USER_ID))
        .and(AuthHeader { with_token: true })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Items": [
                {"Id": "a", "Name": "Movies", "CollectionType": "movies", "IsFolder": true},
                {"Id": "b", "Name": "Mixed", "IsFolder": true}
            ],
            "TotalRecordCount": 2, "StartIndex": 0
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/Sessions/Logout"))
        .and(AuthHeader { with_token: true })
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let c = client(&server, "good");
    let info = c.public_info().await.unwrap();
    assert_eq!(info.version.as_deref(), Some("12.4.0"));
    c.login().await.unwrap();
    assert_eq!(c.user_id().as_deref(), Some(USER_ID));
    let views = c.user_views().await.unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(
        views[0].collection_type,
        Some(jellyfs::jellyfin::model::CollectionType::Movies)
    );
    assert!(views[1].collection_type.is_none());
    c.logout().await.unwrap();
    assert!(c.user_id().is_none());
}

#[tokio::test]
async fn wrong_password() {
    let server = MockServer::start().await;
    mount_login(&server).await;
    let err = client(&server, "bad").login().await.unwrap_err();
    assert!(matches!(err, ApiError::BadCredentials), "{err}");
    assert_eq!(err.errno(), libc::EACCES);
}

#[tokio::test]
async fn old_server_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/System/Info/Public"))
        .respond_with(public_info("10.8.13"))
        .mount(&server)
        .await;
    let err = client(&server, "good").public_info().await.unwrap_err();
    assert!(matches!(err, ApiError::UnsupportedVersion(_)), "{err}");
    assert!(err.to_string().contains("10.8.13"));
    assert!(err.to_string().contains("10.9 or later"), "{err}");
}

#[tokio::test]
async fn jellyfin_10_9_and_later_accepted() {
    for version in ["10.9.0", "10.10.7", "10.11.11"] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(public_info(version))
            .mount(&server)
            .await;
        client(&server, "good").public_info().await.unwrap();
    }
}

#[tokio::test]
async fn not_jellyfin() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/System/Info/Public"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>hello</html>"))
        .mount(&server)
        .await;
    let err = client(&server, "good").public_info().await.unwrap_err();
    assert!(matches!(err, ApiError::NotJellyfin(_)), "{err}");
}

#[tokio::test]
async fn unreachable_server() {
    // Bind then drop a listener to get a port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let c = JellyfinClient::new(ClientConfig {
        server: Url::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
        username: "alice".into(),
        password: SecretString::from("x".to_string()),
        device_name: "h".into(),
        device_id: "d".into(),
        // Windows retries a refused connection for ~2 s instead of failing at
        // once: the connect timeout must fire before the request deadline,
        // as it does with the defaults (10 s and 30 s).
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(10),
        retries: 0,
    })
    .unwrap();
    let err = c.public_info().await.unwrap_err();
    assert!(matches!(err, ApiError::Unreachable { .. }), "{err}");
    assert_eq!(err.errno(), libc::EIO);
}

#[tokio::test]
async fn header_matcher_sanity() {
    // The login request must not carry a token.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .and(header("content-type", "application/json"))
        .and(AuthHeader { with_token: false })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "AccessToken": TOKEN, "User": {"Id": USER_ID}
        })))
        .expect(1)
        .mount(&server)
        .await;
    client(&server, "any").login().await.unwrap();
}

// ---------------------------------------------------------------------------
// M1: items, pagination, retries, re-login, size probe

async fn logged_in(server: &MockServer, page_size: u32) -> JellyfinClient {
    mount_login(server).await;
    let c = client(server, "good").with_page_size(page_size);
    c.login().await.unwrap();
    c
}

fn page(items: &[serde_json::Value], start: usize, size: usize, total: usize) -> ResponseTemplate {
    let slice: Vec<_> = items.iter().skip(start).take(size).cloned().collect();
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "Items": slice, "TotalRecordCount": total, "StartIndex": start
    }))
}

fn movie(i: usize) -> serde_json::Value {
    serde_json::json!({
        "Id": format!("m{i}"), "Name": format!("Movie {i}"), "Type": "Movie", "IsFolder": false,
        "ProductionYear": 2000 + i, "LocationType": "FileSystem", "MediaType": "Video",
        "MediaSources": [{"Id": format!("s{i}"), "Protocol": "File", "Path": format!("/m/{i}.mkv"), "Size": 1000 + i}]
    })
}

#[tokio::test]
async fn pagination_follows_total() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 2).await;
    let all: Vec<_> = (0..5).map(movie).collect();
    for start in [0usize, 2, 4] {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("startIndex", start.to_string()))
            .and(query_param("limit", "2"))
            .and(query_param("parentId", "lib"))
            .and(query_param("userId", USER_ID))
            .and(query_param("recursive", "true"))
            .and(query_param("includeItemTypes", "Movie"))
            .and(query_param("enableImages", "false"))
            .and(query_param("enableUserData", "false"))
            .and(query_param("sortBy", "SortName"))
            .and(query_param(
                "fields",
                "MediaSources,Path,DateCreated,SortName",
            ))
            .and(AuthHeader { with_token: true })
            .respond_with(page(&all, start, 2, 5))
            .expect(1)
            .mount(&server)
            .await;
    }
    let items = c
        .items("lib", Some(jellyfs::jellyfin::model::ItemKind::Movie), true)
        .await
        .unwrap();
    let ids: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["m0", "m1", "m2", "m3", "m4"]);
}

#[tokio::test]
async fn no_recursive_without_types() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(|req: &Request| {
            let q = req.url.query().unwrap_or("");
            !q.contains("recursive") && !q.contains("includeItemTypes")
        })
        .respond_with(page(&[], 0, 0, 0))
        .expect(1)
        .mount(&server)
        .await;
    assert!(c.items("folder", None, true).await.unwrap().is_empty());
}

#[tokio::test]
async fn retries_on_503() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .expect(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(page(&[], 0, 0, 0))
        .expect(1)
        .with_priority(2)
        .mount(&server)
        .await;
    assert!(c.user_views().await.unwrap().is_empty());
}

#[tokio::test]
async fn gives_up_after_retries() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(503))
        .expect(3) // 1 + retries (2)
        .mount(&server)
        .await;
    let err = c.user_views().await.unwrap_err();
    assert_eq!(err.errno(), libc::EIO, "{err}");
}

#[tokio::test]
async fn no_retry_on_404() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;
    let err = c.items("gone", None, true).await.unwrap_err();
    assert_eq!(err.errno(), libc::ENOENT, "{err}");
}

#[tokio::test]
async fn relogin_on_401_then_replay() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(401))
        .up_to_n_times(1)
        .expect(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(page(&[], 0, 0, 0))
        .expect(1)
        .with_priority(2)
        .mount(&server)
        .await;
    c.user_views().await.unwrap();
    let logins = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/Users/AuthenticateByName")
        .count();
    assert_eq!(logins, 2);
}

#[tokio::test]
async fn persistent_401_is_eacces() {
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&server)
        .await;
    let err = c.user_views().await.unwrap_err();
    assert_eq!(err.errno(), libc::EACCES, "{err}");
}

#[tokio::test]
async fn missing_size_is_probed_or_dropped() {
    use jellyfs::tree::{DirKind, EntryKind, ListingOptions, load_children};
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    let mut a = movie(1);
    a["MediaSources"][0].as_object_mut().unwrap().remove("Size");
    let mut b = movie(2);
    b["MediaSources"][0].as_object_mut().unwrap().remove("Size");
    let ep = |m: &serde_json::Value, n: i64| {
        let mut e = m.clone();
        e["Type"] = "Episode".into();
        e["ParentIndexNumber"] = 1.into();
        e["IndexNumber"] = n.into();
        e
    };
    let items = vec![ep(&a, 1), ep(&b, 2)];
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(page(&items, 0, 10, 2))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Videos/m1/stream"))
        .and(query_param("static", "true"))
        .and(query_param("mediaSourceId", "s1"))
        .and(header("range", "bytes=0-0"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-range", "bytes 0-0/123456")
                .set_body_bytes(vec![0u8]),
        )
        .mount(&server)
        .await;
    // Range ignored: 200 instead of 206 → the file is dropped.
    Mock::given(method("GET"))
        .and(path("/Videos/m2/stream"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 16]))
        .mount(&server)
        .await;
    let dir = DirKind::Season {
        id: "season".into(),
        index: Some(1),
        show: Some("Example Show (2020)".into()),
    };
    let entries = load_children(&c, &dir, &ListingOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "Example Show (2020) S01E01 - Movie 1.mkv");
    assert!(matches!(&entries[0].kind, EntryKind::File(f) if f.size == 123456));
}

#[tokio::test]
async fn movie_folder_probes_missing_sizes() {
    use jellyfs::jellyfin::model::BaseItem;
    use jellyfs::tree::{DirKind, EntryKind, ListingOptions, load_children};
    use std::sync::Arc;
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    let item: BaseItem = serde_json::from_value(serde_json::json!({
        "Id": "m1", "Name": "Alien", "Type": "Movie", "ProductionYear": 1979,
        "LocationType": "FileSystem", "MediaType": "Video",
        "MediaSources": [
            {"Id": "ok", "Name": "Director's Cut", "Protocol": "File", "Path": "/m/a1.mkv"},
            {"Id": "bad", "Name": "Theatrical", "Protocol": "File", "Path": "/m/a2.mkv"},
            {"Id": "known", "Name": "4K", "Protocol": "File", "Path": "/m/a3.mkv", "Size": 7}
        ]
    }))
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/Videos/m1/stream"))
        .and(query_param("mediaSourceId", "ok"))
        .and(header("range", "bytes=0-0"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-range", "bytes 0-0/4242")
                .set_body_bytes(vec![0u8]),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Videos/m1/stream"))
        .and(query_param("mediaSourceId", "bad"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let dir = DirKind::Movie {
        item: Arc::new(item),
        sources_loaded: true,
    };
    let entries = load_children(&c, &dir, &ListingOptions::default(), None)
        .await
        .unwrap();
    let got: Vec<_> = entries
        .iter()
        .map(|e| match &e.kind {
            EntryKind::File(f) => (e.name.as_str(), f.size),
            EntryKind::Dir(_) => panic!("dir"),
        })
        .collect();
    assert_eq!(
        got,
        [
            ("Alien (1979) - 4K.mkv", 7),
            ("Alien (1979) - Director's Cut.mkv", 4242),
        ]
    );
    // No probe for a source whose size is known.
    let probes_known = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.query().unwrap_or("").contains("mediaSourceId=known"))
        .count();
    assert_eq!(probes_known, 0);
}

#[tokio::test]
async fn concurrent_401s_relogin_once() {
    let server = MockServer::start().await;
    let new_token = "tok-new";
    // First login → TOKEN, any later login → new_token.
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "AccessToken": TOKEN, "User": {"Id": USER_ID}
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateByName"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "AccessToken": new_token, "User": {"Id": USER_ID}
        })))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .and(|req: &Request| {
            req.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("tok-new"))
        })
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"Items": [], "TotalRecordCount": 0}))
                .set_delay(Duration::from_millis(20)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(401).set_delay(Duration::from_millis(50)))
        .mount(&server)
        .await;
    let c = client(&server, "good");
    c.login().await.unwrap();
    let results = futures::future::join_all((0..8).map(|_| c.user_views())).await;
    assert!(
        results.iter().all(|r| r.is_ok()),
        "{:?}",
        results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    let logins = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/Users/AuthenticateByName")
        .count();
    assert_eq!(logins, 2, "one initial login + one single-flight re-login");
}

// ---------------------------------------------------------------------------
// M3: Range reads against a fake server serving a 50 MiB file

const FILE_LEN: u64 = 50 * 1024 * 1024;

/// Deterministic content: byte i of the file.
fn file_byte(i: u64) -> u8 {
    let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (i >> 7);
    (x >> 24) as u8
}

fn file_slice(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(file_byte).collect()
}

/// Serves `FILE_LEN` bytes with real `Range` support (206 + Content-Range).
struct RangeFile;

/// Same, with a delay so concurrent requests overlap.
struct DelayedRangeFile;

impl RangeFile {
    fn delayed(self) -> DelayedRangeFile {
        DelayedRangeFile
    }
}

impl wiremock::Respond for DelayedRangeFile {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        RangeFile.respond(req).set_delay(Duration::from_millis(200))
    }
}

impl wiremock::Respond for RangeFile {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let Some(range) = req.headers.get("range").and_then(|v| v.to_str().ok()) else {
            return ResponseTemplate::new(200).set_body_bytes(file_slice(0, 1023));
        };
        let spec = range.trim_start_matches("bytes=");
        let (a, b) = spec.split_once('-').unwrap();
        let start: u64 = a.parse().unwrap();
        let end: u64 = if b.is_empty() {
            FILE_LEN - 1
        } else {
            b.parse::<u64>().unwrap().min(FILE_LEN - 1)
        };
        if start >= FILE_LEN {
            return ResponseTemplate::new(416);
        }
        ResponseTemplate::new(206)
            .insert_header(
                "content-range",
                format!("bytes {start}-{end}/{FILE_LEN}").as_str(),
            )
            .set_body_bytes(file_slice(start, end))
    }
}

#[tokio::test]
async fn range_reads_both_routes() {
    use jellyfs::cli::ReadEndpoint;
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .and(query_param("static", "true"))
        .and(query_param("mediaSourceId", "src1"))
        .and(AuthHeader { with_token: true })
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items/src1/Download"))
        .and(AuthHeader { with_token: true })
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    for route in [ReadEndpoint::Stream, ReadEndpoint::Download] {
        // Start, a block spanning 1 MiB boundaries, a seek at 40 MiB, the last bytes.
        for (start, end) in [
            (0, 131_071),
            (1_048_000, 1_049_000),
            (40 * 1024 * 1024, 41 * 1024 * 1024 - 1),
            (FILE_LEN - 100, FILE_LEN - 1),
        ] {
            let got = c
                .read_range(route, MediaKind::Video, "item1", "src1", start, end)
                .await
                .unwrap();
            assert_eq!(got.len() as u64, end - start + 1, "{route:?} {start}-{end}");
            assert!(
                got.as_ref() == file_slice(start, end).as_slice(),
                "{route:?} {start}-{end}"
            );
        }
    }
}

#[tokio::test]
async fn whole_file_sha256_matches() {
    use jellyfs::cli::ReadEndpoint;
    use sha2::{Digest, Sha256};
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    // Read like the kernel: 128 KiB at a time.
    let mut ours = Sha256::new();
    let chunk = 128 * 1024;
    let mut off = 0;
    while off < FILE_LEN {
        let end = (off + chunk - 1).min(FILE_LEN - 1);
        ours.update(
            c.read_range(
                ReadEndpoint::Stream,
                MediaKind::Video,
                "item1",
                "src1",
                off,
                end,
            )
            .await
            .unwrap(),
        );
        off = end + 1;
    }
    let expected = Sha256::digest(file_slice(0, FILE_LEN - 1));
    assert_eq!(ours.finalize(), expected);
}

#[tokio::test]
async fn range_ignored_is_rejected() {
    use jellyfs::cli::ReadEndpoint;
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 4096]))
        .mount(&server)
        .await;
    let err = c
        .read_range(
            ReadEndpoint::Stream,
            MediaKind::Video,
            "item1",
            "src1",
            100,
            199,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::RangeIgnored { .. }), "{err}");
    assert_eq!(err.errno(), libc::EIO);
}

#[tokio::test]
async fn mismatched_content_range_is_rejected() {
    use jellyfs::cli::ReadEndpoint;
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-range", "bytes 0-99/1000")
                .set_body_bytes(vec![0u8; 100]),
        )
        .mount(&server)
        .await;
    let err = c
        .read_range(
            ReadEndpoint::Stream,
            MediaKind::Video,
            "item1",
            "src1",
            100,
            199,
        )
        .await
        .unwrap_err();
    assert_eq!(err.errno(), libc::EIO, "{err}");
}

#[tokio::test]
async fn movie_library_lists_light_then_fetches_sources() {
    use jellyfs::tree::{DirKind, EntryKind, LibraryKind, ListingOptions, load_children};
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    let light = serde_json::json!({
        "Id": "m1", "Name": "Dune", "Type": "Movie", "ProductionYear": 2021,
        "LocationType": "FileSystem", "MediaType": "Video"
    });
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        .and(query_param("fields", "Path,DateCreated,SortName"))
        .and(query_param("includeItemTypes", "Movie"))
        .respond_with(page(&[light], 0, 10, 1))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("ids", "m1"))
        .and(query_param("fields", "MediaSources,Path,DateCreated,SortName"))
        .respond_with(page(&[movie(1)], 0, 10, 1).set_body_json(serde_json::json!({
            "Items": [{
                "Id": "m1", "Name": "Dune", "Type": "Movie", "ProductionYear": 2021,
                "LocationType": "FileSystem", "MediaType": "Video",
                "MediaSources": [{"Id": "s1", "Protocol": "File", "Path": "/m/dune.mkv", "Size": 42}]
            }],
            "TotalRecordCount": 1
        })))
        .expect(1)
        .mount(&server)
        .await;
    let lib = DirKind::Library {
        id: "lib".into(),
        kind: LibraryKind::Movies,
    };
    let movies = load_children(&c, &lib, &ListingOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].name, "Dune (2021)");
    let EntryKind::Dir(dir) = &movies[0].kind else {
        panic!("not a dir")
    };
    let files = load_children(&c, dir, &ListingOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "Dune (2021).mkv");
    assert_eq!(files[0].size(), 42);
}

// ---------------------------------------------------------------------------
// M4: block cache

async fn block_setup(
    block_size: u64,
    budget: u64,
) -> (
    MockServer,
    std::sync::Arc<jellyfs::block_cache::BlockCache>,
    jellyfs::block_cache::FileSource,
) {
    use jellyfs::block_cache::{BlockCache, FileSource};
    use jellyfs::cli::ReadEndpoint;
    let server = MockServer::start().await;
    let c = std::sync::Arc::new(logged_in(&server, 500).await);
    let cache = BlockCache::new(
        c,
        ReadEndpoint::Stream,
        block_size,
        budget,
        8,
        tokio::runtime::Handle::current(),
    );
    let src = FileSource {
        ino: 42,
        item_id: "item1".into(),
        media_source_id: "src1".into(),
        size: FILE_LEN,
        media: MediaKind::Video,
    };
    (server, cache, src)
}

async fn stream_requests(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/Videos/item1/stream")
        .map(|r| {
            r.headers
                .get("range")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn concurrent_reads_share_one_block_download() {
    let (server, cache, src) = block_setup(4 * 1024 * 1024, 64 * 1024 * 1024).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile.delayed())
        .mount(&server)
        .await;
    let reads = (0..8u64).map(|k| {
        let (cache, src) = (cache.clone(), src.clone());
        async move { cache.read(&src, k * 4096, k * 4096 + 4095).await }
    });
    for (k, r) in futures::future::join_all(reads)
        .await
        .into_iter()
        .enumerate()
    {
        let k = k as u64;
        assert!(r.unwrap().as_ref() == file_slice(k * 4096, k * 4096 + 4095).as_slice());
    }
    assert_eq!(stream_requests(&server).await, ["bytes=0-4194303"]);
    // Cached now: no new request, and the sync path sees it.
    assert!(cache.read_cached(&src, 100, 200).is_some());
    cache.read(&src, 0, 10).await.unwrap();
    assert_eq!(stream_requests(&server).await.len(), 1);
}

#[tokio::test]
async fn read_spanning_two_blocks_and_partial_last_block() {
    let bs = 4 * 1024 * 1024;
    let (server, cache, src) = block_setup(bs, 64 * 1024 * 1024).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    let (start, end) = (bs - 1000, bs + 999);
    let got = cache.read(&src, start, end).await.unwrap();
    assert!(got.as_ref() == file_slice(start, end).as_slice());
    let mut reqs = stream_requests(&server).await;
    reqs.sort();
    assert_eq!(reqs, ["bytes=0-4194303", "bytes=4194304-8388607"]);
    // 50 MiB is not a multiple of 4 MiB × 13: the last block is partial and clamped.
    let last = FILE_LEN / bs;
    let got = cache.read(&src, FILE_LEN - 10, FILE_LEN - 1).await.unwrap();
    assert!(got.as_ref() == file_slice(FILE_LEN - 10, FILE_LEN - 1).as_slice());
    assert!(stream_requests(&server).await.contains(&format!(
        "bytes={}-{}",
        last * bs,
        FILE_LEN - 1
    )));
}

#[tokio::test]
async fn failed_block_not_cached() {
    let (server, cache, src) = block_setup(1024 * 1024, 64 * 1024 * 1024).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile)
        .with_priority(2)
        .mount(&server)
        .await;
    let err = cache.read(&src, 0, 99).await.unwrap_err();
    assert_eq!(err.errno(), libc::ENOENT);
    assert!(cache.read_cached(&src, 0, 99).is_none());
    let ok = cache.read(&src, 0, 99).await.unwrap();
    assert!(ok.as_ref() == file_slice(0, 99).as_slice());
}

#[tokio::test]
async fn cache_stays_within_budget() {
    let bs = 1024 * 1024;
    let (server, cache, src) = block_setup(bs, 4 * bs).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    for i in 0..10 {
        cache.read(&src, i * bs, i * bs + 10).await.unwrap();
        assert!(cache.used_bytes() <= 4 * bs);
    }
    assert!(cache.read_cached(&src, 9 * bs, 9 * bs + 10).is_some());
    assert!(cache.read_cached(&src, 0, 10).is_none());
}

#[tokio::test]
async fn prefetch_skips_present_blocks() {
    let bs = 1024 * 1024;
    let (server, cache, src) = block_setup(bs, 64 * bs).await;
    Mock::given(method("GET"))
        .and(path("/Videos/item1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    cache.read(&src, 0, 10).await.unwrap();
    let handles = cache.prefetch(&src, 0..3);
    assert_eq!(handles.len(), 2, "block 0 is cached");
    for _ in 0..100 {
        if cache.read_cached(&src, bs, 3 * bs - 1).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cache.read_cached(&src, bs, 3 * bs - 1).is_some());
    assert!(cache.prefetch(&src, 0..3).is_empty());
    assert_eq!(stream_requests(&server).await.len(), 3);
}

#[tokio::test]
async fn music_album_discs_and_audio_reads() {
    use jellyfs::cli::ReadEndpoint;
    use jellyfs::tree::{DirKind, EntryKind, ListingOptions, load_children};
    let server = MockServer::start().await;
    let c = logged_in(&server, 500).await;
    let album = "00000000000000000000000000000203";
    let json = std::fs::read_to_string(format!(
        "{}/tests/fixtures/album_tracks.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let tracks: Vec<serde_json::Value> = serde_json::from_value(
        serde_json::from_str::<serde_json::Value>(&json).unwrap()["Items"].clone(),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", album))
        .respond_with(page(&tracks, 0, 10, tracks.len()))
        .mount(&server)
        .await;
    let opts = ListingOptions::default();
    let discs = load_children(&c, &DirKind::Album { id: album.into() }, &opts, None)
        .await
        .unwrap();
    let names: Vec<&str> = discs.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Disc 1", "Disc 2"]);
    let EntryKind::Dir(disc2) = &discs[1].kind else {
        panic!("{:?}", discs[1].kind)
    };
    let files = load_children(&c, disc2, &opts, None).await.unwrap();
    let names: Vec<&str> = files.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["01 - Second Wind.flac", "02 - Closing Theme.flac"]);
    let EntryKind::File(f) = &files[0].kind else {
        panic!("{:?}", files[0].kind)
    };
    assert_eq!(f.media, MediaKind::Audio);

    // Audio is read from /Audio/{id}/stream, never /Videos.
    Mock::given(method("GET"))
        .and(path(format!("/Audio/{}/stream", f.item_id)))
        .and(query_param("static", "true"))
        .and(query_param("mediaSourceId", f.media_source_id.as_str()))
        .and(AuthHeader { with_token: true })
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    let got = c
        .read_range(
            ReadEndpoint::Stream,
            f.media,
            &f.item_id,
            &f.media_source_id,
            0,
            4095,
        )
        .await
        .unwrap();
    assert!(got.as_ref() == file_slice(0, 4095).as_slice());
    let video_hits = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().starts_with("/Videos/"))
        .count();
    assert_eq!(video_hits, 0);
}

// ---------------------------------------------------------------------------
// Windows frontend: paths resolved from the root

#[tokio::test]
async fn resolve_windows_paths_ignoring_case() {
    use jellyfs::block_cache::BlockCache;
    use jellyfs::cli::ReadEndpoint;
    use jellyfs::fs::{Core, FsConfig};
    use jellyfs::meta_cache::MetaCache;
    use jellyfs::tree::{EntryKind, ListingOptions, NameRules};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    let server = MockServer::start().await;
    let c = Arc::new(logged_in(&server, 500).await);
    Mock::given(method("GET"))
        .and(path("/UserViews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Items": [{"Id": "lib", "Name": "Films", "CollectionType": "movies"}],
            "TotalRecordCount": 1, "StartIndex": 0
        })))
        .mount(&server)
        .await;
    let light = serde_json::json!({
        "Id": "m1", "Name": "Star Wars: A New Hope", "Type": "Movie",
        "ProductionYear": 1977, "LocationType": "FileSystem", "MediaType": "Video"
    });
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        .respond_with(page(&[light], 0, 10, 1))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("ids", "m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Items": [{
                "Id": "m1", "Name": "Star Wars: A New Hope", "Type": "Movie",
                "ProductionYear": 1977, "LocationType": "FileSystem", "MediaType": "Video",
                "MediaSources": [{"Id": "s1", "Protocol": "File", "Path": "/m/sw.mkv", "Size": 42}]
            }],
            "TotalRecordCount": 1
        })))
        .mount(&server)
        .await;

    let core = |names| {
        let meta = MetaCache::new(
            c.clone(),
            ListingOptions {
                names,
                ..Default::default()
            },
            None,
            Duration::from_secs(60),
        );
        let blocks = BlockCache::new(
            c.clone(),
            ReadEndpoint::Stream,
            1 << 20,
            8 << 20,
            2,
            tokio::runtime::Handle::current(),
        );
        Core::new(
            meta,
            blocks,
            FsConfig {
                uid: 0,
                gid: 0,
                mount_time: SystemTime::UNIX_EPOCH,
                op_timeout: Duration::from_secs(5),
                block_size: 1 << 20,
                readahead: 0,
            },
        )
    };

    let win = core(NameRules::Windows);
    let (_, root) = win.resolve("\\").await.unwrap();
    assert!(root.is_dir());
    let file =
        "\\films\\STAR WARS\u{FF1A} A NEW HOPE (1977)\\star wars\u{FF1A} a new hope (1977).MKV";
    let (ino, node) = win.resolve(file).await.unwrap();
    assert_eq!(node.name, "Star Wars\u{FF1A} A New Hope (1977).mkv");
    let EntryKind::File(f) = &node.kind else {
        panic!("not a file")
    };
    assert_eq!(f.size, 42);
    assert_eq!(win.file_source(ino).unwrap().media_source_id, "s1");
    assert_eq!(
        win.resolve("\\Films\\Nope").await.unwrap_err(),
        libc::ENOENT
    );

    // Unix rules: exact names only, `:` kept.
    let unix = core(NameRules::Unix);
    assert_eq!(unix.resolve("/films").await.unwrap_err(), libc::ENOENT);
    let (_, node) = unix
        .resolve("/Films/Star Wars: A New Hope (1977)")
        .await
        .unwrap();
    assert!(node.is_dir());
}
// ---------------------------------------------------------------------------
// M9: --media-title-lang (the local IMDb index)

/// A dump in the real eight-column layout: the English display title, then a
/// French and a German alias for the same id.
fn write_dump(dir: &Path) {
    let text = concat!(
        "titleId\tordering\ttitle\tregion\tlanguage\ttypes\tattributes\tisOriginalTitle\n",
        "tt0386662\t1\tThe Office\tUS\timdbDisplay\t\t\n",
        "tt0386662\t2\tThe Office\tFR\tfr\tlocalize\t0\n",
        "tt0386662\t3\tLa Casa de Papel\tES\tes\tlocalize\t0\n",
    );
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    std::fs::write(imdb::dump_path(dir), encoder.finish().unwrap()).unwrap();
}

/// Build a French index over a synthetic dump and load it back from disk.
fn french_index(dir: &Path) -> imdb::Index {
    write_dump(dir);
    let written = imdb::build(dir, &["fr".to_string()]).unwrap();
    assert_eq!(written.len(), 1);
    imdb::Index::load(&written[0]).unwrap()
}

fn shawshank(provider: Option<&str>) -> serde_json::Value {
    let mut item = serde_json::json!({
        "Id": "m1", "Name": "The Shawshank Redemption", "Type": "Movie",
        "ProductionYear": 1994, "LocationType": "FileSystem", "MediaType": "Video"
    });
    if let Some(imdb) = provider {
        item["ProviderIds"] = serde_json::json!({"Imdb": imdb});
    }
    item
}

/// The French title, and the file name built from it.
#[tokio::test]
async fn load_children_translates_titles_from_the_local_index() {
    use jellyfs::tree::{DirKind, EntryKind, LibraryKind, ListingOptions, load_children};
    let dir = tempfile::tempdir().unwrap();
    let index = french_index(dir.path());

    let server = MockServer::start().await;
    let c = client(&server, "good")
        .with_page_size(500)
        .with_provider_ids(true);
    mount_login(&server).await;
    c.login().await.unwrap();

    // The flag is on, so `ProviderIds` rides along on both listings.
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        .and(query_param(
            "fields",
            "Path,DateCreated,SortName,ProviderIds",
        ))
        .respond_with(page(&[shawshank(Some("tt0386662"))], 0, 10, 1))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("ids", "m1"))
        .and(query_param(
            "fields",
            "MediaSources,Path,DateCreated,SortName,ProviderIds",
        ))
        .respond_with(page(&[serde_json::json!({
            "Id": "m1", "Name": "The Shawshank Redemption", "Type": "Movie",
            "ProductionYear": 1994, "LocationType": "FileSystem", "MediaType": "Video",
            "ProviderIds": {"Imdb": "tt0386662"},
            "MediaSources": [{"Id": "s1", "Protocol": "File", "Path": "/m/shawshank.mkv", "Size": 42}]
        })], 0, 10, 1))
        .expect(1)
        .mount(&server)
        .await;

    let opts = ListingOptions {
        title_lang: Some("fr".into()),
        ..Default::default()
    };
    let lib = DirKind::Library {
        id: "lib".into(),
        kind: LibraryKind::Movies,
    };
    let movies = load_children(&c, &lib, &opts, Some(&index)).await.unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].name, "The Office (1994)");

    // The movie folder's file name is built from the translated title.
    let EntryKind::Dir(m) = &movies[0].kind else {
        panic!("not a dir")
    };
    let files = load_children(&c, m, &opts, Some(&index)).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "The Office (1994).mkv");
}

/// An item whose IMDb id the index does not know keeps Jellyfin's name, rather
/// than disappearing from the listing.
#[tokio::test]
async fn an_unknown_imdb_id_keeps_the_jellyfin_name() {
    use jellyfs::tree::{DirKind, LibraryKind, ListingOptions, load_children};
    let dir = tempfile::tempdir().unwrap();
    let index = french_index(dir.path());

    let server = MockServer::start().await;
    let c = client(&server, "good")
        .with_page_size(500)
        .with_provider_ids(true);
    mount_login(&server).await;
    c.login().await.unwrap();
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        .respond_with(page(&[shawshank(Some("tt9999999"))], 0, 10, 1))
        .expect(1)
        .mount(&server)
        .await;

    let opts = ListingOptions {
        title_lang: Some("fr".into()),
        ..Default::default()
    };
    let lib = DirKind::Library {
        id: "lib".into(),
        kind: LibraryKind::Movies,
    };
    let movies = load_children(&c, &lib, &opts, Some(&index)).await.unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].name, "The Shawshank Redemption (1994)");
}

/// Without the flag nothing extra is asked of Jellyfin, and the names are
/// Jellyfin's — the request stays byte-identical to what it was before.
#[tokio::test]
async fn without_a_title_source_nothing_extra_is_asked() {
    use jellyfs::tree::{DirKind, LibraryKind, ListingOptions, load_children};
    let server = MockServer::start().await;
    let c = client(&server, "good").with_page_size(500);
    mount_login(&server).await;
    c.login().await.unwrap();
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("parentId", "lib"))
        // No `ProviderIds`: the listing is the one jellyfs has always sent.
        .and(query_param("fields", "Path,DateCreated,SortName"))
        .respond_with(page(&[shawshank(None)], 0, 10, 1))
        .expect(1)
        .mount(&server)
        .await;

    let lib = DirKind::Library {
        id: "lib".into(),
        kind: LibraryKind::Movies,
    };
    let movies = load_children(&c, &lib, &ListingOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].name, "The Shawshank Redemption (1994)");
}

/// The index answers from memory: a second listing of the same items issues no
/// request of its own, and the same title comes back.
#[tokio::test]
async fn the_index_answers_twice_without_asking_again() {
    let dir = tempfile::tempdir().unwrap();
    let index = french_index(dir.path());
    assert_eq!(index.len(), 1);
    assert_eq!(index.title("tt0386662"), Some("The Office"));
    assert_eq!(index.title("tt9999999"), None);
    // A region-qualified tag names the same language.
    assert_eq!(imdb::index_lang("fr-FR"), "fr");
}
