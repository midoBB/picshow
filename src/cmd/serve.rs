use anyhow::Result;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{self, Interval},
};

use tracing::{debug, error, info};

use crate::{
    cache::AppCache,
    clustering::ClusterBuilder,
    config::{AppConfig, ConfigManager},
    data::repository::MediaRepository,
    files::{command_handler::CommandHandler, processor::Processor, watcher},
    ipc::CommandChannels,
    server::api,
    settings::SettingsManager,
};

pub async fn handle_serve(config: &AppConfig, cli_port: Option<u16>) -> Result<()> {
    let config = Arc::new(config.clone().with_port(cli_port));
    if !port_is_available(config.port) {
        return Err(anyhow::anyhow!(
            "Port {} is already in use, Maybe another instance is running?",
            config.port
        ));
    }
    info!("PicShow {} is starting", env!("APP_VERSION"));
    let channels = CommandChannels::default();
    let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let processor_shutdown = shutdown_tx.subscribe();
    let command_shutdown = shutdown_tx.subscribe();
    let api_shutdown = shutdown_tx.subscribe();
    let backup_shutdown = shutdown_tx.subscribe();
    let watcher_shutdown = shutdown_tx.subscribe();

    // Initialize ConfigManager
    let config_manager = ConfigManager::new((*config).clone()).await?;

    let cache = AppCache::new(config.cache_size_mb as u64);
    let repository = Arc::new(MediaRepository::new(cache.clone(), config.clone()).await?);
    if let Ok(stats) = repository.get_stats().await {
        info!(
            "Loaded {} files ({} images, {} videos, {} favorites)",
            stats.count, stats.images, stats.videos, stats.favorites
        );
    }
    let status_tx = channels.status_tx.clone();
    let mut command_handler = CommandHandler::new(
        config.clone(),
        repository.clone(),
        channels.command_rx,
        channels.status_tx,
    );
    let processor = Processor::new(config.clone(), repository.clone());

    // Render again any thumbnail whose file is missing (e.g. after restoring a database-only
    // backup). In the background so startup isn't held up; scans run the same job afterwards.
    let thumbnail_processor = processor.clone();
    let thumbnail_shutdown = shutdown_tx.subscribe();
    let thumbnail_handle = tokio::spawn(async move {
        let mut shutdown_rx = thumbnail_shutdown;
        tokio::select! {
            result = thumbnail_processor.regenerate_missing_thumbnails() => {
                if let Err(e) = result {
                    error!("Failed to regenerate missing thumbnails: {:?}", e);
                }
            }
            _ = shutdown_rx.recv() => debug!("Stopping thumbnail regeneration"),
        }
    });

    let settings_manager = SettingsManager::new(config_manager.clone()).await;
    let auto_refresh_enabled = config.auto_refresh_enabled;
    let auto_refresh_duration = config.auto_refresh_duration; // Duration is in hours
    let processor_tick = if auto_refresh_enabled {
        // Convert hours to seconds
        Some(time::interval(Duration::from_secs(
            auto_refresh_duration as u64 * 3600,
        )))
    } else {
        None
    };
    let processor_semaphore = Semaphore::new(1);
    // Get a config change receiver for the processor
    let mut config_change_rx = config_manager.subscribe();

    let command_tx = channels.command_tx.clone();
    let status_rx = channels.status_rx;
    let api_command_tx = command_tx.clone();
    let processorer_handle = tokio::spawn(async move {
        let mut shutdown_rx = processor_shutdown;
        let command_rx = command_tx.subscribe();
        process_files(
            processor,
            processor_tick,
            processor_semaphore,
            &mut shutdown_rx,
            &mut config_change_rx,
            auto_refresh_enabled,
            status_tx,
            command_rx,
        )
        .await
    });
    // Pick up files as they arrive. The periodic scan stays on as the fallback, for what
    // the watcher can't see (network mounts) or loses (event overflow).
    let watcher_handle = tokio::spawn({
        let config = config.clone();
        let command_tx = api_command_tx.clone();
        async move {
            if let Err(e) = watcher::run_watcher(config, command_tx, watcher_shutdown).await {
                error!("File watcher not running, relying on periodic scans: {:#}", e);
            }
        }
    });
    let api_handle = tokio::spawn(api::run_server(
        config.clone(),
        repository.clone(),
        api_shutdown,
        api_command_tx,
        status_rx,
        settings_manager,
    ));
    let command_handle = tokio::spawn(async move {
        let mut shutdown_rx = command_shutdown;
        command_handler.run_command_handler(&mut shutdown_rx).await;
    });
    let mut backup_config_change_rx = config_manager.subscribe();
    let backup_config = config.clone();
    let backup_repository = repository.clone();
    let backup_handle = tokio::spawn(async move {
        let mut shutdown_rx = backup_shutdown;
        run_backup_scheduler(
            backup_config,
            backup_repository,
            &mut shutdown_rx,
            &mut backup_config_change_rx,
        )
        .await
    });
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    debug!("Shutting down...");
    shutdown_tx.send(())?;
    let _ = tokio::join!(
        processorer_handle,
        api_handle,
        command_handle,
        backup_handle,
        thumbnail_handle,
        watcher_handle
    );
    repository.cleanup().await?;
    Ok(())
}

