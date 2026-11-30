use crate::{
    config::{AppConfig, DuplicateHandling},
    data::{repository::MediaRepository, MediaFile, MediaType, UnfilledMediaFile},
    files::handler::get_mime_guess,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::{
    fs::{self, File},
    sync::{Mutex, Semaphore},
    time::Instant,
};
use tracing::{debug, error, info, warn};

use super::handler::Handler;
use walkdir::{DirEntry, WalkDir};

#[derive(Clone)]
pub struct Processor {
    pub(crate) config: Arc<AppConfig>,
    handler: Handler,
    pub(crate) repository: Arc<MediaRepository>,
    duplicate_path: Arc<PathBuf>,
    /// Held while missing thumbnails are being regenerated, so the startup run and a scan's
    /// run never redo each other's work.
    thumbnail_job: Arc<Mutex<()>>,
}

impl Processor {
    pub fn new(config: Arc<AppConfig>, repository: Arc<MediaRepository>) -> Self {
        Self {
            config: config.clone(),
            handler: Handler::new(config.clone()),
            repository,
            duplicate_path: Arc::new(
                PathBuf::from(config.clone().folder_path.as_str()).join("duplicates"),
            ),
            thumbnail_job: Arc::new(Mutex::new(())),
        }
    }

    pub async fn process(
        &self,
        shutdown_rx: &mut tokio::sync::broadcast::Receiver<()>,
    ) -> Result<(u32, Option<()>)> {
        info!("Starting processing files");
        info!("Folder path: {}", self.config.folder_path);
        info!(
            "Duplicate path: {}",
            self.duplicate_path.as_path().display()
        );
        ensure_path(self.duplicate_path.clone()).await?;

        // Track processed hashes for cleanup phase
        let processed_hashes: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let final_processed_hashes = processed_hashes.clone();

        let folder = PathBuf::from(self.config.clone().folder_path.as_str());
        let concurrency_max = self.config.concurrency as usize;
        let semaphore = Arc::new(Semaphore::new(concurrency_max));

        let entries = WalkDir::new(folder.clone())
            .max_depth(1)
            .into_iter()
            .filter_entry(|e| !is_hidden(e))
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file());
        let progress_counter = Arc::new(AtomicUsize::new(0));
        let last_update = Arc::new(Mutex::new(Instant::now()));

        let mut media_stream = futures::stream::iter(entries)
            .map(|entry| {
                let semaphore_clone = semaphore.clone();
                let processed_hashes_clone = processed_hashes.clone();
                let progress_counter = progress_counter.clone();
                let last_update = last_update.clone();
                async move {
                    let entry_arc = Arc::new(entry);
                    let _permit = semaphore_clone.acquire().await?;
                    let res = self
                        .process_file(entry_arc.path(), processed_hashes_clone)
                        .await;
                    if let Err(ref error) = res {
                        let filename = entry_arc
                            .clone()
                            .file_name()
                            .to_os_string()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("Couldn't get filename"))?;
                        error!("Error processing file {}: {}", filename, error);
                    } else {
                        let new_count = progress_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut last_update_time = last_update.lock().await;
                        let now = Instant::now();
                        if now.duration_since(*last_update_time).as_secs() >= 60 {
                            info!("Progress update: {} files processed", new_count);
                            progress_counter.store(0, Ordering::SeqCst);
                            *last_update_time = now;
                        }
                    }
                    res
                }
            })
            .buffer_unordered(concurrency_max);
        let mut media_files = 0u32;
        let exit_option: Option<()>;
        loop {
            tokio::select! {
                next = media_stream.next() => {
                    if let Some(result) = next {
                        if result.is_ok() {
                            media_files += 1;
                        }
                    } else {
                        exit_option = None;
                        break;
                    }
                },
                Ok(()) = shutdown_rx.recv() => {
                    debug!("Received shutdown signal, stopping file processing");
                    exit_option = Some(());
                    break;
                }
            }
        }
        self.handle_non_exsiting_files(final_processed_hashes)
            .await?;
        if exit_option.is_none() {
            // Self-heal thumbnails lost since the last scan (e.g. a restored backup).
            if let Err(e) = self.regenerate_missing_thumbnails().await {
                error!("Failed to regenerate missing thumbnails: {:?}", e);
            }
        }
        info!("Finished processing files");
        Ok((media_files, exit_option))
    }
    async fn process_file(
        &self,
        path: &Path,
        processed_hashes: Arc<Mutex<HashSet<String>>>,
    ) -> Result<MediaFile> {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("Couldn't get filename"))?;
        let file_path = path.to_str().ok_or(anyhow::anyhow!("Invalid path"))?;
        let file = File::open(file_path).await?;
        let metadata = file.metadata().await?;
        let created_at = chrono::Utc::now();
        let last_modified: DateTime<Utc> = metadata.modified()?.into();
        let size = metadata.len() as i64;
        let key = self.handler.generate_key(file_path).await?;

        // Check if file exists and hasn't been modified
        if let Ok(existing_file) = self
            .repository
            .get_file_by_filename(filename.as_str(), false)
            .await
        {
            let existing_file: UnfilledMediaFile = existing_file.into();
            if existing_file.hash == key && existing_file.last_modified == last_modified {
                debug!(
                    "File {} has not been modified since last processing, skipping",
                    filename
                );
                // Add to processed hashes for cleanup
                processed_hashes.lock().await.insert(key);

                // Backfill perceptual hashes for existing images that don't have them
                if existing_file.media_type == MediaType::Image {
                    let media_file_id = existing_file.id;
                    if !self
                        .repository
                        .has_missing_perceptual_hashes(media_file_id)
                        .await
                        .unwrap_or(true)
                    {
                        debug!("Image {} already has perceptual hashes, skipping", filename);
                        return Ok(MediaFile::Unfilled(existing_file));
                    }
                    if let Ok(features) = self.handler.compute_perceptual_hashes(file_path).await {
                        if !features.is_empty() {
                            if let Err(e) = self
                                .repository
                                .update_image_perceptual_hashes(media_file_id, &features)
                                .await
                            {
                                warn!(
                                    "Failed to backfill perceptual hashes for {}: {}",
                                    filename, e
                                );
                            } else {
                                debug!(
                                    "Backfilled perceptual hashes for existing image {}",
                                    filename
                                );
                                // Trigger incremental clustering for the newly hashed image
                                if let Ok(actual_image_id) =
                                    self.repository.resolve_image_id(media_file_id).await
                                {
                                    let builder = crate::clustering::ClusterBuilder::new(
                                        self.repository.clone(),
                                        &self.config,
                                    );
                                    if let Err(e) = builder
                                        .add_to_clusters_multi(actual_image_id, &features)
                                        .await
                                    {
                                        warn!(
                                            "Failed to cluster backfilled image {}: {}",
                                            filename, e
                                        );
                                    }
                                } else {
                                    warn!(
                                        "Failed to resolve image ID for backfilled image {}",
                                        filename
                                    );
                                }
                            }
                        }
                    }
                }

                return Ok(MediaFile::Unfilled(existing_file));
            }
        }

        debug!("Processing new file {}", filename);
        let mime = get_mime_guess(file_path).await?;
        let file = UnfilledMediaFile {
            id: uuid::Uuid::now_v7(),
            hash: key.clone(),
            created_at,
            filename: filename.clone(),
            size,
            media_type: mime.clone(),
            last_modified,
            media: None,
            mime_type: None,
            is_favorite: false,
        };

        let file = match mime {
            MediaType::Image => self.handler.clone().handle_new_image(file, file_path).await,
            MediaType::Video => self.handler.clone().handle_new_video(file, file_path).await,
        }?;

        // Use the new upsert method to handle duplicates atomically
        match self.repository.upsert_file(file.clone()).await {
            Ok(media_file) => {
                // Add to processed hashes for cleanup
                processed_hashes.lock().await.insert(key);
                Ok(media_file)
            }
            Err(e) if e.to_string().contains("Duplicate file detected") => {
                // Handle duplicate based on configuration
                match self.config.duplicate_handling {
                    DuplicateHandling::MoveToFolder => {
                        // Try to get the original file for moving
                        if let Ok(original_file) =
                            self.repository.get_file_by_hash(key.clone(), false).await
                        {
                            let original_file: UnfilledMediaFile = original_file.into();
                            self.handle_duplicate_file(
                                filename.as_str(),
                                original_file.filename.as_str(),
                            )
                            .await?;
                        }
                    }
                    DuplicateHandling::Delete => {
                        let file_path =
                            PathBuf::from(self.config.folder_path.as_str()).join(&filename);
                        if let Err(delete_err) = fs::remove_file(file_path).await {
                            error!(
                                "Failed to delete duplicate file {}: {}",
                                filename, delete_err
                            );
                        }
                    }
                    DuplicateHandling::Skip => {
                        debug!("Skipping duplicate file: {}", filename);
                    }
                }
                Err(anyhow::anyhow!("Found duplicate file: {}", filename))
            }
            Err(e) => Err(e),
        }
    }

    /// Brings the library in line with specific paths in the media folder that changed:
    /// a path that is gone has its record removed, one that is there is processed like a
    /// scan would. Everything else is left alone, so this is cheap enough to run for each
    /// new photo. Paths outside the folder (or not directly in it) are ignored.
    pub async fn process_paths(&self, paths: Vec<PathBuf>) -> Result<PathsOutcome> {
        let folder = PathBuf::from(self.config.folder_path.as_str());
        let mut present = Vec::new();
        let mut removed = 0;
        let mut seen = HashSet::new();
        for path in paths {
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || !seen.insert(name.clone()) {
                continue;
            }
            let path = folder.join(&name);
            match fs::metadata(&path).await {
                Ok(m) if m.is_file() => present.push(path),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Removals first, so a rename (old name gone, new name present) is seen
                    // as a move and not as the new name being a duplicate of the old one.
                    if self.forget_file(&name).await? {
                        removed += 1;
                    }
                }
                Err(e) => warn!("Could not inspect {}: {}", path.display(), e),
            }
        }

        let hashes: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let concurrency = (self.config.concurrency as usize).max(1);
        let inserted: Vec<Inserted> = futures::stream::iter(present)
            .map(|path| {
                let hashes = hashes.clone();
                async move {
                    match self.process_file(&path, hashes).await {
                        Ok(MediaFile::Filled(file)) => Some(Inserted { path, file }),
                        Ok(MediaFile::Unfilled(_)) => None,
                        Err(e) => {
                            debug!("Not adding {}: {}", path.display(), e);
                            None
                        }
                    }
                }
            })
            .buffer_unordered(concurrency)
            .filter_map(|r| async move { r })
            .collect()
            .await;

        let mut added = 0;
        for Inserted { path, file } in inserted {
            added += 1;
            if file.media_type == MediaType::Image {
                self.cluster_new_image(file.id, &path).await;
            }
        }
        Ok(PathsOutcome { added, removed })
    }

    /// Drops the record for `filename` if there is one. Returns whether there was.
    async fn forget_file(&self, filename: &str) -> Result<bool> {
        let Ok(file) = self.repository.get_file_by_filename(filename, false).await else {
            return Ok(false);
        };
        let file: UnfilledMediaFile = file.into();
        self.repository.batch_delete_files(vec![file.id]).await?;
        info!("{} is gone, removed it from the library", filename);
        Ok(true)
    }

    /// Puts a freshly added image into the existing clusters, as the backfill does.
    async fn cluster_new_image(&self, media_file_id: uuid::Uuid, path: &Path) {
        let Some(path) = path.to_str() else { return };
        let result: Result<()> = async {
            let features = self.handler.compute_perceptual_hashes(path).await?;
            if features.is_empty() {
                return Ok(());
            }
            let image_id = self.repository.resolve_image_id(media_file_id).await?;
            crate::clustering::ClusterBuilder::new(self.repository.clone(), &self.config)
                .add_to_clusters_multi(image_id, &features)
                .await
        }
        .await;
        if let Err(e) = result {
            warn!("Failed to cluster new image {}: {}", path, e);
        }
    }

    /// Renders again every thumbnail whose file is missing, from the original in the media
    /// folder, at the size already recorded for it. Returns how many were regenerated.
    /// A file whose original is gone or unreadable is logged and skipped.
    pub async fn regenerate_missing_thumbnails(&self) -> Result<usize> {
        let Ok(_running) = self.thumbnail_job.try_lock() else {
            debug!("Thumbnail regeneration is already running");
            return Ok(0);
        };
        let missing = self.repository.thumbnails_missing_files().await?;
        if missing.is_empty() {
            return Ok(0);
        }
        info!("Regenerating {} missing thumbnails", missing.len());
        let folder = PathBuf::from(self.config.folder_path.as_str());
        let concurrency = (self.config.concurrency as usize).max(1);
        let regenerated = AtomicUsize::new(0);
        futures::stream::iter(missing)
            .for_each_concurrent(concurrency, |m| {
                let path = folder.join(&m.filename);
                let regenerated = &regenerated;
                async move {
                    let result = async {
                        let path = path
                            .to_str()
                            .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8"))?;
                        let data = self
                            .handler
                            .regenerate_thumbnail(
                                path,
                                &m.media_type,
                                m.width,
                                m.height,
                                m.duration_secs,
                            )
                            .await?;
                        self.repository.store_thumbnail_file(m.id, &data).await
                    }
                    .await;
                    match result {
                        Ok(()) => {
                            regenerated.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => warn!("Could not regenerate thumbnail for {}: {}", m.filename, e),
                    }
                }
            })
            .await;
        let regenerated = regenerated.into_inner();
        info!("Regenerated {regenerated} thumbnails");
        Ok(regenerated)
    }

    async fn handle_duplicate_file(&self, filename: &str, original_filename: &str) -> Result<()> {
        info!("Duplicate file found: {}", filename);
        let duplicate_path = self.duplicate_path.join(filename);
        info!(
            "Moving file to duplicate path: {}, original file: {}",
            duplicate_path.as_path().display(),
            original_filename
        );
        fs::rename(
            PathBuf::from(self.config.clone().folder_path.as_str()).join(filename),
            duplicate_path.as_path(),
        )
        .await?;
        Ok(())
    }

    async fn handle_non_exsiting_files(
        &self,
        processed_hashes: Arc<Mutex<HashSet<String>>>,
    ) -> Result<()> {
        let hashes = processed_hashes
            .lock()
            .await
            .iter()
            .cloned()
            .collect::<Vec<String>>();
        self.repository
            .remove_non_existing_files_by_hashes(hashes)
            .await
    }
}

pub(crate) async fn ensure_path(duplicate_path: Arc<PathBuf>) -> Result<()> {
    fs::create_dir_all(duplicate_path.as_path()).await?;
    Ok(())
}
fn is_hidden(entry: &DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .map(|s| s.starts_with("."))
        .unwrap_or(false)
}

/// What `Processor::process_paths` changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathsOutcome {
    pub added: usize,
    pub removed: usize,
}

impl PathsOutcome {
    pub fn changed(&self) -> bool {
        self.added + self.removed > 0
    }
}

struct Inserted {
    path: PathBuf,
    file: crate::data::FilledMediaFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DeleteMode {
    MoveToTrash,
    DeletePermanently,
}
