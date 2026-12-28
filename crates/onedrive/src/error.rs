use std::time::Duration;

/// Authentication failures without credential-bearing response bodies.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Invalid public-client configuration or callback data.
    #[error("invalid authentication input: {0}")]
    InvalidInput(&'static str),
    /// The identity provider declined or rejected the requested flow.
    #[error("authentication was declined or rejected")]
    Declined,
    /// Device authorization or loopback callback expired.
    #[error("authentication expired")]
    Expired,
    /// The caller cancelled an in-progress flow.
    #[error("authentication cancelled")]
    Cancelled,
    /// The identity provider returned an unsuccessful status.
    #[error("identity provider returned HTTP {0}")]
    HttpStatus(u16),
    /// Network, decoding, or persistence failure.
    #[error("authentication operation failed: {0}")]
    Operation(String),
}

/// Graph failures with a sanitized status and retry hint.
#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// Authentication could not produce a usable access token.
    #[error(transparent)]
    Authentication(#[from] AuthError),
    /// Access was rejected or the required delegated permission is absent.
    #[error("OneDrive authentication is required or Files.Read is not granted")]
    Unauthorized,
    /// The remote source is unavailable after bounded retries.
    #[error("OneDrive is temporarily unavailable")]
    Offline,
    /// An expired delta cursor requires a fresh root traversal.
    #[error("delta cursor expired")]
    CursorExpired,
    /// The provider returned an invalid URL, page, or range response.
    #[error("invalid OneDrive response: {0}")]
    InvalidResponse(&'static str),
    /// A non-retryable Graph status.
    #[error("Microsoft Graph returned HTTP {0}")]
    HttpStatus(u16),
    /// The operation was cancelled.
    #[error("OneDrive operation cancelled")]
    Cancelled,
}

/// Catalog synchronization failures.
#[derive(Debug, thiserror::Error)]
pub enum CatalogSyncError {
    /// Graph traversal failed before the cursor could advance.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// The catalog rejected the atomic page update.
    #[error(transparent)]
    Catalog(#[from] soundstore::catalog::CatalogError),
}

/// Token-store failures without exposing stored content.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Platform does not support the requested protected store.
    #[error("protected token storage is unavailable on this platform")]
    UnsupportedPlatform,
    /// Protected persistence failed; plaintext fallback is never attempted.
    #[error("protected token persistence failed")]
    Persistence,
    /// Could not read or write the token store.
    #[error("token storage operation failed")]
    Io,
}

pub(crate) async fn cancellable_delay(
    duration: Duration,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<(), GraphError> {
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = cancellation.cancelled() => Err(GraphError::Cancelled),
    }
}
