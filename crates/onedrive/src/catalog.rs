use std::collections::{HashMap, HashSet};

use soundstore::catalog::{
    self, CloudChange, CloudItem, CloudItemKind, CloudItemState, OneDriveIdentity, OneDriveSource,
    RemoteDisplayPath,
};
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;

use crate::{
    CatalogSyncError, GraphError,
    graph::{DriveItem, GraphClient, ItemKind},
};

/// Outcome of an all-pages-staged, single-transaction source sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSyncResult {
    /// Number of provider items returned across the traversal.
    pub traversed_items: usize,
    /// Number of deduplicated catalog changes committed.
    pub applied_changes: usize,
    /// Whether an expired cursor required a fresh root delta traversal.
    pub cursor_reset: bool,
    /// Opaque final delta link, committed with the catalog changes.
    pub final_cursor: String,
}

/// Synchronize a drive delta traversal into the additive soundstore catalog.
///
/// The function stages every page before calling the catalog's atomic update,
/// applies duplicate IDs in provider order (the final duplicate wins), and
/// commits only the final `deltaLink`. Intermediate pages are never checkpointed,
/// so cancellation or request failure cannot leave a partial catalog snapshot.
/// Cancellation while acquiring database access rolls back the items and cursor;
/// once the atomic commit starts, it completes and is reported as success.
pub async fn sync_catalog(
    pool: &SqlitePool,
    graph: &GraphClient,
    source: &OneDriveSource,
    display_name: &str,
    cancellation: &CancellationToken,
) -> Result<CatalogSyncResult, CatalogSyncError> {
    catalog::upsert_source(pool, source, display_name).await?;
    let existing_source = catalog::list_sources(pool)
        .await?
        .into_iter()
        .find(|candidate| candidate.source == *source)
        .ok_or(soundstore::catalog::CatalogError::SourceNotFound)?;
    let current_items = catalog::list_items(pool, source).await?;
    let previous: HashMap<_, _> = current_items
        .into_iter()
        .map(|item| (item.identity.item_id.clone(), item))
        .collect();
    let initial_cursor = existing_source.delta_cursor.as_deref();
    let (items, final_cursor, cursor_reset) = match graph
        .collect_delta(&source.drive_id, initial_cursor, cancellation)
        .await
    {
        Ok((items, final_cursor)) => (items, final_cursor, false),
        Err(GraphError::CursorExpired) if initial_cursor.is_some() => {
            let (items, final_cursor) = match graph
                .collect_delta(&source.drive_id, None, cancellation)
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    mark_offline_for_connectivity_error(pool, source, &error).await?;
                    return Err(error.into());
                }
            };
            (items, final_cursor, true)
        }
        Err(error) => {
            mark_offline_for_connectivity_error(pool, source, &error).await?;
            return Err(error.into());
        }
    };
    let traversed_items = items.len();
    let mut last_by_id = HashMap::<String, DriveItem>::new();
    let mut order = Vec::new();
    for item in items {
        if item.id.is_empty() {
            return Err(GraphError::InvalidResponse("empty drive item ID").into());
        }
        if item.size.is_some_and(|size| size < 0) {
            return Err(GraphError::InvalidResponse("negative drive item size").into());
        }
        if let Some(parent) = &item.parent_reference
            && parent
                .drive_id
                .as_deref()
                .is_some_and(|drive_id| drive_id != source.drive_id)
        {
            return Err(GraphError::InvalidResponse("unexpected drive identity").into());
        }
        if !last_by_id.contains_key(&item.id) {
            order.push(item.id.clone());
        }
        if let Some(previous_change) = last_by_id.get(&item.id).cloned() {
            last_by_id.insert(item.id.clone(), merge_drive_item(&previous_change, item));
        } else {
            last_by_id.insert(item.id.clone(), item);
        }
    }

    async fn mark_offline_for_connectivity_error(
        pool: &SqlitePool,
        source: &OneDriveSource,
        error: &GraphError,
    ) -> Result<(), soundstore::catalog::CatalogError> {
        if matches!(error, GraphError::Offline | GraphError::Unauthorized) {
            catalog::mark_source_offline(pool, source).await?;
        }
        Ok(())
    }

    let mut changes = Vec::new();
    let mut present = HashSet::new();
    for item_id in order {
        let item = last_by_id
            .remove(&item_id)
            .expect("item ID order is consistent");
        present.insert(item_id.clone());
        let identity = OneDriveIdentity {
            source: source.clone(),
            item_id: item_id.clone(),
        };
        if item.kind() == ItemKind::Deleted {
            changes.push(CloudChange::Delete(identity));
            continue;
        }
        if let Some(change) = make_upsert(identity, item, previous.get(&item_id)) {
            changes.push(CloudChange::Upsert(change));
        }
    }
    if cursor_reset {
        for (item_id, old) in &previous {
            if old.state != CloudItemState::Deleted && !present.contains(item_id) {
                changes.push(CloudChange::Delete(OneDriveIdentity {
                    source: source.clone(),
                    item_id: item_id.clone(),
                }));
            }
        }
    }
    let applied_changes = changes.len();
    catalog::apply_delta_page_cancellable(
        pool,
        source,
        initial_cursor,
        &final_cursor,
        &changes,
        cancellation.cancelled(),
    )
    .await
    .map_err(|error| match error {
        catalog::CatalogError::Cancelled => CatalogSyncError::Graph(GraphError::Cancelled),
        error => CatalogSyncError::Catalog(error),
    })?;
    tracing::debug!(
        traversed_items,
        applied_changes,
        cursor_reset,
        "Committed OneDrive catalog delta"
    );
    Ok(CatalogSyncResult {
        traversed_items,
        applied_changes,
        cursor_reset,
        final_cursor,
    })
}

