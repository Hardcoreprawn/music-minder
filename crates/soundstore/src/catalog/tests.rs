use super::*;
use crate::db;
use sqlx::sqlite::SqlitePoolOptions;

fn make_source(account: &str) -> OneDriveSource {
    OneDriveSource {
        account_namespace: account.into(),
        drive_id: "drive".into(),
    }
}

fn item(source: &OneDriveSource, id: &str) -> CloudItem {
    CloudItem {
        identity: OneDriveIdentity {
            source: source.clone(),
            item_id: id.into(),
        },
        parent_item_id: Some("selected-folder".into()),
        display_path: Some(RemoteDisplayPath("Music/song.mp3".into())),
        title: Some("Song".into()),
        kind: CloudItemKind::Track,
        c_tag: Some("content-1".into()),
        e_tag: Some("metadata-1".into()),
        size_bytes: Some(1024),
        state: CloudItemState::Available,
    }
}

async fn setup() -> (SqlitePool, OneDriveSource) {
    let pool = db::init_db("sqlite::memory:").await.unwrap();
    let source = make_source("account-1");
    upsert_source(&pool, &source, "Personal").await.unwrap();
    (pool, source)
}

#[tokio::test]
async fn migration_preserves_existing_local_schema_and_records() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    for migration in [
        include_str!("../../migrations/20250101000000_initial_schema.sql"),
        include_str!("../../migrations/20250101000001_file_health.sql"),
        include_str!("../../migrations/20250101000002_track_mtime.sql"),
        include_str!("../../migrations/20250101000003_track_quality.sql"),
        include_str!("../../migrations/20250101000004_alternative_matches.sql"),
        include_str!("../../migrations/20250123000001_enrichment_levels.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let local_path = r"C:\Music\song.mp3";
    sqlx::query(
        "INSERT INTO tracks (id, title, path, quality_score, enrichment_level)
         VALUES (42, 'Local Song', ?, 90, 'enhanced')",
    )
    .bind(local_path)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261228000000_onedrive_catalog.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let source = make_source("account");
    upsert_source(&pool, &source, "Cloud").await.unwrap();
    apply_delta_page(
        &pool,
        &source,
        None,
        "cursor",
        &[CloudChange::Upsert(item(&source, "42"))],
    )
    .await
    .unwrap();
    let tracks = db::get_all_tracks(&pool).await.unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].path, local_path);
    assert_eq!(tracks[0].quality_score, Some(90));
    assert_eq!(tracks[0].enrichment_level.as_deref(), Some("enhanced"));
    let local = LocalSource::from(&tracks[0]);
    assert_eq!(local.track_id, 42);
    assert_eq!(local.locator, PathBuf::from(local_path));
    assert_eq!(
        db::get_track_by_id(&pool, 42).await.unwrap().unwrap().path,
        local_path
    );
}

#[tokio::test]
async fn selected_folders_and_items_are_account_and_drive_scoped() {
    let (pool, first) = setup().await;
    let second = make_source("account-2");
    let mut third = first.clone();
    third.drive_id = "other-drive".into();
    for source in [&first, &second, &third] {
        upsert_source(&pool, source, "Cloud").await.unwrap();
        set_selected_folders(
            &pool,
            source,
            &["selected-folder".into(), "selected-folder".into()],
        )
        .await
        .unwrap();
        let mut folder = item(source, "selected-folder");
        folder.kind = CloudItemKind::Folder;
        folder.parent_item_id = Some("not-yet-indexed".into());
        apply_delta_page(
            &pool,
            source,
            None,
            "cursor",
            &[
                CloudChange::Upsert(folder),
                CloudChange::Upsert(item(source, "shared-item")),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            selected_folders(&pool, source).await.unwrap(),
            ["selected-folder"]
        );
        assert_eq!(list_items(&pool, source).await.unwrap().len(), 2);
        let tracks = list_cloud_tracks(&pool, source).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].identity.source, *source);
        assert_eq!(tracks[0].parent_item_id.as_deref(), Some("selected-folder"));
    }
    set_selected_folders(&pool, &first, &["new-folder".into()])
        .await
        .unwrap();
    assert_eq!(
        selected_folders(&pool, &second).await.unwrap(),
        ["selected-folder"]
    );
    assert_eq!(list_items(&pool, &first).await.unwrap().len(), 2);
    upsert_source(&pool, &first, "Renamed source")
        .await
        .unwrap();
    let sources = list_sources(&pool).await.unwrap();
    assert_eq!(sources.len(), 3);
    assert!(
        sources
            .iter()
            .all(|entry| entry.delta_cursor.as_deref() == Some("cursor"))
    );
}

