//! OneDrive Elm state and generation-scoped asynchronous operations.

use std::{sync::Arc, time::Duration};

use iced::Task;
use soundstore::catalog::{self, OneDriveSource, SourceIdentity};
use tokio_util::sync::CancellationToken;

use super::{messages::Message, state::LoadedState};
use crate::cloud::cache::{CacheConfig, DiskCache};
use crate::cloud::source::{CloudSourceFactory, queue_source};
use crate::cloud::{
    CloudService, CloudTrack, OneDriveConfig, list_selected_tracks, platform_token_store,
};

/// A row references its source namespace, never a pretend local track ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryEntry {
    Local(usize),
    Cloud(usize),
}

/// Cloud control and worker completion messages. Auth credentials are never messages.
#[derive(Clone)]
pub enum CloudMessage {
    ClientId(String),
    SessionOnly(bool),
    Connect,
    Disconnect,
    Cancel,
    Browse(Option<String>),
    Select(String, bool),
    Sync,
    Offline(OneDriveSource),
    LocalOnly(bool),
    LocalOnlyRequired(String),
    SettingsSaved(Result<(), String>),
    Completed(u64, Result<Snapshot, String>),
    Play(SourceIdentity, bool),
    Prepared(u64, SourceIdentity, bool, Result<PreparedSource, String>),
}

impl std::fmt::Debug for CloudMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CloudMessage (credential-free)")
    }
}

/// Non-secret snapshot committed only to the generation that requested it.
#[derive(Clone)]
pub struct Snapshot {
    service: Option<Arc<CloudService>>,
    source: Option<OneDriveSource>,
    sources: Vec<catalog::CloudSource>,
    tracks: Vec<CloudTrack>,
    selected: Vec<String>,
    folders: Vec<(String, String)>,
    status: String,
}

/// Prepared source contains no open reader; decoder/network work stays off the UI.
#[derive(Clone)]
pub struct PreparedSource {
    factory: Arc<CloudSourceFactory>,
    track: CloudTrack,
    cache: DiskCache,
    plan: crate::playback::PlaybackPlan,
}

/// GUI cloud state; one control operation in flight, with independent playback epoch.
pub struct CloudState {
    pub client_id: String,
    pub session_only: bool,
    pub busy: bool,
    pub status: String,
    pub sources: Vec<catalog::CloudSource>,
    pub source: Option<OneDriveSource>,
    pub tracks: Vec<CloudTrack>,
    pub selected: Vec<String>,
    pub folders: Vec<(String, String)>,
    pub local_only: bool,
    pub current: Option<CloudTrack>,
    service: Option<Arc<CloudService>>,
    epoch: u64,
    cancellation: CancellationToken,
    play_epoch: u64,
    play_pending: bool,
    play_cancellation: CancellationToken,
    account_cancellation: CancellationToken,
    factories: Vec<Arc<CloudSourceFactory>>,
    cache: Option<DiskCache>,
}

impl CloudState {
    /// Whether an authorized service is retained; this does not probe network health.
    pub fn has_session(&self) -> bool {
        self.service.is_some()
    }

    /// Initialize public configuration without contacting accounts or devices.
    pub fn new(settings: &crate::config::OneDriveSettings) -> Self {
        let client_id = if settings.client_id.is_empty() {
            std::env::var("MUSIC_MINDER_ONEDRIVE_CLIENT_ID").unwrap_or_default()
        } else {
            settings.client_id.clone()
        };
        let status = if client_id.trim().is_empty() {
            "OneDrive sign-in unavailable: Music Minder's publisher must configure its Microsoft app registration. Saved catalog remains available offline."
        } else {
            "Not connected. Saved catalog can be browsed offline."
        };
        Self {
            client_id,
            session_only: settings.session_only,
            busy: false,
            status: status.into(),
            sources: Vec::new(),
            source: None,
            tracks: Vec::new(),
            selected: Vec::new(),
            folders: Vec::new(),
            local_only: false,
            current: None,
            service: None,
            epoch: 0,
            cancellation: CancellationToken::new(),
            play_epoch: 0,
            play_cancellation: CancellationToken::new(),
            account_cancellation: CancellationToken::new(),
            play_pending: false,
            factories: Vec::new(),
            cache: None,
        }
    }

    /// Cancel stale preparation and active range reads before changing source/account.
    pub fn cancel_playback(&mut self) {
        self.supersede_preparation();
        self.account_cancellation.cancel();
        self.account_cancellation = CancellationToken::new();
        for factory in self.factories.drain(..) {
            factory.cancel();
        }
    }

    /// Obsolete a pending start without invalidating already queued sources.
    pub fn supersede_preparation(&mut self) {
        self.play_epoch = self.play_epoch.wrapping_add(1);
        self.play_pending = false;
        self.play_cancellation.cancel();
        self.play_cancellation = CancellationToken::new();
    }

    fn begin(&mut self, status: &str) -> (u64, CancellationToken) {
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        self.epoch = self.epoch.wrapping_add(1);
        self.busy = true;
        self.status = status.into();
        (self.epoch, self.cancellation.clone())
    }

    fn accepts(&self, epoch: u64) -> bool {
        self.busy && self.epoch == epoch && !self.cancellation.is_cancelled()
    }

