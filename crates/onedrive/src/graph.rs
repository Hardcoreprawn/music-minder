use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{GraphError, auth::OAuthClient, error::cancellable_delay};

const MAX_DOWNLOAD_RANGE_BYTES: u64 = 8 * 1024 * 1024;

/// Graph endpoint and bounded retry policy.
#[derive(Clone)]
pub struct GraphConfig {
    /// Graph API base URL, normally `https://graph.microsoft.com/v1.0`.
    pub base_url: String,
    /// Number of retries for throttling and transient server failures.
    pub max_retries: u8,
    /// Maximum delay honored from `Retry-After`.
    pub max_retry_after: Duration,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            base_url: "https://graph.microsoft.com/v1.0".into(),
            max_retries: 4,
            max_retry_after: Duration::from_secs(30),
        }
    }
}

/// Typed Microsoft Graph drive metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drive {
    /// Opaque drive ID.
    pub id: String,
    /// Display name, when supplied.
    pub name: Option<String>,
    /// Drive type reported by Microsoft.
    #[serde(rename = "driveType")]
    pub drive_type: Option<String>,
}

/// Typed drive item with optional file, folder, and deletion facets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveItem {
    /// Opaque item ID.
    pub id: String,
    /// Display name.
    pub name: Option<String>,
    /// Item generation.
    #[serde(rename = "eTag")]
    pub e_tag: Option<String>,
    /// Content generation.
    #[serde(rename = "cTag")]
    pub c_tag: Option<String>,
    /// Provider-reported size in bytes.
    pub size: Option<i64>,
    /// Parent drive and item reference.
    #[serde(rename = "parentReference")]
    pub parent_reference: Option<ParentReference>,
    /// File facet, including MIME type.
    pub file: Option<FileFacet>,
    /// Folder facet, including child count.
    pub folder: Option<FolderFacet>,
    /// Present for a deletion tombstone.
    pub deleted: Option<DeletedFacet>,
}

/// Parent identity and provider presentation path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentReference {
    /// Parent item ID in the drive.
    pub id: Option<String>,
    /// Owning drive ID.
    #[serde(rename = "driveId")]
    pub drive_id: Option<String>,
    /// Provider-supplied path, never treated as a local filesystem path.
    pub path: Option<String>,
}

/// Graph file properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacet {
    /// Content MIME type.
    #[serde(rename = "mimeType")]
    pub mime_type: Option<String>,
}

/// Graph folder properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderFacet {
    /// Number of direct children if supplied.
    #[serde(rename = "childCount")]
    pub child_count: Option<u64>,
}

/// Graph deletion marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedFacet {
    /// Provider deletion state.
    pub state: Option<String>,
}

/// Metadata classification independent of item presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// A drive folder.
    Folder,
    /// A file (not necessarily an audio file).
    File,
    /// An explicit provider deletion.
    Deleted,
    /// No recognized Graph facet.
    Unknown,
}

impl DriveItem {
    /// Return the most specific known provider facet.
    pub fn kind(&self) -> ItemKind {
        if self.deleted.is_some() {
            ItemKind::Deleted
        } else if self.folder.is_some() {
            ItemKind::Folder
        } else if self.file.is_some() {
            ItemKind::File
        } else {
            ItemKind::Unknown
        }
    }
}

/// Graph API client. Download URLs are resolved separately and never receive Graph auth.
pub struct GraphClient {
    oauth: Arc<OAuthClient>,
    config: GraphConfig,
    graph_http: reqwest::Client,
    download_http: reqwest::Client,
    origin: (String, String, Option<u16>),
}

