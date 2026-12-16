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
    assert_eq!(views[0].collection_type.as_deref(), Some("movies"));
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