    fn complete(&mut self, epoch: u64, result: Result<Snapshot, String>) -> bool {
        if !(self.accepts(epoch) || epoch == 0 && self.epoch == 0) {
            return false;
        }
        self.busy = false;
        match result {
            Ok(snapshot) => {
                if self.source != snapshot.source {
                    self.cancel_playback();
                    self.current = None;
                }
                self.service = snapshot.service;
                self.source = snapshot.source;
                self.sources = snapshot.sources;
                self.tracks = snapshot.tracks;
                self.selected = snapshot.selected;
                self.folders = snapshot.folders;
                self.status = snapshot.status;
            }
            Err(error) => self.status = error,
        }
        true
    }
}

/// Startup is catalog-only; no automatic network authentication or audio initialization.
pub fn startup(pool: sqlx::SqlitePool) -> Task<Message> {
    Task::perform(
        async move {
            offline_snapshot(&pool, None)
                .await
                .map_err(|_| "Could not read the saved OneDrive catalog".into())
        },
        |result| Message::Cloud(CloudMessage::Completed(0, result)),
    )
}

async fn offline_snapshot(
    pool: &sqlx::SqlitePool,
    source: Option<OneDriveSource>,
) -> anyhow::Result<Snapshot> {
    let sources = catalog::list_sources(pool).await?;
    let source = source.or_else(|| sources.first().map(|source| source.source.clone()));
    let (tracks, selected) = if let Some(source) = &source {
        (
            list_selected_tracks(pool, source).await?,
            catalog::selected_folders(pool, source).await?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(Snapshot {
        service: None,
        source,
        sources,
        tracks,
        selected,
        folders: Vec::new(),
        status: "Saved catalog — offline; uncached bytes require sign-in.".into(),
    })
}

async fn online_snapshot(
    pool: &sqlx::SqlitePool,
    service: Arc<CloudService>,
    parent: Option<String>,
    cancellation: &CancellationToken,
    status: &str,
) -> anyhow::Result<Snapshot> {
    let source = service.connected_source(cancellation).await?;
    let selected = service.selected_folder_ids(cancellation).await?;
    let tracks = service.selected_tracks_offline(&source).await?;
    let folders = service
        .browse_folders(parent.as_deref(), cancellation)
        .await?
        .into_iter()
        .map(|item| {
            (
                item.id,
                item.name.unwrap_or_else(|| "Unnamed folder".into()),
            )
        })
        .collect();
    Ok(Snapshot {
        service: Some(service),
        source: Some(source),
        sources: catalog::list_sources(pool).await?,
        tracks,
        selected,
        folders,
        status: status.into(),
    })
}

fn save_settings(state: &CloudState) -> Task<Message> {
    let settings = crate::config::OneDriveSettings {
        client_id: state.client_id.clone(),
        session_only: state.session_only,
    };
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                let mut config = crate::config::load();
                config.onedrive = settings;
                crate::config::save(&config)
            })
            .await
            .map_err(|_| "Settings worker stopped".to_owned())?
            .map_err(|_| "Could not save OneDrive settings".to_owned())
        },
        |result| Message::Cloud(CloudMessage::SettingsSaved(result)),
    )
}

