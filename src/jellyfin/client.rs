//! Jellyfin HTTP client: login, authenticated requests, retries.
//!
//! Authentication uses only the `Authorization: MediaBrowser …` header (Jellyfin
//! 12 disables the legacy `X-Emby-*` headers and `api_key` by default). The
//! token and password live in [`SecretString`]s and the header value is marked
//! sensitive, so neither appears in logs or `Debug` output.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde_json::json;
use thiserror::Error;
use tracing::{debug, info, warn};

use super::model::{AuthenticationResult, BaseItem, QueryResult, SystemInfo, major_version};

pub const CLIENT_NAME: &str = "jellyfs";
pub const MIN_MAJOR_VERSION: u32 = 12;

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("cannot reach the server at {url}")]
    Unreachable { url: String, source: reqwest::Error },
    #[error("{method} {path}: request failed")]
    Network {
        method: Method,
        path: String,
        source: reqwest::Error,
    },
    #[error("{method} {path}: HTTP {status}")]
    Status {
        method: Method,
        path: String,
        status: StatusCode,
    },
    #[error("login refused: wrong username or password")]
    BadCredentials,
    #[error("{method} {path}: access denied (HTTP {status})")]
    Denied {
        method: Method,
        path: String,
        status: StatusCode,
    },
    #[error("{path}: unexpected response: {reason}")]
    Decode { path: String, reason: String },
    #[error("{0}")]
    NotJellyfin(String),
    #[error("Jellyfin {0} is not supported: jellyfs needs Jellyfin {MIN_MAJOR_VERSION}.0 or later")]
    UnsupportedVersion(String),
}

impl ApiError {
    /// Errno to return to the kernel for this error.
    pub fn errno(&self) -> i32 {
        match self {
            ApiError::Status {
                status: StatusCode::NOT_FOUND,
                ..
            } => libc::ENOENT,
            ApiError::BadCredentials | ApiError::Denied { .. } => libc::EACCES,
            _ => libc::EIO,
        }
    }

    /// This error and its sources, joined by `: ` (for logs).
    pub fn chain(&self) -> String {
        error_chain(self)
    }

    fn is_retryable(&self) -> bool {
        match self {
            ApiError::Network { .. } | ApiError::Unreachable { .. } => true,
            ApiError::Status { status, .. } => status.is_server_error(),
            _ => false,
        }
    }
}

/// An error and its sources, joined by `: `.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(e) = cur {
        out.push_str(": ");
        out.push_str(&e.to_string());
        cur = e.source();
    }
    out
}

/// Everything needed to build a [`JellyfinClient`].
pub struct ClientConfig {
    pub server: Url,
    pub username: String,
    pub password: SecretString,
    pub device_name: String,
    pub device_id: String,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub retries: u32,
}

#[derive(Clone)]
struct Session {
    token: SecretString,
    user_id: String,
}

pub struct JellyfinClient {
    http: reqwest::Client,
    base: String,
    username: String,
    password: SecretString,
    device_name: String,
    device_id: String,
    read_timeout: Duration,
    retries: u32,
    /// Never held across an `.await`.
    session: RwLock<Option<Session>>,
}

impl std::fmt::Debug for JellyfinClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinClient")
            .field("base", &self.base)
            .field("username", &self.username)
            .field("device_id", &self.device_id)
            .field("logged_in", &self.user_id().is_some())
            .finish_non_exhaustive()
    }
}

/// Backoff before retry number `attempt` (0-based): 200 ms, 400 ms, 800 ms, …
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(200u64.saturating_mul(1u64 << attempt.min(10)))
}