#[tokio::test]
async fn rename_content_generations_and_duplicate_last_wins() {
    let (pool, source) = setup().await;
    let original = item(&source, "stable-id");
    apply_delta_page(
        &pool,
        &source,
        None,
        "page-1",
        &[CloudChange::Upsert(original.clone())],
    )
    .await
    .unwrap();
    let mut renamed = original.clone();
    renamed.display_path = Some(RemoteDisplayPath("Other/renamed.mp3".into()));
    renamed.title = Some("Renamed".into());
    renamed.parent_item_id = Some("other-folder".into());
    renamed.e_tag = Some("metadata-2".into());
    apply_delta_page(
        &pool,
        &source,
        Some("page-1"),
        "page-2",
        &[
            CloudChange::Delete(original.identity.clone()),
            CloudChange::Upsert(original.clone()),
            CloudChange::Upsert(renamed.clone()),
        ],
    )
    .await
    .unwrap();
    let fetched = get_item(&pool, &original.identity).await.unwrap().unwrap();
    assert_eq!(fetched, renamed);
    assert_eq!(fetched.c_tag, original.c_tag);
    assert_eq!(list_items(&pool, &source).await.unwrap().len(), 1);
    let mut changed = renamed;
    changed.c_tag = Some("content-2".into());
    changed.e_tag = Some("metadata-3".into());
    changed.size_bytes = Some(2048);
    apply_delta_page(
        &pool,
        &source,
        Some("page-2"),
        "final-delta",
        &[CloudChange::Upsert(changed.clone())],
    )
    .await
    .unwrap();
    assert_eq!(
        get_item(&pool, &original.identity).await.unwrap(),
        Some(changed)
    );
    assert_eq!(
        list_sources(&pool).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some("final-delta")
    );
}

#[tokio::test]
async fn missing_items_and_offline_failures_are_not_deletions() {
    let (pool, source) = setup().await;
    let track = item(&source, "track");
    sqlx::query("INSERT INTO tracks (id, title, path) VALUES (1, 'Local', 'unchanged.mp3')")
        .execute(&pool)
        .await
        .unwrap();
    apply_delta_page(
        &pool,
        &source,
        None,
        "page",
        &[CloudChange::Upsert(track.clone())],
    )
    .await
    .unwrap();
    apply_delta_page(&pool, &source, Some("page"), "empty-page", &[])
        .await
        .unwrap();
    mark_source_offline(&pool, &source).await.unwrap();
    assert_eq!(
        list_cloud_tracks(&pool, &source).await.unwrap()[0].state,
        CloudItemState::Offline
    );
    assert_eq!(
        list_sources(&pool).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some("empty-page")
    );
    let unknown = item(&source, "unknown").identity;
    apply_delta_page(
        &pool,
        &source,
        Some("empty-page"),
        "deleted-page",
        &[
            CloudChange::Upsert(track.clone()),
            CloudChange::Delete(track.identity.clone()),
            CloudChange::Delete(unknown.clone()),
        ],
    )
    .await
    .unwrap();
    mark_source_offline(&pool, &source).await.unwrap();
    assert!(list_cloud_tracks(&pool, &source).await.unwrap().is_empty());
    let tombstone = get_item(&pool, &track.identity).await.unwrap().unwrap();
    assert_eq!(tombstone.state, CloudItemState::Deleted);
    assert_eq!(tombstone.display_path, track.display_path);
    assert_eq!(
        get_item(&pool, &unknown).await.unwrap().unwrap().kind,
        CloudItemKind::Unknown
    );
    assert_eq!(
        db::get_track_by_id(&pool, 1).await.unwrap().unwrap().path,
        "unchanged.mp3"
    );
    apply_delta_page(
        &pool,
        &source,
        Some("deleted-page"),
        "restored",
        &[CloudChange::Upsert(track.clone())],
    )
    .await
    .unwrap();
    assert_eq!(list_cloud_tracks(&pool, &source).await.unwrap(), [track]);
}

