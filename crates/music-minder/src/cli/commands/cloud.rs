use std::sync::Arc;

use anyhow::Context;
use clap::Subcommand;
use serde_json::{Value, json};
use soundstore::catalog;
use sqlx::SqlitePool;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use super::play::OutputArgs;
use crate::cloud::{CloudService, OneDriveConfig, list_selected_tracks, platform_token_store};
use crate::playback::{PlaybackPlan, PlaybackPreferences, observed_output, plan, plan_remote};

/// OneDrive commands are separate from the existing local `list` command.
#[derive(Subcommand)]
pub enum CloudCommands {
    /// Sign in using Microsoft's device authorization flow
    Login {
        /// Describe the sign-in without opening a device flow or storing tokens
        #[arg(long)]
        dry_run: bool,
    },
    /// Show local credential-store and selected-source state without contacting Microsoft
    Status,
    /// Remove stored OneDrive credentials (catalog and local music are retained)
    Logout {
        /// Describe the action without removing credentials
        #[arg(long)]
        dry_run: bool,
    },
    /// Browse direct child folders in OneDrive (defaults to the drive root)
    Folders {
        /// Parent folder ID; use `root` for the drive root
        #[arg(long)]
        parent: Option<String>,
    },
    /// Manage selected folders used to scope the cloud library
    Select {
        #[command(subcommand)]
        command: SelectCommands,
    },
    /// Synchronize OneDrive's full delta traversal into the additive catalog
    Sync {
        /// Report the local sync plan without contacting Graph or changing state
        #[arg(long)]
        dry_run: bool,
    },
    /// List selected OneDrive audio items without changing the local library
    List,
    /// Play a selected cloud track through the seekable progressive cache/player.
    Play {
        #[command(flatten)]
        output: OutputArgs,
        /// Stable account namespace from `cloud list --json`.
        #[arg(long)]
        account: String,
        /// Stable drive ID.
        #[arg(long)]
        drive: String,
        /// Stable item ID.
        item: String,
        /// Use only verified cached ranges; missing ranges fail explicitly.
        #[arg(long)]
        offline: bool,
        /// Validate identity without tokens, network, cache writes or audio.
        #[arg(long)]
        dry_run: bool,
        /// Seek to a fraction of duration after decoding starts (0..=1).
        #[arg(long, default_value_t = 0.0)]
        seek: f32,
    },
}

