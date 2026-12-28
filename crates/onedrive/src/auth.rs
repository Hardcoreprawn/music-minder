use std::{sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;

use crate::{AuthError, storage::TokenStore};

/// Minimum delegated scopes: read files and retain refresh capability.
pub const REQUIRED_SCOPES: &str = "Files.Read offline_access";
const MAX_TOKEN_LIFETIME_SECS: u64 = 86_400;
const MAX_DEVICE_LIFETIME_SECS: u64 = 86_400;

/// Public-client settings; never configure or store a client secret.
#[derive(Clone)]
pub struct OAuthClientConfig {
    /// Public application client ID from Microsoft Entra.
    pub client_id: String,
    /// Authority base, normally `https://login.microsoftonline.com/consumers`.
    pub authority: String,
}

impl OAuthClientConfig {
    /// Configure a personal Microsoft account authority.
    pub fn consumers(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            authority: "https://login.microsoftonline.com/consumers".into(),
        }
    }

    fn validate(&self) -> Result<(), AuthError> {
        if self.client_id.trim().is_empty() {
            return Err(AuthError::InvalidInput("empty client ID"));
        }
        let url = reqwest::Url::parse(&self.authority)
            .map_err(|_| AuthError::InvalidInput("invalid authority"))?;
        if !(url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        {
            return Err(AuthError::InvalidInput("authority must use HTTPS"));
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(AuthError::InvalidInput("invalid authority"));
        }
        Ok(())
    }

    fn endpoint(&self, path: &str) -> String {
        format!(
            "{}/oauth2/v2.0/{path}",
            self.authority.trim_end_matches('/')
        )
    }
}

/// OAuth credentials held only in memory and protected storage.
///
/// Intentionally does not implement `Debug` or `Serialize`.
#[derive(Clone)]
pub struct OAuthTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: std::time::SystemTime,
}

impl OAuthTokens {
    /// Access token for an authenticated Microsoft Graph request.
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    /// Expiration time of the access token.
    pub fn expires_at(&self) -> std::time::SystemTime {
        self.expires_at
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_unix: u64,
}

impl OAuthTokens {
    fn persisted(&self) -> PersistedTokens {
        PersistedTokens {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_unix: self
                .expires_at
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        }
    }

    fn from_persisted(value: PersistedTokens) -> Option<Self> {
        Some(Self {
            access_token: value.access_token,
            refresh_token: value.refresh_token,
            expires_at: std::time::UNIX_EPOCH
                .checked_add(Duration::from_secs(value.expires_unix))?,
        })
    }
}

/// OAuth client coordinating interactive flows and single-flight refresh.
pub struct OAuthClient {
    config: OAuthClientConfig,
    http: reqwest::Client,
    store: Arc<dyn TokenStore>,
    tokens: Mutex<Option<OAuthTokens>>,
}

impl OAuthClient {
    /// Create a client with the requested persistent or explicitly session-only store.
    pub fn new(config: OAuthClientConfig, store: Arc<dyn TokenStore>) -> Result<Self, AuthError> {
        config.validate()?;
        Ok(Self {
            config,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| AuthError::Operation("HTTP client unavailable".into()))?,
            store,
            tokens: Mutex::new(None),
        })
    }

    /// Load a previously protected token if present.
    pub async fn restore(&self) -> Result<bool, AuthError> {
        let Some(bytes) = self
            .store
            .load()
            .map_err(|_| AuthError::Operation("token restore failed".into()))?
        else {
            return Ok(false);
        };
        let parsed: PersistedTokens = serde_json::from_slice(&bytes)
            .map_err(|_| AuthError::Operation("token restore failed".into()))?;
        *self.tokens.lock().await = Some(
            OAuthTokens::from_persisted(parsed)
                .ok_or_else(|| AuthError::Operation("token restore failed".into()))?,
        );
        Ok(true)
    }

    /// Return a usable access token, refreshing once for concurrent callers.
    pub async fn access_token(&self) -> Result<String, AuthError> {
        let mut current = self.tokens.lock().await;
        if let Some(tokens) = current.as_ref()
            && tokens.expires_at > std::time::SystemTime::now() + Duration::from_secs(60)
        {
            return Ok(tokens.access_token.clone());
        }
        let refresh_token = current
            .as_ref()
            .and_then(|tokens| tokens.refresh_token.clone())
            .ok_or(AuthError::Declined)?;
        let refreshed = self.exchange_refresh(&refresh_token).await?;
        self.persist(&refreshed)?;
        let access = refreshed.access_token.clone();
        *current = Some(refreshed);
        Ok(access)
    }

