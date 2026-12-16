//! Integration tests against a fake Jellyfin server (wiremock).

use std::time::Duration;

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
        .respond_with(public_info("10.11.5"))
        .mount(&server)
        .await;
    let err = client(&server, "good").public_info().await.unwrap_err();
    assert!(matches!(err, ApiError::UnsupportedVersion(_)), "{err}");
    assert!(err.to_string().contains("10.11.5"));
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
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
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
    use jellyfs::tree::{DirKind, EntryKind, load_children};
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
    };
    let entries = load_children(&c, &dir, &[]).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "S01E01 - Movie 1.mkv");
    assert!(matches!(&entries[0].kind, EntryKind::File(f) if f.size == 123456));
}

#[tokio::test]
async fn movie_folder_probes_missing_sizes() {
    use jellyfs::jellyfin::model::BaseItem;
    use jellyfs::tree::{DirKind, EntryKind, load_children};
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
    let entries = load_children(&c, &dir, &[]).await.unwrap();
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
                .read_range(route, "item1", "src1", start, end)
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
            c.read_range(ReadEndpoint::Stream, "item1", "src1", off, end)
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
        .read_range(ReadEndpoint::Stream, "item1", "src1", 100, 199)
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
        .read_range(ReadEndpoint::Stream, "item1", "src1", 100, 199)
        .await
        .unwrap_err();
    assert_eq!(err.errno(), libc::EIO, "{err}");
}

#[tokio::test]
async fn movie_library_lists_light_then_fetches_sources() {
    use jellyfs::tree::{DirKind, EntryKind, LibraryKind, load_children};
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
    let movies = load_children(&c, &lib, &[]).await.unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].name, "Dune (2021)");
    let EntryKind::Dir(dir) = &movies[0].kind else {
        panic!("not a dir")
    };
    let files = load_children(&c, dir, &[]).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "Dune (2021).mkv");
    assert_eq!(files[0].size(), 42);
}