#[tokio::test]
async fn failed_page_rolls_back_items_and_cursor_and_rejects_stale_pages() {
    let (pool, source) = setup().await;
    let track = item(&source, "track");
    apply_delta_page(
        &pool,
        &source,
        None,
        "original",
        &[CloudChange::Upsert(track.clone())],
    )
    .await
    .unwrap();
    // Fail after an earlier valid write, not just preflight validation.
    sqlx::raw_sql(
        "CREATE TRIGGER fail_cloud_item BEFORE INSERT ON onedrive_items
         WHEN NEW.item_id = 'fail'
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut changed = track.clone();
    changed.c_tag = Some("must-rollback".into());
    let result = apply_delta_page(
        &pool,
        &source,
        Some("original"),
        "must-rollback",
        &[
            CloudChange::Upsert(changed.clone()),
            CloudChange::Upsert(item(&source, "fail")),
        ],
    )
    .await;
    assert!(matches!(result, Err(CatalogError::Database(_))));
    assert_eq!(
        get_item(&pool, &track.identity).await.unwrap(),
        Some(track.clone())
    );
    assert_eq!(
        list_sources(&pool).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some("original")
    );
    let invalid = item(&make_source("wrong-account"), "invalid");
    let result = apply_delta_page(
        &pool,
        &source,
        Some("original"),
        "invalid",
        &[CloudChange::Upsert(changed), CloudChange::Upsert(invalid)],
    )
    .await;
    assert!(matches!(result, Err(CatalogError::InvalidInput(_))));
    assert_eq!(get_item(&pool, &track.identity).await.unwrap(), Some(track));
    let result = apply_delta_page(&pool, &source, None, "stale", &[]).await;
    assert!(matches!(result, Err(CatalogError::CursorConflict)));
    assert_eq!(
        list_sources(&pool).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some("original")
    );
    assert!(matches!(
        apply_delta_page(&pool, &make_source("missing"), None, "cursor", &[]).await,
        Err(CatalogError::SourceNotFound)
    ));
}

async fn seed_cancellation_page(pool: &SqlitePool, source: &OneDriveSource) -> CloudItem {
    upsert_source(pool, source, "Cloud").await.unwrap();
    let original = item(source, "existing");
    apply_delta_page(
        pool,
        source,
        None,
        "original",
        &[CloudChange::Upsert(original.clone())],
    )
    .await
    .unwrap();
    original
}

async fn assert_cancelled_page_unchanged(
    pool: &SqlitePool,
    source: &OneDriveSource,
    original: CloudItem,
) {
    assert_eq!(list_items(pool, source).await.unwrap(), [original]);
    assert_eq!(
        list_sources(pool).await.unwrap()[0].delta_cursor.as_deref(),
        Some("original")
    );
}

#[tokio::test]
async fn cancellation_while_waiting_for_pool_preserves_items_and_cursor() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261228000000_onedrive_catalog.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let source = make_source("cancel-pool");
    let original = seed_cancellation_page(&pool, &source).await;
    let mut changed = original.clone();
    changed.title = Some("must-rollback".into());
    let changes = [
        CloudChange::Upsert(changed),
        CloudChange::Upsert(item(&source, "new")),
    ];
    let held_connection = pool.acquire().await.unwrap();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let operation = apply_delta_page_cancellable(
        &pool,
        &source,
        Some("original"),
        "must-rollback",
        &changes,
        async { cancelled.await.unwrap() },
    );
    tokio::pin!(operation);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(operation.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    cancel.send(()).unwrap();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), &mut operation)
            .await
            .unwrap(),
        Err(CatalogError::Cancelled)
    ));
    drop(held_connection);
    assert_cancelled_page_unchanged(&pool, &source, original).await;
}

