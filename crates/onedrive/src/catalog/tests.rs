use super::*;
use crate::{GraphConfig, OAuthClient, OAuthClientConfig, SessionTokenStore, TokenStore};
use std::{sync::Arc, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn fetched_delta_cancelled_while_waiting_for_database_does_not_commit() {
    let server = MockServer::start().await;
    let store = Arc::new(SessionTokenStore::default());
    let expiry = (std::time::SystemTime::now() + Duration::from_secs(3600))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    store
        .save(
            &serde_json::to_vec(&serde_json::json!({
                "access_token": "mock-access-token",
                "refresh_token": null,
                "expires_unix": expiry
            }))
            .unwrap(),
        )
        .unwrap();
    let oauth = Arc::new(
        OAuthClient::new(
            OAuthClientConfig {
                client_id: "mock-client".into(),
                authority: server.uri(),
            },
            store,
        )
        .unwrap(),
    );
    assert!(oauth.restore().await.unwrap());
    let graph = GraphClient::new(
        oauth,
        GraphConfig {
            base_url: format!("{}/v1.0", server.uri()),
            max_retries: 0,
            max_retry_after: Duration::from_secs(1),
        },
    )
    .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../soundstore/migrations/20261228000000_onedrive_catalog.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let source = OneDriveSource {
        account_namespace: "test-account".into(),
        drive_id: "drive".into(),
    };
    catalog::upsert_source(&pool, &source, "Cloud")
        .await
        .unwrap();
    let original_cursor = format!("{}/v1.0/drives/drive/root/delta?original", server.uri());
    let original = CloudItem {
        identity: OneDriveIdentity {
            source: source.clone(),
            item_id: "existing".into(),
        },
        parent_item_id: None,
        display_path: None,
        title: Some("original.mp3".into()),
        kind: CloudItemKind::Track,
        c_tag: Some("original-content".into()),
        e_tag: None,
        size_bytes: Some(20),
        state: CloudItemState::Available,
    };
    catalog::apply_delta_page(
        &pool,
        &source,
        None,
        &original_cursor,
        &[CloudChange::Upsert(original.clone())],
    )
    .await
    .unwrap();
    let request_seen = Arc::new(tokio::sync::Notify::new());
    let signal = request_seen.clone();
    let response = ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({
            "value": [
                {"id": "existing", "name": "changed.mp3", "file": {}, "cTag": "changed"},
                {"id": "new", "name": "new.mp3", "file": {}}
            ],
            "@odata.deltaLink": format!("{}/v1.0/drives/drive/root/delta?new", server.uri())
        }))
        .set_delay(Duration::from_millis(100));
    Mock::given(method("GET"))
        .and(path("/v1.0/drives/drive/root/delta"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            response.clone()
        })
        .expect(1)
        .mount(&server)
        .await;
    let cancellation = CancellationToken::new();
    let operation = sync_catalog(&pool, &graph, &source, "Cloud", &cancellation);
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => panic!("sync completed before delta response: {result:?}"),
        _ = request_seen.notified() => {},
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("delta request did not arrive"),
    }
    let held_connection = pool.acquire().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut operation)
            .await
            .is_err()
    );
    cancellation.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), &mut operation)
            .await
            .unwrap(),
        Err(CatalogSyncError::Graph(GraphError::Cancelled))
    ));
    drop(held_connection);
    assert_eq!(
        catalog::list_items(&pool, &source).await.unwrap(),
        [original]
    );
    assert_eq!(
        catalog::list_sources(&pool).await.unwrap()[0]
            .delta_cursor
            .as_deref(),
        Some(original_cursor.as_str())
    );
}