/// Route controls through the shared provider and progressive source facade.
pub fn update(s: &mut LoadedState, message: CloudMessage) -> Task<Message> {
    match message {
        CloudMessage::SettingsSaved(result) => {
            if let Err(error) = result {
                s.cloud.status = error;
            }
        }
        CloudMessage::ClientId(id) => {
            if !s.cloud.busy && s.cloud.service.is_none() {
                s.cloud.client_id = id.trim().to_owned();
            }
        }
        CloudMessage::SessionOnly(value) => {
            if !s.cloud.busy && s.cloud.service.is_none() {
                s.cloud.session_only = value;
            }
        }
        CloudMessage::LocalOnly(value) => {
            s.cloud.local_only = value;
            rebuild_library(s);
        }
        CloudMessage::LocalOnlyRequired(reason) => {
            s.status_message = reason;
        }
        CloudMessage::Cancel => {
            s.output.supersede();
            s.cloud.cancellation.cancel();
            s.cloud.epoch = s.cloud.epoch.wrapping_add(1);
            s.cloud.busy = false;
            s.cloud.status = "Cancelled. Saved catalog retained; sign in again if needed.".into();
            s.cloud.cancel_playback();
            if s.cloud.current.is_some()
                && let Some(player) = &s.player
            {
                let _ = player.stop();
            }
        }
        CloudMessage::Completed(epoch, result) => {
            let old_source = s.cloud.source.clone();
            let was_cloud_playing = s.cloud.current.is_some();
            if s.cloud.complete(epoch, result) {
                if old_source != s.cloud.source {
                    s.output.supersede();
                }
                if was_cloud_playing
                    && old_source != s.cloud.source
                    && let Some(player) = &s.player
                {
                    let _ = player.stop();
                }
                rebuild_library(s);
            }
        }
        CloudMessage::Disconnect => {
            s.output.supersede();
            s.cloud.cancel_playback();
            if s.cloud.current.take().is_some()
                && let Some(player) = &s.player
            {
                let _ = player.stop();
            }
            let service = s.cloud.service.take();
            let session_only = s.cloud.session_only;
            let pool = s.pool.clone();
            let source = s.cloud.source.clone();
            let (epoch, _) = s.cloud.begin("Disconnecting — removing credentials…");
            return Task::perform(
                async move {
                    if let Some(service) = service {
                        service
                            .logout()
                            .await
                            .map_err(|_| "Could not remove protected credentials".to_owned())?;
                    } else {
                        platform_token_store(session_only)
                            .and_then(|store| store.clear())
                            .map_err(|_| "Could not remove protected credentials".to_owned())?;
                    }
                    offline_snapshot(&pool, source)
                        .await
                        .map_err(|_| "Disconnected; could not reload catalog".into())
                },
                move |result| Message::Cloud(CloudMessage::Completed(epoch, result)),
            );
        }
        CloudMessage::Offline(source) => {
            if s.cloud.busy {
                return Task::none();
            }
            s.output.supersede();
            s.cloud.cancel_playback();
            if s.cloud.current.take().is_some()
                && let Some(player) = &s.player
            {
                let _ = player.stop();
            }
            s.cloud.service = None;
            let pool = s.pool.clone();
            let (epoch, _) = s.cloud.begin("Loading saved source offline…");
            return Task::perform(
                async move {
                    offline_snapshot(&pool, Some(source))
                        .await
                        .map_err(|_| "Could not load saved source".into())
                },
                move |result| Message::Cloud(CloudMessage::Completed(epoch, result)),
            );
        }
        CloudMessage::Play(identity, queued) => {
            s.output.supersede();
            let preferences = if queued {
                crate::playback::PlaybackPreferences::default()
            } else {
                super::output::playback_preferences(s)
            };
            if let Err(error) = preferences.validate() {
                s.status_message = format!(
                    "{error:#}. Set volume to 100% yourself before loading, or select Device default in Settings → Audio."
                );
                return Task::none();
            }
            let SourceIdentity::OneDrive(identity) = identity else {
                if let SourceIdentity::Local { track_id } = identity
                    && let Some(index) = s.tracks.iter().position(|track| track.id == track_id)
                {
                    return Task::done(if queued {
                        Message::PlayerQueueTrack(index)
                    } else {
                        Message::PlayerPlayTrack(index)
                    });
                }
                return Task::none();
            };
            let Some(track) = s
                .cloud
                .tracks
                .iter()
                .find(|track| track.identity == identity)
                .cloned()
            else {
                return Task::none();
            };
            if queued && s.cloud.play_pending {
                s.status_message =
                    "Wait for cloud preparation to finish before adding another track.".into();
                return Task::none();
            }
            if s.cloud.source.as_ref() != Some(&identity.source) {
                return Task::none();
            }
            if !queued {
                s.cloud.cancel_playback();
            }
            let epoch = s.cloud.play_epoch;
            s.cloud.play_pending = true;
            let cancellation = s.cloud.play_cancellation.clone();
            let account_cancellation = s.cloud.account_cancellation.clone();
            let graph = s
                .cloud
                .service
                .as_ref()
                .map(|service| service.graph_client());
            let cache = s.cloud.cache.clone();
            s.status_message = if queued {
                "Preparing cloud queue item…"
            } else {
                "Preparing progressive cloud playback…"
            }
            .into();
            let source_identity = SourceIdentity::OneDrive(identity);
            return Task::perform(
                async move {
                    let worker_cancellation = cancellation.clone();
                    let prepared =
                        tokio::task::spawn_blocking(move || -> Result<PreparedSource, String> {
                            if cancellation.is_cancelled() {
                                return Err("Cloud preparation cancelled".into());
                            }
                            let cache = if let Some(cache) = cache {
                                cache
                            } else {
                                let root = dirs::cache_dir()
                                    .ok_or_else(|| {
                                        "No private cache directory is available".to_owned()
                                    })?
                                    .join("music-minder")
                                    .join("onedrive");
                                DiskCache::open(CacheConfig::new(root), DiskCache::now())
                                    .map_err(|error| error.to_string())?
                            };
                            let factory = Arc::new(
                                CloudSourceFactory::new(
                                    &track,
                                    cache.clone(),
                                    graph,
                                    account_cancellation,
                                )
                                .map_err(|error| error.to_string())?,
                            );
                            let plan = crate::playback::plan(Default::default(), || unreachable!())
                                .map_err(|error| error.to_string())?;
                            Ok(PreparedSource {
                                factory,
                                track,
                                cache,
                                plan,
                            })
                        })
                        .await
                        .unwrap_or_else(|_| Err("Cloud source worker stopped".into()))?;
                    let factory = prepared.factory.clone();
                    let source = queue_source(&prepared.track, factory.clone());
                    let mut probe = tokio::task::spawn_blocking(move || {
                        crate::playback::plan_remote(preferences, &source)
                            .map_err(|error| format!("{error:#}"))
                    });
                    let result = tokio::select! {
                        result = &mut probe => result.unwrap_or_else(|_| Err("Output planning worker stopped".into())),
                        _ = worker_cancellation.cancelled() => {
                            factory.cancel();
                            let _ = probe.await;
                            Err("Cloud preparation cancelled".into())
                        }
                    };
                    match result {
                        Ok(plan) => Ok(PreparedSource { plan, ..prepared }),
                        Err(error) => {
                            factory.cancel();
                            Err(error)
                        }
                    }
                },
                move |result| {
                    Message::Cloud(CloudMessage::Prepared(
                        epoch,
                        source_identity.clone(),
                        queued,
                        result,
                    ))
                },
            );
        }
        CloudMessage::Prepared(epoch, identity, queued, result) => {
            if epoch != s.cloud.play_epoch
                || s.cloud.play_cancellation.is_cancelled()
                || !matches!(&identity, SourceIdentity::OneDrive(identity) if s.cloud.source.as_ref() == Some(&identity.source))
            {
                if let Ok(prepared) = result {
                    prepared.factory.cancel();
                    if s.cloud.cache.is_none() {
                        s.cloud.cache = Some(prepared.cache);
                    }
                }
                return Task::none();
            }
            match result {
                Ok(prepared) => {
                    if !queued {
                        if let Err(error) = super::output::install(s, prepared.plan) {
                            prepared.factory.cancel();
                            s.status_message = error;
                            s.cloud.play_pending = false;
                            return Task::none();
                        }
                    } else {
                        if s.player.is_none() && s.output.requires_planning() {
                            prepared.factory.cancel();
                            s.status_message = "Choose a track to play before queueing in preserve-integer mode; no output device has been opened.".into();
                            s.cloud.play_pending = false;
                            return Task::none();
                        }
                        s.ensure_player();
                    }
                    let Some(player) = &mut s.player else {
                        prepared.factory.cancel();
                        return Task::none();
                    };
                    let info = crate::player::TrackInfo {
                        title: prepared.track.title.clone(),
                        ..Default::default()
                    };
                    let source = queue_source(&prepared.track, prepared.factory.clone());
                    s.cloud.cache = Some(prepared.cache);
                    s.cloud.factories.push(prepared.factory);
                    if queued {
                        player.queue_source(source, info);
                        s.status_message = "Queued OneDrive track".into();
                    } else {
                        s.cloud.current = Some(prepared.track);
                        s.auto_queue_enabled = false;
                        s.cover_art = Default::default();
                        if let Err(error) = player.play_source(source, info) {
                            s.status_message = format!("Cloud playback failed: {error}");
                        } else {
                            s.status_message =
                                "Loading OneDrive audio — progressive reads, seeking available"
                                    .into();
                        }
                    }
                }
                Err(error) => s.status_message = format!("Cloud playback unavailable: {error}"),
            }
            s.cloud.play_pending = false;
        }
        action => {
            if s.cloud.busy {
                return Task::none();
            }
            let pool = s.pool.clone();
            let service = s.cloud.service.clone();
            let client_id = s.cloud.client_id.clone();
            let session_only = s.cloud.session_only;
            if matches!(action, CloudMessage::Connect) && client_id.trim().is_empty() {
                s.cloud.status =
                    "OneDrive sign-in unavailable: this build needs Music Minder's publisher-provided Microsoft app registration. You do not need an enterprise account. See docs/ONEDRIVE.md."
                        .into();
                return Task::none();
            }
            if !matches!(action, CloudMessage::Connect) && service.is_none() {
                s.cloud.status = "Sign in to browse, select folders or sync. Saved tracks remain available offline.".into();
                return Task::none();
            }
            let save = save_settings(&s.cloud);
            let status = if matches!(action, CloudMessage::Connect) {
                "Waiting for browser sign-in (5 minute timeout)…"
            } else {
                "Contacting OneDrive…"
            };
            let (epoch, cancellation) = s.cloud.begin(status);
            let operation = Task::perform(
                async move {
                    let result: anyhow::Result<Snapshot> = async {
                        let service = if let Some(service) = service {
                            service
                        } else {
                            Arc::new(
                                CloudService::open(
                                    pool.clone(),
                                    OneDriveConfig::personal(client_id),
                                    platform_token_store(session_only)?,
                                )
                                .await?,
                            )
                        };
                        let parent = match action {
                            CloudMessage::Connect => {
                                service
                                    .login_browser(
                                        Duration::from_secs(300),
                                        &cancellation,
                                        super::platform::open_auth_browser,
                                    )
                                    .await?;
                                None
                            }
                            CloudMessage::Browse(parent) => parent,
                            CloudMessage::Select(id, selected) => {
                                if selected {
                                    service.add_selected_folder(&id, &cancellation).await?;
                                } else {
                                    service.remove_selected_folder(&id, &cancellation).await?;
                                }
                                None
                            }
                            CloudMessage::Sync => {
                                service.sync(&cancellation).await?;
                                None
                            }
                            _ => None,
                        };
                        online_snapshot(
                            &pool,
                            service,
                            parent,
                            &cancellation,
                            "Connected. Select music folders, then Sync.",
                        )
                        .await
                    }
                    .await;
                    result.map_err(|error| operation_error(&error))
                },
                move |result| Message::Cloud(CloudMessage::Completed(epoch, result)),
            );
            return Task::batch([save, operation]);
        }
    }
    Task::none()
}