#[tokio::test]
async fn cancellation_while_waiting_for_sqlite_writer_preserves_items_and_cursor() {
    let directory = tempfile::tempdir_in(".").unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("cancel-writer.db"))
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/20261228000000_onedrive_catalog.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let source = make_source("cancel-writer");
    let original = seed_cancellation_page(&pool, &source).await;
    let mut changed = original.clone();
    changed.title = Some("must-rollback".into());
    let changes = [
        CloudChange::Upsert(changed),
        CloudChange::Upsert(item(&source, "new")),
    ];
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE onedrive_sources SET display_name = display_name")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let operation = apply_delta_page_cancellable(
        &pool,
        &source,
        Some("original"),
        "must-rollback",
        &changes,
        async { cancelled.await.unwrap() },
    );
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut operation)
            .await
            .is_err()
    );
    assert_eq!(pool.num_idle(), 0, "the update holds the other connection");
    cancel.send(()).unwrap();
    // Poll cancellation before releasing the writer: the queued SQLite update
    // may finish afterward, but its transaction must roll back, not commit.
    tokio::select! {
        biased;
        result = &mut operation => panic!("rollback completed before writer released: {result:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
    }
    writer.rollback().await.unwrap();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut operation)
            .await
            .unwrap(),
        Err(CatalogError::Cancelled)
    ));
    assert_cancelled_page_unchanged(&pool, &source, original).await;
    pool.close().await;
}

#[tokio::test]
async fn invalid_size_and_folder_replacement_do_not_mutate_persistence() {
    let (pool, source) = setup().await;
    set_selected_folders(&pool, &source, &["folder".into()])
        .await
        .unwrap();
    assert!(
        set_selected_folders(&pool, &source, &["".into()])
            .await
            .is_err()
    );
    assert_eq!(selected_folders(&pool, &source).await.unwrap(), ["folder"]);
    let mut invalid = item(&source, "negative");
    invalid.size_bytes = Some(-1);
    assert!(
        apply_delta_page(
            &pool,
            &source,
            None,
            "cursor",
            &[CloudChange::Upsert(invalid)],
        )
        .await
        .is_err()
    );
    assert!(list_items(&pool, &source).await.unwrap().is_empty());
    assert_eq!(list_sources(&pool).await.unwrap()[0].delta_cursor, None);
}

#[tokio::test]
async fn catalog_and_cursor_survive_database_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.db");
    let url = db::db_url(Some(&path));
    let pool = db::init_db(&url).await.unwrap();
    let source = make_source("durable-account");
    let track = item(&source, "durable-item");
    upsert_source(&pool, &source, "Cloud").await.unwrap();
    set_selected_folders(&pool, &source, &["selected-folder".into()])
        .await
        .unwrap();
    apply_delta_page(
        &pool,
        &source,
        None,
        "durable-cursor",
        &[CloudChange::Upsert(track.clone())],
    )
    .await
    .unwrap();
    pool.close().await;
    let reopened = db::init_db(&url).await.unwrap();
    assert_eq!(
        get_item(&reopened, &track.identity).await.unwrap(),
        Some(track)
    );
    assert_eq!(
        selected_folders(&reopened, &source).await.unwrap(),
        ["selected-folder"]
    );
    assert_eq!(
        list_sources(&reopened).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some("durable-cursor")
    );
    reopened.close().await;
}