/// Selected-folder operations.
#[derive(Subcommand)]
pub enum SelectCommands {
    /// List selected folder IDs saved in the local catalog
    List,
    /// Add a verified folder ID to the selected library scope
    Add {
        /// Opaque OneDrive folder ID
        folder_id: String,
        /// Describe the change without contacting Graph or saving it
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a folder ID from the selected library scope
    Remove {
        /// Opaque OneDrive folder ID
        folder_id: String,
        /// Describe the change without contacting Graph or saving it
        #[arg(long)]
        dry_run: bool,
    },
}

pub fn run_command(
    runtime: &Runtime,
    pool: SqlitePool,
    client_id: Option<&str>,
    session_only: bool,
    json_output: bool,
    verbose: bool,
    command: &CloudCommands,
) -> anyhow::Result<()> {
    runtime.block_on(run_command_async(
        pool,
        client_id,
        session_only,
        json_output,
        verbose,
        command,
    ))
}

async fn run_command_async(
    pool: SqlitePool,
    client_id: Option<&str>,
    session_only: bool,
    json_output: bool,
    verbose: bool,
    command: &CloudCommands,
) -> anyhow::Result<()> {
    match command {
        CloudCommands::Play {
            account,
            drive,
            item,
            offline,
            dry_run,
            seek,
            output,
        } => {
            let preferences = output.preferences();
            preferences.validate()?;
            anyhow::ensure!(
                seek.is_finite() && (0.0..=1.0).contains(seek),
                "--seek must be between 0 and 1"
            );
            let source = catalog::OneDriveSource {
                account_namespace: account.clone(),
                drive_id: drive.clone(),
            };
            let track = list_selected_tracks(&pool, &source).await?.into_iter().find(|track| track.identity.item_id == *item)
                .ok_or_else(|| anyhow::anyhow!("Track is not in the selected cloud library; sync and check account/drive/item IDs"))?;
            if verbose {
                eprintln!(
                    "Preparing progressive playback for OneDrive item {}.",
                    track.identity.item_id
                );
            }
            if *dry_run {
                let output_plan = plan(preferences, || {
                    anyhow::bail!(
                        "Cloud dry-run cannot verify source precision without reading pinned audio ranges; no auth/cache/device access attempted. Retry without --dry-run (optionally --offline), or use --output device-default"
                    )
                })?;
                emit(
                    json_output,
                    json!({"dry_run": true, "identity": track.identity, "offline": offline, "seek": seek, "output": output_plan.report()}),
                    || {
                        println!(
                            "Dry run: selected cloud track would play progressively; no network, cache or audio was opened."
                        )
                    },
                )?;
                return Ok(());
            }
            let cancellation = cancellation_token();
            let graph = if *offline {
                None
            } else {
                let service = open_service(&pool, client_id, session_only).await?;
                anyhow::ensure!(
                    service.connected_source(&cancellation).await? == source,
                    "Signed-in account does not own the requested drive"
                );
                Some(service.graph_client())
            };
            let preparation = cancellation.clone();
            let (track, factory) = tokio::task::spawn_blocking(move || {
                let root = dirs::cache_dir()
                    .context("No private cache directory")?
                    .join("music-minder")
                    .join("onedrive");
                let cache = crate::cloud::cache::DiskCache::open(
                    crate::cloud::cache::CacheConfig::new(root),
                    crate::cloud::cache::DiskCache::now(),
                )?;
                let factory = Arc::new(crate::cloud::source::CloudSourceFactory::new(
                    &track,
                    cache,
                    graph,
                    preparation,
                )?);
                Ok::<_, anyhow::Error>((track, factory))
            })
            .await??;
            let probe_source = crate::cloud::source::queue_source(&track, factory.clone());
            let output_plan =
                prepare_remote_output(preferences, probe_source, &cancellation).await?;
            if verbose {
                eprintln!("Output plan: {}", output_plan.report());
            }
            let mut player = output_plan.open_player(crate::player::BufferConfig::default())?;
            player.play_source(
                crate::cloud::source::queue_source(&track, factory.clone()),
                crate::player::TrackInfo {
                    title: track.title.clone(),
                    ..Default::default()
                },
            )?;
            if verbose {
                eprintln!("Source queued; waiting for decoder readiness.");
            }
            let mut seek_pending = *seek > 0.0;
            let finished = loop {
                if cancellation.is_cancelled() {
                    break false;
                }
                let mut finished = false;
                for event in player.poll_events() {
                    match event {
                        crate::player::PlayerEvent::SourceLoaded { request_id, .. }
                            if request_id == player.current_load_id() =>
                        {
                            if verbose {
                                eprintln!("Progressive decoder is ready.");
                            }
                            if seek_pending {
                                player.seek(*seek)?;
                                seek_pending = false;
                            }
                        }
                        crate::player::PlayerEvent::PlaybackFinished => finished = true,
                        crate::player::PlayerEvent::SourcePlaybackFinished { request_id }
                            if request_id == player.current_load_id() =>
                        {
                            finished = true;
                        }
                        crate::player::PlayerEvent::SourceError { request_id, error }
                            if request_id == player.current_load_id() =>
                        {
                            factory.cancel();
                            let _ = player.stop();
                            anyhow::bail!("Cloud playback failed: {error}");
                        }
                        crate::player::PlayerEvent::Error(error) => {
                            factory.cancel();
                            let _ = player.stop();
                            anyhow::bail!("Cloud playback failed: {error}");
                        }
                        _ => {}
                    }
                }
                if finished {
                    break true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            };
            let observed = observed_output(&player);
            factory.cancel();
            let _ = player.stop();
            emit(
                json_output,
                json!({"identity": track.identity, "finished": finished, "cancelled": !finished, "output": output_plan.report(), "observed_output": observed}),
                || {
                    println!(
                        "Cloud playback {}. Output: {observed}",
                        if finished { "finished" } else { "cancelled" },
                    )
                },
            )?;
        }
        CloudCommands::Status => {
            let store = token_store(session_only)?;
            let credentials_stored = store
                .load()
                .context("Could not inspect the OneDrive credential store")?
                .is_some();
            let sources = catalog::list_sources(&pool)
                .await
                .context("Could not read the OneDrive catalog")?;
            let mut source_status = Vec::with_capacity(sources.len());
            for source in sources {
                let selected = catalog::selected_folders(&pool, &source.source).await?;
                source_status.push(json!({
                    "account_namespace": source.source.account_namespace,
                    "drive_id": source.source.drive_id,
                    "display_name": source.display_name,
                    "has_delta_cursor": source.delta_cursor.is_some(),
                    "selected_folder_count": selected.len(),
                }));
            }
            emit(
                json_output,
                json!({
                    "credentials_stored": credentials_stored,
                    "storage_mode": if session_only { "session_only" } else if cfg!(windows) { "windows_dpapi" } else { "unsupported" },
                    "sources": source_status,
                }),
                || {
                    println!(
                        "OneDrive credentials stored: {}",
                        yes_no(credentials_stored)
                    );
                    println!(
                        "Token storage: {}",
                        if session_only {
                            "memory-only for this process"
                        } else if cfg!(windows) {
                            "Windows DPAPI"
                        } else {
                            "unavailable"
                        }
                    );
                    if source_status.is_empty() {
                        println!("Configured OneDrive sources: none");
                    } else {
                        for source in &source_status {
                            println!(
                                "{} ({}) — {} selected folder(s), delta cursor {}",
                                source["display_name"].as_str().unwrap_or("OneDrive"),
                                source["drive_id"].as_str().unwrap_or("unknown drive"),
                                source["selected_folder_count"].as_u64().unwrap_or_default(),
                                if source["has_delta_cursor"] == true {
                                    "saved"
                                } else {
                                    "not synced"
                                }
                            );
                        }
                    }
                    println!("Status is local-only; Microsoft was not contacted.");
                },
            )?;
        }
        CloudCommands::Logout { dry_run } => {
            if *dry_run {
                emit(
                    json_output,
                    json!({"dry_run": true, "action": "remove_stored_credentials"}),
                    || {
                        println!(
                            "Dry run: stored OneDrive credentials would be removed; catalog data is retained."
                        )
                    },
                )?;
            } else {
                token_store(session_only)?
                    .clear()
                    .context("Could not remove OneDrive credentials")?;
                emit(
                    json_output,
                    json!({"logged_out": true, "catalog_retained": true}),
                    || {
                        println!(
                            "OneDrive credentials removed. Catalog records and selected folders were retained."
                        )
                    },
                )?;
            }
        }
        CloudCommands::Login { dry_run } => {
            if *dry_run {
                let config = crate::config::load();
                let client_id_configured =
                    resolve_client_id(client_id, Some(&config.onedrive.client_id)).is_some();
                emit(
                    json_output,
                    json!({"dry_run": true, "action": "device_authorization", "client_id_configured": client_id_configured}),
                    || {
                        println!(
                            "Dry run: device sign-in would start; client ID {}configured.",
                            if client_id_configured { "" } else { "not " }
                        )
                    },
                )?;
                return Ok(());
            }
            let service = open_service(&pool, client_id, session_only).await?;
            let cancellation = cancellation_token();
            service
                .login_device(&cancellation, |verification_uri, user_code, expires| {
                    eprintln!("Sign in at {verification_uri}");
                    eprintln!("Enter code: {user_code}");
                    eprintln!(
                        "This code expires in about {} minute(s). Press Ctrl-C to cancel.",
                        expires.as_secs().div_ceil(60)
                    );
                })
                .await
                .map_err(auth_error)?;
            emit(
                json_output,
                json!({
                    "authenticated": true,
                    "credentials_persisted": !session_only,
                    "storage_mode": if session_only {
                        "session_only"
                    } else if cfg!(windows) {
                        "windows_dpapi"
                    } else {
                        "unsupported"
                    },
                }),
                || {
                    println!("OneDrive sign-in completed.");
                    if session_only {
                        eprintln!("Session-only credentials will not survive this process.");
                    }
                },
            )?;
        }
        CloudCommands::Folders { parent } => {
            let service = open_service(&pool, client_id, session_only).await?;
            let cancellation = cancellation_token();
            let folders = service
                .browse_folders(parent.as_deref(), &cancellation)
                .await
                .map_err(|error| {
                    cloud_operation_error(
                        error,
                        "browsing was cancelled; no catalog changes were made",
                        "Run `music-minder cloud login` and confirm Files.Read access if needed",
                    )
                })?;
            let result: Vec<_> = folders
                .iter()
                .map(|folder| json!({"id": folder.id, "name": folder.name}))
                .collect();
            emit(json_output, json!({"folders": result}), || {
                if folders.is_empty() {
                    println!("No child folders.");
                } else {
                    for folder in &folders {
                        println!(
                            "{}\t{}",
                            folder.id,
                            folder.name.as_deref().unwrap_or("(unnamed folder)")
                        );
                    }
                }
            })?;
        }
        CloudCommands::Select { command } => match command {
            SelectCommands::List => {
                let sources = catalog::list_sources(&pool).await?;
                let mut selected = Vec::new();
                for source in sources {
                    for folder_id in catalog::selected_folders(&pool, &source.source).await? {
                        selected.push(json!({
                            "drive_id": source.source.drive_id,
                            "folder_id": folder_id,
                        }));
                    }
                }
                emit(json_output, json!({"selected_folders": selected}), || {
                    if selected.is_empty() {
                        println!("No OneDrive folders selected.");
                    } else {
                        for folder in &selected {
                            println!(
                                "{}\t{}",
                                folder["drive_id"].as_str().unwrap_or("unknown drive"),
                                folder["folder_id"].as_str().unwrap_or("unknown folder")
                            );
                        }
                    }
                })?;
            }
            SelectCommands::Add { folder_id, dry_run } => {
                if *dry_run {
                    emit(
                        json_output,
                        json!({"dry_run": true, "action": "select_folder", "folder_id": folder_id}),
                        || println!("Dry run: OneDrive folder {folder_id} would be selected."),
                    )?;
                    return Ok(());
                }
                let service = open_service(&pool, client_id, session_only).await?;
                let cancellation = cancellation_token();
                let selected = service
                    .add_selected_folder(folder_id, &cancellation)
                    .await
                    .map_err(|error| {
                        cloud_operation_error(
                            error,
                            "folder selection was cancelled; no selected-folder change was committed",
                            "Run `music-minder cloud login` and browse folders to verify the ID",
                        )
                    })?;
                emit(
                    json_output,
                    json!({"selected_folder_ids": selected}),
                    || println!("Selected OneDrive folder {folder_id}."),
                )?;
            }
            SelectCommands::Remove { folder_id, dry_run } => {
                if *dry_run {
                    emit(
                        json_output,
                        json!({"dry_run": true, "action": "unselect_folder", "folder_id": folder_id}),
                        || {
                            println!(
                                "Dry run: OneDrive folder {folder_id} would be removed from the selection."
                            )
                        },
                    )?;
                    return Ok(());
                }
                let service = open_service(&pool, client_id, session_only).await?;
                let cancellation = cancellation_token();
                let selected = service
                    .remove_selected_folder(folder_id, &cancellation)
                    .await
                    .map_err(|error| {
                        cloud_operation_error(
                            error,
                            "folder removal was cancelled; no selected-folder change was committed",
                            "Run `music-minder cloud login` to access the selected OneDrive source",
                        )
                    })?;
                emit(
                    json_output,
                    json!({"selected_folder_ids": selected}),
                    || {
                        println!(
                            "Removed OneDrive folder {folder_id} from the selection; catalog records were retained."
                        )
                    },
                )?;
            }
        },
        CloudCommands::Sync { dry_run } => {
            if *dry_run {
                let sources = catalog::list_sources(&pool).await?;
                let mut plans = Vec::new();
                for source in sources {
                    let selected = catalog::selected_folders(&pool, &source.source).await?;
                    plans.push(json!({
                        "drive_id": source.source.drive_id,
                        "selected_folder_count": selected.len(),
                        "has_delta_cursor": source.delta_cursor.is_some(),
                    }));
                }
                emit(
                    json_output,
                    json!({"dry_run": true, "sources": plans}),
                    || {
                        if plans.is_empty() {
                            println!(
                                "Dry run: no OneDrive source is configured; no network or catalog changes were made."
                            );
                        } else {
                            for plan in &plans {
                                println!(
                                    "Dry run: drive {} would sync {} selected folder(s); cursor {}. No network or catalog changes were made.",
                                    plan["drive_id"].as_str().unwrap_or("unknown"),
                                    plan["selected_folder_count"].as_u64().unwrap_or_default(),
                                    if plan["has_delta_cursor"] == true {
                                        "saved"
                                    } else {
                                        "not initialized"
                                    }
                                );
                            }
                        }
                    },
                )?;
                return Ok(());
            }
            let service = open_service(&pool, client_id, session_only).await?;
            let cancellation = cancellation_token();
            let result = service.sync(&cancellation).await.map_err(|error| {
                cloud_operation_error(
                    error,
                    "sync was cancelled; the saved delta cursor was not advanced",
                    "Run `music-minder cloud login` and verify the selected folder IDs",
                )
            })?;
            emit(
                json_output,
                json!({
                    "traversed_items": result.traversed_items,
                    "applied_changes": result.applied_changes,
                    "cursor_reset": result.cursor_reset,
                }),
                || {
                    println!(
                        "OneDrive sync complete: {} item(s) traversed, {} change(s) applied{}.",
                        result.traversed_items,
                        result.applied_changes,
                        if result.cursor_reset {
                            " after rebuilding an expired delta cursor"
                        } else {
                            ""
                        }
                    );
                    if verbose {
                        println!(
                            "The final delta cursor was committed atomically with catalog changes."
                        );
                    }
                },
            )?;
        }
        CloudCommands::List => {
            let sources = catalog::list_sources(&pool).await?;
            let mut tracks = Vec::new();
            for source in sources {
                tracks.extend(list_selected_tracks(&pool, &source.source).await?);
            }
            emit(json_output, json!({"tracks": tracks}), || {
                if tracks.is_empty() {
                    println!(
                        "No OneDrive tracks in selected folders. Run `cloud sync` after selecting folders."
                    );
                } else {
                    for track in &tracks {
                        println!(
                            "{}\t{}\t{}",
                            track.identity.source.drive_id,
                            track.identity.item_id,
                            track
                                .display_path
                                .as_ref()
                                .map_or("(path unavailable)", |path| path.0.as_str())
                        );
                        if verbose {
                            println!(
                                "  title: {}; state: {:?}",
                                track.title.as_deref().unwrap_or("(untitled)"),
                                track.state
                            );
                        }
                    }
                }
            })?;
        }
    }
    Ok(())
}

async fn open_service(
    pool: &SqlitePool,
    client_id: Option<&str>,
    session_only: bool,
) -> anyhow::Result<CloudService> {
    let configured_client_id = if client_id.filter(|value| !value.trim().is_empty()).is_none() {
        Some(crate::config::load().onedrive.client_id)
    } else {
        None
    };
    let client_id = resolve_client_id(client_id, configured_client_id.as_deref()).ok_or_else(|| {
            anyhow::anyhow!(
                "OneDrive sign-in unavailable: Music Minder's publisher must configure its Microsoft application client ID. Personal OneDrive users do not need an Entra tenant; --client-id / MUSIC_MINDER_ONEDRIVE_CLIENT_ID are developer overrides."
            )
        })?;
    let store = token_store(session_only)?;
    let service = CloudService::open(pool.clone(), OneDriveConfig::personal(client_id), store)
        .await
        .context("Could not initialize OneDrive support")?;
    if !service.has_restored_credentials() {
        tracing::debug!("OneDrive credential store is empty");
    }
    Ok(service)
}

fn resolve_client_id<'a>(
    explicit: Option<&'a str>,
    configured: Option<&'a str>,
) -> Option<&'a str> {
    explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| configured.map(str::trim).filter(|value| !value.is_empty()))
}

