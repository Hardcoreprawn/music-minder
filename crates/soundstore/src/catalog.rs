//! Additive OneDrive catalog, independent of local [`crate::Track`] records.
//!
//! Register sources and selected folders, then submit already-reconciled delta
//! pages with [`apply_delta_page`]. This module performs no HTTP, authentication,
//! cache management, or filesystem operations. Missing items in a page are never
//! interpreted as deletions. Callers must supply explicit remote tombstones.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

/// Stable library identity; local IDs continue to refer to the `tracks` table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceIdentity {
    /// Existing local track database ID, not a cloud display path.
    Local { track_id: i64 },
    /// Account/drive/item identity, unchanged by remote moves and renames.
    OneDrive(OneDriveIdentity),
}

/// Filesystem locator for a local track, kept separate from remote display paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSource {
    /// Existing `tracks.id`.
    pub track_id: i64,
    /// Existing `tracks.path`, without normalization or reinterpretation.
    pub locator: PathBuf,
}

impl From<&crate::Track> for LocalSource {
    fn from(track: &crate::Track) -> Self {
        Self {
            track_id: track.id,
            locator: PathBuf::from(&track.path),
        }
    }
}

/// Application-owned account namespace plus provider drive ID.
///
/// The namespace must be stable across authentication refreshes and distinct
/// across accounts. Tokens and account display names are not suitable IDs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, FromRow)]
pub struct OneDriveSource {
    /// Stable account namespace; never a credential.
    pub account_namespace: String,
    /// Opaque provider drive ID.
    pub drive_id: String,
}

/// Stable remote identity, scoped to an account and drive.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, FromRow)]
pub struct OneDriveIdentity {
    /// Owning account and drive.
    #[sqlx(flatten)]
    pub source: OneDriveSource,
    /// Opaque provider item ID.
    pub item_id: String,
}

/// Presentation-only remote path; deliberately not a filesystem `Path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(transparent)]
#[sqlx(transparent)]
pub struct RemoteDisplayPath(pub String);

/// Catalog item type; folders retain parent membership for later traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum CloudItemKind {
    /// An audio item selected by the indexing layer.
    Track,
    /// A remote folder, including ancestors needed to determine membership.
    Folder,
    /// A tombstone whose prior item metadata is not known.
    Unknown,
}

/// Remote availability, unrelated to whether a local cache exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum CloudItemState {
    /// Remote item last observed successfully.
    Available,
    /// Temporarily inaccessible; retained for offline browsing.
    Offline,
    /// Explicit provider deletion; retained as a tombstone.
    Deleted,
}

/// Cloud catalog record; never inserted into the local `tracks` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct CloudItem {
    /// Durable identity, independent of all presentation metadata.
    #[sqlx(flatten)]
    pub identity: OneDriveIdentity,
    /// Parent folder ID in the same drive; may not yet be indexed.
    pub parent_item_id: Option<String>,
    /// Presentation path only; may be unknown for tombstones.
    pub display_path: Option<RemoteDisplayPath>,
    /// Display title supplied by the indexer.
    pub title: Option<String>,
    /// Audio item, folder, or unknown tombstone.
    pub kind: CloudItemKind,
    /// Opaque content generation (`cTag`); never infer content from a rename.
    pub c_tag: Option<String>,
    /// Opaque metadata generation (`eTag`).
    pub e_tag: Option<String>,
    /// Provider-reported size in bytes; nonnegative when known.
    pub size_bytes: Option<i64>,
    /// Offline items remain queryable; deleted items are hidden from track lists.
    pub state: CloudItemState,
}

/// Persisted source configuration and resume point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct CloudSource {
    /// Stable account and drive identity.
    #[sqlx(flatten)]
    pub source: OneDriveSource,
    /// Presentation name; updating it does not reset the cursor.
    pub display_name: String,
    /// Opaque next-page or final delta cursor, committed with the corresponding page.
    pub delta_cursor: Option<String>,
}

/// Reconciled change. Order is significant: duplicate item IDs use the last change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudChange {
    /// Complete catalog snapshot; callers merge partial provider updates first.
    Upsert(CloudItem),
    /// Explicit provider tombstone, not absence, timeout, or authentication failure.
    Delete(OneDriveIdentity),
}

/// Catalog validation, optimistic cursor conflict, cancellation, or database failure.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// SQLite query or transaction failure.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// Invalid IDs, cursor, size, or mixed source page.
    #[error("invalid cloud catalog input: {0}")]
    InvalidInput(&'static str),
    /// Source must be registered before indexing.
    #[error("cloud source is not registered")]
    SourceNotFound,
    /// Another page already advanced the source cursor; refetch before retrying.
    #[error("cloud delta cursor changed")]
    CursorConflict,
    /// The caller cancelled before the transaction began committing.
    #[error("cloud catalog update cancelled")]
    Cancelled,
}

fn validate_source(source: &OneDriveSource) -> Result<(), CatalogError> {
    if source.account_namespace.is_empty() || source.drive_id.is_empty() {
        return Err(CatalogError::InvalidInput("empty account or drive ID"));
    }
    Ok(())
}