impl GraphClient {
    /// Create a Graph client with redirects disabled on both HTTP clients.
    pub fn new(oauth: Arc<OAuthClient>, config: GraphConfig) -> Result<Self, GraphError> {
        let base = reqwest::Url::parse(&config.base_url)
            .map_err(|_| GraphError::InvalidResponse("invalid Graph base URL"))?;
        if !(base.scheme() == "https"
            || (base.scheme() == "http"
                && matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        {
            return Err(GraphError::InvalidResponse("Graph API must use HTTPS"));
        }
        if !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(GraphError::InvalidResponse("invalid Graph base URL"));
        }
        let origin = (
            base.scheme().to_owned(),
            base.host_str()
                .ok_or(GraphError::InvalidResponse("invalid Graph base URL"))?
                .to_owned(),
            base.port_or_known_default(),
        );
        let graph_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| GraphError::Offline)?;
        let download_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| GraphError::Offline)?;
        Ok(Self {
            oauth,
            config,
            graph_http,
            download_http,
            origin,
        })
    }

    /// List drives visible to the authenticated personal account.
    pub async fn list_drives(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Drive>, GraphError> {
        let mut url = self.base_url();
        url.path_segments_mut()
            .map_err(|_| GraphError::InvalidResponse("invalid Graph base URL"))?
            .push("me")
            .push("drives");
        self.collect_pages(url, cancellation).await
    }

    /// Read one drive item by opaque drive and item IDs.
    pub async fn get_item(
        &self,
        drive_id: &str,
        item_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<DriveItem, GraphError> {
        let url = self.item_url(drive_id, item_id, None)?;
        self.get_json(url, cancellation).await
    }

    /// Read all direct children, following validated `@odata.nextLink` pages.
    pub async fn list_children(
        &self,
        drive_id: &str,
        folder_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DriveItem>, GraphError> {
        let url = self.item_url(drive_id, folder_id, Some("children"))?;
        self.collect_pages(url, cancellation).await
    }

    /// Resolve Graph `/content` into an HTTPS signed download URL.
    ///
    /// The Graph authorization header is only sent to Graph. The returned URL
    /// must be treated as a bearer credential and must never be logged or persisted.
    pub async fn resolve_download_url(
        &self,
        drive_id: &str,
        item_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<reqwest::Url, GraphError> {
        let url = self.item_url(drive_id, item_id, Some("content"))?;
        let response = self.authenticated_get(url, cancellation).await?;
        let status = response.status();
        if !(status.is_redirection()) {
            return Err(
                if status == reqwest::StatusCode::UNAUTHORIZED
                    || status == reqwest::StatusCode::FORBIDDEN
                {
                    GraphError::Unauthorized
                } else {
                    GraphError::HttpStatus(status.as_u16())
                },
            );
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(GraphError::InvalidResponse("missing download location"))?;
        let download_url = response
            .url()
            .join(location)
            .map_err(|_| GraphError::InvalidResponse("invalid download URL"))?;
        if !safe_download_url(&download_url) {
            return Err(GraphError::InvalidResponse("unsafe download URL"));
        }
        Ok(download_url)
    }

    /// Fetch a byte range from an untrusted signed URL, without Graph headers.
    ///
    /// Accepts a validated 206 response or a 200 fallback when the host ignores
    /// Range. Only the requested interval is retained (at most 8 MiB), even for
    /// HTTP 200: its prefix is discarded incrementally and its tail is not read.
    /// A known content length can shorten the interval at end-of-file.
    pub async fn download_range(
        &self,
        download_url: &reqwest::Url,
        range: RangeRequest,
        cancellation: &CancellationToken,
    ) -> Result<DownloadResponse, GraphError> {
        let range = RangeRequest::new(range.start, range.end)?;
        if range.length() > MAX_DOWNLOAD_RANGE_BYTES {
            return Err(GraphError::InvalidResponse("download range exceeds limit"));
        }
        if !safe_download_url(download_url) {
            return Err(GraphError::InvalidResponse("unsafe download URL"));
        }
        let request = self
            .download_http
            .get(download_url.clone())
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", range.start, range.end),
            )
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send();
        let mut response = tokio::select! {
            _ = cancellation.cancelled() => return Err(GraphError::Cancelled),
            result = request => result.map_err(|_| GraphError::Offline)?,
        };
        let status = response.status();
        if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
            return Err(GraphError::HttpStatus(status.as_u16()));
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
            || (status == reqwest::StatusCode::OK
                && response
                    .headers()
                    .contains_key(reqwest::header::CONTENT_RANGE))
        {
            return Err(GraphError::InvalidResponse("unexpected download headers"));
        }
        let content_range = if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let content_range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or(GraphError::InvalidResponse("missing Content-Range"))?;
            Some(
                parse_content_range(content_range, range)
                    .ok_or(GraphError::InvalidResponse("unexpected Content-Range"))?,
            )
        } else {
            None
        };
        let expected_length = match content_range {
            Some(content_range) => {
                if response
                    .content_length()
                    .is_some_and(|length| length != content_range.length())
                {
                    return Err(GraphError::InvalidResponse("range length mismatch"));
                }
                content_range.length()
            }
            None => response.content_length().map_or(range.length(), |length| {
                length.saturating_sub(range.start).min(range.length())
            }),
        };
        if expected_length == 0 {
            return Err(GraphError::InvalidResponse("range length mismatch"));
        }
        let mut bytes = Vec::with_capacity(expected_length as usize);
        let mut position = if content_range.is_some() {
            range.start
        } else {
            0
        };
        loop {
            let chunk = tokio::select! {
                _ = cancellation.cancelled() => return Err(GraphError::Cancelled),
                result = response.chunk() => result.map_err(|_| GraphError::Offline)?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            let end = position
                .checked_add(chunk.len() as u64)
                .ok_or(GraphError::InvalidResponse("download offset overflow"))?;
            let start_copy = position.max(range.start);
            let count = end
                .saturating_sub(start_copy)
                .min(expected_length - bytes.len() as u64);
            if count > 0 {
                let start = (start_copy - position) as usize;
                bytes.extend_from_slice(&chunk[start..start + count as usize]);
            }
            if content_range.is_some() && end - range.start > expected_length {
                return Err(GraphError::InvalidResponse("range length mismatch"));
            }
            position = end;
            if content_range.is_none() && bytes.len() as u64 == expected_length {
                break;
            }
        }
        if bytes.len() as u64 != expected_length {
            return Err(GraphError::InvalidResponse("range length mismatch"));
        }
        Ok(DownloadResponse {
            partial: status == reqwest::StatusCode::PARTIAL_CONTENT,
            bytes,
            content_range,
        })
    }

    pub(crate) async fn collect_delta(
        &self,
        drive_id: &str,
        initial_cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<DriveItem>, String), GraphError> {
        let mut next = match initial_cursor {
            Some(cursor) => {
                let url = reqwest::Url::parse(cursor)
                    .map_err(|_| GraphError::InvalidResponse("invalid delta cursor"))?;
                self.validate_graph_url(&url)?;
                url
            }
            None => {
                let mut url = self.base_url();
                url.path_segments_mut()
                    .map_err(|_| GraphError::InvalidResponse("invalid Graph base URL"))?
                    .push("drives")
                    .push(drive_id)
                    .push("root")
                    .push("delta");
                url
            }
        };
        let mut items = Vec::new();
        loop {
            let page: DeltaPage = self.get_json(next.clone(), cancellation).await?;
            items.extend(page.value);
            if let Some(link) = page.next_link {
                next = reqwest::Url::parse(&link)
                    .map_err(|_| GraphError::InvalidResponse("invalid nextLink"))?;
                self.validate_graph_url(&next)?;
            } else if let Some(final_link) = page.delta_link {
                let final_url = reqwest::Url::parse(&final_link)
                    .map_err(|_| GraphError::InvalidResponse("invalid deltaLink"))?;
                self.validate_graph_url(&final_url)?;
                return Ok((items, final_link));
            } else {
                return Err(GraphError::InvalidResponse(
                    "delta page has no continuation",
                ));
            }
        }
    }

    async fn collect_pages<T>(
        &self,
        first: reqwest::Url,
        cancellation: &CancellationToken,
    ) -> Result<Vec<T>, GraphError>
    where
        T: for<'de> Deserialize<'de>,
    {
        let mut next = first;
        let mut result = Vec::new();
        loop {
            let page: CollectionPage<T> = self.get_json(next.clone(), cancellation).await?;
            result.extend(page.value);
            match page.next_link {
                Some(link) => {
                    next = reqwest::Url::parse(&link)
                        .map_err(|_| GraphError::InvalidResponse("invalid nextLink"))?;
                    self.validate_graph_url(&next)?;
                }
                None => return Ok(result),
            }
        }
    }

    async fn get_json<T>(
        &self,
        url: reqwest::Url,
        cancellation: &CancellationToken,
    ) -> Result<T, GraphError>
    where
        T: for<'de> Deserialize<'de>,
    {
        let response = self.authenticated_get(url, cancellation).await?;
        if response.status() == reqwest::StatusCode::GONE {
            return Err(GraphError::CursorExpired);
        }
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Err(GraphError::Unauthorized);
        }
        if !response.status().is_success() {
            return Err(GraphError::HttpStatus(response.status().as_u16()));
        }
        tokio::select! {
            _ = cancellation.cancelled() => Err(GraphError::Cancelled),
            result = response.json() => result
                .map_err(|_| GraphError::InvalidResponse("invalid Graph JSON")),
        }
    }

    async fn authenticated_get(
        &self,
        url: reqwest::Url,
        cancellation: &CancellationToken,
    ) -> Result<reqwest::Response, GraphError> {
        self.validate_graph_url(&url)?;
        for attempt in 0..=self.config.max_retries {
            if cancellation.is_cancelled() {
                return Err(GraphError::Cancelled);
            }
            let token = tokio::select! {
                _ = cancellation.cancelled() => return Err(GraphError::Cancelled),
                result = self.oauth.access_token() => match result {
                    Ok(token) => token,
                    Err(crate::AuthError::Cancelled) => return Err(GraphError::Cancelled),
                    Err(error) => return Err(error.into()),
                },
            };
            let request = self.graph_http.get(url.clone()).bearer_auth(token).send();
            let response = tokio::select! {
                _ = cancellation.cancelled() => return Err(GraphError::Cancelled),
                result = request => result.map_err(|_| GraphError::Offline)?,
            };
            if !is_retryable(response.status()) || attempt == self.config.max_retries {
                return Ok(response);
            }
            let delay = retry_after(&response, self.config.max_retry_after);
            cancellable_delay(delay, cancellation).await?;
        }
        Err(GraphError::Offline)
    }

    fn item_url(
        &self,
        drive_id: &str,
        item_id: &str,
        suffix: Option<&str>,
    ) -> Result<reqwest::Url, GraphError> {
        if drive_id.is_empty() || item_id.is_empty() {
            return Err(GraphError::InvalidResponse("empty drive or item ID"));
        }
        let mut url = self.base_url();
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| GraphError::InvalidResponse("invalid Graph base URL"))?;
        segments.push("drives").push(drive_id);
        if item_id == "root" {
            segments.push("root");
        } else {
            segments.push("items").push(item_id);
        }
        if let Some(suffix) = suffix {
            segments.push(suffix);
        }
        drop(segments);
        Ok(url)
    }

    fn base_url(&self) -> reqwest::Url {
        reqwest::Url::parse(&self.config.base_url).expect("validated Graph base URL")
    }

    fn validate_graph_url(&self, url: &reqwest::Url) -> Result<(), GraphError> {
        let origin = (
            url.scheme().to_owned(),
            url.host_str()
                .ok_or(GraphError::InvalidResponse("invalid Graph URL"))?
                .to_owned(),
            url.port_or_known_default(),
        );
        if origin != self.origin
            || !url.path().starts_with("/v1.0/")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(GraphError::InvalidResponse("Graph URL origin mismatch"));
        }
        Ok(())
    }
}