/// Rebuild the shared virtualized local/cloud display order.
pub fn rebuild_library(s: &mut LoadedState) {
    let selection = s.library_selected_identity.clone();
    s.library_entries = build_library_entries(LibraryOrdering {
        tracks: &s.tracks,
        cloud_tracks: &s.cloud.tracks,
        query: &s.search_query,
        local_only: s.cloud.local_only,
        sort_column: s.sort_column,
        ascending: s.sort_ascending,
        format: s.filter_format.as_deref(),
        lossless: s.filter_lossless,
    });
    s.library_selection = selection.as_ref().and_then(|identity| {
        selection_index(&s.library_entries, identity, &s.tracks, &s.cloud.tracks)
    });
    s.library_selected_identity = s.library_selection.and_then(|index| identity_at(s, index));
}

struct LibraryOrdering<'a> {
    tracks: &'a [crate::db::TrackWithMetadata],
    cloud_tracks: &'a [CloudTrack],
    query: &'a str,
    local_only: bool,
    sort_column: super::state::SortColumn,
    ascending: bool,
    format: Option<&'a str>,
    lossless: Option<bool>,
}

/// Local enrichment follows the displayed order and never includes cloud rows.
pub(super) fn local_library_indices(entries: &[LibraryEntry]) -> Vec<usize> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            LibraryEntry::Local(index) => Some(*index),
            LibraryEntry::Cloud(_) => None,
        })
        .collect()
}