/// Register or rename a source without modifying its existing delta cursor.
pub async fn upsert_source(
    pool: &SqlitePool,
    source: &OneDriveSource,
    display_name: &str,
) -> Result<(), CatalogError> {
    validate_source(source)?;
    sqlx::query(
        "INSERT INTO onedrive_sources (account_namespace, drive_id, display_name)
         VALUES (?, ?, ?) ON CONFLICT(account_namespace, drive_id)
         DO UPDATE SET display_name = excluded.display_name",
    )
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .bind(display_name)
    .execute(pool)
    .await?;
    Ok(())
}

/// List configured sources, including account/drive-scoped durable cursors.
pub async fn list_sources(pool: &SqlitePool) -> Result<Vec<CloudSource>, CatalogError> {
    Ok(sqlx::query_as(
        "SELECT account_namespace, drive_id, display_name, delta_cursor
         FROM onedrive_sources ORDER BY account_namespace, drive_id",
    )
    .fetch_all(pool)
    .await?)
}

/// Atomically replace a source's selected folder IDs; does not delete catalog items.
///
/// Selection changes do not reset the drive-wide delta cursor. The integration
/// layer decides when a newly selected subtree requires an initial enumeration.
pub async fn set_selected_folders(
    pool: &SqlitePool,
    source: &OneDriveSource,
    folder_ids: &[String],
) -> Result<(), CatalogError> {
    validate_source(source)?;
    if folder_ids.iter().any(String::is_empty) {
        return Err(CatalogError::InvalidInput("empty selected folder ID"));
    }
    let mut tx = pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM onedrive_sources
         WHERE account_namespace = ? AND drive_id = ?)",
    )
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(CatalogError::SourceNotFound);
    }
    sqlx::query(
        "DELETE FROM onedrive_selected_folders WHERE account_namespace = ? AND drive_id = ?",
    )
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .execute(&mut *tx)
    .await?;
    for folder_id in folder_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO onedrive_selected_folders
             (account_namespace, drive_id, folder_id) VALUES (?, ?, ?)",
        )
        .bind(&source.account_namespace)
        .bind(&source.drive_id)
        .bind(folder_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// List selected folder IDs in stable order.
pub async fn selected_folders(
    pool: &SqlitePool,
    source: &OneDriveSource,
) -> Result<Vec<String>, CatalogError> {
    Ok(sqlx::query_scalar(
        "SELECT folder_id FROM onedrive_selected_folders
         WHERE account_namespace = ? AND drive_id = ? ORDER BY folder_id",
    )
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .fetch_all(pool)
    .await?)
}

const ITEM_COLUMNS: &str = "account_namespace, drive_id, item_id, parent_item_id,
    display_path, title, kind, c_tag, e_tag, size_bytes, state";

/// Get an item by durable identity, including a retained tombstone if present.
pub async fn get_item(
    pool: &SqlitePool,
    identity: &OneDriveIdentity,
) -> Result<Option<CloudItem>, CatalogError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ITEM_COLUMNS} FROM onedrive_items
         WHERE account_namespace = ? AND drive_id = ? AND item_id = ?"
    ))
    .bind(&identity.source.account_namespace)
    .bind(&identity.source.drive_id)
    .bind(&identity.item_id)
    .fetch_optional(pool)
    .await?)
}

/// List all source items, including folders and tombstones for reconciliation.
pub async fn list_items(
    pool: &SqlitePool,
    source: &OneDriveSource,
) -> Result<Vec<CloudItem>, CatalogError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ITEM_COLUMNS} FROM onedrive_items
         WHERE account_namespace = ? AND drive_id = ? ORDER BY item_id"
    ))
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .fetch_all(pool)
    .await?)
}

/// List nondeleted cloud audio records, including offline records.
///
/// This is the additive library merge seam. Selection filtering is left to the
/// integration layer using selected folder IDs and catalog parent membership.
pub async fn list_cloud_tracks(
    pool: &SqlitePool,
    source: &OneDriveSource,
) -> Result<Vec<CloudItem>, CatalogError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ITEM_COLUMNS} FROM onedrive_items
         WHERE account_namespace = ? AND drive_id = ?
         AND kind = 'track' AND state != 'deleted' ORDER BY item_id"
    ))
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .fetch_all(pool)
    .await?)
}

