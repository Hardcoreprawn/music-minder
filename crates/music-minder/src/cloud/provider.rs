//! Application integration for read-only OneDrive library sources.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use soundstore::catalog::{self, CloudItem, CloudItemKind, CloudItemState, OneDriveSource};
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;

use onedrive::{
    AuthError, CatalogSyncResult, DeviceAuthorization, GraphClient, GraphConfig, OAuthClient,
    OAuthClientConfig, ProviderError, SessionTokenStore, TokenStore, WindowsTokenStore,
    sync_catalog,
};

/// OneDrive application configuration. Client IDs are public identifiers, not secrets.
#[derive(Clone)]
pub struct OneDriveConfig {
    /// Microsoft Entra public application client ID.
    pub client_id: String,
    /// OAuth authority; personal accounts use the `consumers` authority.
    pub authority: String,
    /// Microsoft Graph endpoint and bounded retry policy.
    pub graph: GraphConfig,
}

impl OneDriveConfig {
    /// Configure a Microsoft personal account with the production Graph endpoint.
    pub fn personal(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            authority: "https://login.microsoftonline.com/consumers".into(),
            graph: GraphConfig::default(),
        }
    }
}

/// A durable remote track reference; it is never converted into a filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CloudTrack {
    /// Account, drive, and item identity.
    pub identity: soundstore::catalog::OneDriveIdentity,
    /// Presentation-only remote path.
    pub display_path: Option<soundstore::catalog::RemoteDisplayPath>,
    /// Remote display title.
    pub title: Option<String>,
    /// Provider-reported content length, when available.
    pub size_bytes: Option<i64>,
    /// Remote availability retained from the catalog.
    pub state: CloudItemState,
    /// Authoritative content generation needed for isolated progressive caching.
    pub c_tag: Option<String>,
}

/// Non-secret summary of a locally registered OneDrive source.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CloudSourceSummary {
    /// Stable account and drive identity.
    pub source: OneDriveSource,
    /// Presentation name from the provider.
    pub display_name: String,
    /// Whether a delta cursor exists; the opaque cursor itself is never returned.
    pub has_delta_cursor: bool,
    /// Number of selected folder IDs.
    pub selected_folder_count: usize,
}

impl From<CloudItem> for CloudTrack {
    fn from(item: CloudItem) -> Self {
        Self {
            identity: item.identity,
            display_path: item.display_path,
            title: item.title,
            size_bytes: item.size_bytes,
            state: item.state,
            c_tag: item.c_tag,
        }
    }
}

/// Read-only application service shared by CLI commands and later GUI integration.
pub struct CloudService {
    pool: SqlitePool,
    oauth: Arc<OAuthClient>,
    graph: Arc<GraphClient>,
    restored_credentials: AtomicBool,
}

impl CloudService {
    /// Create a service and restore tokens from the caller-selected secure store.
    pub async fn open(
        pool: SqlitePool,
        config: OneDriveConfig,
        store: Arc<dyn TokenStore>,
    ) -> anyhow::Result<Self> {
        let oauth_config = OAuthClientConfig {
            client_id: config.client_id,
            authority: config.authority,
        };
        let oauth = Arc::new(OAuthClient::new(oauth_config, store)?);
        let restored_credentials = oauth.restore().await?;
        let graph = Arc::new(GraphClient::new(oauth.clone(), config.graph)?);
        Ok(Self {
            pool,
            oauth,
            graph,
            restored_credentials: AtomicBool::new(restored_credentials),
        })
    }

    /// Whether this process restored a protected credential payload.
    ///
    /// This does not probe Microsoft; the next Graph operation validates or
    /// refreshes the credentials and returns a sanitized actionable error.
    pub fn has_restored_credentials(&self) -> bool {
        self.restored_credentials.load(Ordering::Acquire)
    }