    /// Clear in-memory credentials and their protected persistent copy.
    pub async fn disconnect(&self) -> Result<(), AuthError> {
        *self.tokens.lock().await = None;
        self.store
            .clear()
            .map_err(|_| AuthError::Operation("token removal failed".into()))
    }

    /// Create a PKCE authorization request without starting a listener.
    pub fn authorization_code_flow(
        &self,
        redirect_uri: impl Into<String>,
    ) -> Result<AuthCodeFlow, AuthError> {
        let redirect_uri = redirect_uri.into();
        validate_loopback_redirect(&redirect_uri)?;
        let verifier = random_url_token(32);
        let state = random_url_token(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = reqwest::Url::parse(&self.config.endpoint("authorize"))
            .map_err(|_| AuthError::InvalidInput("invalid authority"))?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.config.client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_mode", "query")
            .append_pair("scope", REQUIRED_SCOPES)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(AuthCodeFlow {
            authorization_url: url.into(),
            redirect_uri,
            state,
            verifier,
        })
    }

    /// Hand the authorization URL to the caller's system-browser opener, then
    /// bound both callback and token exchange by one cancellable deadline.
    /// The callback never logs its query string.
    pub async fn authenticate_loopback<F>(
        &self,
        timeout: Duration,
        cancellation: &CancellationToken,
        open_system_browser: F,
    ) -> Result<(), AuthError>
    where
        F: FnOnce(&str) -> Result<(), AuthError>,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let listener = TcpListener::bind(("localhost", 0))
            .await
            .map_err(|_| AuthError::Operation("loopback listener unavailable".into()))?;
        let port = listener
            .local_addr()
            .map_err(|_| AuthError::Operation("loopback listener unavailable".into()))?
            .port();
        let redirect = format!("http://localhost:{port}");
        let flow = self.authorization_code_flow(redirect)?;
        open_system_browser(flow.authorization_url())?;
        let callback = tokio::select! {
            _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
            result = tokio::time::timeout_at(deadline, receive_callback(&listener)) => {
                match result {
                    Ok(result) => result?,
                    Err(_) => return Err(AuthError::Expired),
                }
            }
        };
        let code = flow.callback_code(&callback)?;
        let tokens = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
            result = tokio::time::timeout_at(
                deadline,
                self.exchange_code(&code, &flow.redirect_uri, &flow.verifier),
            ) => result.map_err(|_| AuthError::Expired)??,
        };
        self.install(tokens, cancellation).await?;
        Ok(())
    }

    /// Request a Microsoft device-code challenge.
    pub async fn request_device_code(&self) -> Result<DeviceAuthorization, AuthError> {
        let response = self
            .http
            .post(self.config.endpoint("devicecode"))
            .form(&[
                ("client_id", self.config.client_id.as_str()),
                ("scope", REQUIRED_SCOPES),
            ])
            .send()
            .await
            .map_err(|_| AuthError::Operation("device authorization unavailable".into()))?;
        if !response.status().is_success() {
            return Err(AuthError::HttpStatus(response.status().as_u16()));
        }
        let data: DeviceCodeResponse = response
            .json()
            .await
            .map_err(|_| AuthError::Operation("invalid device authorization response".into()))?;
        if data.device_code.is_empty() || data.user_code.trim().is_empty() || data.expires_in == 0 {
            return Err(AuthError::Operation(
                "invalid device authorization response".into(),
            ));
        }
        let verification_uri = reqwest::Url::parse(&data.verification_uri)
            .map_err(|_| AuthError::Operation("invalid device authorization response".into()))?;
        if verification_uri.scheme() != "https"
            || verification_uri.username() != ""
            || verification_uri.password().is_some()
        {
            return Err(AuthError::Operation(
                "invalid device authorization response".into(),
            ));
        }
        Ok(DeviceAuthorization {
            device_code: data.device_code,
            user_code: data.user_code,
            verification_uri: data.verification_uri,
            expires_in: Duration::from_secs(data.expires_in.min(MAX_DEVICE_LIFETIME_SECS)),
            interval: Duration::from_secs(data.interval.max(1)),
        })
    }

    /// Poll a device-code request until approved, declined, expired, or cancelled.
    pub async fn poll_device_code(
        &self,
        device: &DeviceAuthorization,
        cancellation: &CancellationToken,
    ) -> Result<(), AuthError> {
        let deadline = tokio::time::Instant::now() + device.expires_in;
        let mut interval = device.interval;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthError::Expired);
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
                _ = tokio::time::sleep(interval.min(deadline.saturating_duration_since(tokio::time::Instant::now()))) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AuthError::Expired);
            }
            let request = self
                .http
                .post(self.config.endpoint("token"))
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", self.config.client_id.as_str()),
                    ("device_code", device.device_code.as_str()),
                ])
                .send();
            let response = tokio::select! {
                _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => return Err(AuthError::Expired),
                result = request => result
                    .map_err(|_| AuthError::Operation("device authorization unavailable".into()))?,
            };
            if response.status().is_success() {
                let tokens = tokio::select! {
                    _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
                    _ = tokio::time::sleep_until(deadline) => return Err(AuthError::Expired),
                    result = parse_token_response(response) => result?,
                };
                self.install(tokens, cancellation).await?;
                return Ok(());
            }
            let status = response.status();
            let error: OAuthErrorResponse = tokio::select! {
                _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => return Err(AuthError::Expired),
                result = response.json() => result.unwrap_or(OAuthErrorResponse {
                    error: String::new(),
                }),
            };
            match error.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => interval += Duration::from_secs(5),
                "authorization_declined" | "access_denied" | "bad_verification_code" => {
                    return Err(AuthError::Declined);
                }
                "expired_token" => return Err(AuthError::Expired),
                _ if status == reqwest::StatusCode::UNAUTHORIZED => {
                    return Err(AuthError::Declined);
                }
                _ => return Err(AuthError::HttpStatus(status.as_u16())),
            }
        }
    }

    async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
    ) -> Result<OAuthTokens, AuthError> {
        let response = self
            .http
            .post(self.config.endpoint("token"))
            .form(&[
                ("client_id", self.config.client_id.as_str()),
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
                ("scope", REQUIRED_SCOPES),
            ])
            .send()
            .await
            .map_err(|_| AuthError::Operation("authorization exchange failed".into()))?;
        parse_token_response(response).await
    }

    async fn exchange_refresh(&self, refresh_token: &str) -> Result<OAuthTokens, AuthError> {
        let response = self
            .http
            .post(self.config.endpoint("token"))
            .form(&[
                ("client_id", self.config.client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("scope", REQUIRED_SCOPES),
            ])
            .send()
            .await
            .map_err(|_| AuthError::Operation("token refresh failed".into()))?;
        let mut tokens = parse_token_response(response).await?;
        if tokens.refresh_token.is_none() {
            tokens.refresh_token = Some(refresh_token.to_owned());
        }
        Ok(tokens)
    }

    fn persist(&self, tokens: &OAuthTokens) -> Result<(), AuthError> {
        let bytes = serde_json::to_vec(&tokens.persisted())
            .map_err(|_| AuthError::Operation("token persistence failed".into()))?;
        self.store
            .save(&bytes)
            .map_err(|_| AuthError::Operation("token persistence failed".into()))
    }

    async fn install(
        &self,
        tokens: OAuthTokens,
        cancellation: &CancellationToken,
    ) -> Result<(), AuthError> {
        let mut current = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
            current = self.tokens.lock() => current,
        };
        if cancellation.is_cancelled() {
            return Err(AuthError::Cancelled);
        }
        self.persist(&tokens)?;
        *current = Some(tokens);
        Ok(())
    }
}