/// Inclusive byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeRequest {
    /// First requested byte.
    pub start: u64,
    /// Last requested byte.
    pub end: u64,
}

impl RangeRequest {
    /// Construct a valid inclusive range.
    pub fn new(start: u64, end: u64) -> Result<Self, GraphError> {
        if end < start
            || end
                .checked_sub(start)
                .and_then(|size| size.checked_add(1))
                .is_none()
        {
            return Err(GraphError::InvalidResponse("invalid byte range"));
        }
        Ok(Self { start, end })
    }

    /// Number of requested bytes.
    pub fn length(self) -> u64 {
        self.end - self.start + 1
    }
}

/// Download result containing only the requested interval, regardless of status.
#[derive(Clone)]
pub struct DownloadResponse {
    /// True for a validated HTTP 206 response; false for HTTP 200 fallback.
    pub partial: bool,
    /// Requested bytes only, bounded to 8 MiB; HTTP 200 prefixes/tails are omitted.
    pub bytes: Vec<u8>,
    /// Validated response range for HTTP 206; absent for full-content HTTP 200.
    pub content_range: Option<ContentRange>,
}

/// Validated range metadata from an HTTP 206 response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    /// First response byte.
    pub start: u64,
    /// Last response byte (may be shorter than the request at end-of-file).
    pub end: u64,
    /// Full object size when the server reports it.
    pub total: Option<u64>,
}