fn build_library_entries(order: LibraryOrdering<'_>) -> Vec<LibraryEntry> {
    let query = order.query.to_lowercase();
    let mut entries = Vec::new();
    for (index, track) in order.tracks.iter().enumerate() {
        let format = super::views::helpers::format_from_path(&track.path);
        if !query.is_empty()
            && ![
                &track.title,
                &track.artist_name,
                &track.album_name,
                &track.path,
            ]
            .iter()
            .any(|value| value.to_lowercase().contains(&query))
        {
            continue;
        }
        if order.format.is_some_and(|wanted| wanted != format)
            || order.lossless == Some(true) && !super::views::helpers::is_lossless(format)
        {
            continue;
        }
        entries.push(LibraryEntry::Local(index));
    }
    if !order.local_only {
        for (index, track) in order.cloud_tracks.iter().enumerate() {
            let title = track.title.as_deref().unwrap_or("OneDrive track");
            let format = track
                .display_path
                .as_ref()
                .map(|path| super::views::helpers::format_from_path(&path.0))
                .unwrap_or("?");
            if !query.is_empty()
                && !title.to_lowercase().contains(&query)
                && !track
                    .display_path
                    .as_ref()
                    .is_some_and(|path| path.0.to_lowercase().contains(&query))
            {
                continue;
            }
            if order.format.is_some_and(|wanted| wanted != format)
                || order.lossless == Some(true) && !super::views::helpers::is_lossless(format)
            {
                continue;
            }
            entries.push(LibraryEntry::Cloud(index));
        }
    }
    entries.sort_by(|a, b| {
        use super::state::SortColumn;
        let title = |entry: &LibraryEntry| match entry {
            LibraryEntry::Local(index) => order.tracks[*index].title.as_str(),
            LibraryEntry::Cloud(index) => order.cloud_tracks[*index].title.as_deref().unwrap_or(""),
        };
        let local = |entry: &LibraryEntry| match entry {
            LibraryEntry::Local(index) => Some(&order.tracks[*index]),
            LibraryEntry::Cloud(_) => None,
        };
        let format = |entry: &LibraryEntry| {
            let value = match entry {
                LibraryEntry::Local(index) => {
                    super::views::helpers::format_from_path(&order.tracks[*index].path)
                }
                LibraryEntry::Cloud(index) => order.cloud_tracks[*index]
                    .display_path
                    .as_ref()
                    .map(|path| super::views::helpers::format_from_path(&path.0))
                    .unwrap_or("?"),
            };
            (value != "?").then_some(value)
        };
        let cmp = match order.sort_column {
            SortColumn::Title => compare_optional(
                Some(title(a).to_lowercase()),
                Some(title(b).to_lowercase()),
                order.ascending,
            ),
            SortColumn::Artist => compare_optional(
                local(a).map(|track| track.artist_name.to_lowercase()),
                local(b).map(|track| track.artist_name.to_lowercase()),
                order.ascending,
            ),
            SortColumn::Album => compare_optional(
                local(a).map(|track| track.album_name.to_lowercase()),
                local(b).map(|track| track.album_name.to_lowercase()),
                order.ascending,
            ),
            SortColumn::Year => compare_optional(
                local(a).and_then(|track| track.year),
                local(b).and_then(|track| track.year),
                order.ascending,
            ),
            SortColumn::Duration => compare_optional(
                local(a).and_then(|track| track.duration),
                local(b).and_then(|track| track.duration),
                order.ascending,
            ),
            SortColumn::Format => compare_optional(format(a), format(b), order.ascending),
        };
        cmp.then_with(|| {
            compare_optional(
                Some(title(a).to_lowercase()),
                Some(title(b).to_lowercase()),
                order.ascending,
            )
        })
        .then_with(|| match (a, b) {
            (LibraryEntry::Local(a), LibraryEntry::Local(b)) => {
                order.tracks[*a].id.cmp(&order.tracks[*b].id)
            }
            (LibraryEntry::Cloud(a), LibraryEntry::Cloud(b)) => {
                let (a, b) = (
                    &order.cloud_tracks[*a].identity,
                    &order.cloud_tracks[*b].identity,
                );
                (&a.source.account_namespace, &a.source.drive_id, &a.item_id).cmp(&(
                    &b.source.account_namespace,
                    &b.source.drive_id,
                    &b.item_id,
                ))
            }
            (LibraryEntry::Local(_), LibraryEntry::Cloud(_)) => std::cmp::Ordering::Less,
            (LibraryEntry::Cloud(_), LibraryEntry::Local(_)) => std::cmp::Ordering::Greater,
        })
    });
    entries
}