    /// Complete device authorization. The challenge callback is the only place
    /// user-facing code is exposed; callers must not log or serialize it.
    pub async fn login_device<F>(
        &self,
        cancellation: &CancellationToken,
        on_challenge: F,
    ) -> Result<(), AuthError>
    where
        F: FnOnce(&str, &str, Duration),
    {
        let challenge = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AuthError::Cancelled),
            result = self.oauth.request_device_code() => result?,
        };
        show_device_challenge(&challenge, on_challenge);
        self.oauth
            .poll_device_code(&challenge, cancellation)
            .await?;
        self.restored_credentials.store(true, Ordering::Release);
        Ok(())
    }

    /// Start browser-based authorization-code PKCE for a future GUI flow.
    pub async fn login_browser<F>(
        &self,
        timeout: Duration,
        cancellation: &CancellationToken,
        open_system_browser: F,
    ) -> Result<(), AuthError>
    where
        F: FnOnce(&str) -> Result<(), AuthError>,
    {
        self.oauth
            .authenticate_loopback(timeout, cancellation, open_system_browser)
            .await?;
        self.restored_credentials.store(true, Ordering::Release);
        Ok(())
    }

    /// Forget active and persisted credentials without changing the catalog.
    pub async fn logout(&self) -> Result<(), AuthError> {
        self.oauth.disconnect().await?;
        self.restored_credentials.store(false, Ordering::Release);
        Ok(())
    }

    /// List direct remote folder children; `root` means the OneDrive root.
    pub async fn browse_folders(
        &self,
        parent_id: Option<&str>,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Vec<onedrive::DriveItem>> {
        let (drive, _) = self.discover_drive(cancellation).await?;
        let parent = parent_id.unwrap_or("root");
        let items = self
            .graph
            .list_children(&drive.id, parent, cancellation)
            .await
            .context("Could not browse this OneDrive folder")?;
        Ok(items
            .into_iter()
            .filter(|item| item.kind() == onedrive::ItemKind::Folder)
            .collect())
    }

    /// Add a verified folder ID to the selection used for cloud-library listing.
    pub async fn add_selected_folder(
        &self,
        folder_id: &str,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Vec<String>> {
        let (drive, source) = self.ensure_source(cancellation).await?;
        let item = self
            .graph
            .get_item(&drive.id, folder_id, cancellation)
            .await
            .context("Could not verify the selected OneDrive folder")?;
        if item.kind() != onedrive::ItemKind::Folder {
            bail!("OneDrive selection must refer to a folder, not a file");
        }
        let mut selected = catalog::selected_folders(&self.pool, &source).await?;
        if !selected.iter().any(|id| id == folder_id) {
            selected.push(folder_id.to_owned());
            selected.sort();
            catalog::set_selected_folders(&self.pool, &source, &selected).await?;
        }
        Ok(selected)
    }

    /// Remove one folder ID from the selected scope without deleting catalog data.
    pub async fn remove_selected_folder(
        &self,
        folder_id: &str,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Vec<String>> {
        let (_, source) = self.ensure_source(cancellation).await?;
        let mut selected = catalog::selected_folders(&self.pool, &source).await?;
        selected.retain(|id| id != folder_id);
        catalog::set_selected_folders(&self.pool, &source, &selected).await?;
        Ok(selected)
    }

    /// Read the configured selected-folder IDs for the current personal drive.
    pub async fn selected_folder_ids(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Vec<String>> {
        let (_, source) = self.discover_source(cancellation).await?;
        catalog::selected_folders(&self.pool, &source)
            .await
            .context("Could not read the OneDrive folder selection")
    }

    /// Synchronize a complete Graph delta traversal and atomically commit its cursor.
    ///
    /// A folder selection is mandatory. The additive catalog retains provider
    /// ancestry metadata, while [`selected_cloud_tracks`] strictly filters which
    /// audio items are exposed to the library.
    pub async fn sync(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<CatalogSyncResult> {
        let (drive, source) = self.discover_drive(cancellation).await?;
        let selected = catalog::selected_folders(&self.pool, &source).await?;
        if selected.is_empty() {
            bail!("Select at least one OneDrive folder before syncing");
        }
        catalog::upsert_source(
            &self.pool,
            &source,
            drive.name.as_deref().unwrap_or("OneDrive"),
        )
        .await
        .context("Could not register the OneDrive source")?;
        sync_catalog(
            &self.pool,
            &self.graph,
            &source,
            drive.name.as_deref().unwrap_or("OneDrive"),
            cancellation,
        )
        .await
        .context("OneDrive sync failed; the saved catalog cursor was not advanced")
    }

    /// List only audio items inside selected folders and their current descendants.
    pub async fn selected_tracks(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<Vec<CloudTrack>> {
        let (_, source) = self.discover_source(cancellation).await?;
        let selected = catalog::selected_folders(&self.pool, &source).await?;
        let all_items = catalog::list_items(&self.pool, &source).await?;
        let tracks = catalog::list_cloud_tracks(&self.pool, &source).await?;
        Ok(selected_cloud_tracks(&tracks, &all_items, &selected)
            .into_iter()
            .cloned()
            .map(CloudTrack::from)
            .collect())
    }

    /// Read selected tracks for a source already registered in the local catalog.
    ///
    /// This is useful for offline browsing and does not contact Microsoft.
    pub async fn selected_tracks_offline(
        &self,
        source: &OneDriveSource,
    ) -> anyhow::Result<Vec<CloudTrack>> {
        list_selected_tracks(&self.pool, source).await
    }

    /// Access the Graph client for the separately-scoped progressive playback seam.
    pub fn graph_client(&self) -> Arc<GraphClient> {
        self.graph.clone()
    }

    /// Verify the currently authorized personal drive's stable account identity.
    pub async fn connected_source(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<OneDriveSource> {
        let (_, source) = self.ensure_source(cancellation).await?;
        Ok(source)
    }

    /// Read the source and selected IDs without performing network requests.
    pub async fn stored_sources(&self) -> anyhow::Result<Vec<CloudSourceSummary>> {
        let sources = catalog::list_sources(&self.pool).await?;
        let mut output = Vec::with_capacity(sources.len());
        for source in sources {
            let selected = catalog::selected_folders(&self.pool, &source.source).await?;
            output.push(CloudSourceSummary {
                source: source.source,
                display_name: source.display_name,
                has_delta_cursor: source.delta_cursor.is_some(),
                selected_folder_count: selected.len(),
            });
        }
        Ok(output)
    }

    async fn discover_drive(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<(onedrive::Drive, OneDriveSource)> {
        let drives = self.graph.list_drives(cancellation).await.context(
            "Could not list OneDrive drives; run `cloud login` and verify Files.Read access",
        )?;
        let personal: Vec<_> = drives
            .iter()
            .filter(|drive| {
                drive
                    .drive_type
                    .as_deref()
                    .is_some_and(|kind| kind == "personal")
            })
            .cloned()
            .collect();
        let drive = match personal.as_slice() {
            [drive] => drive.clone(),
            [] if drives.len() == 1 => drives[0].clone(),
            [] => bail!("No personal OneDrive drive was found for this account"),
            _ => {
                bail!("More than one personal OneDrive drive was found; choose a drive explicitly")
            }
        };
        let source = source_for_drive(&drive);
        Ok((drive, source))
    }

    async fn discover_source(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<(onedrive::Drive, OneDriveSource)> {
        self.discover_drive(cancellation).await
    }

    async fn ensure_source(
        &self,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<(onedrive::Drive, OneDriveSource)> {
        let (drive, source) = self.discover_drive(cancellation).await?;
        catalog::upsert_source(
            &self.pool,
            &source,
            drive.name.as_deref().unwrap_or("OneDrive"),
        )
        .await
        .context("Could not register the OneDrive source")?;
        Ok((drive, source))
    }
}

fn show_device_challenge<F>(challenge: &DeviceAuthorization, callback: F)
where
    F: FnOnce(&str, &str, Duration),
{
    callback(
        &challenge.verification_uri,
        &challenge.user_code,
        challenge.expires_in(),
    );
}

/// Select visible cloud audio using current item-parent ancestry, never path prefixes.
///
/// Tombstoned ancestors, moved-out tracks, and tracks outside all selected
/// folders are excluded. Offline metadata remains visible for browsing.
pub fn selected_cloud_tracks<'a>(
    tracks: &'a [CloudItem],
    all_items: &[CloudItem],
    selected_folder_ids: &[String],
) -> Vec<&'a CloudItem> {
    let active_folders: HashSet<&str> = all_items
        .iter()
        .filter(|item| item.kind == CloudItemKind::Folder && item.state != CloudItemState::Deleted)
        .map(|item| item.identity.item_id.as_str())
        .collect();
    let selected: HashSet<&str> = selected_folder_ids
        .iter()
        .map(String::as_str)
        .filter(|folder_id| active_folders.contains(folder_id))
        .collect();
    let by_id: HashMap<&str, &CloudItem> = all_items
        .iter()
        .map(|item| (item.identity.item_id.as_str(), item))
        .collect();
    tracks
        .iter()
        .filter(|track| {
            track.kind == CloudItemKind::Track
                && track.state != CloudItemState::Deleted
                && belongs_to_selection(track, &by_id, &selected)
        })
        .collect()
}

/// Read selected cloud tracks directly from a local catalog without networking.
pub async fn list_selected_tracks(
    pool: &SqlitePool,
    source: &OneDriveSource,
) -> anyhow::Result<Vec<CloudTrack>> {
    let selected = catalog::selected_folders(pool, source).await?;
    let all_items = catalog::list_items(pool, source).await?;
    let tracks = catalog::list_cloud_tracks(pool, source).await?;
    Ok(selected_cloud_tracks(&tracks, &all_items, &selected)
        .into_iter()
        .cloned()
        .map(CloudTrack::from)
        .collect())
}

fn belongs_to_selection(
    track: &CloudItem,
    by_id: &HashMap<&str, &CloudItem>,
    selected: &HashSet<&str>,
) -> bool {
    let mut parent_id = track.parent_item_id.as_deref();
    let mut visited = HashSet::new();
    while let Some(id) = parent_id {
        if !visited.insert(id) {
            return false;
        }
        let Some(parent) = by_id.get(id) else {
            return false;
        };
        if parent.state == CloudItemState::Deleted || parent.kind != CloudItemKind::Folder {
            return false;
        }
        if selected.contains(id) {
            return true;
        }
        parent_id = parent.parent_item_id.as_deref();
    }
    false
}

/// Choose the explicit Windows DPAPI store, or a visibly opted-in memory-only store.
pub fn platform_token_store(session_only: bool) -> Result<Arc<dyn TokenStore>, ProviderError> {
    if session_only {
        return Ok(Arc::new(SessionTokenStore::default()));
    }
    #[cfg(windows)]
    {
        Ok(Arc::new(WindowsTokenStore::new()?))
    }
    #[cfg(not(windows))]
    {
        let _ = WindowsTokenStore::new()?;
        unreachable!("unsupported platform returned an error")
    }
}

/// Construct the personal-account source identity without retaining account credentials.
pub fn source_for_drive(drive: &onedrive::Drive) -> OneDriveSource {
    OneDriveSource {
        account_namespace: format!("personal:{}", drive.id),
        drive_id: drive.id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn item(
        id: &str,
        parent: Option<&str>,
        kind: CloudItemKind,
        state: CloudItemState,
    ) -> CloudItem {
        CloudItem {
            identity: soundstore::catalog::OneDriveIdentity {
                source: OneDriveSource {
                    account_namespace: "personal:drive".into(),
                    drive_id: "drive".into(),
                },
                item_id: id.into(),
            },
            parent_item_id: parent.map(str::to_owned),
            display_path: None,
            title: Some(format!("{id}.mp3")),
            kind,
            c_tag: None,
            e_tag: None,
            size_bytes: None,
            state,
        }
    }

    #[test]
    fn selected_tracks_follow_folder_ids_not_remote_path_prefixes() {
        let items = vec![
            item(
                "selected",
                None,
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "nested",
                Some("selected"),
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "outside",
                None,
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "inside-song",
                Some("nested"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
            item(
                "outside-song",
                Some("outside"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
            item(
                "orphan-song",
                Some("missing"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
        ];
        let selected = vec!["selected".into()];
        let tracks = selected_cloud_tracks(&items[3..], &items, &selected);
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.identity.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["inside-song"]
        );
    }

    #[test]
    fn deleted_ancestors_and_moved_out_tracks_leave_selected_scope() {
        let items = vec![
            item(
                "selected",
                None,
                CloudItemKind::Folder,
                CloudItemState::Deleted,
            ),
            item(
                "nested",
                Some("selected"),
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "song",
                Some("nested"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
            item(
                "moved",
                Some("outside"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
        ];
        let selected = vec!["selected".into()];
        assert!(selected_cloud_tracks(&items[2..], &items, &selected).is_empty());
    }

    #[test]
    fn cycles_and_deleted_tracks_are_not_returned() {
        let items = vec![
            item(
                "root",
                None,
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "a",
                Some("b"),
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "b",
                Some("a"),
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "cycle-song",
                Some("a"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
            item(
                "deleted-song",
                Some("root"),
                CloudItemKind::Track,
                CloudItemState::Deleted,
            ),
        ];
        let selected = vec!["root".into()];
        assert!(selected_cloud_tracks(&items[3..], &items, &selected).is_empty());
    }

    #[test]
    fn a_track_move_changes_membership_by_parent_identity() {
        let mut items = vec![
            item(
                "selected",
                None,
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "outside",
                None,
                CloudItemKind::Folder,
                CloudItemState::Available,
            ),
            item(
                "song",
                Some("outside"),
                CloudItemKind::Track,
                CloudItemState::Available,
            ),
        ];
        let selected = vec!["selected".into()];
        assert!(selected_cloud_tracks(&items[2..], &items, &selected).is_empty());
        items[2].parent_item_id = Some("selected".into());
        assert_eq!(
            selected_cloud_tracks(&items[2..], &items, &selected)
                .first()
                .map(|track| track.identity.item_id.as_str()),
            Some("song")
        );
    }

    #[tokio::test]
    async fn device_login_cancels_a_stalled_initial_challenge() {
        let server = MockServer::start().await;
        let requested = Arc::new(tokio::sync::Notify::new());
        let notify_request = requested.clone();
        Mock::given(method("POST"))
            .and(path("/consumers/oauth2/v2.0/devicecode"))
            .respond_with(move |_: &wiremock::Request| {
                notify_request.notify_one();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(3))
            })
            .expect(1)
            .mount(&server)
            .await;
        let pool = soundstore::db::init_db("sqlite::memory:").await.unwrap();
        let store = Arc::new(SessionTokenStore::default());
        let service = CloudService::open(
            pool,
            OneDriveConfig {
                client_id: "mock-client".into(),
                authority: format!("{}/consumers", server.uri()),
                graph: GraphConfig::default(),
            },
            store.clone(),
        )
        .await
        .unwrap();
        let cancellation = CancellationToken::new();
        let cancel_request = cancellation.clone();
        let cancel_task = tokio::spawn(async move {
            requested.notified().await;
            cancel_request.cancel();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            service.login_device(&cancellation, |_, _, _| panic!("no challenge available")),
        )
        .await
        .expect("initial device request must respond to cancellation");
        assert!(matches!(result, Err(AuthError::Cancelled)));
        cancel_task.await.unwrap();
        assert!(!service.has_restored_credentials());
        assert!(store.load().unwrap().is_none());
    }

    #[tokio::test]
    async fn mocked_device_oauth_graph_and_delta_sync_keep_tracks_in_selected_scope() {
        let oauth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/consumers/oauth2/v2.0/devicecode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "opaque-device-challenge",
                "user_code": "MOCK-CODE",
                "verification_uri": "https://microsoft.com/devicelogin",
                "expires_in": 30,
                "interval": 1
            })))
            .mount(&oauth_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/consumers/oauth2/v2.0/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "mock-access-token",
                "refresh_token": "mock-refresh-token",
                "expires_in": 3600
            })))
            .mount(&oauth_server)
            .await;

        let graph_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1.0/me/drives"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [{
                    "id": "drive-id",
                    "name": "Personal OneDrive",
                    "driveType": "personal"
                }]
            })))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/children"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [
                    {"id":"selected-folder","name":"Music","folder":{"childCount":1}},
                    {"id":"root-file","name":"root.mp3","file":{"mimeType":"audio/mpeg"}}
                ]
            })))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/items/selected-folder"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"selected-folder",
                "name":"Music",
                "folder":{"childCount":1}
            })))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/items/root-file"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"root-file",
                "name":"root.mp3",
                "file":{"mimeType":"audio/mpeg"}
            })))
            .mount(&graph_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1.0/drives/drive-id/root/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [
                    {
                        "id":"selected-folder",
                        "name":"Music",
                        "folder":{"childCount":1},
                        "parentReference":{"id":"root","driveId":"drive-id","path":"/drive/root:"}
                    },
                    {
                        "id":"nested-folder",
                        "name":"Live",
                        "folder":{"childCount":1},
                        "parentReference":{"id":"selected-folder","driveId":"drive-id","path":"/drive/root:/Music"}
                    },
                    {
                        "id":"selected-song",
                        "name":"selected.mp3",
                        "file":{"mimeType":"audio/mpeg"},
                        "parentReference":{"id":"nested-folder","driveId":"drive-id","path":"/drive/root:/Music/Live"}
                    },
                    {
                        "id":"outside-folder",
                        "name":"Other",
                        "folder":{"childCount":1},
                        "parentReference":{"id":"root","driveId":"drive-id","path":"/drive/root:"}
                    },
                    {
                        "id":"outside-song",
                        "name":"outside.mp3",
                        "file":{"mimeType":"audio/mpeg"},
                        "parentReference":{"id":"outside-folder","driveId":"drive-id","path":"/drive/root:/Other"}
                    }
                ],
                "@odata.deltaLink": format!("{}/v1.0/drives/drive-id/root/delta?$deltatoken=opaque", graph_server.uri())
            })))
            .mount(&graph_server)
            .await;

        let pool = soundstore::db::init_db("sqlite::memory:").await.unwrap();
        let store = Arc::new(SessionTokenStore::default());
        let service = CloudService::open(
            pool,
            OneDriveConfig {
                client_id: "mock-public-client".into(),
                authority: format!("{}/consumers", oauth_server.uri()),
                graph: GraphConfig {
                    base_url: format!("{}/v1.0", graph_server.uri()),
                    max_retries: 1,
                    max_retry_after: Duration::from_secs(1),
                },
            },
            store.clone(),
        )
        .await
        .unwrap();

        let mut shown_code = None;
        service
            .login_device(&CancellationToken::new(), |_, code, _| {
                shown_code = Some(code.to_owned());
            })
            .await
            .unwrap();
        assert_eq!(shown_code.as_deref(), Some("MOCK-CODE"));
        assert!(service.has_restored_credentials());
        assert!(store.load().unwrap().is_some());

        let folders = service
            .browse_folders(None, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "selected-folder");
        let selection_error = service
            .add_selected_folder("root-file", &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            selection_error
                .to_string()
                .contains("selection must refer to a folder")
        );

        service
            .add_selected_folder("selected-folder", &CancellationToken::new())
            .await
            .unwrap();
        let sync = service.sync(&CancellationToken::new()).await.unwrap();
        assert_eq!(sync.traversed_items, 5);
        assert!(!sync.final_cursor.is_empty());
        let source_summary = service.stored_sources().await.unwrap();
        assert_eq!(source_summary.len(), 1);
        assert!(source_summary[0].has_delta_cursor);
        assert_eq!(source_summary[0].selected_folder_count, 1);

        let tracks = service
            .selected_tracks_offline(&source_for_drive(&onedrive::Drive {
                id: "drive-id".into(),
                name: Some("Personal OneDrive".into()),
                drive_type: Some("personal".into()),
            }))
            .await
            .unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].identity.item_id, "selected-song");
        assert_eq!(
            tracks[0].display_path.as_ref().map(|path| path.0.as_str()),
            Some("Music/Live/selected.mp3")
        );
    }
}
