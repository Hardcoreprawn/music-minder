//! Read-only cloud source integration and playback modules.
//!
//! OneDrive records remain separate from local tracks; this module exposes
//! application APIs while keeping audio callback work outside the provider.

pub mod cache;
pub mod playback;
pub mod provider;
pub mod source;

pub use provider::{
    CloudService, CloudSourceSummary, CloudTrack, OneDriveConfig, list_selected_tracks,
    platform_token_store, selected_cloud_tracks, source_for_drive,
};