/// Change visual selection and its stable local/cloud identity together.
pub fn select_library(s: &mut LoadedState, index: Option<usize>) {
    s.library_selected_identity = index.and_then(|index| identity_at(s, index));
    s.library_selection = index.filter(|_| s.library_selected_identity.is_some());
}

/// Typed identity at a visual position for keyboard and pointer playback.
pub fn identity_at(s: &LoadedState, visual: usize) -> Option<SourceIdentity> {
    entry_identity(&s.library_entries, visual, &s.tracks, &s.cloud.tracks)
}

fn entry_identity(
    entries: &[LibraryEntry],
    visual: usize,
    tracks: &[crate::db::TrackWithMetadata],
    cloud_tracks: &[CloudTrack],
) -> Option<SourceIdentity> {
    match *entries.get(visual)? {
        LibraryEntry::Local(index) => Some(SourceIdentity::Local {
            track_id: tracks.get(index)?.id,
        }),
        LibraryEntry::Cloud(index) => Some(SourceIdentity::OneDrive(
            cloud_tracks.get(index)?.identity.clone(),
        )),
    }
}

fn selection_index(
    entries: &[LibraryEntry],
    identity: &SourceIdentity,
    tracks: &[crate::db::TrackWithMetadata],
    cloud_tracks: &[CloudTrack],
) -> Option<usize> {
    (0..entries.len()).find(|&index| {
        entry_identity(entries, index, tracks, cloud_tracks).as_ref() == Some(identity)
    })
}

/// Guard whole-library or selected local-only actions before any filesystem work.
pub fn local_operation_allowed(s: &LoadedState, whole_library: bool) -> bool {
    local_scope_allowed(
        s.cloud.local_only,
        !s.cloud.tracks.is_empty(),
        s.library_selected_identity.as_ref(),
        whole_library,
    )
}

fn local_scope_allowed(
    local_only: bool,
    has_cloud: bool,
    selected: Option<&SourceIdentity>,
    whole_library: bool,
) -> bool {
    if whole_library {
        local_only || !has_cloud
    } else {
        !matches!(selected, Some(SourceIdentity::OneDrive(_)))
    }
}

fn compare_optional<T: Ord>(a: Option<T>, b: Option<T>, ascending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(a), Some(b)) => {
            if ascending {
                a.cmp(&b)
            } else {
                b.cmp(&a)
            }
        }
    }
}