/// PKCE authorization request. Verifier and state are never formatted.
pub struct AuthCodeFlow {
    authorization_url: String,
    redirect_uri: String,
    state: String,
    verifier: String,
}

impl AuthCodeFlow {
    /// URL to open in the user's system browser.
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// Validate callback origin, path, state, and response fields without
    /// returning the authorization code to callers.
    pub fn validate_callback(&self, callback: &str) -> Result<(), AuthError> {
        self.callback_code(callback).map(|_| ())
    }

    fn callback_code(&self, callback: &str) -> Result<String, AuthError> {
        let url = reqwest::Url::parse(callback)
            .map_err(|_| AuthError::InvalidInput("invalid callback"))?;
        let expected = reqwest::Url::parse(&self.redirect_uri)
            .map_err(|_| AuthError::InvalidInput("invalid redirect URI"))?;
        if url.scheme() != expected.scheme()
            || url.host_str() != expected.host_str()
            || url.port_or_known_default() != expected.port_or_known_default()
            || url.path() != expected.path()
            || url.fragment().is_some()
        {
            return Err(AuthError::InvalidInput("callback origin mismatch"));
        }
        let mut state = None;
        let mut code = None;
        let mut error = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "state" if state.is_none() => state = Some(value.into_owned()),
                "code" if code.is_none() => code = Some(value.into_owned()),
                "error" if error.is_none() => error = Some(value.into_owned()),
                "state" | "code" | "error" => {
                    return Err(AuthError::InvalidInput("duplicate callback field"));
                }
                _ => {}
            }
        }
        let returned_state = state.ok_or(AuthError::InvalidInput("missing callback state"))?;
        if returned_state
            .as_bytes()
            .ct_eq(self.state.as_bytes())
            .unwrap_u8()
            != 1
        {
            return Err(AuthError::InvalidInput("callback state mismatch"));
        }
        if error.is_some() {
            return Err(AuthError::Declined);
        }
        code.filter(|value| !value.is_empty())
            .ok_or(AuthError::InvalidInput("missing authorization code"))
    }
}