fn token_store(session_only: bool) -> anyhow::Result<Arc<dyn onedrive::TokenStore>> {
    platform_token_store(session_only).map_err(|error| {
        if matches!(error, onedrive::ProviderError::UnsupportedPlatform) && !session_only {
            anyhow::anyhow!(
                "Persistent OneDrive token storage requires Windows DPAPI on this platform; explicitly pass --session-only for memory-only use (credentials will not survive process exit)"
            )
        } else {
            anyhow::anyhow!("Could not initialize protected OneDrive token storage: {error}")
        }
    })
}

async fn prepare_remote_output(
    preferences: PlaybackPreferences,
    source: symphonium::player::RemoteSource,
    cancellation: &CancellationToken,
) -> anyhow::Result<PlaybackPlan> {
    let factory = source.factory.clone();
    let mut worker = tokio::task::spawn_blocking(move || plan_remote(preferences, &source));
    let plan = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            factory.cancel();
            let _cancelled_probe = worker.await.context("Cloud output probe worker failed")?;
            anyhow::bail!("Cloud playback preparation cancelled by Ctrl-C");
        }
        result = &mut worker => result.context("Cloud output probe worker failed")??,
    };
    if cancellation.is_cancelled() {
        factory.cancel();
        anyhow::bail!("Cloud playback preparation cancelled by Ctrl-C");
    }
    Ok(plan)
}

