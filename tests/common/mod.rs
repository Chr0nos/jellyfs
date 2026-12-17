//! The fake Jellyfin server shared by the end-to-end tests.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

pub const FILE_LEN: u64 = 50 * 1024 * 1024;

pub fn file_byte(i: u64) -> u8 {
    let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (i >> 7);
    (x >> 24) as u8
}

pub fn file_slice(start: u64, end: u64) -> Vec<u8> {
    (start..=end).map(file_byte).collect()
}

pub struct RangeFile;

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

/// A fake Jellyfin server with one movie library holding one movie,
/// `movie` (2021), whose file is [`FILE_LEN`] bytes of [`file_byte`].
pub async fn fake_server(movie: &str) -> MockServer {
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
    let items = |with_sources: bool| {
        let mut m = serde_json::json!({
            "Id": "m1", "Name": movie, "Type": "Movie", "ProductionYear": 2021,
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
        .respond_with(json(items(false)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .and(query_param("ids", "m1"))
        .respond_with(json(items(true)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/Videos/m1/stream"))
        .respond_with(RangeFile)
        .mount(&server)
        .await;
    server
}