fn merge_drive_item(previous: &DriveItem, mut change: DriveItem) -> DriveItem {
    if change.deleted.is_some() {
        return change;
    }
    if previous.deleted.is_some() {
        return change;
    }
    change.name = change.name.or_else(|| previous.name.clone());
    change.e_tag = change.e_tag.or_else(|| previous.e_tag.clone());
    change.c_tag = change.c_tag.or_else(|| previous.c_tag.clone());
    change.size = change.size.or(previous.size);
    change.parent_reference = match (previous.parent_reference.as_ref(), change.parent_reference) {
        (Some(old), Some(mut new)) => {
            new.id = new.id.or_else(|| old.id.clone());
            new.drive_id = new.drive_id.or_else(|| old.drive_id.clone());
            new.path = new.path.or_else(|| old.path.clone());
            Some(new)
        }
        (Some(old), None) => Some(old.clone()),
        (_, Some(new)) => Some(new),
        (None, None) => None,
    };
    change.file = change.file.or_else(|| previous.file.clone());
    change.folder = change.folder.or_else(|| previous.folder.clone());
    change
}

fn make_upsert(
    identity: OneDriveIdentity,
    item: DriveItem,
    previous: Option<&CloudItem>,
) -> Option<CloudItem> {
    let old = previous.filter(|old| old.state != CloudItemState::Deleted);
    let kind = match item.kind() {
        ItemKind::Folder => CloudItemKind::Folder,
        ItemKind::File => {
            let name = item
                .name
                .as_deref()
                .or(old.and_then(|old| old.title.as_deref()))?;
            if !is_audio_file(name) {
                CloudItemKind::Unknown
            } else {
                CloudItemKind::Track
            }
        }
        ItemKind::Unknown => old?.kind,
        ItemKind::Deleted => return None,
    };
    let parent_item_id = item
        .parent_reference
        .as_ref()
        .and_then(|parent| parent.id.clone())
        .or_else(|| old.and_then(|old| old.parent_item_id.clone()));
    let title = item
        .name
        .clone()
        .or_else(|| old.and_then(|old| old.title.clone()));
    let display_path = item
        .parent_reference
        .as_ref()
        .and_then(|parent| parent.path.as_deref())
        .zip(item.name.as_deref())
        .map(|(parent, name)| {
            let rootless = parent
                .split_once("root:")
                .map_or(parent, |(_, path)| path)
                .trim_matches('/');
            if rootless.is_empty() {
                RemoteDisplayPath(name.to_owned())
            } else {
                RemoteDisplayPath(format!("{rootless}/{name}"))
            }
        })
        .or_else(|| old.and_then(|old| old.display_path.clone()));
    Some(CloudItem {
        identity,
        parent_item_id,
        display_path,
        title,
        kind,
        c_tag: item.c_tag.or_else(|| old.and_then(|old| old.c_tag.clone())),
        e_tag: item.e_tag.or_else(|| old.and_then(|old| old.e_tag.clone())),
        size_bytes: item.size.or_else(|| old.and_then(|old| old.size_bytes)),
        state: CloudItemState::Available,
    })
}

fn is_audio_file(name: &str) -> bool {
    matches!(
        name.rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .as_deref(),
        Some(
            "aac"
                | "aif"
                | "aiff"
                | "alac"
                | "flac"
                | "m4a"
                | "m4b"
                | "mp3"
                | "ogg"
                | "opus"
                | "wav"
                | "wma"
        )
    )
}

#[cfg(test)]
mod tests;