impl JellyfinClient {
    pub fn new(cfg: ClientConfig) -> Result<Self, ApiError> {
        let http = reqwest::Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .read_timeout(cfg.read_timeout)
            .user_agent(concat!("jellyfs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ApiError::Unreachable {
                url: cfg.server.to_string(),
                source: e,
            })?;
        Ok(Self {
            http,
            base: cfg.server.as_str().trim_end_matches('/').to_string(),
            username: cfg.username,
            password: cfg.password,
            device_name: cfg.device_name,
            device_id: cfg.device_id,
            read_timeout: cfg.read_timeout,
            retries: cfg.retries,
            session: RwLock::new(None),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub fn user_id(&self) -> Option<String> {
        self.session
            .read()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.user_id.clone()))
    }

    fn token(&self) -> Option<SecretString> {
        self.session
            .read()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.token.clone()))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// The `Authorization` header, marked sensitive so it is never printed.
    pub fn auth_header(&self, token: Option<&SecretString>) -> HeaderValue {
        let mut v = format!(
            r#"MediaBrowser Client="{CLIENT_NAME}", Device="{}", DeviceId="{}", Version="{}""#,
            self.device_name,
            self.device_id,
            env!("CARGO_PKG_VERSION")
        );
        if let Some(t) = token {
            v.push_str(&format!(r#", Token="{}""#, t.expose_secret()));
        }
        let mut hv = HeaderValue::from_str(&v)
            .unwrap_or_else(|_| HeaderValue::from_static("MediaBrowser Client=\"jellyfs\""));
        hv.set_sensitive(true);
        hv
    }

    /// Send one request (no retry), logging method, path, status and duration.
    async fn send_once(
        &self,
        method: &Method,
        path: &str,
        build: &(dyn Fn(RequestBuilder) -> RequestBuilder + Sync),
        token: Option<&SecretString>,
    ) -> Result<Response, ApiError> {
        let start = Instant::now();
        let req = self
            .http
            .request(method.clone(), self.url(path))
            .header(AUTHORIZATION, self.auth_header(token))
            .timeout(self.read_timeout);
        let res = build(req).send().await;
        match res {
            Ok(resp) => {
                debug!(
                    %method, path, status = resp.status().as_u16(),
                    ms = start.elapsed().as_millis() as u64, "http"
                );
                Ok(resp)
            }
            Err(e) => {
                debug!(%method, path, error = error_chain(&e), ms = start.elapsed().as_millis() as u64, "http");
                Err(if e.is_connect() {
                    ApiError::Unreachable {
                        url: self.base.clone(),
                        source: e,
                    }
                } else {
                    ApiError::Network {
                        method: method.clone(),
                        path: path.into(),
                        source: e,
                    }
                })
            }
        }
    }

    /// Send with retries on network errors and 5xx (exponential backoff).
    /// Non-success statuses other than 5xx are returned as `Ok(resp)`.
    async fn send_retrying(
        &self,
        method: &Method,
        path: &str,
        build: &(dyn Fn(RequestBuilder) -> RequestBuilder + Sync),
        token: Option<&SecretString>,
    ) -> Result<Response, ApiError> {
        let mut attempt = 0;
        loop {
            let result = match self.send_once(method, path, build, token).await {
                Ok(r) if r.status().is_server_error() => Err(ApiError::Status {
                    method: method.clone(),
                    path: path.into(),
                    status: r.status(),
                }),
                other => other,
            };
            match result {
                Err(e) if e.is_retryable() && attempt < self.retries => {
                    let wait = backoff(attempt);
                    warn!(%method, path, error = e.chain(), retry_in_ms = wait.as_millis() as u64, "retrying");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// Authenticated request: retries, and on a `401` logs in again once and
    /// replays the request. Returns the response for any 2xx/3xx/4xx except
    /// 401/403, which become [`ApiError::Denied`].
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        build: &(dyn Fn(RequestBuilder) -> RequestBuilder + Sync),
    ) -> Result<Response, ApiError> {
        let token = match self.token() {
            Some(t) => t,
            None => {
                self.login().await?;
                self.token().ok_or(ApiError::BadCredentials)?
            }
        };
        let resp = self
            .send_retrying(&method, path, build, Some(&token))
            .await?;
        let resp = if resp.status() == StatusCode::UNAUTHORIZED {
            info!(path, "token rejected, logging in again");
            self.login().await?;
            let token = self.token().ok_or(ApiError::BadCredentials)?;
            self.send_retrying(&method, path, build, Some(&token))
                .await?
        } else {
            resp
        };
        match resp.status() {
            s @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Err(ApiError::Denied {
                method,
                path: path.into(),
                status: s,
            }),
            _ => Ok(resp),
        }
    }

    /// Authenticated `GET` returning JSON; any non-2xx status is an error.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        let resp = self.send(Method::GET, path, &|r| r.query(query)).await?;
        decode(Method::GET, path, resp).await
    }

    /// `GET /System/Info/Public`, without authentication: checks that the URL
    /// points at a Jellyfin server whose version is supported.
    pub async fn public_info(&self) -> Result<SystemInfo, ApiError> {
        let path = "/System/Info/Public";
        let resp = self.send_retrying(&Method::GET, path, &|r| r, None).await?;
        let info: SystemInfo = decode(Method::GET, path, resp).await.map_err(|e| match e {
            ApiError::Decode { .. } | ApiError::Status { .. } => ApiError::NotJellyfin(format!(
                "{} does not look like a Jellyfin server ({e})",
                self.base
            )),
            e => e,
        })?;
        check_version(&info)?;
        Ok(info)
    }

    /// `POST /Users/AuthenticateByName`; stores the token and user id.
    pub async fn login(&self) -> Result<(), ApiError> {
        let path = "/Users/AuthenticateByName";
        let body = json!({
            "Username": self.username,
            "Pw": self.password.expose_secret(),
        });
        let resp = self
            .send_retrying(&Method::POST, path, &|r| r.json(&body), None)
            .await?;
        if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
            return Err(ApiError::BadCredentials);
        }
        let auth: AuthenticationResult = decode(Method::POST, path, resp).await?;
        let (Some(token), Some(user)) = (auth.access_token, auth.user) else {
            return Err(ApiError::Decode {
                path: path.into(),
                reason: "missing AccessToken or User".into(),
            });
        };
        if let Ok(mut s) = self.session.write() {
            *s = Some(Session {
                token: SecretString::from(token),
                user_id: user.id,
            });
        }
        info!(username = %self.username, "logged in");
        Ok(())
    }

    /// `POST /Sessions/Logout`: ends this session on the server.
    pub async fn logout(&self) -> Result<(), ApiError> {
        let Some(token) = self.token() else {
            return Ok(());
        };
        let path = "/Sessions/Logout";
        let resp = self
            .send_once(&Method::POST, path, &|r| r, Some(&token))
            .await?;
        if let Ok(mut s) = self.session.write() {
            *s = None;
        }
        if resp.status().is_success() || resp.status() == StatusCode::UNAUTHORIZED {
            info!("logged out");
            Ok(())
        } else {
            Err(ApiError::Status {
                method: Method::POST,
                path: path.into(),
                status: resp.status(),
            })
        }
    }

    /// `GET /System/Info` (authenticated).
    pub async fn system_info(&self) -> Result<SystemInfo, ApiError> {
        let info: SystemInfo = self.get_json("/System/Info", &[]).await?;
        check_version(&info)?;
        Ok(info)
    }

    /// `GET /UserViews?userId=`: the libraries this user can see.
    pub async fn user_views(&self) -> Result<Vec<BaseItem>, ApiError> {
        let user_id = self.require_user_id().await?;
        let r: QueryResult<BaseItem> = self.get_json("/UserViews", &[("userId", user_id)]).await?;
        Ok(r.items)
    }

    async fn require_user_id(&self) -> Result<String, ApiError> {
        if let Some(id) = self.user_id() {
            return Ok(id);
        }
        self.login().await?;
        self.user_id().ok_or(ApiError::BadCredentials)
    }
}

fn check_version(info: &SystemInfo) -> Result<(), ApiError> {
    let v = info.version.as_deref().unwrap_or("unknown");
    match major_version(v) {
        Some(m) if m >= MIN_MAJOR_VERSION => Ok(()),
        _ => Err(ApiError::UnsupportedVersion(v.to_string())),
    }
}

async fn decode<T: DeserializeOwned>(
    method: Method,
    path: &str,
    resp: Response,
) -> Result<T, ApiError> {
    let status = resp.status();
    if !status.is_success() {
        return Err(ApiError::Status {
            method,
            path: path.into(),
            status,
        });
    }
    let bytes = resp.bytes().await.map_err(|e| ApiError::Network {
        method,
        path: path.into(),
        source: e,
    })?;
    serde_json::from_slice(&bytes).map_err(|e| ApiError::Decode {
        path: path.into(),
        reason: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> JellyfinClient {
        JellyfinClient::new(ClientConfig {
            server: Url::parse("https://jf.example/base").unwrap(),
            username: "alice".into(),
            password: SecretString::from("hunter2".to_string()),
            device_name: "host".into(),
            device_id: "dev123".into(),
            connect_timeout: Duration::from_secs(1),
            read_timeout: Duration::from_secs(1),
            retries: 0,
        })
        .unwrap()
    }

    #[test]
    fn header_format_and_sensitive() {
        let c = client();
        let h = c.auth_header(None);
        assert_eq!(
            h.to_str().unwrap(),
            format!(
                r#"MediaBrowser Client="jellyfs", Device="host", DeviceId="dev123", Version="{}""#,
                env!("CARGO_PKG_VERSION")
            )
        );
        let t = SecretString::from("tok-xyz".to_string());
        let h = c.auth_header(Some(&t));
        assert!(h.is_sensitive());
        assert!(h.to_str().unwrap().ends_with(r#", Token="tok-xyz""#));
        assert!(!format!("{h:?}").contains("tok-xyz"));
    }

    #[test]
    fn debug_has_no_secret() {
        let c = client();
        if let Ok(mut s) = c.session.write() {
            *s = Some(Session {
                token: SecretString::from("tok-xyz".to_string()),
                user_id: "u".into(),
            });
        }
        let d = format!("{c:?}");
        assert!(!d.contains("hunter2") && !d.contains("tok-xyz"), "{d}");
    }

    #[test]
    fn url_keeps_base_path() {
        assert_eq!(
            client().url("/UserViews"),
            "https://jf.example/base/UserViews"
        );
    }

    #[test]
    fn backoff_doubles() {
        assert_eq!(backoff(0), Duration::from_millis(200));
        assert_eq!(backoff(1), Duration::from_millis(400));
        assert_eq!(backoff(2), Duration::from_millis(800));
    }
}