impl ContentRange {
    /// Number of response bytes.
    pub fn length(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Deserialize)]
struct CollectionPage<T> {
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
}

#[derive(Deserialize)]
struct DeltaPage {
    value: Vec<DriveItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta_link: Option<String>,
}

fn is_retryable(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn retry_after(response: &reqwest::Response, maximum: Duration) -> Duration {
    retry_after_value(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
        maximum,
    )
}

fn retry_after_value(value: Option<&str>, maximum: Duration) -> Duration {
    value
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value).ok().map(|deadline| {
                        deadline
                            .duration_since(std::time::SystemTime::now())
                            .unwrap_or_default()
                    })
                })
        })
        .unwrap_or(Duration::from_secs(1))
        .min(maximum)
}

fn parse_content_range(value: &str, requested: RangeRequest) -> Option<ContentRange> {
    let value = value.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().ok()?)
    };
    if start != requested.start
        || end < start
        || end
            .checked_sub(start)
            .and_then(|size| size.checked_add(1))
            .is_none()
        || end > requested.end
        || total.is_some_and(|size| size <= end)
    {
        return None;
    }
    Some(ContentRange { start, end, total })
}

fn safe_download_url(url: &reqwest::Url) -> bool {
    let safe_scheme = url.scheme() == "https"
        || (cfg!(test)
            && url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
    safe_scheme && url.username().is_empty() && url.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio_util::sync::CancellationToken;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    async fn authenticated_client() -> (Arc<OAuthClient>, MockServer) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/devicecode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "device_code": "opaque-device-code",
                "user_code": "ABCD-EFGH",
                "verification_uri": "https://microsoft.com/devicelogin",
                "expires_in": 30,
                "interval": 1
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "mock-access-token",
                "refresh_token": "mock-refresh-token",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let oauth = Arc::new(
            OAuthClient::new(
                crate::OAuthClientConfig {
                    client_id: "mock-client".into(),
                    authority: server.uri(),
                },
                Arc::new(crate::SessionTokenStore::default()),
            )
            .unwrap(),
        );
        let device = oauth.request_device_code().await.unwrap();
        oauth
            .poll_device_code(&device, &CancellationToken::new())
            .await
            .unwrap();
        (oauth, server)
    }

    fn graph_client(oauth: Arc<OAuthClient>, server: &MockServer) -> GraphClient {
        GraphClient::new(
            oauth,
            GraphConfig {
                base_url: format!("{}/v1.0", server.uri()),
                max_retries: 2,
                max_retry_after: Duration::from_secs(2),
            },
        )
        .unwrap()
    }

    async fn catalog_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE onedrive_sources (
                account_namespace TEXT NOT NULL, drive_id TEXT NOT NULL,
                display_name TEXT NOT NULL, delta_cursor TEXT,
                PRIMARY KEY (account_namespace, drive_id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE onedrive_items (
                account_namespace TEXT NOT NULL, drive_id TEXT NOT NULL,
                item_id TEXT NOT NULL, parent_item_id TEXT, display_path TEXT, title TEXT,
                kind TEXT NOT NULL, c_tag TEXT, e_tag TEXT, size_bytes INTEGER, state TEXT NOT NULL,
                PRIMARY KEY (account_namespace, drive_id, item_id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn test_source() -> soundstore::catalog::OneDriveSource {
        soundstore::catalog::OneDriveSource {
            account_namespace: "test-account".into(),
            drive_id: "drive-id".into(),
        }
    }

    #[test]
    fn validates_content_range_and_item_facets() {
        let range = RangeRequest::new(4, 8).unwrap();
        assert_eq!(
            parse_content_range("bytes 4-8/9", range),
            Some(ContentRange {
                start: 4,
                end: 8,
                total: Some(9)
            })
        );
        assert!(parse_content_range("bytes 4-6/7", range).is_some());
        assert!(parse_content_range("bytes 3-7/9", range).is_none());
        assert!(parse_content_range("bytes 4-8/8", range).is_none());
        let item: DriveItem = serde_json::from_str(
            r#"{"id":"id","name":"song.mp3","file":{"mimeType":"audio/mpeg"},"size":5}"#,
        )
        .unwrap();
        assert_eq!(item.kind(), ItemKind::File);
    }

    #[test]
    fn retry_after_supports_seconds_and_dates_with_a_cap() {
        let maximum = Duration::from_secs(20);
        assert_eq!(
            retry_after_value(Some("5"), maximum),
            Duration::from_secs(5)
        );
        assert_eq!(retry_after_value(Some("200"), maximum), maximum);
        let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(60));
        let delay = retry_after_value(Some(&date), maximum);
        assert!(delay > Duration::ZERO);
        assert!(delay <= maximum);
    }

    #[tokio::test]
    async fn follows_next_links_and_retries_throttling_with_auth() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        let second_page = format!("{}/v1.0/me/drives/page2", graph.uri());
        Mock::given(method("GET"))
            .and(path("/v1.0/me/drives"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "drive-a", "name": "Music"}],
                "@odata.nextLink": second_page
            })))
            .mount(&graph)
            .await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let request_attempts = attempts.clone();
        Mock::given(method("GET"))
            .and(path("/v1.0/me/drives/page2"))
            .respond_with(move |_: &wiremock::Request| {
                if request_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(429).insert_header("retry-after", "0")
                } else {
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"value": [{"id": "drive-b"}]}))
                }
            })
            .mount(&graph)
            .await;
        let client = graph_client(oauth, &graph);
        let drives = client.list_drives(&CancellationToken::new()).await.unwrap();
        assert_eq!(drives.len(), 2);
        assert_eq!(drives[1].id, "drive-b");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let requests = graph.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .all(|request| request.headers.contains_key(reqwest::header::AUTHORIZATION))
        );
    }

    #[tokio::test]
    async fn folder_children_use_root_alias_and_opaque_item_routes() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        for route in [
            "/v1.0/drives/d/root/children",
            "/v1.0/drives/d/items/folder-id/children",
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "value": [{"id": "child", "name": "Albums", "folder": {}}]
                })))
                .expect(1)
                .mount(&graph)
                .await;
        }
        let client = graph_client(oauth, &graph);
        for folder in ["root", "folder-id"] {
            let children = client
                .list_children("d", folder, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(children.len(), 1);
            assert_eq!(children[0].id, "child");
        }
    }

    #[tokio::test]
    async fn expired_delta_cursor_is_reported_for_atomic_full_sync_recovery() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/d/expired"))
            .respond_with(ResponseTemplate::new(410))
            .mount(&graph)
            .await;
        let client = graph_client(oauth, &graph);
        let url = reqwest::Url::parse(&format!("{}/v1.0/drives/d/expired", graph.uri())).unwrap();
        assert!(matches!(
            client
                .get_json::<serde_json::Value>(url, &CancellationToken::new())
                .await,
            Err(GraphError::CursorExpired)
        ));
    }

    #[tokio::test]
    async fn graph_errors_report_offline_and_cancel_retry_waits() {
        let (oauth, _) = authenticated_client().await;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = GraphClient::new(
            oauth.clone(),
            GraphConfig {
                base_url: format!("http://127.0.0.1:{port}/v1.0"),
                max_retries: 0,
                max_retry_after: Duration::from_secs(2),
            },
        )
        .unwrap();
        assert!(matches!(
            client.list_drives(&CancellationToken::new()).await,
            Err(GraphError::Offline)
        ));

        let throttled = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1.0/me/drives"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
            .mount(&throttled)
            .await;
        let client = GraphClient::new(
            oauth,
            GraphConfig {
                base_url: format!("{}/v1.0", throttled.uri()),
                max_retries: 4,
                max_retry_after: Duration::from_secs(30),
            },
        )
        .unwrap();
        let cancellation = CancellationToken::new();
        let cancel_retry = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_retry.cancel();
        });
        assert!(matches!(
            client.list_drives(&cancellation).await,
            Err(GraphError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn root_delta_follows_all_pages_and_returns_only_final_cursor() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        let second_page = format!("{}/v1.0/drives/d/root/delta/page2", graph.uri());
        let final_cursor = format!("{}/v1.0/drives/d/root/delta?token=final", graph.uri());
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/d/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "item", "name": "old.mp3", "file": {}, "eTag": "one"}],
                "@odata.nextLink": second_page
            })))
            .mount(&graph)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/d/root/delta/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "item", "name": "new.mp3", "file": {}, "eTag": "two"}],
                "@odata.deltaLink": final_cursor
            })))
            .mount(&graph)
            .await;
        let client = graph_client(oauth, &graph);
        let (items, cursor) = client
            .collect_delta("d", None, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items.last().unwrap().name.as_deref(), Some("new.mp3"));
        assert!(cursor.contains("token=final"));
    }

    #[tokio::test]
    async fn catalog_sync_deduplicates_metadata_and_commits_only_final_delta_cursor() {
        let (oauth, _) = authenticated_client().await;
        let graph_server = MockServer::start().await;
        let final_cursor = format!(
            "{}/v1.0/drives/drive-id/root/delta?token=final",
            graph_server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [
                    {
                        "id": "folder", "name": "Albums", "folder": {},
                        "parentReference": {"driveId": "drive-id", "path": "/drive/root:"}
                    },
                    {
                        "id": "track", "name": "song.mp3", "file": {"mimeType": "audio/mpeg"},
                        "eTag": "old", "cTag": "content-tag", "size": 20,
                        "parentReference": {
                            "id": "folder", "driveId": "drive-id", "path": "/drive/root:/Albums"
                        }
                    },
                    {"id": "track", "name": "renamed.flac", "eTag": "new"}
                ],
                "@odata.deltaLink": final_cursor
            })))
            .mount(&graph_server)
            .await;
        let graph = graph_client(oauth, &graph_server);
        let pool = catalog_pool().await;
        let source = test_source();
        let result = crate::sync_catalog(
            &pool,
            &graph,
            &source,
            "Personal OneDrive",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.traversed_items, 3);
        assert_eq!(result.applied_changes, 2);
        assert_eq!(result.final_cursor, final_cursor);
        let source_record = soundstore::catalog::list_sources(&pool).await.unwrap();
        assert_eq!(
            source_record[0].delta_cursor.as_deref(),
            Some(result.final_cursor.as_str())
        );
        let items = soundstore::catalog::list_items(&pool, &source)
            .await
            .unwrap();
        let track = items
            .iter()
            .find(|item| item.identity.item_id == "track")
            .unwrap();
        assert_eq!(track.title.as_deref(), Some("renamed.flac"));
        assert_eq!(track.e_tag.as_deref(), Some("new"));
        assert_eq!(track.c_tag.as_deref(), Some("content-tag"));
        assert_eq!(track.size_bytes, Some(20));
        assert_eq!(
            track.display_path.as_ref().map(|path| path.0.as_str()),
            Some("Albums/renamed.flac")
        );
    }

    #[tokio::test]
    async fn failed_later_delta_page_leaves_catalog_and_cursor_unchanged() {
        let (oauth, _) = authenticated_client().await;
        let graph_server = MockServer::start().await;
        let second_page = format!(
            "{}/v1.0/drives/drive-id/root/delta/page2",
            graph_server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "not-committed", "name": "song.mp3", "file": {}}],
                "@odata.nextLink": second_page
            })))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta/page2"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&graph_server)
            .await;
        let graph = GraphClient::new(
            oauth,
            GraphConfig {
                base_url: format!("{}/v1.0", graph_server.uri()),
                max_retries: 0,
                max_retry_after: Duration::from_secs(2),
            },
        )
        .unwrap();
        let pool = catalog_pool().await;
        let source = test_source();
        assert!(matches!(
            crate::sync_catalog(
                &pool,
                &graph,
                &source,
                "Personal OneDrive",
                &CancellationToken::new()
            )
            .await,
            Err(crate::CatalogSyncError::Graph(GraphError::HttpStatus(400)))
        ));
        let source_record = soundstore::catalog::list_sources(&pool).await.unwrap();
        assert_eq!(source_record[0].delta_cursor, None);
        assert!(
            soundstore::catalog::list_items(&pool, &source)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn catalog_sync_recovers_an_expired_cursor_without_advancing_partial_pages() {
        let (oauth, _) = authenticated_client().await;
        let graph_server = MockServer::start().await;
        let expired_cursor = format!(
            "{}/v1.0/drives/drive-id/root/delta/expired",
            graph_server.uri()
        );
        let final_cursor = format!(
            "{}/v1.0/drives/drive-id/root/delta?token=recovered",
            graph_server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta/expired"))
            .respond_with(ResponseTemplate::new(410))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "value": [{"id": "recovered", "name": "song.mp3", "file": {}}],
                "@odata.deltaLink": final_cursor
            })))
            .mount(&graph_server)
            .await;
        let graph = graph_client(oauth, &graph_server);
        let pool = catalog_pool().await;
        let source = test_source();
        soundstore::catalog::upsert_source(&pool, &source, "Personal OneDrive")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE onedrive_sources SET delta_cursor = ? WHERE account_namespace = ? AND drive_id = ?",
        )
        .bind(&expired_cursor)
        .bind(&source.account_namespace)
        .bind(&source.drive_id)
        .execute(&pool)
        .await
        .unwrap();
        let result = crate::sync_catalog(
            &pool,
            &graph,
            &source,
            "Personal OneDrive",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(result.cursor_reset);
        assert_eq!(result.final_cursor, final_cursor);
        let items = soundstore::catalog::list_items(&pool, &source)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].identity.item_id, "recovered");
    }

    #[tokio::test]
    async fn signed_download_uses_a_separate_unauthenticated_client() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        let download = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/d/items/i/content"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/bytes", download.uri())),
            )
            .mount(&graph)
            .await;
        Mock::given(method("GET"))
            .and(path("/bytes"))
            .respond_with(|request: &wiremock::Request| {
                if request.headers.contains_key(reqwest::header::AUTHORIZATION) {
                    ResponseTemplate::new(401)
                } else {
                    ResponseTemplate::new(206)
                        .insert_header("content-range", "bytes 1-3/6")
                        .set_body_bytes(b"bcd".to_vec())
                }
            })
            .mount(&download)
            .await;
        Mock::given(method("GET"))
            .and(path("/full"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abcdef".to_vec()))
            .mount(&download)
            .await;
        let client = graph_client(oauth, &graph);
        let cancellation = CancellationToken::new();
        let url = client
            .resolve_download_url("d", "i", &cancellation)
            .await
            .unwrap();
        let response = client
            .download_range(&url, RangeRequest::new(1, 3).unwrap(), &cancellation)
            .await
            .unwrap();
        assert!(response.partial);
        assert_eq!(response.bytes, b"bcd");
        let requests = download.received_requests().await.unwrap();
        assert!(
            !requests[0]
                .headers
                .contains_key(reqwest::header::AUTHORIZATION)
        );
        let fallback = client
            .download_range(
                &reqwest::Url::parse(&format!("{}/full", download.uri())).unwrap(),
                RangeRequest::new(2, 4).unwrap(),
                &cancellation,
            )
            .await
            .unwrap();
        assert!(!fallback.partial);
        assert_eq!(fallback.content_range, None);
        assert_eq!(fallback.bytes, b"cde");
        let at_eof = client
            .download_range(
                &reqwest::Url::parse(&format!("{}/full", download.uri())).unwrap(),
                RangeRequest::new(4, 8).unwrap(),
                &cancellation,
            )
            .await
            .unwrap();
        assert_eq!(at_eof.bytes, b"ef");
    }

    async fn stalled_download(
        response: &'static [u8],
    ) -> (reqwest::Url, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/bytes", listener.local_addr().unwrap()))
            .unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let count = socket.read(&mut [0; 4096]).await.unwrap();
            assert!(count > 0);
            socket.write_all(response).await.unwrap();
            std::future::pending::<()>().await;
        });
        (url, server)
    }

    #[tokio::test]
    async fn ignored_range_retains_only_requested_bytes_without_reading_huge_tail() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        let client = graph_client(oauth, &graph);
        // A whole-body reader would wait for the unneeded 256-MiB tail.
        let (url, server) =
            stalled_download(b"HTTP/1.1 200 OK\r\nContent-Length: 268435456\r\n\r\nabcdef").await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.download_range(
                &url,
                RangeRequest::new(2, 4).unwrap(),
                &CancellationToken::new(),
            ),
        )
        .await;
        server.abort();
        let _ = server.await;
        let response = result
            .expect("download waited for unrequested tail")
            .unwrap();
        assert!(!response.partial);
        assert_eq!(response.content_range, None);
        assert_eq!(response.bytes, b"cde");
        assert_eq!(response.bytes.capacity(), 3);
    }

    #[tokio::test]
    async fn download_range_streaming_rejects_excess_partial_bytes_and_cancels() {
        let (oauth, _) = authenticated_client().await;
        let graph = MockServer::start().await;
        let client = graph_client(oauth, &graph);
        let (url, server) = stalled_download(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-3/6\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbcde\r\n",
        )
        .await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.download_range(
                &url,
                RangeRequest::new(1, 3).unwrap(),
                &CancellationToken::new(),
            ),
        )
        .await;
        server.abort();
        let _ = server.await;
        assert!(matches!(
            result.expect("download waited for excess body"),
            Err(GraphError::InvalidResponse("range length mismatch"))
        ));

        let (url, server) =
            stalled_download(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nab").await;
        let cancellation = CancellationToken::new();
        let cancel_read = cancellation.clone();
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_read.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.download_range(&url, RangeRequest::new(8, 9).unwrap(), &cancellation),
        )
        .await;
        server.abort();
        let _ = server.await;
        cancel.await.unwrap();
        assert!(matches!(
            result.expect("cancellation did not interrupt prefix read"),
            Err(GraphError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn download_range_rejects_oversized_requests_and_mismatched_bodies() {
        let (oauth, _) = authenticated_client().await;
        let download = MockServer::start().await;
        let client = graph_client(oauth, &download);
        let cancellation = CancellationToken::new();
        let url = reqwest::Url::parse(&format!("{}/bytes", download.uri())).unwrap();
        assert!(matches!(
            client
                .download_range(
                    &url,
                    RangeRequest::new(0, MAX_DOWNLOAD_RANGE_BYTES).unwrap(),
                    &cancellation,
                )
                .await,
            Err(GraphError::InvalidResponse("download range exceeds limit"))
        ));
        assert!(download.received_requests().await.unwrap().is_empty());
        for body in [b"bc".to_vec(), b"bcde".to_vec()] {
            download.reset().await;
            Mock::given(method("GET"))
                .and(path("/bytes"))
                .respond_with(
                    ResponseTemplate::new(206)
                        .insert_header("content-range", "bytes 1-3/6")
                        .set_body_bytes(body),
                )
                .mount(&download)
                .await;
            assert!(matches!(
                client
                    .download_range(&url, RangeRequest::new(1, 3).unwrap(), &cancellation)
                    .await,
                Err(GraphError::InvalidResponse("range length mismatch"))
            ));
        }
    }
}