/// User-facing instructions and opaque device code for the device flow.
///
/// Intentionally does not implement `Debug` or `Serialize`.
pub struct DeviceAuthorization {
    device_code: String,
    /// Short code the user types into Microsoft's verification page.
    pub user_code: String,
    /// Microsoft verification URL, without credentials.
    pub verification_uri: String,
    expires_in: Duration,
    interval: Duration,
}

impl DeviceAuthorization {
    /// Polling interval returned by Microsoft.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Time until the device challenge expires.
    pub fn expires_in(&self) -> Duration {
        self.expires_in
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

#[derive(Deserialize)]
struct OAuthErrorResponse {
    error: String,
}

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

async fn parse_token_response(response: reqwest::Response) -> Result<OAuthTokens, AuthError> {
    if !response.status().is_success() {
        return Err(AuthError::HttpStatus(response.status().as_u16()));
    }
    let data: TokenResponse = response
        .json()
        .await
        .map_err(|_| AuthError::Operation("invalid token response".into()))?;
    if data.access_token.is_empty() || data.expires_in == 0 {
        return Err(AuthError::Operation("invalid token response".into()));
    }
    Ok(OAuthTokens {
        access_token: data.access_token,
        refresh_token: data.refresh_token,
        expires_at: std::time::SystemTime::now()
            + Duration::from_secs(data.expires_in.min(MAX_TOKEN_LIFETIME_SECS)),
    })
}

fn random_url_token(bytes: usize) -> String {
    let mut random = vec![0; bytes];
    rand::rng().fill_bytes(&mut random);
    URL_SAFE_NO_PAD.encode(random)
}

fn validate_loopback_redirect(value: &str) -> Result<(), AuthError> {
    let url =
        reqwest::Url::parse(value).map_err(|_| AuthError::InvalidInput("invalid redirect URI"))?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || url.port().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AuthError::InvalidInput(
            "redirect URI must be loopback HTTP",
        ));
    }
    Ok(())
}