/// Mark nondeleted source items offline, without changing cursor or deleting anything.
///
/// Use for timeout/authentication failures. Successful snapshots restore individual
/// items to `Available`; this does not assert that any local cache exists.
pub async fn mark_source_offline(
    pool: &SqlitePool,
    source: &OneDriveSource,
) -> Result<(), CatalogError> {
    sqlx::query(
        "UPDATE onedrive_items SET state = 'offline'
         WHERE account_namespace = ? AND drive_id = ? AND state != 'deleted'",
    )
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Commit an ordered, reconciled delta page and its resume cursor atomically.
///
/// `expected_cursor` must match the persisted cursor (`None` for first sync).
/// The opaque `next_cursor` may represent an intermediate page or final delta
/// token. On any validation/query failure the whole page rolls back. Empty pages
/// advance the cursor but never delete missing items. No filesystem is touched.
pub async fn apply_delta_page(
    pool: &SqlitePool,
    source: &OneDriveSource,
    expected_cursor: Option<&str>,
    next_cursor: &str,
    changes: &[CloudChange],
) -> Result<(), CatalogError> {
    apply_delta_page_cancellable(
        pool,
        source,
        expected_cursor,
        next_cursor,
        changes,
        std::future::pending(),
    )
    .await
}

/// Atomically apply a delta page unless `cancelled` resolves before commit starts.
///
/// Cancellation interrupts waiting for a pool connection or SQLite write access
/// and explicitly rolls back all staged items and the cursor. Once commit starts
/// it is awaited without cancellation, so a committed page is reported as success.
pub async fn apply_delta_page_cancellable(
    pool: &SqlitePool,
    source: &OneDriveSource,
    expected_cursor: Option<&str>,
    next_cursor: &str,
    changes: &[CloudChange],
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<(), CatalogError> {
    validate_source(source)?;
    if next_cursor.is_empty() {
        return Err(CatalogError::InvalidInput("empty delta cursor"));
    }
    tokio::pin!(cancelled);
    let mut tx = tokio::select! {
        biased;
        _ = &mut cancelled => return Err(CatalogError::Cancelled),
        result = pool.begin() => result?,
    };
    let result = tokio::select! {
        biased;
        _ = &mut cancelled => Err(CatalogError::Cancelled),
        result = apply_delta_page_in_transaction(
            &mut tx, source, expected_cursor, next_cursor, changes,
        ) => result,
    };
    if let Err(error) = result {
        tx.rollback().await?;
        return Err(error);
    }
    tokio::select! {
        biased;
        _ = &mut cancelled => {
            tx.rollback().await?;
            return Err(CatalogError::Cancelled);
        }
        _ = std::future::ready(()) => {}
    }
    tx.commit().await?;
    tracing::debug!(
        changes = changes.len(),
        "Committed cloud catalog delta page"
    );
    Ok(())
}

async fn apply_delta_page_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    source: &OneDriveSource,
    expected_cursor: Option<&str>,
    next_cursor: &str,
    changes: &[CloudChange],
) -> Result<(), CatalogError> {
    // Acquire the write lock and compare the cursor before mutating any items.
    let updated = sqlx::query(
        "UPDATE onedrive_sources SET delta_cursor = ?
         WHERE account_namespace = ? AND drive_id = ? AND delta_cursor IS ?",
    )
    .bind(next_cursor)
    .bind(&source.account_namespace)
    .bind(&source.drive_id)
    .bind(expected_cursor)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() == 0 {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM onedrive_sources
             WHERE account_namespace = ? AND drive_id = ?)",
        )
        .bind(&source.account_namespace)
        .bind(&source.drive_id)
        .fetch_one(&mut **tx)
        .await?;
        return Err(if exists {
            CatalogError::CursorConflict
        } else {
            CatalogError::SourceNotFound
        });
    }
    for change in changes {
        let identity = match change {
            CloudChange::Upsert(item) => &item.identity,
            CloudChange::Delete(identity) => identity,
        };
        if &identity.source != source || identity.item_id.is_empty() {
            return Err(CatalogError::InvalidInput("mixed source or empty item ID"));
        }
        match change {
            CloudChange::Upsert(item) => {
                if item.size_bytes.is_some_and(|size| size < 0) {
                    return Err(CatalogError::InvalidInput("negative item size"));
                }
                sqlx::query(
                    "INSERT INTO onedrive_items
                     (account_namespace, drive_id, item_id, parent_item_id, display_path,
                      title, kind, c_tag, e_tag, size_bytes, state)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT(account_namespace, drive_id, item_id) DO UPDATE SET
                     parent_item_id = excluded.parent_item_id,
                     display_path = excluded.display_path, title = excluded.title,
                     kind = excluded.kind, c_tag = excluded.c_tag, e_tag = excluded.e_tag,
                     size_bytes = excluded.size_bytes, state = excluded.state",
                )
                .bind(&source.account_namespace)
                .bind(&source.drive_id)
                .bind(&identity.item_id)
                .bind(&item.parent_item_id)
                .bind(&item.display_path)
                .bind(&item.title)
                .bind(item.kind)
                .bind(&item.c_tag)
                .bind(&item.e_tag)
                .bind(item.size_bytes)
                .bind(item.state)
                .execute(&mut **tx)
                .await?;
            }
            CloudChange::Delete(_) => {
                sqlx::query(
                    "INSERT INTO onedrive_items
                     (account_namespace, drive_id, item_id, kind, state)
                     VALUES (?, ?, ?, 'unknown', 'deleted')
                     ON CONFLICT(account_namespace, drive_id, item_id)
                     DO UPDATE SET state = 'deleted'",
                )
                .bind(&source.account_namespace)
                .bind(&source.drive_id)
                .bind(&identity.item_id)
                .execute(&mut **tx)
                .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