fn operation_error(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<onedrive::AuthError>() {
            return match error {
                    onedrive::AuthError::Cancelled => "OneDrive sign-in cancelled. Saved catalog retained.",
                    onedrive::AuthError::Expired => "OneDrive sign-in expired. Sign in again; saved catalog retained.",
                    onedrive::AuthError::Declined => "Microsoft sign-in was declined or credentials expired. Sign in again and confirm Files.Read permission.",
                    onedrive::AuthError::InvalidInput(_) => "Music Minder's Microsoft app configuration is invalid. Its publisher must check the client ID and desktop redirect; your personal OneDrive account does not need enterprise setup.",
                    _ => "OneDrive authentication is unavailable. Check your connection and sign in again; saved catalog retained.",
                }.into();
        }
        if let Some(error) = cause.downcast_ref::<onedrive::GraphError>() {
            return match error {
                    onedrive::GraphError::Unauthorized | onedrive::GraphError::HttpStatus(401 | 403) => "OneDrive authentication is required. Sign in again and confirm Files.Read permission.",
                    onedrive::GraphError::Offline => "OneDrive is offline or temporarily unavailable. Retry when connected; saved catalog retained.",
                    onedrive::GraphError::Cancelled => "OneDrive operation cancelled. Saved catalog retained.",
                    onedrive::GraphError::Authentication(_) => continue,
                    _ => "OneDrive could not complete the request. Check your connection and folder selection, then retry; saved catalog retained.",
                }.into();
        }
    }
    "OneDrive operation failed. Check connection, permissions and folder selection, then retry; saved catalog retained.".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_and_stale_operations_cannot_commit() {
        let mut state = CloudState::new(&Default::default());
        let (old, token) = state.begin("sign-in");
        let (new, _) = state.begin("sync");
        assert!(token.is_cancelled());
        assert!(!state.accepts(old));
        assert!(state.accepts(new));
        state.cancellation.cancel();
        assert!(!state.accepts(new));
        state.busy = false;
        assert!(!state.accepts(new));
    }

    fn snapshot(account: &str) -> Snapshot {
        Snapshot {
            service: None,
            source: Some(OneDriveSource {
                account_namespace: account.into(),
                drive_id: "drive".into(),
            }),
            sources: Vec::new(),
            tracks: Vec::new(),
            selected: vec!["folder".into()],
            folders: Vec::new(),
            status: "offline".into(),
        }
    }

    #[test]
    fn stale_account_success_and_current_error_preserve_the_catalog() {
        let mut state = CloudState::new(&Default::default());
        assert!(state.complete(0, Ok(snapshot("original"))));
        let (old, _) = state.begin("sign-in");
        let (current, _) = state.begin("sync");
        assert!(!state.complete(old, Ok(snapshot("wrong-account"))));
        assert_eq!(state.source.as_ref().unwrap().account_namespace, "original");
        assert!(state.complete(current, Err("network unavailable".into())));
        assert!(!state.busy);
        assert_eq!(state.selected, vec!["folder"]);
        assert_eq!(state.status, "network unavailable");
        let (cancelled, _) = state.begin("sign-in");
        state.cancellation.cancel();
        assert!(!state.complete(cancelled, Ok(snapshot("cancelled-account"))));
        assert_eq!(state.source.as_ref().unwrap().account_namespace, "original");
    }

    #[test]
    fn local_only_operations_reject_cloud_and_mixed_scopes() {
        let local = SourceIdentity::Local { track_id: 7 };
        let cloud = SourceIdentity::OneDrive(catalog::OneDriveIdentity {
            source: OneDriveSource {
                account_namespace: "account".into(),
                drive_id: "drive".into(),
            },
            item_id: "7".into(),
        });
        assert!(local_scope_allowed(false, true, Some(&local), false));
        assert!(!local_scope_allowed(false, true, Some(&cloud), false));
        assert!(!local_scope_allowed(false, true, None, true));
        assert!(local_scope_allowed(true, true, None, true));
        assert!(local_scope_allowed(false, false, None, true));
        let mut state = CloudState::new(&Default::default());
        let old = state.play_epoch;
        state.play_pending = true;
        state.supersede_preparation();
        assert_ne!(old, state.play_epoch);
        assert!(!state.play_pending);
        assert!(!state.account_cancellation.is_cancelled());
    }

    #[test]
    fn missing_cloud_metadata_sorts_last_in_both_directions() {
        for ascending in [true, false] {
            assert_eq!(
                compare_optional(None, Some(2026), ascending),
                std::cmp::Ordering::Greater
            );
            assert_eq!(
                compare_optional(Some(2026), None, ascending),
                std::cmp::Ordering::Less
            );
        }
        assert_eq!(
            compare_optional(Some("a"), Some("b"), true),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_optional(Some("a"), Some("b"), false),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn enrichment_uses_displayed_metadata_order_and_excludes_cloud_rows() {
        use super::super::state::SortColumn;
        let tracks: Vec<_> = (0..52)
            .map(|index| crate::db::TrackWithMetadata {
                id: index,
                title: format!("Track {index}"),
                path: format!("{index}.flac"),
                duration: (index != 0).then_some(index),
                track_number: None,
                artist_name: String::new(),
                album_name: String::new(),
                year: (index != 0).then_some(2000 + index),
                quality_score: None,
                quality_flags: None,
            })
            .collect();
        for sort_column in [SortColumn::Year, SortColumn::Duration] {
            let entries = build_library_entries(LibraryOrdering {
                tracks: &tracks,
                cloud_tracks: &[],
                query: "",
                local_only: false,
                sort_column,
                ascending: true,
                format: None,
                lossless: None,
            });
            let indices = local_library_indices(&entries);
            assert_eq!(&indices[..50], &(1..=50).collect::<Vec<_>>());
            assert_eq!(indices.last(), Some(&0));
        }
        assert_eq!(
            local_library_indices(&[
                LibraryEntry::Cloud(0),
                LibraryEntry::Local(3),
                LibraryEntry::Local(1),
            ]),
            vec![3, 1]
        );
        assert!(local_library_indices(&[]).is_empty());
        assert!(local_library_indices(&[LibraryEntry::Cloud(0)]).is_empty());
    }

    #[test]
    fn gui_errors_are_actionable_without_echoing_provider_details() {
        let sensitive = "access-token signed-download-url";
        let error = anyhow::anyhow!(onedrive::AuthError::Operation(sensitive.into()));
        assert!(!operation_error(&error).contains(sensitive));
        assert!(operation_error(&error).contains("sign in again"));
        let error = anyhow::anyhow!(onedrive::GraphError::Offline);
        assert!(operation_error(&error).contains("Retry when connected"));
        let error = anyhow::anyhow!(onedrive::AuthError::Expired);
        assert!(operation_error(&error).contains("Sign in again"));
        let error = anyhow::anyhow!(onedrive::AuthError::InvalidInput(sensitive));
        assert!(operation_error(&error).contains("publisher"));
        assert!(!operation_error(&error).contains(sensitive));
    }

    #[test]
    fn combined_library_search_sort_and_selection_keep_source_namespaces() {
        use super::super::state::SortColumn;
        let tracks = [crate::db::TrackWithMetadata {
            id: 7,
            title: "Zebra".into(),
            path: r"C:\Music\Library.flac".into(),
            duration: Some(60),
            track_number: None,
            artist_name: "Local artist".into(),
            album_name: "Local album".into(),
            year: Some(2026),
            quality_score: None,
            quality_flags: None,
        }];
        let cloud_tracks = [CloudTrack {
            identity: catalog::OneDriveIdentity {
                source: OneDriveSource {
                    account_namespace: "account".into(),
                    drive_id: "drive".into(),
                },
                item_id: "7".into(),
            },
            title: Some("Alpha.m4a".into()),
            display_path: Some(catalog::RemoteDisplayPath(r"Remote\Music\Alpha.m4a".into())),
            size_bytes: Some(100),
            state: catalog::CloudItemState::Available,
            c_tag: Some("version".into()),
        }];
        let build = |query, ascending, local_only, format, sort_column| {
            build_library_entries(LibraryOrdering {
                tracks: &tracks,
                cloud_tracks: &cloud_tracks,
                query,
                ascending,
                local_only,
                format,
                sort_column,
                lossless: None,
            })
        };
        let ascending = build("", true, false, None, SortColumn::Title);
        for query in ["LOCAL ARTIST", "local album", "library.flac"] {
            assert_eq!(
                build(query, true, false, None, SortColumn::Title),
                vec![LibraryEntry::Local(0)]
            );
        }
        assert_eq!(
            ascending,
            vec![LibraryEntry::Cloud(0), LibraryEntry::Local(0)]
        );
        let selected = entry_identity(&ascending, 0, &tracks, &cloud_tracks).unwrap();
        let descending = build("", false, false, None, SortColumn::Title);
        let preserved = selection_index(&descending, &selected, &tracks, &cloud_tracks);
        assert_eq!(preserved, Some(1));
        assert_ne!(selected, SourceIdentity::Local { track_id: 7 });
        assert_eq!(
            build("remote", true, false, None, SortColumn::Title),
            vec![LibraryEntry::Cloud(0)]
        );
        assert_eq!(
            build("REMOTE", true, false, None, SortColumn::Title),
            vec![LibraryEntry::Cloud(0)]
        );
        assert_eq!(
            build("library", true, false, None, SortColumn::Title),
            vec![LibraryEntry::Local(0)]
        );
        assert_eq!(
            build("LIBRARY", true, false, None, SortColumn::Title),
            vec![LibraryEntry::Local(0)]
        );
        assert!(build("missing", true, false, None, SortColumn::Title).is_empty());
        assert_eq!(
            selection_index(
                &build("missing", true, false, None, SortColumn::Title),
                &selected,
                &tracks,
                &cloud_tracks
            ),
            None
        );
        assert_eq!(
            selection_index(
                &build("remote", true, false, None, SortColumn::Title),
                &selected,
                &tracks,
                &cloud_tracks
            ),
            Some(0)
        );
        let mut refreshed = cloud_tracks.clone();
        refreshed[0].title = Some("Renamed.m4a".into());
        assert_eq!(
            selection_index(&[LibraryEntry::Cloud(0)], &selected, &tracks, &refreshed),
            Some(0)
        );
        refreshed[0].identity.item_id = "replacement".into();
        assert_eq!(
            selection_index(&[LibraryEntry::Cloud(0)], &selected, &tracks, &refreshed),
            None
        );
        assert_eq!(
            build("", true, false, Some("AAC"), SortColumn::Title),
            vec![LibraryEntry::Cloud(0)]
        );
        assert_eq!(
            build("", true, true, None, SortColumn::Title),
            vec![LibraryEntry::Local(0)]
        );
        for ascending in [true, false] {
            assert_eq!(
                build("", ascending, false, None, SortColumn::Year),
                vec![LibraryEntry::Local(0), LibraryEntry::Cloud(0)]
            );
        }
    }

    #[test]
    fn account_change_cancels_pending_starts_and_old_session_queue_factories() {
        use symphonium::player::SourceFactory;
        let mut state = CloudState::new(&Default::default());
        let account_token = state.account_cancellation.clone();
        let preparation_token = state.play_cancellation.clone();
        let pending_epoch = state.play_epoch;
        state.play_pending = true;
        let track = CloudTrack {
            identity: catalog::OneDriveIdentity {
                source: OneDriveSource {
                    account_namespace: "old-account".into(),
                    drive_id: "drive".into(),
                },
                item_id: "item".into(),
            },
            title: Some("track.wav".into()),
            display_path: None,
            size_bytes: Some(100),
            state: catalog::CloudItemState::Available,
            c_tag: Some("version".into()),
        };
        let directory = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(
            CacheConfig::new(directory.path().to_owned()),
            DiskCache::now(),
        )
        .unwrap();
        let factory =
            Arc::new(CloudSourceFactory::new(&track, cache, None, account_token.clone()).unwrap());
        state.factories.push(factory.clone());
        let mut queue = crate::player::PlayQueue::new();
        queue.add(crate::player::QueueItem::from_path(
            std::path::PathBuf::from("local.wav"),
        ));
        queue.add(crate::player::QueueItem::from_source(
            queue_source(&track, factory.clone()),
            Default::default(),
        ));
        queue.jump_to(0);
        state.cancel_playback();
        assert!(account_token.is_cancelled());
        assert!(preparation_token.is_cancelled());
        assert_ne!(pending_epoch, state.play_epoch);
        assert!(!state.play_pending);
        assert!(!state.account_cancellation.is_cancelled());
        assert!(factory.open().is_err());
        assert_eq!(
            queue.current().unwrap().path.as_deref(),
            Some(std::path::Path::new("local.wav"))
        );
        assert!(queue.current().unwrap().source.is_none());
    }
}