fn backup_interval(config: &AppConfig) -> Option<Interval> {
    if !config.backup_scheduled_enabled {
        return None;
    }
    let seconds = (config.backup_interval_hours as u64)
        .saturating_mul(3600)
        .max(1);
    Some(time::interval(Duration::from_secs(seconds)))
}

async fn run_backup_scheduler(
    mut config: Arc<AppConfig>,
    repository: Arc<MediaRepository>,
    shutdown_rx: &mut tokio::sync::broadcast::Receiver<()>,
    config_change_rx: &mut tokio::sync::broadcast::Receiver<crate::config::ConfigChange>,
) {
    let mut enabled = config.backup_scheduled_enabled;
    let mut tick = backup_interval(&config);

    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                debug!("Shutting down backup scheduler");
                break;
            }
            config_result = config_change_rx.recv() => {
                if let Ok(config_change) = config_result {
                    config = Arc::new(config_change.config);
                    enabled = config.backup_scheduled_enabled;
                    tick = backup_interval(&config);
                    if enabled {
                        info!(
                            "Scheduled backups enabled with interval {} hours",
                            config.backup_interval_hours
                        );
                    } else {
                        info!("Scheduled backups disabled");
                    }
                } else {
                    debug!("Config change receiver error: channel closed");
                }
            }
            _ = async {
                match &mut tick {
                    Some(t) => t.tick().await,
                    None => std::future::pending().await,
                }
            }, if enabled => {
                run_scheduled_backup(&config, &repository).await;
            }
        }
    }
}