fn cancellation_token() -> CancellationToken {
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    cancellation
}

fn auth_error(error: onedrive::AuthError) -> anyhow::Error {
    match error {
        onedrive::AuthError::Cancelled => {
            anyhow::anyhow!("OneDrive sign-in cancelled by the user.")
        }
        onedrive::AuthError::Expired => {
            anyhow::anyhow!("OneDrive sign-in expired; run `music-minder cloud login` again.")
        }
        onedrive::AuthError::Declined => anyhow::anyhow!(
            "Microsoft sign-in was declined or rejected; sign in with your personal account again and approve Music Minder's read-only file access."
        ),
        error => anyhow::anyhow!(
            "OneDrive sign-in failed: {error}. Retry personal-account sign-in; Music Minder's publisher must verify its app registration if the problem persists."
        ),
    }
}

fn cloud_operation_error(
    error: anyhow::Error,
    cancelled_message: &'static str,
    actionable_context: &'static str,
) -> anyhow::Error {
    let cancelled = error.chain().any(|cause| {
        cause
            .downcast_ref::<onedrive::GraphError>()
            .is_some_and(|error| matches!(error, onedrive::GraphError::Cancelled))
    });
    if cancelled {
        anyhow::anyhow!("OneDrive operation cancelled by Ctrl-C; {cancelled_message}.")
    } else {
        error.context(actionable_context)
    }
}

