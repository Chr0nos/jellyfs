//! Jellyfin HTTP client: login, authenticated requests, retries.
//!
//! Authentication uses only the `Authorization: MediaBrowser …` header (Jellyfin
//! 12 disables the legacy `X-Emby-*` headers and `api_key` by default). The
//! token and password live in [`SecretString`]s and the header value is marked
//! sensitive, so neither appears in logs or `Debug` output.

use std::collections::HashSet;

use bytes::Bytes;
use std::sync::RwLock;

use futures::{StreamExt, TryStreamExt};
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde_json::json;
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::cli::ReadEndpoint;

use super::model::{
    AuthenticationResult, BaseItem, ItemKind, MediaKind, QueryResult, SystemInfo, parse_version,
};

pub const CLIENT_NAME: &str = "jellyfs";
/// Oldest supported server, as `(major, minor)`. The routes and fields jellyfs
/// uses are the same from 10.9 to 12.x (12.0 followed 10.11 in the numbering);
/// 10.9 introduced `/UserViews` and `/Items?userId=`.
pub const MIN_VERSION: (u32, u32) = (10, 9);
/// Items per page for `GET /Items`.
pub const PAGE_SIZE: u32 = 500;
/// Pages of `GET /Items` fetched at once after the first one.
pub const PAGE_CONCURRENCY: usize = 4;
/// `fields=` requested on every item listing.
pub const ITEM_FIELDS: &str = "MediaSources,Path,DateCreated,SortName";
/// `fields=` for listings that do not need the files: much cheaper on the
/// server, which builds full media-source info (every stream) per item.
pub const ITEM_FIELDS_LIGHT: &str = "Path,DateCreated,SortName";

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
    #[error("GET {path}: server ignored the Range header (HTTP {status} instead of 206)")]
    RangeIgnored { path: String, status: StatusCode },
    #[error("Jellyfin {0} is not supported: jellyfs needs Jellyfin {major}.{minor} or later", major = MIN_VERSION.0, minor = MIN_VERSION.1)]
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
    page_size: u32,
    /// Ask for `ProviderIds` on every listing (for `--media-title-lang`).
    include_provider_ids: bool,
    /// Serializes logins: Jellyfin revokes the previous token of a device on
    /// each login, so concurrent re-logins would invalidate each other.
    login_lock: tokio::sync::Mutex<()>,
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
            page_size: PAGE_SIZE,
            include_provider_ids: false,
            login_lock: tokio::sync::Mutex::new(()),
            session: RwLock::new(None),
        })
    }

    /// Override the page size of `GET /Items` (tests).
    pub fn with_page_size(mut self, page_size: u32) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    /// Also request `ProviderIds` on every listing. Only `--media-title-lang`
    /// needs them; without it the `fields=` list stays as small as possible.
    pub fn with_provider_ids(mut self, yes: bool) -> Self {
        self.include_provider_ids = yes;
        self
    }

    /// The `fields=` value for a listing, `ProviderIds` appended only when
    /// [`Self::with_provider_ids`] asked for it.
    fn fields(&self, with_sources: bool) -> String {
        let base = if with_sources {
            ITEM_FIELDS
        } else {
            ITEM_FIELDS_LIGHT
        };
        if self.include_provider_ids {
            format!("{base},ProviderIds")
        } else {
            base.to_string()
        }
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
            None => self.relogin(None).await?,
        };
        let resp = self
            .send_retrying(&method, path, build, Some(&token))
            .await?;
        let resp = if resp.status() == StatusCode::UNAUTHORIZED {
            info!(path, "token rejected, logging in again");
            let token = self.relogin(Some(&token)).await?;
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

    /// Log in unless another task already replaced `stale` (single-flight).
    /// Returns the current token.
    async fn relogin(&self, stale: Option<&SecretString>) -> Result<SecretString, ApiError> {
        let _guard = self.login_lock.lock().await;
        let refreshed = match (self.token(), stale) {
            (Some(cur), Some(old)) => cur.expose_secret() != old.expose_secret(),
            (Some(_), None) => true,
            (None, _) => false,
        };
        if !refreshed {
            self.login_unlocked().await?;
        }
        self.token().ok_or(ApiError::BadCredentials)
    }

    /// `POST /Users/AuthenticateByName`; stores the token and user id.
    pub async fn login(&self) -> Result<(), ApiError> {
        let _guard = self.login_lock.lock().await;
        self.login_unlocked().await
    }

    async fn login_unlocked(&self) -> Result<(), ApiError> {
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

    /// `GET /Items?userId=&parentId=…`, following pagination until
    /// `TotalRecordCount`. `include_item_types` is always sent together with
    /// `recursive=true` (Jellyfin 12 changed how `recursive` applies with filters).
    ///
    /// The first page gives the total; the remaining pages are then fetched
    /// [`PAGE_CONCURRENCY`] at a time. Items are de-duplicated by id, in case
    /// the library changes between pages.
    pub async fn items(
        &self,
        parent_id: &str,
        include_item_types: Option<ItemKind>,
        with_sources: bool,
    ) -> Result<Vec<BaseItem>, ApiError> {
        let user_id = self.require_user_id().await?;
        let fields = self.fields(with_sources);
        let first = self
            .items_page(&user_id, parent_id, include_item_types, &fields, 0)
            .await?;
        let total = first.total_record_count;
        let mut out = first.items;
        if !out.is_empty() && (out.len() as u64) < total {
            let starts = (out.len() as u64..total).step_by(self.page_size as usize);
            let pages: Vec<QueryResult<BaseItem>> = futures::stream::iter(starts)
                .map(|start| {
                    self.items_page(&user_id, parent_id, include_item_types, &fields, start)
                })
                .buffered(PAGE_CONCURRENCY)
                .try_collect()
                .await?;
            let mut seen: HashSet<String> = out.iter().map(|i| i.id.clone()).collect();
            for page in pages {
                out.extend(page.items.into_iter().filter(|i| seen.insert(i.id.clone())));
            }
        }
        Ok(out)
    }

    /// One item with its media sources (`GET /Items?ids=`). A missing item
    /// is reported as a `404`.
    pub async fn item_with_sources(&self, item_id: &str) -> Result<BaseItem, ApiError> {
        let user_id = self.require_user_id().await?;
        let q = [
            ("userId", user_id),
            ("ids", item_id.to_string()),
            ("fields", self.fields(true)),
            ("enableImages", "false".to_string()),
            ("enableUserData", "false".to_string()),
        ];
        let r: QueryResult<BaseItem> = self.get_json("/Items", &q).await?;
        r.items
            .into_iter()
            .find(|i| i.id == item_id)
            .ok_or(ApiError::Status {
                method: Method::GET,
                path: "/Items".into(),
                status: StatusCode::NOT_FOUND,
            })
    }

    async fn items_page(
        &self,
        user_id: &str,
        parent_id: &str,
        include_item_types: Option<ItemKind>,
        fields: &str,
        start: u64,
    ) -> Result<QueryResult<BaseItem>, ApiError> {
        let mut q: Vec<(&str, String)> = vec![
            ("userId", user_id.to_string()),
            ("parentId", parent_id.to_string()),
            ("fields", fields.to_string()),
            ("enableImages", "false".into()),
            ("enableUserData", "false".into()),
            ("sortBy", "SortName".into()),
            ("startIndex", start.to_string()),
            ("limit", self.page_size.to_string()),
        ];
        if let Some(types) = include_item_types {
            q.push(("recursive", "true".into()));
            q.push(("includeItemTypes", types.as_str().to_string()));
        }
        self.get_json("/Items", &q).await
    }

    /// Read bytes `start..=end` of a media source with one `Range` request.
    ///
    /// The server must answer `206` with a `Content-Range` starting at `start`;
    /// a `200` (Range ignored) is an error and its body is not read. The body
    /// may stop short of `end` only if `Content-Range` says so.
    pub async fn read_range(
        &self,
        route: ReadEndpoint,
        media: MediaKind,
        item_id: &str,
        media_source_id: &str,
        start: u64,
        end: u64,
    ) -> Result<Bytes, ApiError> {
        let (path, query): (String, Vec<(&str, &str)>) = match route {
            ReadEndpoint::Stream => (
                stream_path(media, item_id),
                vec![("static", "true"), ("mediaSourceId", media_source_id)],
            ),
            ReadEndpoint::Download => (format!("/Items/{media_source_id}/Download"), vec![]),
        };
        let range = format!("bytes={start}-{end}");
        let resp = self
            .send(Method::GET, &path, &|r| {
                r.query(&query)
                    .header(reqwest::header::RANGE, range.as_str())
            })
            .await?;
        let status = resp.status();
        if status != StatusCode::PARTIAL_CONTENT {
            drop(resp);
            return Err(if status.is_success() {
                warn!(
                    path,
                    range,
                    status = status.as_u16(),
                    "server ignored the Range header"
                );
                ApiError::RangeIgnored { path, status }
            } else {
                ApiError::Status {
                    method: Method::GET,
                    path,
                    status,
                }
            });
        }
        let cr = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        let Some(cr) = cr.filter(|cr| cr.start == start && cr.end <= end) else {
            return Err(ApiError::Decode {
                path,
                reason: format!("206 with a Content-Range that does not match {range}"),
            });
        };
        // Read into a buffer of exactly the expected size: `bytes()` grows its
        // buffer and can leave a block in an allocation larger than its length,
        // which the block cache's byte budget would not see.
        let expected = cr.end - cr.start + 1;
        let mut resp = resp;
        let mut body = bytes::BytesMut::with_capacity(expected as usize);
        loop {
            let chunk = resp.chunk().await.map_err(|e| ApiError::Network {
                method: Method::GET,
                path: path.clone(),
                source: e,
            })?;
            let Some(chunk) = chunk else { break };
            if (body.len() + chunk.len()) as u64 > expected {
                return Err(ApiError::Decode {
                    path,
                    reason: format!("body longer than the {expected} bytes announced"),
                });
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() as u64 != expected {
            return Err(ApiError::Decode {
                path,
                reason: format!("expected {expected} bytes, got {}", body.len()),
            });
        }
        let body = body.freeze();
        Ok(body)
    }

    /// Size of a media source from a `Range: bytes=0-0` request on the stream
    /// route, read from `Content-Range`. The body is not read.
    pub async fn probe_size(
        &self,
        media: MediaKind,
        item_id: &str,
        media_source_id: &str,
    ) -> Result<u64, ApiError> {
        let path = stream_path(media, item_id);
        let q = [("static", "true"), ("mediaSourceId", media_source_id)];
        let resp = self
            .send(Method::GET, &path, &|r| {
                r.query(&q).header(reqwest::header::RANGE, "bytes=0-0")
            })
            .await?;
        let status = resp.status();
        let range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        drop(resp);
        match (status, range) {
            (StatusCode::PARTIAL_CONTENT, Some(cr)) => cr.total.ok_or(ApiError::Decode {
                path,
                reason: "Content-Range without total size".into(),
            }),
            (StatusCode::PARTIAL_CONTENT, None) => Err(ApiError::Decode {
                path,
                reason: "206 without a valid Content-Range".into(),
            }),
            (s, _) if s.is_success() => Err(ApiError::RangeIgnored { path, status: s }),
            (s, _) => Err(ApiError::Status {
                method: Method::GET,
                path,
                status: s,
            }),
        }
    }

    async fn require_user_id(&self) -> Result<String, ApiError> {
        if let Some(id) = self.user_id() {
            return Ok(id);
        }
        self.relogin(None).await?;
        self.user_id().ok_or(ApiError::BadCredentials)
    }
}

/// Static-stream route of an item: `/Audio/{id}/stream` for audio,
/// `/Videos/{id}/stream` otherwise (both take `static=true&mediaSourceId=`).
fn stream_path(media: MediaKind, item_id: &str) -> String {
    match media {
        MediaKind::Audio => format!("/Audio/{item_id}/stream"),
        MediaKind::Video => format!("/Videos/{item_id}/stream"),
    }
}

/// A parsed `Content-Range: bytes start-end/total` (total may be `*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub fn parse_content_range(v: &str) -> Option<ContentRange> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    if end < start || total.is_some_and(|t| end >= t) {
        return None;
    }
    Some(ContentRange { start, end, total })
}

fn check_version(info: &SystemInfo) -> Result<(), ApiError> {
    let v = info.version.as_deref().unwrap_or("unknown");
    match parse_version(v) {
        Some(version) if version >= MIN_VERSION => Ok(()),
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
    fn fields_include_provider_ids_only_when_asked() {
        let c = client();
        assert_eq!(c.fields(true), ITEM_FIELDS);
        assert_eq!(c.fields(false), ITEM_FIELDS_LIGHT);
        let c = c.with_provider_ids(true);
        assert_eq!(
            c.fields(true),
            "MediaSources,Path,DateCreated,SortName,ProviderIds"
        );
        assert_eq!(c.fields(false), "Path,DateCreated,SortName,ProviderIds");
    }

    #[test]
    fn content_range() {
        assert_eq!(
            parse_content_range("bytes 0-0/4690444720"),
            Some(ContentRange {
                start: 0,
                end: 0,
                total: Some(4690444720)
            })
        );
        assert_eq!(
            parse_content_range("bytes 10-19/*"),
            Some(ContentRange {
                start: 10,
                end: 19,
                total: None
            })
        );
        assert_eq!(parse_content_range("bytes 10-5/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("bytes */100"), None);
    }

    #[test]
    fn backoff_doubles() {
        assert_eq!(backoff(0), Duration::from_millis(200));
        assert_eq!(backoff(1), Duration::from_millis(400));
        assert_eq!(backoff(2), Duration::from_millis(800));
    }
}
