//! Read-only OneDrive provider foundations for Music Minder.
//!
//! The application publisher must register a public client in Microsoft Entra with **Mobile and desktop
//! applications**, the `http://localhost` redirect, and public-client flows
//! enabled. Supply its client ID and the `consumers` authority; no client
//! secret is used. The minimum delegated scopes are `Files.Read offline_access`.
//! Personal OneDrive users only sign in and consent; they do not register apps
//! or need an enterprise account or their own Entra tenant.
//! No live-account behavior is guaranteed until the application owner registers
//! and configures that app. This crate does not collect credentials or perform
//! account login on behalf of consumers.
//!
//! [`OAuthClient`] exposes authorization-code PKCE and device-code flows.
//! Persist credentials with [`WindowsTokenStore`] on Windows, or explicitly
//! opt into [`SessionTokenStore`] for memory-only sessions. [`GraphClient`]
//! provides read-only metadata/delta APIs and an unauthenticated download
//! client. Catalog synchronization stages a complete traversal before
//! atomically advancing its final delta cursor.
//!
//! Metadata writes, cache management, playback integration, and application
//! CLI/GUI glue are intentionally outside this crate.

mod auth;
mod catalog;
mod error;
mod graph;
mod storage;

pub use auth::{
    AuthCodeFlow, DeviceAuthorization, OAuthClient, OAuthClientConfig, OAuthTokens, REQUIRED_SCOPES,
};
pub use catalog::{CatalogSyncResult, sync_catalog};
pub use error::{AuthError, CatalogSyncError, GraphError, ProviderError};
pub use graph::{
    ContentRange, DownloadResponse, Drive, DriveItem, GraphClient, GraphConfig, ItemKind,
    RangeRequest,
};
pub use storage::{SessionTokenStore, TokenStore, WindowsTokenStore};