fn emit<F>(json_output: bool, value: Value, text: F) -> anyhow::Result<()>
where
    F: FnOnce(),
{
    if json_output {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        text();
    }
    Ok(())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    use crate::cli::commands::{Cli, Commands};

    #[tokio::test]
    async fn cloud_output_probe_cancels_its_pending_reader_before_worker_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct PendingSource {
            reading: Arc<AtomicBool>,
            cancelled: Arc<AtomicBool>,
        }
        impl std::io::Read for PendingSource {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.reading.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(3);
                while !self.cancelled.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(std::io::Error::other("mock source cancelled or expired"))
            }
        }
        impl std::io::Seek for PendingSource {
            fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
                Ok(0)
            }
        }
        impl crate::player::MediaSource for PendingSource {
            fn is_seekable(&self) -> bool {
                true
            }
            fn byte_len(&self) -> Option<u64> {
                Some(1024)
            }
        }
        struct Factory {
            reading: Arc<AtomicBool>,
            cancelled: Arc<AtomicBool>,
        }
        impl symphonium::player::SourceFactory for Factory {
            fn open(
                &self,
            ) -> Result<Box<dyn crate::player::MediaSource>, symphonium::player::PlayerError>
            {
                Ok(Box::new(PendingSource {
                    reading: self.reading.clone(),
                    cancelled: self.cancelled.clone(),
                }))
            }
            fn cancel(&self) {
                self.cancelled.store(true, Ordering::Release);
            }
        }
        let reading = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let factory = Arc::new(Factory {
            reading: reading.clone(),
            cancelled: cancelled.clone(),
        });
        let cancellation = CancellationToken::new();
        let cancel_request = cancellation.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(1), async {
                while !reading.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("strict probe must start reading");
            cancel_request.cancel();
        });
        let started = Instant::now();
        let result = prepare_remote_output(
            PlaybackPreferences {
                output: crate::playback::OutputPreference::PreserveInteger,
                ..Default::default()
            },
            symphonium::player::RemoteSource {
                identity: "mock".into(),
                extension: Some("wav".into()),
                factory,
            },
            &cancellation,
        )
        .await;
        cancel_task.await.unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cancelled by Ctrl-C")
        );
        assert!(cancelled.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cloud_client_id_prefers_explicit_input_then_saved_public_setting() {
        assert_eq!(
            resolve_client_id(Some(" explicit "), Some("saved")),
            Some("explicit")
        );
        assert_eq!(resolve_client_id(None, Some(" saved ")), Some("saved"));
        assert_eq!(resolve_client_id(Some(" "), Some("saved")), Some("saved"));
        assert_eq!(resolve_client_id(None, Some(" ")), None);
    }

    #[test]
    fn cloud_cli_exposes_device_login_safe_listing_and_dry_run_options() {
        let cli = Cli::try_parse_from([
            "music-minder",
            "cloud",
            "--client-id",
            "public-client",
            "--json",
            "sync",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Cloud {
                client_id: Some(client_id),
                json: true,
                command: CloudCommands::Sync { dry_run: true },
                ..
            }) if client_id == "public-client"
        ));

        assert!(
            Cli::try_parse_from([
                "music-minder",
                "cloud",
                "select",
                "add",
                "opaque-folder",
                "--dry-run"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["music-minder", "cloud", "login", "--dry-run"]).is_ok());
    }

    #[test]
    fn status_logout_and_cloud_list_do_not_require_client_id() {
        for args in [
            vec!["music-minder", "cloud", "status"],
            vec!["music-minder", "cloud", "logout", "--dry-run"],
            vec!["music-minder", "cloud", "list", "--json"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
    }

    #[test]
    fn cancellation_and_auth_failures_have_actionable_cli_messages() {
        let cancelled = cloud_operation_error(
            anyhow::anyhow!(onedrive::GraphError::Cancelled),
            "sync was cancelled; the saved delta cursor was not advanced",
            "Run `music-minder cloud login`",
        );
        assert!(cancelled.to_string().contains("cancelled by Ctrl-C"));
        assert!(cancelled.to_string().contains("cursor was not advanced"));

        let expired = auth_error(onedrive::AuthError::Expired);
        assert!(expired.to_string().contains("cloud login"));
    }

    #[tokio::test]
    async fn local_status_and_sync_dry_run_do_not_mutate_cloud_catalog() {
        let pool = soundstore::db::init_db("sqlite::memory:").await.unwrap();
        let initial_sources = catalog::list_sources(&pool).await.unwrap();
        assert!(initial_sources.is_empty());

        run_command_async(
            pool.clone(),
            None,
            true,
            true,
            false,
            &CloudCommands::Status,
        )
        .await
        .unwrap();
        run_command_async(
            pool.clone(),
            None,
            true,
            true,
            false,
            &CloudCommands::Sync { dry_run: true },
        )
        .await
        .unwrap();
        run_command_async(
            pool.clone(),
            None,
            true,
            true,
            false,
            &CloudCommands::Select {
                command: SelectCommands::Add {
                    folder_id: "unverified-folder".into(),
                    dry_run: true,
                },
            },
        )
        .await
        .unwrap();

        assert!(catalog::list_sources(&pool).await.unwrap().is_empty());
        assert!(
            catalog::list_items(
                &pool,
                &soundstore::catalog::OneDriveSource {
                    account_namespace: "personal:drive".into(),
                    drive_id: "drive".into(),
                },
            )
            .await
            .unwrap()
            .is_empty()
        );
    }

    #[tokio::test]
    async fn cloud_play_dry_run_checks_selection_without_network_tokens_or_audio() {
        let pool = soundstore::db::init_db("sqlite::memory:").await.unwrap();
        let source = catalog::OneDriveSource {
            account_namespace: "account".into(),
            drive_id: "drive".into(),
        };
        catalog::upsert_source(&pool, &source, "OneDrive")
            .await
            .unwrap();
        catalog::set_selected_folders(&pool, &source, &["folder".into()])
            .await
            .unwrap();
        let identity = catalog::OneDriveIdentity {
            source: source.clone(),
            item_id: "item".into(),
        };
        catalog::apply_delta_page(
            &pool,
            &source,
            None,
            "cursor",
            &[
                catalog::CloudChange::Upsert(catalog::CloudItem {
                    identity: catalog::OneDriveIdentity {
                        source: source.clone(),
                        item_id: "folder".into(),
                    },
                    parent_item_id: None,
                    display_path: None,
                    title: Some("Music".into()),
                    kind: catalog::CloudItemKind::Folder,
                    c_tag: None,
                    e_tag: None,
                    size_bytes: None,
                    state: catalog::CloudItemState::Available,
                }),
                catalog::CloudChange::Upsert(catalog::CloudItem {
                    identity: identity.clone(),
                    parent_item_id: Some("folder".into()),
                    display_path: None,
                    title: Some("music.wav".into()),
                    kind: catalog::CloudItemKind::Track,
                    c_tag: Some("version".into()),
                    e_tag: None,
                    size_bytes: Some(100),
                    state: catalog::CloudItemState::Available,
                }),
            ],
        )
        .await
        .unwrap();
        let command = CloudCommands::Play {
            output: OutputArgs::default(),
            account: "account".into(),
            drive: "drive".into(),
            item: "item".into(),
            offline: false,
            dry_run: true,
            seek: 0.5,
        };
        run_command_async(pool.clone(), None, false, true, true, &command)
            .await
            .unwrap();
        assert_eq!(
            catalog::get_item(&pool, &identity)
                .await
                .unwrap()
                .unwrap()
                .c_tag
                .as_deref(),
            Some("version")
        );
        let strict_command = CloudCommands::Play {
            output: OutputArgs {
                output: crate::playback::OutputPreference::PreserveInteger,
                volume: 1.0,
            },
            account: "account".into(),
            drive: "drive".into(),
            item: "item".into(),
            offline: false,
            dry_run: true,
            seek: 0.0,
        };
        let error = run_command_async(pool.clone(), None, false, true, true, &strict_command)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("Cloud dry-run cannot verify"));
        let nonunity = CloudCommands::Play {
            output: OutputArgs {
                output: crate::playback::OutputPreference::PreserveInteger,
                volume: 0.5,
            },
            account: "account".into(),
            drive: "drive".into(),
            item: "item".into(),
            offline: false,
            dry_run: true,
            seek: 0.0,
        };
        assert!(
            run_command_async(pool.clone(), None, false, true, true, &nonunity)
                .await
                .unwrap_err()
                .to_string()
                .contains("unity volume")
        );
        let command = CloudCommands::Play {
            output: OutputArgs::default(),
            account: "different-account".into(),
            drive: "drive".into(),
            item: "item".into(),
            offline: false,
            dry_run: true,
            seek: 0.5,
        };
        assert!(
            run_command_async(pool, None, false, true, true, &command)
                .await
                .is_err()
        );
    }
}