async fn receive_callback(listener: &TcpListener) -> Result<String, AuthError> {
    let (mut stream, peer) = listener
        .accept()
        .await
        .map_err(|_| AuthError::Operation("callback listener failed".into()))?;
    if !peer.ip().is_loopback() {
        return Err(AuthError::InvalidInput("callback peer is not loopback"));
    }
    let mut request = Vec::with_capacity(1024);
    let mut buffer = [0; 1024];
    while request.len() <= 8192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(|_| AuthError::InvalidInput("invalid callback request"))?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..count]);
    }
    let first_line = std::str::from_utf8(&request)
        .ok()
        .and_then(|text| text.lines().next())
        .ok_or(AuthError::InvalidInput("invalid callback request"))?;
    if request.len() > 8192 || !request.windows(4).any(|window| window == b"\r\n\r\n") {
        return Err(AuthError::InvalidInput("callback request is too large"));
    }
    let mut fields = first_line.split_ascii_whitespace();
    if fields.next() != Some("GET") {
        return Err(AuthError::InvalidInput("invalid callback method"));
    }
    let target = fields
        .next()
        .ok_or(AuthError::InvalidInput("invalid callback request"))?;
    let callback = format!(
        "http://localhost:{}{}",
        listener
            .local_addr()
            .map_err(|_| AuthError::InvalidInput("invalid callback"))?
            .port(),
        target
    );
    let body = b"Authentication response received. You may close this window.";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .map_err(|_| AuthError::Operation("callback response failed".into()))?;
    stream
        .write_all(body)
        .await
        .map_err(|_| AuthError::Operation("callback response failed".into()))?;
    Ok(callback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SessionTokenStore;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn client() -> OAuthClient {
        OAuthClient::new(
            OAuthClientConfig::consumers("test-client"),
            Arc::new(SessionTokenStore::default()),
        )
        .unwrap()
    }

    #[test]
    fn pkce_uses_s256_and_minimal_scopes() {
        let flow = client()
            .authorization_code_flow("http://localhost:1234/callback")
            .unwrap();
        let url = reqwest::Url::parse(flow.authorization_url()).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["scope"], REQUIRED_SCOPES);
        assert!(!query.contains_key("User.Read"));
        assert_eq!(flow.state.len(), 43);
    }

    #[test]
    fn callback_rejects_bad_origin_state_and_duplicate_fields() {
        let flow = client()
            .authorization_code_flow("http://localhost:1234/callback")
            .unwrap();
        assert!(
            flow.validate_callback("http://localhost:1235/callback?code=x&state=y")
                .is_err()
        );
        assert!(
            flow.validate_callback("http://localhost:1234/callback?code=x&state=wrong")
                .is_err()
        );
        let duplicate = format!(
            "http://localhost:1234/callback?code=x&state={}&state={}",
            flow.state, flow.state
        );
        assert!(flow.validate_callback(&duplicate).is_err());
        let valid = format!("http://localhost:1234/callback?code=x&state={}", flow.state);
        assert!(flow.validate_callback(&valid).is_ok());
        assert!(matches!(
            flow.validate_callback(&format!(
                "http://localhost:1234/callback?error=access_denied&state={}",
                flow.state
            )),
            Err(AuthError::Declined)
        ));
        assert!(matches!(
            flow.validate_callback("http://localhost:1234/callback?error=access_denied"),
            Err(AuthError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn concurrent_expired_access_tokens_refresh_once_and_disconnect_clears_store() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "rotated-access",
                "refresh_token": "rotated-refresh",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let store = Arc::new(SessionTokenStore::default());
        let old = PersistedTokens {
            access_token: "expired-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_unix: 1,
        };
        store.save(&serde_json::to_vec(&old).unwrap()).unwrap();
        let client = Arc::new(
            OAuthClient::new(
                OAuthClientConfig {
                    client_id: "mock-client".into(),
                    authority: server.uri(),
                },
                store.clone(),
            )
            .unwrap(),
        );
        assert!(client.restore().await.unwrap());
        let mut callers = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            callers.push(tokio::spawn(
                async move { client.access_token().await.unwrap() },
            ));
        }
        for caller in callers {
            assert_eq!(caller.await.unwrap(), "rotated-access");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        client.disconnect().await.unwrap();
        assert_eq!(store.load().unwrap(), None);
    }

    fn complete_loopback_callback(authorization_url: &str) -> Result<(), AuthError> {
        let authorization = reqwest::Url::parse(authorization_url).unwrap();
        let query: std::collections::HashMap<_, _> =
            authorization.query_pairs().into_owned().collect();
        let redirect = reqwest::Url::parse(&query["redirect_uri"]).unwrap();
        assert_eq!(redirect.path(), "/");
        let state = query["state"].clone();
        let port = redirect.port().unwrap();
        tokio::spawn(async move {
            let mut stream = tokio::net::TcpStream::connect(("localhost", port))
                .await
                .unwrap();
            stream
                .write_all(format!(
                    "GET /?code=mock-code&state={state} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                ).as_bytes())
                .await
                .unwrap();
            let mut response = [0; 512];
            assert!(stream.read(&mut response).await.unwrap() > 0);
        });
        Ok(())
    }

    #[tokio::test]
    async fn loopback_browser_handoff_exchanges_a_validated_pkce_callback() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "pkce-access",
                "refresh_token": "pkce-refresh",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let client = OAuthClient::new(
            OAuthClientConfig {
                client_id: "mock-client".into(),
                authority: server.uri(),
            },
            Arc::new(SessionTokenStore::default()),
        )
        .unwrap();
        client
            .authenticate_loopback(
                Duration::from_secs(5),
                &CancellationToken::new(),
                complete_loopback_callback,
            )
            .await
            .unwrap();
        assert_eq!(client.access_token().await.unwrap(), "pkce-access");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            String::from_utf8_lossy(&requests[0].body).contains("grant_type=authorization_code")
        );
    }

    #[tokio::test]
    async fn loopback_token_exchange_honors_cancellation_and_deadline() {
        for cancel_after_request in [true, false] {
            let server = MockServer::start().await;
            let requested = Arc::new(tokio::sync::Notify::new());
            let notify_request = requested.clone();
            Mock::given(method("POST"))
                .and(path("/oauth2/v2.0/token"))
                .respond_with(move |_: &wiremock::Request| {
                    notify_request.notify_one();
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_secs(3))
                        .set_body_json(serde_json::json!({
                            "access_token": "late-access",
                            "refresh_token": "late-refresh",
                            "expires_in": 3600
                        }))
                })
                .expect(1)
                .mount(&server)
                .await;
            let store = Arc::new(SessionTokenStore::default());
            let client = OAuthClient::new(
                OAuthClientConfig {
                    client_id: "mock-client".into(),
                    authority: server.uri(),
                },
                store.clone(),
            )
            .unwrap();
            let cancellation = CancellationToken::new();
            let cancel_request = cancellation.clone();
            let cancel_task = tokio::spawn(async move {
                requested.notified().await;
                if cancel_after_request {
                    cancel_request.cancel();
                }
            });
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                client.authenticate_loopback(
                    Duration::from_millis(500),
                    &cancellation,
                    complete_loopback_callback,
                ),
            )
            .await
            .expect("token exchange must not outlive the authentication deadline");
            if cancel_after_request {
                assert!(matches!(result, Err(AuthError::Cancelled)));
            } else {
                assert!(matches!(result, Err(AuthError::Expired)));
            }
            tokio::time::timeout(Duration::from_secs(1), cancel_task)
                .await
                .expect("the token endpoint must receive the exchange request")
                .unwrap();
            assert!(store.load().unwrap().is_none());
            assert!(matches!(
                client.access_token().await,
                Err(AuthError::Declined)
            ));
        }
    }

    #[tokio::test]
    async fn cancelled_install_does_not_persist_while_waiting_for_token_lock() {
        let store = Arc::new(SessionTokenStore::default());
        let client =
            OAuthClient::new(OAuthClientConfig::consumers("mock-client"), store.clone()).unwrap();
        let lock = client.tokens.lock().await;
        let cancellation = CancellationToken::new();
        let install = client.install(
            OAuthTokens {
                access_token: "mock-access".into(),
                refresh_token: None,
                expires_at: std::time::SystemTime::now() + Duration::from_secs(3600),
            },
            &cancellation,
        );
        tokio::pin!(install);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut install)
                .await
                .is_err()
        );
        assert!(store.load().unwrap().is_none());
        cancellation.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(200), &mut install)
                .await
                .unwrap(),
            Err(AuthError::Cancelled)
        ));
        drop(lock);
        assert!(client.tokens.lock().await.is_none());
        assert!(store.load().unwrap().is_none());
    }

    #[tokio::test]
    async fn device_decline_is_reported_after_provider_interval() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/devicecode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "device_code": "opaque-code",
                "user_code": "ABCD-EFGH",
                "verification_uri": "https://microsoft.com/devicelogin",
                "expires_in": 10,
                "interval": 1
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "authorization_declined"
            })))
            .mount(&server)
            .await;
        let client = OAuthClient::new(
            OAuthClientConfig {
                client_id: "mock-client".into(),
                authority: server.uri(),
            },
            Arc::new(SessionTokenStore::default()),
        )
        .unwrap();
        let device = client.request_device_code().await.unwrap();
        let started = tokio::time::Instant::now();
        assert!(matches!(
            client
                .poll_device_code(&device, &CancellationToken::new())
                .await,
            Err(AuthError::Declined)
        ));
        assert!(started.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn device_poll_honors_expiry_and_cancellation() {
        let client = client();
        let expired = DeviceAuthorization {
            device_code: "opaque".into(),
            user_code: "ABCD".into(),
            verification_uri: "https://microsoft.com/devicelogin".into(),
            expires_in: Duration::from_millis(10),
            interval: Duration::from_secs(2),
        };
        assert!(matches!(
            client
                .poll_device_code(&expired, &CancellationToken::new())
                .await,
            Err(AuthError::Expired)
        ));

        let cancelled = DeviceAuthorization {
            expires_in: Duration::from_secs(30),
            interval: Duration::from_secs(30),
            ..expired
        };
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(matches!(
            client.poll_device_code(&cancelled, &cancellation).await,
            Err(AuthError::Cancelled)
        ));
    }
}