async fn run_scheduled_backup(config: &AppConfig, repository: &Arc<MediaRepository>) {
    let _file_lock = match crate::ipc::BackupFileLock::try_acquire().await {
        Ok(lock) => lock,
        Err(_) => {
            debug!("Skipping scheduled backup: another backup/restore is already in progress");
            return;
        }
    };

    let db_path = format!("{}picshow.db", &config.db_path);
    let destination = crate::data::backup_manager::backup_filename(&config.backup_folder_path);
    info!("Starting scheduled backup to {}", destination);

    // Integrity-check the source before pausing writes; on a multi-GB database
    // the check takes about as long as the copy itself.
    let manager = match crate::data::backup_manager::BackupManager::new(db_path).await {
        Ok(manager) => manager,
        Err(e) => {
            error!("Scheduled backup failed: {}", e);
            return;
        }
    };

    if let Err(e) = repository.lock_writes().await {
        error!("Scheduled backup: failed to lock writes: {}", e);
        return;
    }
    let snapshot = manager.snapshot(&destination).await;
    if let Err(e) = repository.unlock_writes().await {
        error!("Scheduled backup: failed to unlock writes: {}", e);
    }

    // Verify and publish the copy with writes running again.
    let backup_result = match snapshot {
        Ok(temp) => {
            let destination = std::path::PathBuf::from(&destination);
            tokio::task::spawn_blocking(move || {
                crate::data::backup_manager::finalize_snapshot(&temp, &destination)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
        }
        Err(e) => Err(e),
    };

    match backup_result {
        Ok(_) => {
            info!("Scheduled backup completed");
            if let Err(e) = crate::data::backup_manager::rotate_backups(
                &config.backup_folder_path,
                config.backup_retention_count,
            )
            .await
            {
                error!("Failed to rotate old backups: {}", e);
            }
        }
        Err(e) => {
            error!("Scheduled backup failed: {}", e);
        }
    }
}

async fn process_files(
    processor: Processor,
    mut tick: Option<Interval>,
    semaphore: Semaphore,
    shutdown_rx: &mut tokio::sync::broadcast::Receiver<()>,
    config_change_rx: &mut tokio::sync::broadcast::Receiver<crate::config::ConfigChange>,
    mut auto_refresh_enabled: bool,
    status_tx: tokio::sync::broadcast::Sender<crate::ipc::ProcessorStatus>,
    mut command_rx: tokio::sync::broadcast::Receiver<crate::ipc::ProcessorCommand>,
) -> Result<()> {
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                debug!("Shutting down processor");
                break Ok(());
            }
            command = command_rx.recv() => {
                if let Ok(crate::ipc::ProcessorCommand::ProcessPaths(paths)) = command {
                    let _permit = semaphore.acquire().await;
                    if _permit.is_err() {
                        continue;
                    }
                    process_changed_paths(&processor, paths, &status_tx).await;
                    continue;
                }
                if let Ok(crate::ipc::ProcessorCommand::TriggerScan) = command {
                    let _permit = semaphore.acquire().await;
                    if _permit.is_err() {
                        continue;
                    }
                    // Send processing started status
                    let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingStarted);
                    info!("Processing started");
                    let (media_files_count, _) = processor.process(shutdown_rx).await?;
                    info!("Processing complete: {} files found", media_files_count);
                    // Rebuild clusters after scan
                    rebuild_clusters(&processor).await;
                    // Recreate stats from actual data after scan
                    if let Err(e) = processor.repository.recreate_stats().await {
                        error!("Failed to recreate stats: {:?}", e);
                    }
                    // Send processing finished status
                    let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingFinished);
                    info!("Processing finished");
                }
            }
            config_result = config_change_rx.recv() => {
                if let std::result::Result::Ok(config_change) = config_result {
                    // Update auto_refresh_enabled state
                    auto_refresh_enabled = config_change.config.auto_refresh_enabled;

                    // Update the refresh interval if auto_refresh is enabled
                    if auto_refresh_enabled {
                        // Convert hours to seconds safely to avoid overflow
                        let duration_hours = config_change.config.auto_refresh_duration as u64;
                        let duration_seconds = duration_hours.saturating_mul(3600);
                        let new_duration = Duration::from_secs(duration_seconds);
                        tick = Some(time::interval(new_duration));
                        info!("Auto-refresh enabled with interval {} hours ({} seconds)", duration_hours, duration_seconds);
                    } else {
                        tick = None;
                        info!("Auto-refresh disabled");
                    }
                } else {
                    debug!("Config change receiver error: channel closed");
                }
            }
            _ = async {
                match &mut tick {
                    Some(t) => t.tick().await,
                    None => std::future::pending().await,
                }
            }, if auto_refresh_enabled => {
                let _permit = semaphore.acquire().await;
                if _permit.is_err() {
                    continue;
                }
                // Send processing started status
                let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingStarted);
                info!("Processing started");
                let (media_files_count, exit_option) = processor.process(shutdown_rx).await?;
                info!("Processing complete: {} files found", media_files_count);
                // Rebuild clusters after scan
                rebuild_clusters(&processor).await;
                // Recreate stats from actual data after scan
                if let Err(e) = processor.repository.recreate_stats().await {
                    error!("Failed to recreate stats: {:?}", e);
                }
                // Send processing finished status
                let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingFinished);
                info!("Processing finished");
                if exit_option.is_some() {
                    break Ok(());
                }
            }
        }
    }
}
fn port_is_available(port: u16) -> bool {
    match std::net::TcpListener::bind(format!("0.0.0.0:{}", port)) {
        Ok(listener) => {
            drop(listener);
            true
        }
        Err(_) => false,
    }
}

/// Handles files the watcher saw arrive or leave, without a full scan.
async fn process_changed_paths(
    processor: &Processor,
    paths: Vec<std::path::PathBuf>,
    status_tx: &tokio::sync::broadcast::Sender<crate::ipc::ProcessorStatus>,
) {
    let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingStarted);
    match processor.process_paths(paths).await {
        Ok(outcome) if outcome.changed() => {
            info!(
                "Watcher: {} file(s) added, {} removed",
                outcome.added, outcome.removed
            );
            if let Err(e) = processor.repository.recreate_stats().await {
                error!("Failed to recreate stats: {:?}", e);
            }
        }
        Ok(_) => {}
        Err(e) => error!("Failed to process changed files: {:?}", e),
    }
    let _ = status_tx.send(crate::ipc::ProcessorStatus::ProcessingFinished);
}

async fn rebuild_clusters(processor: &Processor) {
    let builder = ClusterBuilder::new(processor.repository.clone(), &processor.config);
    match builder.build_clusters(false, true).await {
        Ok(stats) => {
            info!(
                "Cluster rebuild complete: {} clusters, {} images clustered",
                stats.clusters_created, stats.images_clustered
            );
        }
        Err(e) => {
            error!("Failed to rebuild clusters: {:?}", e);
        }
    }
}
