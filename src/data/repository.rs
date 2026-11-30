use anyhow::Result;
use base64::{prelude::BASE64_STANDARD, Engine as _};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    Row,
};
use std::borrow::Borrow;
use std::str::FromStr as _;
use std::time::Duration;
use std::{path::Path, sync::Arc};
use tokio::fs;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, trace};
use uuid::Uuid;

use super::*;
use crate::cache::{self, AppCache};
use crate::clustering::features::ImageFeatures;
use crate::config::AppConfig;
use crate::server::FilledFileQuery;

use super::listing_index::{Entry, ListingIndex, Snapshot};
use super::thumbnail_store::ThumbnailStore;

/// Thumbnail bytes live in the `ThumbnailStore`; the `thumbnails.data` column is kept (so old
/// databases and the schema stay valid) but written empty. Rows from before the move still
/// hold their bytes until `migrate_thumbnails_to_files` has run.
const NO_BLOB: &[u8] = &[];

#[derive(Clone, Debug)]
pub struct MediaRepository {
    read_pool: sqlx::SqlitePool,
    write_pool: Arc<sqlx::SqlitePool>,
    write_semaphore: Arc<Semaphore>,
    lock_semaphore: Arc<Semaphore>,
    cache: AppCache,
    thumbs: ThumbnailStore,
    listing: Arc<ListingIndex>,
}

impl MediaRepository {
    pub async fn new(cache: AppCache, config: Arc<AppConfig>) -> Result<Self> {
        match Self::try_new(cache.clone(), config.clone()).await {
            Ok(repo) => Ok(repo),
            Err(e) => {
                error!(
                    "Database failed to open cleanly: {}. Attempting automatic restore from the latest verified backup...",
                    e
                );
                if let Err(restore_err) = Self::restore_from_latest_backup(&config).await {
                    error!("Automatic restore from backup failed: {}", restore_err);
                    return Err(e);
                }
                info!("Restored database from backup, retrying startup");
                Self::try_new(cache, config).await
            }
        }
    }

    /// Find the newest backup in `config.backup_folder_path` that passes an
    /// integrity check, and copy it over the primary database file. The existing
    /// (unopenable/corrupt) file is preserved alongside as `picshow.db.corrupt-<ts>`
    /// rather than deleted, so there's forensic evidence of what went wrong.
    async fn restore_from_latest_backup(config: &AppConfig) -> Result<()> {
        let db_path = format!("{}picshow.db", &config.db_path);
        let candidates = super::backup_manager::list_backups(&config.backup_folder_path)?;

        for candidate in &candidates {
            if super::backup_manager::verify_database_file(candidate).is_err() {
                continue;
            }

            info!(
                "Restoring database from verified backup: {}",
                candidate.display()
            );

            if Path::new(&db_path).exists() {
                let corrupt_marker = format!(
                    "{}.corrupt-{}",
                    db_path,
                    chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")
                );
                fs::rename(&db_path, &corrupt_marker).await?;
                info!("Preserved corrupt database as {}", corrupt_marker);
            }

            fs::copy(candidate, &db_path).await?;
            let _ = fs::remove_file(format!("{}-journal", db_path)).await;

            return Ok(());
        }

        anyhow::bail!(
            "No verified-good backup found among {} candidate(s) in {}",
            candidates.len(),
            config.backup_folder_path
        );
    }

    async fn try_new(cache: AppCache, config: Arc<AppConfig>) -> Result<Self> {
        let db_path = format!("{}picshow.db", &config.db_path);
        ensure_dir(db_path.as_str()).await?;
        let url_db_path = &format!("sqlite://{}", db_path);
        let read_options = super::apply_sqlx_pragmas(
            SqliteConnectOptions::from_str(&format!("{}?mode=ro", url_db_path))?,
            false,
        );
        let write_options =
            super::apply_sqlx_pragmas(SqliteConnectOptions::from_str(url_db_path)?, true);
        let read_pool = SqlitePoolOptions::new()
            .max_connections(10)
            .min_connections(2)
            .acquire_timeout(Duration::from_secs(30))
            .idle_timeout(Some(Duration::from_secs(600)))
            .test_before_acquire(true)
            .connect_with(read_options)
            .await?;

        let write_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(30))
            .idle_timeout(Some(Duration::from_secs(600)))
            .test_before_acquire(true)
            .connect_with(write_options)
            .await?;

        let repo = Self {
            read_pool,
            write_pool: Arc::new(write_pool),
            write_semaphore: Arc::new(Semaphore::new(1)),
            lock_semaphore: Arc::new(Semaphore::new(1)),
            cache,
            listing: Arc::new(ListingIndex::default()),
            thumbs: ThumbnailStore::new(
                Path::new(&db_path)
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("thumbs"),
            ),
        };

        repo.init_schema().await?;
        repo.check_database_integrity().await?;
        Ok(repo)
    }

    fn get_read_conn(&self) -> &sqlx::SqlitePool {
        &self.read_pool
    }

    async fn get_write_conn(&self) -> Result<Arc<sqlx::SqlitePool>> {
        // Waits, with no timeout, while a backup holds the write permit (see
        // lock_writes). A backup of a multi-GB database can take minutes, and a
        // fixed timeout turned every write in that window into an error.
        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to acquire write semaphore: {}", e))?;
        Ok(Arc::clone(&self.write_pool))
    }

    async fn init_schema(&self) -> Result<()> {
        sqlx::migrate!("./migrations")
            .run(self.get_write_conn().await?.borrow())
            .await?;
        Ok(())
    }

    pub async fn check_database_integrity(&self) -> Result<()> {
        info!("Checking database integrity...");
        super::verify_sqlx_journal_mode(self.get_read_conn()).await?;
        super::check_sqlx_integrity(self.get_read_conn())
            .await
            .map_err(|e| {
                error!("Database integrity check failed: {}", e);
                anyhow::anyhow!(
                    "Database integrity check failed. Refusing to start; restore from a verified backup. {}",
                    e
                )
            })?;
        info!("Database integrity checks passed");
        Ok(())
    }

    /// Files whose thumbnail has neither a legacy in-row copy nor a file on disk, for example
    /// after restoring a database-only backup. Thumbnails are derived data, so these can be
    /// rendered again from the original.
    pub async fn thumbnails_missing_files(&self) -> Result<Vec<MissingThumbnail>> {
        let rows = sqlx::query(
            r#"SELECT mf.filename, mf.media_type,
                      t.id AS thumbnail_id, t.width AS thumb_width, t.height AS thumb_height,
                      COALESCE(v.duration_ms, 0) AS duration_ms
               FROM media_files mf
               LEFT JOIN media_images mi ON mf.id = mi.media_id
               LEFT JOIN images i ON mi.image_id = i.id
               LEFT JOIN media_videos mv ON mf.id = mv.media_id
               LEFT JOIN videos v ON mv.video_id = v.id
               JOIN thumbnails t ON t.id = COALESCE(i.thumbnail_id, v.thumbnail_id)
               WHERE length(t.data) = 0"#,
        )
        .fetch_all(self.get_read_conn())
        .await?;
        let candidates: Vec<MissingThumbnail> = rows
            .iter()
            .map(|row| MissingThumbnail {
                id: row.get("thumbnail_id"),
                filename: row.get("filename"),
                media_type: row.get("media_type"),
                width: row.get("thumb_width"),
                height: row.get("thumb_height"),
                duration_secs: row.get::<i64, _>("duration_ms") as u64,
            })
            .collect();
        let ids = candidates.iter().map(|c| c.id).collect();
        let missing: std::collections::HashSet<Uuid> =
            self.thumbs.retain_missing(ids).await?.into_iter().collect();
        Ok(candidates
            .into_iter()
            .filter(|c| missing.contains(&c.id))
            .collect())
    }

    /// Writes a thumbnail's file again; its database row is already in place.
    pub async fn store_thumbnail_file(&self, id: Uuid, data: &[u8]) -> Result<()> {
        self.thumbs.put(&id, data).await
    }

    /// Thumbnail bytes for `id`: the legacy in-database copy if one is still there,
    /// otherwise the file. A missing thumbnail yields empty bytes (and a warning) rather
    /// than failing the whole request that happened to need it.
    async fn thumb_bytes(&self, id: Uuid, db_data: Vec<u8>) -> Vec<u8> {
        if !db_data.is_empty() {
            return db_data;
        }
        match self.thumbs.get(&id).await {
            Ok(Some(data)) => data,
            Ok(None) => {
                tracing::warn!(thumbnail = %id, "thumbnail file is missing");
                Vec::new()
            }
            Err(e) => {
                error!(thumbnail = %id, "failed to read thumbnail file: {e:?}");
                Vec::new()
            }
        }
    }

    /// Deleting a media file only cascades to the join tables, so its video row and its
    /// thumbnail used to be kept forever. Drops videos no media file points at and
    /// thumbnails no image or video points at, together with their files.
    /// Returns (images deleted, videos deleted, thumbnails deleted).
    pub async fn purge_orphaned_media(&self) -> Result<(i64, u64, usize)> {
        // Orphaned images (and their cluster members) first: they are what keeps most
        // thumbnails referenced after their file is gone.
        let (_, images) = self.cleanup_orphaned_data().await?;
        let write = self.get_write_conn().await?;
        let videos = sqlx::query(
            "DELETE FROM videos WHERE id NOT IN (SELECT video_id FROM media_videos)",
        )
        .execute(&*write)
        .await?
        .rows_affected();

        let orphan_ids: Vec<Uuid> = sqlx::query_scalar(
            r#"SELECT id FROM thumbnails WHERE id NOT IN (
                   SELECT thumbnail_id FROM images WHERE thumbnail_id IS NOT NULL
                   UNION
                   SELECT thumbnail_id FROM videos WHERE thumbnail_id IS NOT NULL
               )"#,
        )
        .fetch_all(&*write)
        .await?;
        // Chunked so a large purge doesn't become one huge journaled transaction.
        for chunk in orphan_ids.chunks(500) {
            let placeholders = ["?"].repeat(chunk.len()).join(",");
            let sql = format!("DELETE FROM thumbnails WHERE id IN ({placeholders})");
            chunk
                .iter()
                .fold(sqlx::query(&sql), |q, id| q.bind(id))
                .execute(&*write)
                .await?;
        }
        for id in &orphan_ids {
            self.thumbs.remove(id).await?;
        }
        Ok((images, videos, orphan_ids.len()))
    }

    async fn purge_after_delete(&self) {
        if let Err(e) = self.purge_orphaned_media().await {
            error!("Failed to purge orphaned media after delete: {e:?}");
        }
    }

    /// Removes thumbnail files no row refers to (left by a rolled-back insert, say).
    pub(crate) async fn sweep_orphan_thumbnail_files(&self, min_age: Duration) -> Result<usize> {
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM thumbnails")
            .fetch_all(self.get_read_conn())
            .await?;
        self.thumbs.sweep(ids.into_iter().collect(), min_age).await
    }

    /// One-off move of thumbnail bytes from the database into the thumbnail store.
    ///
    /// Resumable and crash-safe: each file is fsynced before its row is blanked, and a
    /// row that still holds bytes is simply picked up again. Run with the server stopped.
    pub async fn migrate_thumbnails_to_files(&self) -> Result<()> {
        use futures::{StreamExt, TryStreamExt};

        let (images, videos, thumbnails) = self.purge_orphaned_media().await?;
        info!(
            "Removed {images} orphaned images, {videos} orphaned videos and {thumbnails} unreferenced thumbnails"
        );

        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM thumbnails WHERE length(data) > 0")
                .fetch_one(self.get_read_conn())
                .await?;
        info!("Moving {total} thumbnails out of the database");

        let mut last_rowid = 0i64;
        let mut moved = 0usize;
        loop {
            let rows = sqlx::query(
                "SELECT rowid, id, data FROM thumbnails
                 WHERE rowid > ? AND length(data) > 0 ORDER BY rowid LIMIT 100",
            )
            .bind(last_rowid)
            .fetch_all(self.get_read_conn())
            .await?;
            if rows.is_empty() {
                break;
            }
            let mut batch: Vec<(Uuid, Vec<u8>)> = Vec::with_capacity(rows.len());
            for row in &rows {
                last_rowid = row.get("rowid");
                batch.push((row.get("id"), row.get("data")));
            }
            futures::stream::iter(batch.iter())
                .map(|(id, data)| self.thumbs.put(id, data))
                .buffer_unordered(8)
                .try_collect::<Vec<_>>()
                .await?;

            let mut tx = self.get_write_conn().await?.begin().await?;
            for (id, _) in &batch {
                sqlx::query("UPDATE thumbnails SET data = X'' WHERE id = ?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;

            moved += batch.len();
            info!("Moved {moved}/{total} thumbnails");
        }

        let swept = self.sweep_orphan_thumbnail_files(Duration::ZERO).await?;
        info!("Moved {moved} thumbnails; removed {swept} stray files. Reclaiming database space...");
        self.perform_maintenance().await
    }

    pub async fn perform_maintenance(&self) -> Result<()> {
        use tracing::{debug, info};

        info!("Starting database maintenance...");

        debug!("Performing incremental vacuum...");
        sqlx::query("PRAGMA incremental_vacuum")
            .execute(self.get_write_conn().await?.borrow())
            .await?;

        debug!("Removing stray thumbnail files...");
        match self
            .sweep_orphan_thumbnail_files(Duration::from_secs(600))
            .await
        {
            Ok(0) => {}
            Ok(n) => info!("Removed {n} stray thumbnail files"),
            Err(e) => error!("Failed to sweep thumbnail files: {e:?}"),
        }

        debug!("Analyzing database statistics...");
        sqlx::query("PRAGMA analyze")
            .execute(self.get_write_conn().await?.borrow())
            .await?;

        info!("Database maintenance completed");
        Ok(())
    }

    pub(crate) async fn cleanup(&self) -> Result<()> {
        debug!("Starting DB cleanup");
        {
            let _write_lock = self.write_semaphore.acquire().await?;
            trace!("Acquired write lock for cleanup");
        }

        trace!("Closing read connection pool...");
        self.read_pool.close().await;
        loop {
            if Arc::strong_count(&self.write_pool) == 1 {
                self.write_pool.close().await;
                break;
            } else {
                trace!("Write pool still has other references, skipping write pool cleanup");
                continue;
            }
        }

        debug!("Database cleanup completed");
        Ok(())
    }

    pub async fn get_app_state(&self, key: &str) -> Result<Option<String>> {
        let row = sqlx::query!("SELECT value FROM app_state WHERE key = ?", key)
            .fetch_optional(self.get_read_conn())
            .await?;
        Ok(row.map(|r| r.value))
    }

    pub async fn set_app_state(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query!(
            "INSERT OR REPLACE INTO app_state (key, value) VALUES (?, ?)",
            key,
            value
        )
        .execute(self.get_write_conn().await?.borrow())
        .await?;
        Ok(())
    }

    pub async fn remove_app_state(&self, key: &str) -> Result<()> {
        sqlx::query!("DELETE FROM app_state WHERE key = ?", key)
            .execute(self.get_write_conn().await?.borrow())
            .await?;
        Ok(())
    }

    pub async fn lock_writes(&self) -> Result<()> {
        trace!("Locking writes");
        // Acquire and intentionally leak the permit so the semaphore stays at 0
        // until unlock_writes() restores it. The previous code used `let _lock`
        // which dropped the guard immediately, leaking permits via add_permits()
        // and allowing concurrent lock_writes() to interleave.
        let permit = self
            .lock_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to acquire lock semaphore: {}", e))?;
        std::mem::forget(permit);

        // Take the single write permit and hold it until unlock_writes(), so new
        // writers queue in get_write_conn() rather than erroring out.
        self.write_semaphore
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to acquire write semaphore: {}", e))?
            .forget();

        // Wait a small duration for current operations to complete
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    }

    pub async fn unlock_writes(&self) -> Result<()> {
        debug!("Unlocking writes");
        // Guard against an unlock without a matching lock (e.g. a stray
        // /internal/unlock call), which would otherwise mint extra permits.
        if self.write_semaphore.available_permits() == 0 {
            self.write_semaphore.add_permits(1);
        }
        if self.lock_semaphore.available_permits() == 0 {
            self.lock_semaphore.add_permits(1);
        }
        Ok(())
    }
    async fn fetch_media(
        &self,
        media_file: UnfilledMediaFile,
        img_vid_id: uuid::Uuid,
        _thumb_id: uuid::Uuid,
    ) -> Result<FilledMediaFile> {
        // Single optimized query with JOIN to get both media and thumbnail data
        let query_str = match &media_file.media_type {
            MediaType::Image => {
                "SELECT i.id, i.width, i.height,
                        i.perceptual_hash, i.perceptual_hash_center, i.perceptual_hash_tl, i.perceptual_hash_tr, i.perceptual_hash_bl, i.perceptual_hash_br,
                        0 as duration_ms,
                        t.id as thumb_id, t.width as thumb_width, t.height as thumb_height, t.data as thumb_data
                 FROM images i JOIN thumbnails t ON i.thumbnail_id = t.id
                 WHERE i.id = ?"
            }
            MediaType::Video => {
                "SELECT v.id, v.width, v.height,
                        NULL as perceptual_hash, NULL as perceptual_hash_center, NULL as perceptual_hash_tl, NULL as perceptual_hash_tr, NULL as perceptual_hash_bl, NULL as perceptual_hash_br,
                        v.duration_ms,
                        t.id as thumb_id, t.width as thumb_width, t.height as thumb_height, t.data as thumb_data
                 FROM videos v JOIN thumbnails t ON v.thumbnail_id = t.id
                 WHERE v.id = ?"
            }
        };

        let row = sqlx::query(query_str)
            .bind(img_vid_id)
            .fetch_one(self.get_read_conn())
            .await?;

        let thumb_id: Uuid = row.get("thumb_id");
        let thumbnail = Thumbnail {
            id: thumb_id,
            width: row.get("thumb_width"),
            height: row.get("thumb_height"),
            data: self.thumb_bytes(thumb_id, row.get("thumb_data")).await,
        };

        let mime_type = match media_file.mime_type.clone() {
            Some(mime) => mime,
            None => return Err(anyhow::anyhow!("Missing mime_type for media file")),
        };

        match &media_file.media_type {
            MediaType::Image => {
                let image = Image {
                    id: row.get("id"),
                    width: row.get("width"),
                    height: row.get("height"),
                    perceptual_hash: row.try_get("perceptual_hash").ok(),
                    perceptual_hash_center: row.try_get("perceptual_hash_center").ok(),
                    perceptual_hash_tl: row.try_get("perceptual_hash_tl").ok(),
                    perceptual_hash_tr: row.try_get("perceptual_hash_tr").ok(),
                    perceptual_hash_bl: row.try_get("perceptual_hash_bl").ok(),
                    perceptual_hash_br: row.try_get("perceptual_hash_br").ok(),
                    perceptual_hash_256: None,
                    color_histogram: None,
                    thumbnail,
                };
                Ok(media_file.with_image(image, mime_type.clone()))
            }
            MediaType::Video => {
                let video = Video {
                    id: row.get("id"),
                    width: row.get("width"),
                    height: row.get("height"),
                    duration_ms: row.get::<i64, _>("duration_ms") as u64,
                    thumbnail,
                };
                Ok(media_file.with_video(video, mime_type.clone()))
            }
        }
    }

    async fn get_file(&self, find_by: FindBy, with_media: bool) -> Result<MediaFile> {
        let main_query = "SELECT id, hash, created_at, filename, size, media_type, last_modified, is_favorite, mime_type FROM media_files WHERE";
        let query = match find_by {
            FindBy::Id(_) => format!("{} id = ?", main_query),
            FindBy::Hash(_) => format!("{} hash = ?", main_query),
            FindBy::Filename(_) => format!("{} filename = ?", main_query),
        };

        let query_builder = match find_by {
            FindBy::Id(id) => sqlx::query_as::<_, UnfilledMediaFile>(&query).bind(id),
            FindBy::Hash(hash) => sqlx::query_as::<_, UnfilledMediaFile>(&query).bind(hash),
            FindBy::Filename(filename) => {
                sqlx::query_as::<_, UnfilledMediaFile>(&query).bind(filename)
            }
        };
        let media_file: UnfilledMediaFile = query_builder.fetch_one(self.get_read_conn()).await?;
        if !with_media {
            Ok(MediaFile::Unfilled(media_file))
        } else {
            let media_file_id = media_file.id;
            let media_file_type = media_file.media_type.clone();

            let (img_vid_id, thumb_id) = self
                .get_img_vid_thumb_ids(media_file_id, media_file_type)
                .await?;

            let media_file = self.fetch_media(media_file, img_vid_id, thumb_id).await?;
            Ok(MediaFile::Filled(media_file))
        }
    }

    async fn get_img_vid_thumb_ids(
        &self,
        media_file_id: Uuid,
        media_type: MediaType,
    ) -> Result<(Uuid, Uuid)> {
        let cache_key = cache::get_img_vid_thumb_cache_key(media_file_id, &media_type);
        if let Some(ids) = self.cache.get::<(Uuid, Uuid)>(cache_key.clone()).await {
            return Ok(ids);
        }
        let query = match media_type {
        MediaType::Image => "SELECT id, thumbnail_id FROM images LEFT JOIN media_images ON images.id = media_images.image_id WHERE media_images.media_id = ?",
        MediaType::Video => "SELECT id, thumbnail_id FROM videos LEFT JOIN media_videos ON videos.id = media_videos.video_id WHERE media_videos.media_id = ?",
    };

        let (img_vid_id, thumb_id) = sqlx::query_as::<_, (Uuid, Uuid)>(query)
            .bind(media_file_id)
            .fetch_one(self.get_read_conn())
            .await?;
        self.cache.set(cache_key, &(img_vid_id, thumb_id)).await;
        Ok((img_vid_id, thumb_id))
    }
    pub async fn resolve_image_id(&self, media_file_id: Uuid) -> Result<Uuid> {
        let image_id: Uuid =
            sqlx::query_scalar("SELECT image_id FROM media_images WHERE media_id = ?")
                .bind(media_file_id)
                .fetch_one(self.get_read_conn())
                .await?;
        Ok(image_id)
    }

    pub async fn get_file_by_id(&self, id: uuid::Uuid, with_media: bool) -> Result<MediaFile> {
        self.get_file(FindBy::Id(id), with_media).await
    }

    pub async fn get_file_by_hash(&self, hash: String, with_media: bool) -> Result<MediaFile> {
        self.get_file(FindBy::Hash(hash.clone()), with_media).await
    }
    pub async fn get_file_by_filename(
        &self,
        filename: &str,
        with_media: bool,
    ) -> Result<MediaFile> {
        self.get_file(FindBy::Filename(filename.to_string()), with_media)
            .await
    }

    pub async fn recreate_stats(&self) -> Result<()> {
        sqlx::query!(
            r#"UPDATE stats SET
                count = (SELECT COUNT(*) FROM media_files),
                images = (SELECT COUNT(*) FROM media_files WHERE media_type = 'Image'),
                videos = (SELECT COUNT(*) FROM media_files WHERE media_type = 'Video'),
                favorites = (SELECT COUNT(*) FROM media_files WHERE is_favorite = 1)
            WHERE id = 1"#
        )
        .execute(self.get_write_conn().await?.borrow())
        .await?;
        self.cache.invalidate_stats_cache();
        self.cache.invalidate_files_cache();
        Ok(())
    }

    pub async fn get_stats(&self) -> Result<Stats> {
        if let Some(stats) = self
            .cache
            .get::<Stats>(cache::STATS_CACHE_KEY.to_string())
            .await
        {
            return Ok(stats);
        }
        let stats = sqlx::query_as::<_, Stats>(
            "SELECT count, images, videos, favorites FROM stats LIMIT 1",
        )
        .fetch_one(self.get_read_conn())
        .await?;
        self.cache
            .set(cache::STATS_CACHE_KEY.to_string(), &stats)
            .await;
        Ok(stats)
    }
    pub async fn exists_by_name(&self, filename: &str) -> Result<bool> {
        // Optimized EXISTS query using COUNT with LIMIT for early termination
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM media_files WHERE filename = ? LIMIT 1",
        )
        .bind(filename)
        .fetch_one(self.get_read_conn())
        .await?
            > 0)
    }

    pub async fn exists_by_hash(&self, hash: String) -> Result<bool> {
        // Optimized EXISTS query using COUNT with LIMIT for early termination
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_files WHERE hash = ? LIMIT 1")
                .bind(hash)
                .fetch_one(self.get_read_conn())
                .await?
                > 0,
        )
    }

    pub async fn get_favorite_status(&self, file_id: Uuid) -> Result<bool> {
        let cache_key = cache::get_favorite_status_cache_key(&file_id);

        if let Some(status) = self.cache.get::<bool>(cache_key.clone()).await {
            debug!(
                "Cache hit for favorite status for file {} with status {}",
                file_id, status
            );
            return Ok(status);
        }

        // Optimized query with explicit type casting
        let is_fav: bool = sqlx::query_scalar("SELECT is_favorite FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_one(self.get_read_conn())
            .await?;
        self.cache.set(cache_key, &is_fav).await;
        Ok(is_fav)
    }
    pub async fn batch_delete_files(&self, file_ids: Vec<Uuid>) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }

        let mut tx = self.get_write_conn().await?.begin().await?;
        let placeholders = ["?"].repeat(file_ids.len()).join(",");

        // Optimized single query to get stats and delete in one operation using CTE
        let combined_query = format!(
            r#"WITH deleted_files AS (
                SELECT id, media_type, is_favorite, filename
                FROM media_files
                WHERE id IN ({})
            ),
            stats_calc AS (
                SELECT
                    COUNT(*) as total_count,
                    SUM(CASE WHEN media_type = 'Image' THEN 1 ELSE 0 END) as img_count,
                    SUM(CASE WHEN media_type = 'Video' THEN 1 ELSE 0 END) as vid_count,
                    SUM(CASE WHEN is_favorite = 1 THEN 1 ELSE 0 END) as fav_count
                FROM deleted_files
            )
            SELECT total_count, img_count, vid_count, fav_count FROM stats_calc"#,
            placeholders
        );

        let stats_row = file_ids
            .iter()
            .fold(sqlx::query(&combined_query), |builder, id| builder.bind(id))
            .fetch_one(&mut *tx)
            .await?;

        let count: i64 = stats_row.get("total_count");
        let img_count: i64 = stats_row.get("img_count");
        let vid_count: i64 = stats_row.get("vid_count");
        let fav_count: i64 = stats_row.get("fav_count");

        // Delete the files
        let delete_query = format!("DELETE FROM media_files WHERE id IN ({})", placeholders);
        file_ids
            .iter()
            .fold(sqlx::query(&delete_query), |builder, id| builder.bind(id))
            .execute(&mut *tx)
            .await?;

        // Update stats in single query
        sqlx::query!(
            "UPDATE stats SET count = count - ?, images = images - ?, videos = videos - ?, favorites = favorites - ? WHERE id = 1",
            count,
            img_count,
            vid_count,
            fav_count,
        )
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        // Cache invalidation
        self.cache.invalidate_stats_cache();
        let generation = self.cache.invalidate_files_cache();
        let gone: std::collections::HashSet<Uuid> = file_ids.iter().copied().collect();
        self.listing
            .apply(generation, |s| Some(s.without(generation, &gone)))
            .await;
        for file_id in &file_ids {
            self.cache.invalidate_file_cache(file_id);
            self.cache.invalidate_favorite_status_cache(file_id);
        }
        self.purge_after_delete().await;
        Ok(())
    }

    /// Atomically insert or update a file, handling duplicates gracefully
    /// Returns Ok(MediaFile) if successful, Err if file should be treated as duplicate
    pub async fn upsert_file(&self, media_file: FilledMediaFile) -> Result<MediaFile> {
        let mut tx = self.get_write_conn().await?.begin().await?;

        // Check if file with same hash exists
        let existing_by_hash: Option<UnfilledMediaFile> = sqlx::query_as::<_, UnfilledMediaFile>(
            "SELECT id, hash, created_at, filename, size, media_type, last_modified, is_favorite, mime_type FROM media_files WHERE hash = ?"
        )
        .bind(&media_file.hash)
        .fetch_optional(&mut *tx)
        .await?;

        // Check if file with same filename exists
        let existing_by_filename: Option<UnfilledMediaFile> = sqlx::query_as::<_, UnfilledMediaFile>(
            "SELECT id, hash, created_at, filename, size, media_type, last_modified, is_favorite, mime_type FROM media_files WHERE filename = ?"
        )
        .bind(&media_file.filename)
        .fetch_optional(&mut *tx)
        .await?;

        let mut updated_in_place = false;
        match (existing_by_hash, existing_by_filename) {
            (Some(mut existing_by_hash), _) => {
                // File with same hash exists - check if it's the same filename
                if existing_by_hash.filename == media_file.filename {
                    // Same file, check if it needs updating
                    if existing_by_hash.last_modified != media_file.last_modified {
                        updated_in_place = true;
                        // Update the existing file
                        self.update_file_in_transaction(
                            &mut tx,
                            existing_by_hash.id,
                            &media_file.filename,
                            media_file.last_modified,
                            media_file.size,
                        )
                        .await?;
                        existing_by_hash.last_modified = media_file.last_modified;
                        existing_by_hash.size = media_file.size;
                    }
                    tx.commit().await?;
                    if updated_in_place {
                        // size / last_modified appear in listings
                        self.cache.invalidate_files_cache();
                    }
                    return Ok(MediaFile::Unfilled(existing_by_hash));
                } else {
                    // Different filename but same hash - this is a duplicate
                    debug!(
                        "Duplicate detected: hash '{}' found in files '{}' and '{}'",
                        media_file.hash, existing_by_hash.filename, media_file.filename
                    );
                    tx.rollback().await?;
                    return Err(anyhow::anyhow!(
                        "Duplicate file detected: hash exists with different filename"
                    ));
                }
            }
            (None, Some(existing_by_filename)) => {
                // Same filename but different hash - file was modified
                debug!("File {} was modified, updating record", media_file.filename);
                self.delete_file_in_transaction(&mut tx, existing_by_filename.id)
                    .await?;
                // Continue to insert the new file
            }
            (None, None) => {
                // New file - continue with insertion
            }
        }

        // Insert the new file
        let result = match &media_file.media_type {
            MediaType::Image => {
                self.insert_image_in_transaction(&mut tx, media_file.clone())
                    .await
            }
            MediaType::Video => {
                self.insert_video_in_transaction(&mut tx, media_file.clone())
                    .await
            }
        };

        if result.is_err() {
            tx.rollback().await?;
            return result.map(|_| MediaFile::Filled(media_file));
        }

        tx.commit().await?;

        // Update cache
        self.cache.invalidate_stats_cache();
        self.cache.invalidate_files_cache();
        self.cache
            .invalidate_img_vid_thumb_cache(&media_file.id, &media_file.media_type);
        self.cache.invalidate_favorite_status_cache(&media_file.id);

        Ok(MediaFile::Filled(media_file))
    }

    pub async fn insert_file(&self, media_file: FilledMediaFile) -> Result<()> {
        let clone = media_file.clone();
        let result = match &media_file.media_type {
            MediaType::Image => self.insert_image(media_file).await,
            MediaType::Video => self.insert_video(media_file).await,
        };
        if result.is_ok() {
            self.cache.invalidate_stats_cache();
            self.cache.invalidate_files_cache();
            self.cache
                .invalidate_img_vid_thumb_cache(&clone.id, &clone.media_type);
            self.cache.invalidate_favorite_status_cache(&clone.id);
        }
        result
    }
    async fn insert_image_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        media_file: FilledMediaFile,
    ) -> Result<()> {
        debug!("Saving image to database {}", media_file.filename);
        let image = media_file.media.as_image().expect("Should be an image");

        // Insert thumbnail first
        let thumb_id = image.thumbnail.id;
        let thumb_width = image.thumbnail.width;
        let thumb_height = image.thumbnail.height;
        self.thumbs.put(&thumb_id, &image.thumbnail.data).await?;
        let thumb_data = NO_BLOB;
        sqlx::query!(
            r#"INSERT INTO thumbnails (id, width, height, data) VALUES (?, ?, ?, ?)"#,
            thumb_id,
            thumb_width,
            thumb_height,
            thumb_data,
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!(
            r#"INSERT INTO images (
                    id, width, height, thumbnail_id,
                    perceptual_hash, perceptual_hash_center, perceptual_hash_tl, perceptual_hash_tr, perceptual_hash_bl, perceptual_hash_br,
                    perceptual_hash_256, color_histogram
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            image.id,
            image.width,
            image.height,
            image.thumbnail.id,
            image.perceptual_hash,
            image.perceptual_hash_center,
            image.perceptual_hash_tl,
            image.perceptual_hash_tr,
            image.perceptual_hash_bl,
            image.perceptual_hash_br,
            image.perceptual_hash_256,
            image.color_histogram,
        )
            .execute(&mut **tx)
            .await?;

        let hash = &media_file.hash;
        let filename = &media_file.filename;
        let media_type = &media_file.media_type;
        let mime_type = &media_file.mime_type;
        sqlx::query!(r#"INSERT INTO media_files (id, hash, created_at, filename, media_type, last_modified, size, mime_type)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
            media_file.id,
            hash,
            media_file.created_at,
            filename,
            media_type,
            media_file.last_modified,
            media_file.size,
            mime_type,
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!(
            "INSERT INTO media_images (media_id, image_id) VALUES (?, ?)",
            media_file.id,
            image.id
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!("UPDATE stats SET count = count + 1, images = images + 1 WHERE id = 1")
            .execute(&mut **tx)
            .await?;

        Ok(())
    }

    async fn insert_image(&self, media_file: FilledMediaFile) -> Result<()> {
        debug!("Saving image to database {}", media_file.filename);
        let image = media_file.media.as_image().expect("Should be an image");
        let thumbnail = image.thumbnail.clone();
        self.thumbs.put(&thumbnail.id, &thumbnail.data).await?;

        let mut tx = self.get_write_conn().await?.begin().await?;

        sqlx::query!(
            r#"INSERT INTO thumbnails (id, width, height, data) VALUES (?, ?, ?, ?)"#,
            thumbnail.id,
            thumbnail.width,
            thumbnail.height,
            NO_BLOB,
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!(
            r#"INSERT INTO images (
                    id, width, height, thumbnail_id,
                    perceptual_hash, perceptual_hash_center, perceptual_hash_tl, perceptual_hash_tr, perceptual_hash_bl, perceptual_hash_br,
                    perceptual_hash_256, color_histogram
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            image.id,
            image.width,
            image.height,
            thumbnail.id,
            image.perceptual_hash,
            image.perceptual_hash_center,
            image.perceptual_hash_tl,
            image.perceptual_hash_tr,
            image.perceptual_hash_bl,
            image.perceptual_hash_br,
            image.perceptual_hash_256,
            image.color_histogram,
        )
            .execute(&mut *tx)
            .await?;

        let hash = &media_file.hash;
        let filename = &media_file.filename;
        let media_type = &media_file.media_type;
        let mime_type = &media_file.mime_type;
        sqlx::query!(r#"INSERT INTO media_files (id, hash, created_at, filename, media_type, last_modified, size, mime_type)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
            media_file.id,
            hash,
            media_file.created_at,
            filename,
            media_type,
            media_file.last_modified,
            media_file.size,
            mime_type,
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!(
            "INSERT INTO media_images (media_id, image_id) VALUES (?, ?)",
            media_file.id,
            image.id
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!("UPDATE stats SET count = count + 1, images = images + 1 WHERE id = 1")
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    async fn insert_video_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        media_file: FilledMediaFile,
    ) -> Result<()> {
        debug!("Saving video to database {}", media_file.filename);
        let video = media_file.media.as_video().expect("Should be a video");

        // Insert thumbnail first
        let thumb_id = video.thumbnail.id;
        let thumb_width = video.thumbnail.width;
        let thumb_height = video.thumbnail.height;
        self.thumbs.put(&thumb_id, &video.thumbnail.data).await?;
        let thumb_data = NO_BLOB;
        sqlx::query!(
            r#"INSERT INTO thumbnails (id, width, height, data) VALUES (?, ?, ?, ?)"#,
            thumb_id,
            thumb_width,
            thumb_height,
            thumb_data,
        )
        .execute(&mut **tx)
        .await?;

        let duration = video.duration_ms as i64;
        sqlx::query!(
            r#"INSERT INTO videos (id, width, height, duration_ms, thumbnail_id)
                   VALUES (?, ?, ?, ?, ?)"#,
            video.id,
            video.width,
            video.height,
            duration,
            video.thumbnail.id,
        )
        .execute(&mut **tx)
        .await?;

        let hash = &media_file.hash;
        let filename = &media_file.filename;
        let media_type = &media_file.media_type;
        let mime_type = &media_file.mime_type;
        sqlx::query!(r#"INSERT INTO media_files (id, hash, created_at, filename, media_type, last_modified, size, mime_type)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
            media_file.id,
            hash,
            media_file.created_at,
            filename,
            media_type,
            media_file.last_modified,
            media_file.size,
            mime_type,
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!(
            "INSERT INTO media_videos (media_id, video_id) VALUES (?, ?)",
            media_file.id,
            video.id
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!("UPDATE stats SET count = count + 1, videos = videos + 1 WHERE id = 1")
            .execute(&mut **tx)
            .await?;

        Ok(())
    }

    async fn insert_video(&self, media_file: FilledMediaFile) -> Result<()> {
        debug!("Saving video to database {}", media_file.filename);
        let video = media_file.media.as_video().expect("Should be a video");
        let thumbnail = video.thumbnail.clone();
        self.thumbs.put(&thumbnail.id, &thumbnail.data).await?;

        let mut tx = self.get_write_conn().await?.begin().await?;

        sqlx::query!(
            r#"INSERT INTO thumbnails (id, width, height, data) VALUES (?, ?, ?, ?)"#,
            thumbnail.id,
            thumbnail.width,
            thumbnail.height,
            NO_BLOB,
        )
        .execute(&mut *tx)
        .await?;

        let duration = video.duration_ms as i64;
        sqlx::query!(
            r#"INSERT INTO videos (id, width, height, duration_ms, thumbnail_id)
                   VALUES (?, ?, ?, ?, ?)"#,
            video.id,
            video.width,
            video.height,
            duration,
            thumbnail.id,
        )
        .execute(&mut *tx)
        .await?;

        let hash = &media_file.hash;
        let filename = &media_file.filename;
        let media_type = &media_file.media_type;
        let mime_type = &media_file.mime_type;
        sqlx::query!(r#"INSERT INTO media_files (id, hash, created_at, filename, media_type, last_modified, size, mime_type)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
            media_file.id,
            hash,
            media_file.created_at,
            filename,
            media_type,
            media_file.last_modified,
            media_file.size,
            mime_type,
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!(
            "INSERT INTO media_videos (media_id, video_id) VALUES (?, ?)",
            media_file.id,
            video.id
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query!("UPDATE stats SET count = count + 1, videos = videos + 1 WHERE id = 1")
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }
    async fn update_file_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        file_id: Uuid,
        new_file_name: &str,
        last_modified: DateTime<Utc>,
        size: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE media_files SET filename = ?, last_modified = ?, size = ? WHERE id = ?",
            new_file_name,
            last_modified,
            size,
            file_id,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn delete_file_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        file_id: Uuid,
    ) -> Result<()> {
        // Get file info for stats update
        let file_info: Option<(MediaType, bool)> = sqlx::query_as::<_, (MediaType, bool)>(
            "SELECT media_type, is_favorite FROM media_files WHERE id = ?",
        )
        .bind(file_id)
        .fetch_optional(&mut **tx)
        .await?;

        if let Some((media_type, is_favorite)) = file_info {
            // Delete the file (cascades to related tables)
            sqlx::query!("DELETE FROM media_files WHERE id = ?", file_id)
                .execute(&mut **tx)
                .await?;

            // Update stats
            let (img_change, vid_change, fav_change) = match media_type {
                MediaType::Image => (-1, 0, if is_favorite { -1 } else { 0 }),
                MediaType::Video => (0, -1, if is_favorite { -1 } else { 0 }),
            };

            sqlx::query!(
                "UPDATE stats SET count = count + ?, images = images + ?, videos = videos + ?, favorites = favorites + ? WHERE id = 1",
                -1,
                img_change,
                vid_change,
                fav_change,
            )
            .execute(&mut **tx)
            .await?;
        }

        Ok(())
    }

    pub async fn update_file_name_and_modified_date(
        &self,
        file_id: Uuid,
        new_file_name: &str,
        last_modified: DateTime<Utc>,
    ) -> Result<()> {
        let mut tx = self.get_write_conn().await?.begin().await?;
        sqlx::query!(
            "UPDATE media_files SET filename = ?, last_modified = ? WHERE id = ?",
            new_file_name,
            last_modified,
            file_id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.cache.invalidate_file_cache(&file_id);
        self.cache.invalidate_files_cache();
        Ok(())
    }

    pub async fn remove_non_existing_files_by_hashes(&self, hashes: Vec<String>) -> Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }

        let placeholders = ["?"].repeat(hashes.len()).join(",");
        let query = format!(
            "SELECT media_type, is_favorite FROM media_files WHERE id IN ({})",
            placeholders
        );
        let data = hashes
            .iter()
            .fold(
                sqlx::query_as::<_, (MediaType, bool)>(&query),
                |builder, hash| builder.bind(hash),
            )
            .fetch_all(self.get_read_conn())
            .await?;

        let count = data.len() as i64;
        let img_count = data.iter().filter(|(t, _)| *t == MediaType::Image).count() as i64;
        let vid_count = data.iter().filter(|(t, _)| *t == MediaType::Video).count() as i64;
        let fav_count = data.iter().filter(|(_, f)| *f).count() as i64;

        let mut tx = self.get_write_conn().await?.begin().await?;
        let query = format!(
            "DELETE FROM media_files WHERE hash NOT IN ({})",
            placeholders
        );
        hashes
            .iter()
            .fold(sqlx::query(&query), |builder, hash| builder.bind(hash))
            .execute(&mut *tx)
            .await?;

        // Optimized single stats update query
        sqlx::query!(
            "UPDATE stats SET count = count - ?, images = images - ?, videos = videos - ?, favorites = favorites - ? WHERE id = 1",
            count,
            img_count,
            vid_count,
            fav_count,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.cache.invalidate_stats_cache();
        self.cache.invalidate_files_cache();
        self.purge_after_delete().await;
        Ok(())
    }

    pub async fn toggle_favorite_status(&self, file_id: Uuid) -> Result<()> {
        let mut tx = self.get_write_conn().await?.begin().await?;
        let is_favorite: bool =
            sqlx::query_scalar("SELECT is_favorite FROM media_files WHERE id = ?")
                .bind(file_id)
                .fetch_one(&mut *tx)
                .await?;
        let new_fav = !is_favorite;
        sqlx::query!(
            "UPDATE media_files SET is_favorite = ? WHERE id = ?",
            new_fav,
            file_id
        )
        .execute(&mut *tx)
        .await?;
        // Optimized stats update - note: count stays the same, only favorites change
        let fav_change = if new_fav { 1 } else { -1 };
        sqlx::query!(
            "UPDATE stats SET favorites = favorites + ? WHERE id = 1",
            fav_change
        )
        .execute(&mut *tx)
        .await?;
        self.cache.invalidate_stats_cache();
        self.cache.invalidate_file_cache(&file_id);
        debug!(
            "Toggling favorite status for file {} with status {}",
            file_id, !is_favorite
        );
        self.cache.invalidate_favorite_status_cache(&file_id);
        tx.commit().await?;
        // After the commit, so a listing rebuilt in between can't read the old flag.
        let generation = self.cache.invalidate_files_cache();
        self.listing
            .apply(generation, |s| s.with_favorite(generation, &file_id, new_fav))
            .await;
        Ok(())
    }

    pub async fn has_missing_perceptual_hashes(&self, media_file_id: Uuid) -> Result<bool> {
        let has_missing: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(
                SELECT 1 FROM media_images mi
                JOIN images i ON i.id = mi.image_id
                WHERE mi.media_id = ?
                AND (
                    i.perceptual_hash IS NULL
                    OR i.perceptual_hash_center IS NULL
                    OR i.perceptual_hash_tl IS NULL
                    OR i.perceptual_hash_tr IS NULL
                    OR i.perceptual_hash_bl IS NULL
                    OR i.perceptual_hash_br IS NULL
                    OR i.perceptual_hash_256 IS NULL
                    OR i.color_histogram IS NULL
                )
            )"#,
        )
        .bind(media_file_id)
        .fetch_one(self.get_read_conn())
        .await?;
        Ok(has_missing)
    }

    pub async fn update_image_perceptual_hashes(
        &self,
        media_file_id: Uuid,
        features: &PerceptualFeatures,
    ) -> Result<()> {
        let [perceptual_hash, perceptual_hash_center, perceptual_hash_tl, perceptual_hash_tr, perceptual_hash_bl, perceptual_hash_br] =
            features.hashes64;
        let perceptual_hash_256 = features.hash256_blob();
        let color_histogram = features.histogram_blob();
        let mut tx = self.get_write_conn().await?.begin().await?;
        sqlx::query!(
            r#"UPDATE images SET
                    perceptual_hash = ?,
                    perceptual_hash_center = ?,
                    perceptual_hash_tl = ?,
                    perceptual_hash_tr = ?,
                    perceptual_hash_bl = ?,
                    perceptual_hash_br = ?,
                    perceptual_hash_256 = ?,
                    color_histogram = ?
                WHERE id = (
                    SELECT image_id FROM media_images WHERE media_id = ?
                )"#,
            perceptual_hash,
            perceptual_hash_center,
            perceptual_hash_tl,
            perceptual_hash_tr,
            perceptual_hash_bl,
            perceptual_hash_br,
            perceptual_hash_256,
            color_histogram,
            media_file_id,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Bytes of the thumbnail for media file `id`, with the thumbnail's own id (which never
    /// changes for a given image, so it works as an ETag). `None` if there is no such file.
    pub async fn thumbnail_id_for(&self, id: Uuid) -> Result<Option<Uuid>> {
        let snapshot = self.listing_snapshot().await?;
        Ok(snapshot.thumbnail_id(&id))
    }

    pub async fn read_thumbnail_file(&self, thumbnail_id: Uuid) -> Result<Option<Vec<u8>>> {
        self.thumbs.get(&thumbnail_id).await
    }

    async fn listing_snapshot(&self) -> Result<Arc<Snapshot>> {
        self.listing
            .get(
                || self.cache.files_generation(),
                |generation| self.build_listing_snapshot(generation),
            )
            .await
    }

    pub async fn get_files(
        &self,
        query: FilledFileQuery,
    ) -> Result<(Pagination, Vec<FilledMediaFile>)> {
        let snapshot = self.listing_snapshot().await?;
        let (total_records, filled_files) = snapshot.page(&query);

        let page_size = query.page_size.max(1);
        let total_pages = total_records.div_ceil(page_size);
        let pagination = Pagination {
            count: total_records,
            current_page: query.page,
            total_pages,
            next_page: if query.page < total_pages {
                Some(query.page + 1)
            } else {
                None
            },
            prev_page: if query.page > 1 {
                Some(query.page - 1)
            } else {
                None
            },
        };
        Ok((pagination, filled_files))
    }

    /// Loads every media file, oldest first, for the listing index. Thumbnail bytes are
    /// not selected: listings never carry them and clients fetch /thumbnail/:id.
    async fn build_listing_snapshot(&self, generation: u64) -> Result<Snapshot> {
        let rows = sqlx::query(
            r#"SELECT
                mf.rowid AS rid,
                mf.id, mf.hash, mf.created_at, mf.filename, mf.size, mf.media_type,
                mf.last_modified, mf.is_favorite, mf.mime_type,
                COALESCE(i.id, v.id) as media_id,
                COALESCE(i.width, v.width) as width,
                COALESCE(i.height, v.height) as height,
                i.perceptual_hash,
                i.perceptual_hash_center,
                i.perceptual_hash_tl,
                i.perceptual_hash_tr,
                i.perceptual_hash_bl,
                i.perceptual_hash_br,
                COALESCE(v.duration_ms, 0) as duration_ms,
                t.id as thumbnail_id, t.width as thumb_width, t.height as thumb_height
            FROM media_files mf
            LEFT JOIN media_images mi ON mf.id = mi.media_id
            LEFT JOIN images i ON mi.image_id = i.id
            LEFT JOIN media_videos mv ON mf.id = mv.media_id
            LEFT JOIN videos v ON mv.video_id = v.id
            LEFT JOIN thumbnails t ON t.id = COALESCE(i.thumbnail_id, v.thumbnail_id)
            ORDER BY mf.created_at ASC, mf.rowid ASC"#,
        )
        .fetch_all(self.get_read_conn())
        .await?;

        let entries = rows
            .iter()
            .map(|row| {
                Ok(Entry {
                    rowid: row.get("rid"),
                    file: Self::filled_file_from_row(row)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        debug!("Built listing index with {} files", entries.len());
        Ok(Snapshot::from_sorted(generation, entries))
    }

    fn filled_file_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<FilledMediaFile> {
        let media_file = UnfilledMediaFile {
            id: row.get("id"),
            hash: row.get("hash"),
            created_at: row.get("created_at"),
            filename: row.get("filename"),
            size: row.get("size"),
            media_type: row.get("media_type"),
            last_modified: row.get("last_modified"),
            is_favorite: row.get("is_favorite"),
            mime_type: row.get("mime_type"),
            media: None,
        };

        let thumbnail = Thumbnail {
            id: row.get("thumbnail_id"),
            width: row.get("thumb_width"),
            height: row.get("thumb_height"),
            data: Vec::new(),
        };

        let mime_type = match media_file.mime_type.clone() {
            Some(mime) => mime,
            None => return Err(anyhow::anyhow!("Missing mime_type for media file")),
        };
        match media_file.media_type {
            MediaType::Image => {
                let image = Image {
                    id: row.get("media_id"),
                    width: row.get("width"),
                    height: row.get("height"),
                    perceptual_hash: row.try_get("perceptual_hash").ok(),
                    perceptual_hash_center: row.try_get("perceptual_hash_center").ok(),
                    perceptual_hash_tl: row.try_get("perceptual_hash_tl").ok(),
                    perceptual_hash_tr: row.try_get("perceptual_hash_tr").ok(),
                    perceptual_hash_bl: row.try_get("perceptual_hash_bl").ok(),
                    perceptual_hash_br: row.try_get("perceptual_hash_br").ok(),
                    perceptual_hash_256: None,
                    color_histogram: None,
                    thumbnail,
                };
                Ok(media_file.with_image(image, mime_type))
            }
            MediaType::Video => {
                let video = Video {
                    id: row.get("media_id"),
                    width: row.get("width"),
                    height: row.get("height"),
                    duration_ms: row.get::<i64, _>("duration_ms") as u64,
                    thumbnail,
                };
                Ok(media_file.with_video(video, mime_type))
            }
        }
    }

    // ===== Clustering Methods =====

    pub async fn get_all_perceptual_hashes(&self) -> Result<Vec<ImageFeatures>> {
        let rows = sqlx::query!(
            r#"SELECT
                    i.id,
                    i.perceptual_hash,
                    i.perceptual_hash_center,
                    i.perceptual_hash_tl,
                    i.perceptual_hash_tr,
                    i.perceptual_hash_bl,
                    i.perceptual_hash_br,
                    i.perceptual_hash_256,
                    i.color_histogram
               FROM images i
               JOIN media_images mi ON i.id = mi.image_id
               JOIN media_files mf ON mi.media_id = mf.id"#
        )
        .fetch_all(self.get_read_conn())
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = uuid::Uuid::from_slice(&row.id).ok()?;
                let features = ImageFeatures::from_parts(
                    id,
                    [
                        row.perceptual_hash,
                        row.perceptual_hash_center,
                        row.perceptual_hash_tl,
                        row.perceptual_hash_tr,
                        row.perceptual_hash_bl,
                        row.perceptual_hash_br,
                    ],
                    row.perceptual_hash_256.as_deref(),
                    row.color_histogram.as_deref(),
                );
                features.has_hash().then_some(features)
            })
            .collect())
    }

    pub async fn create_cluster(&self, representative_id: uuid::Uuid) -> Result<i64> {
        let created_at = chrono::Utc::now().to_rfc3339();
        let write_conn = self.get_write_conn().await?;
        let result = sqlx::query!(
            "INSERT INTO image_clusters (representative_image_id, created_at, is_resolved) VALUES (?, ?, 0)",
            representative_id,
            created_at
        )
        .execute(write_conn.as_ref())
        .await?;

        Ok(result.last_insert_rowid())
    }

    pub async fn add_to_cluster(
        &self,
        cluster_id: i64,
        image_id: uuid::Uuid,
        distance: u32,
    ) -> Result<()> {
        let added_at = chrono::Utc::now().to_rfc3339();
        let distance_i32 = distance as i32;
        let write_conn = self.get_write_conn().await?;

        sqlx::query!(
            "INSERT INTO cluster_members (cluster_id, image_id, hamming_distance, is_best_shot, added_at)
             VALUES (?, ?, ?, 0, ?)",
            cluster_id,
            image_id,
            distance_i32,
            added_at
        )
        .execute(write_conn.as_ref())
        .await?;

        Ok(())
    }

    /// Batch insert cluster members for efficient bulk operations
    pub async fn add_batch_to_cluster(
        &self,
        cluster_id: i64,
        members: &[(uuid::Uuid, u32)], // (image_id, hamming_distance)
    ) -> Result<()> {
        if members.is_empty() {
            return Ok(());
        }

        let added_at = chrono::Utc::now().to_rfc3339();
        let write_conn = self.get_write_conn().await?;

        // Build batch insert query
        // SQLite supports multi-row INSERT
        let mut query = String::from(
            "INSERT INTO cluster_members (cluster_id, image_id, hamming_distance, is_best_shot, added_at) VALUES "
        );

        let placeholders: Vec<String> = (0..members.len())
            .map(|_| "(?, ?, ?, 0, ?)".to_string())
            .collect();
        query.push_str(&placeholders.join(", "));

        let mut query_builder = sqlx::query(&query);

        // Bind parameters
        for (image_id, distance) in members {
            query_builder = query_builder
                .bind(cluster_id)
                .bind(*image_id)
                .bind(*distance as i32)
                .bind(&added_at);
        }

        query_builder.execute(write_conn.as_ref()).await?;

        Ok(())
    }

    pub async fn create_cluster_with_members(
        &self,
        representative_id: uuid::Uuid,
        members: &[(uuid::Uuid, u32)],
    ) -> Result<i64> {
        let write_conn = self.get_write_conn().await?;
        let mut tx = write_conn.begin().await?;
        let created_at = chrono::Utc::now().to_rfc3339();

        let cluster_id = sqlx::query!(
            "INSERT INTO image_clusters (representative_image_id, created_at, is_resolved) VALUES (?, ?, 0)",
            representative_id,
            created_at
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();

        if !members.is_empty() {
            let mut query = String::from(
                "INSERT INTO cluster_members (cluster_id, image_id, hamming_distance, is_best_shot, added_at) VALUES "
            );
            let placeholders: Vec<String> = (0..members.len())
                .map(|_| "(?, ?, ?, 0, ?)".to_string())
                .collect();
            query.push_str(&placeholders.join(", "));

            let mut query_builder = sqlx::query(&query);
            for (image_id, distance) in members {
                query_builder = query_builder
                    .bind(cluster_id)
                    .bind(*image_id)
                    .bind(*distance as i32)
                    .bind(&created_at);
            }
            query_builder.execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(cluster_id)
    }

    pub async fn get_cluster_member_count(&self, cluster_id: i64) -> Result<i64> {
        let result = sqlx::query!(
            "SELECT COUNT(*) as count FROM cluster_members WHERE cluster_id = ?",
            cluster_id
        )
        .fetch_one(self.get_read_conn())
        .await?;

        Ok(result.count as i64)
    }

    pub async fn delete_cluster(&self, cluster_id: i64) -> Result<()> {
        let write_conn = self.get_write_conn().await?;
        sqlx::query!(
            "DELETE FROM image_clusters WHERE cluster_id = ?",
            cluster_id
        )
        .execute(write_conn.as_ref())
        .await?;

        Ok(())
    }

    pub async fn replace_clusters(
        &self,
        old_cluster_ids: &[i64],
        representative_id: Uuid,
        members: &[(Uuid, u32)],
    ) -> Result<i64> {
        let write_conn = self.get_write_conn().await?;
        let mut tx = write_conn.begin().await?;

        for &old_cluster_id in old_cluster_ids {
            sqlx::query!(
                "DELETE FROM cluster_members WHERE cluster_id = ?",
                old_cluster_id
            )
            .execute(&mut *tx)
            .await?;

            sqlx::query!(
                "DELETE FROM image_clusters WHERE cluster_id = ?",
                old_cluster_id
            )
            .execute(&mut *tx)
            .await?;
        }

        let added_at = chrono::Utc::now().to_rfc3339();

        let at = &added_at;
        let cluster_id: i64 = sqlx::query!(
            "INSERT INTO image_clusters (representative_image_id, created_at, is_resolved) VALUES (?, ?, 0)",
            representative_id,
            at,
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();

        if !members.is_empty() {
            let mut query = String::from(
                "INSERT INTO cluster_members (cluster_id, image_id, hamming_distance, is_best_shot, added_at) VALUES "
            );
            let placeholders: Vec<String> = (0..members.len())
                .map(|_| "(?, ?, ?, 0, ?)".to_string())
                .collect();
            query.push_str(&placeholders.join(", "));

            let mut query_builder = sqlx::query(&query);
            for (image_id, distance) in members {
                query_builder = query_builder
                    .bind(cluster_id)
                    .bind(*image_id)
                    .bind(*distance as i32)
                    .bind(&added_at);
            }
            query_builder.execute(&mut *tx).await?;
        }

        tx.commit().await?;
        Ok(cluster_id)
    }

    pub async fn get_all_clusters_with_members(&self) -> Result<Vec<super::ExistingCluster>> {
        let rows = sqlx::query!(
            r#"SELECT
                   ic.cluster_id,
                   ic.representative_image_id,
                   cm.image_id,
                   cm.hamming_distance
               FROM image_clusters ic
               JOIN cluster_members cm ON cm.cluster_id = ic.cluster_id
               ORDER BY ic.cluster_id"#,
        )
        .fetch_all(self.get_read_conn())
        .await?;

        let mut result: Vec<super::ExistingCluster> = Vec::new();
        let mut current_cluster_id: Option<i64> = None;

        for row in rows {
            let cluster_id = row.cluster_id;

            if current_cluster_id != Some(cluster_id) {
                let representative_id = Uuid::from_slice(&row.representative_image_id)
                    .map_err(|e| anyhow::anyhow!("Invalid UUID: {}", e))?;

                result.push(super::ExistingCluster {
                    cluster_id,
                    representative_id,
                    members: Vec::new(),
                });
                current_cluster_id = Some(cluster_id);
            }

            if let Ok(id) = Uuid::from_slice(&row.image_id) {
                if let Some(last) = result.last_mut() {
                    last.members.push((id, row.hamming_distance as u32));
                }
            }
        }

        Ok(result)
    }

    /// Atomically replace all clusters with a freshly computed set. Unlike calling
    /// `clear_clusters()` followed by per-cluster inserts, this runs as a single
    /// transaction so a kill mid-rebuild leaves either the old clusters or the fully
    /// rebuilt new ones, never a wiped-but-partially-rebuilt state.
    pub async fn clear_and_create_clusters(
        &self,
        clusters: &[(Uuid, Vec<(Uuid, u32)>)],
    ) -> Result<(usize, usize)> {
        let write_conn = self.get_write_conn().await?;
        let mut tx = write_conn.begin().await?;

        sqlx::query!("DELETE FROM cluster_members")
            .execute(&mut *tx)
            .await?;
        sqlx::query!("DELETE FROM image_clusters")
            .execute(&mut *tx)
            .await?;

        let mut clusters_created = 0;
        let mut images_clustered = 0;

        for (representative_id, members) in clusters {
            let created_at = chrono::Utc::now().to_rfc3339();

            let cluster_id = sqlx::query!(
                "INSERT INTO image_clusters (representative_image_id, created_at, is_resolved) VALUES (?, ?, 0)",
                representative_id,
                created_at
            )
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();

            if !members.is_empty() {
                let mut query = String::from(
                    "INSERT INTO cluster_members (cluster_id, image_id, hamming_distance, is_best_shot, added_at) VALUES "
                );
                let placeholders: Vec<String> = (0..members.len())
                    .map(|_| "(?, ?, ?, 0, ?)".to_string())
                    .collect();
                query.push_str(&placeholders.join(", "));

                let mut query_builder = sqlx::query(&query);
                for (image_id, distance) in members {
                    query_builder = query_builder
                        .bind(cluster_id)
                        .bind(*image_id)
                        .bind(*distance as i32)
                        .bind(&created_at);
                }
                query_builder.execute(&mut *tx).await?;
            }

            clusters_created += 1;
            images_clustered += members.len();
        }

        tx.commit().await?;
        Ok((clusters_created, images_clustered))
    }

    pub async fn cleanup_orphaned_data(&self) -> Result<(i64, i64)> {
        let write_conn = self.get_write_conn().await?;
        let mut tx = write_conn.begin().await?;

        // Delete orphaned cluster_members (images that no longer exist in media_files)
        let cluster_members_deleted = sqlx::query!(
            r#"DELETE FROM cluster_members
               WHERE image_id NOT IN (
                   SELECT i.id FROM images i
                   JOIN media_images mi ON i.id = mi.image_id
                   JOIN media_files mf ON mi.media_id = mf.id
               )"#
        )
        .execute(&mut *tx)
        .await?
        .rows_affected() as i64;

        // Delete orphaned images (no corresponding media_files entry)
        let images_deleted = sqlx::query!(
            r#"DELETE FROM images
               WHERE id NOT IN (
                   SELECT i.id FROM images i
                   JOIN media_images mi ON i.id = mi.image_id
                   JOIN media_files mf ON mi.media_id = mf.id
               )"#
        )
        .execute(&mut *tx)
        .await?
        .rows_affected() as i64;

        tx.commit().await?;

        info!(
            "Cleaned up {} orphaned cluster members and {} orphaned images",
            cluster_members_deleted, images_deleted
        );

        Ok((cluster_members_deleted, images_deleted))
    }

    pub async fn get_cluster_representatives(&self) -> Result<Vec<(i64, ImageFeatures)>> {
        let rows = sqlx::query!(
            r#"SELECT
                    c.cluster_id,
                    i.id,
                    i.perceptual_hash,
                    i.perceptual_hash_center,
                    i.perceptual_hash_tl,
                    i.perceptual_hash_tr,
                    i.perceptual_hash_bl,
                    i.perceptual_hash_br,
                    i.perceptual_hash_256,
                    i.color_histogram
               FROM image_clusters c
               JOIN images i ON c.representative_image_id = i.id"#
        )
        .fetch_all(self.get_read_conn())
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = uuid::Uuid::from_slice(&row.id).ok()?;
                let features = ImageFeatures::from_parts(
                    id,
                    [
                        row.perceptual_hash,
                        row.perceptual_hash_center,
                        row.perceptual_hash_tl,
                        row.perceptual_hash_tr,
                        row.perceptual_hash_bl,
                        row.perceptual_hash_br,
                    ],
                    row.perceptual_hash_256.as_deref(),
                    row.color_histogram.as_deref(),
                );
                features.has_hash().then_some((row.cluster_id, features))
            })
            .collect())
    }

    pub async fn get_cluster_members_with_hashes(
        &self,
        cluster_id: i64,
    ) -> Result<Vec<(uuid::Uuid, Vec<i64>)>> {
        let rows = sqlx::query!(
            r#"SELECT
                    i.id,
                    i.perceptual_hash,
                    i.perceptual_hash_center,
                    i.perceptual_hash_tl,
                    i.perceptual_hash_tr,
                    i.perceptual_hash_bl,
                    i.perceptual_hash_br
               FROM cluster_members cm
               JOIN images i ON cm.image_id = i.id
               JOIN media_images mi ON i.id = mi.image_id
               JOIN media_files mf ON mi.media_id = mf.id
               WHERE cm.cluster_id = ? AND (
                    i.perceptual_hash IS NOT NULL OR
                    i.perceptual_hash_center IS NOT NULL OR
                    i.perceptual_hash_tl IS NOT NULL OR
                    i.perceptual_hash_tr IS NOT NULL OR
                    i.perceptual_hash_bl IS NOT NULL OR
                    i.perceptual_hash_br IS NOT NULL
               )"#,
            cluster_id
        )
        .fetch_all(self.get_read_conn())
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = uuid::Uuid::from_slice(&row.id).ok()?;
                let mut hashes = Vec::with_capacity(6);
                if let Some(v) = row.perceptual_hash {
                    hashes.push(v);
                }
                if let Some(v) = row.perceptual_hash_center {
                    hashes.push(v);
                }
                if let Some(v) = row.perceptual_hash_tl {
                    hashes.push(v);
                }
                if let Some(v) = row.perceptual_hash_tr {
                    hashes.push(v);
                }
                if let Some(v) = row.perceptual_hash_bl {
                    hashes.push(v);
                }
                if let Some(v) = row.perceptual_hash_br {
                    hashes.push(v);
                }
                if hashes.is_empty() {
                    None
                } else {
                    Some((id, hashes))
                }
            })
            .collect())
    }

    pub async fn get_clusters_paginated(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Pagination, Vec<crate::server::ClusterDTO>)> {
        use crate::server::ClusterDTO;

        // Get total count — match the main query's JOINs and HAVING so the count can't drift.
        // Members only count while their file still exists, as in `get_cluster_images`;
        // clusters left with a single image are hidden.
        let count_row = sqlx::query!(
            r#"SELECT COUNT(*) as count FROM (
                   SELECT c.cluster_id
                   FROM image_clusters c
                   JOIN cluster_members cm ON c.cluster_id = cm.cluster_id
                   JOIN media_images mi ON cm.image_id = mi.image_id
                   JOIN media_files mf ON mi.media_id = mf.id
                   WHERE c.is_resolved = 0
                   GROUP BY c.cluster_id
                   HAVING COUNT(DISTINCT cm.image_id) > 1
               )"#,
        )
        .fetch_one(self.get_read_conn())
        .await?;
        let total_count: i64 = count_row.count;
        let total_pages = (total_count as f64 / page_size as f64).ceil() as u32;
        let offset = (page - 1) * page_size;

        let pagination = Pagination {
            count: total_count as u32,
            current_page: page,
            total_pages,
            prev_page: if page > 1 { Some(page - 1) } else { None },
            next_page: if page < total_pages {
                Some(page + 1)
            } else {
                None
            },
        };

        // Fetch clusters with preview thumbnails (first 4 images)
        let rows = sqlx::query!(
            r#"SELECT
                c.cluster_id AS "cluster_id!",
                c.representative_image_id AS "representative_image_id!",
                c.created_at AS "created_at!",
                c.is_resolved AS "is_resolved!",
                COUNT(DISTINCT cm.image_id) as image_count
            FROM image_clusters c
            JOIN cluster_members cm ON c.cluster_id = cm.cluster_id
            JOIN media_images mi ON cm.image_id = mi.image_id
            JOIN media_files mf ON mi.media_id = mf.id
            WHERE c.is_resolved = 0
            GROUP BY c.cluster_id
            HAVING COUNT(DISTINCT cm.image_id) > 1
            ORDER BY
                COUNT(DISTINCT cm.image_id) DESC, -- 1. Most images first
                MAX(cm.hamming_distance) ASC,     -- 2. Then tightest (graded by their worst match)
                c.created_at DESC                 -- 3. Then newest
            LIMIT ? OFFSET ?"#,
            page_size,
            offset
        )
        .fetch_all(self.get_read_conn())
        .await?;
        let cluster_ids: Vec<i64> = rows.iter().map(|r| r.cluster_id).collect();
        let mut thumb_map: std::collections::HashMap<i64, Vec<String>> =
            std::collections::HashMap::new();

        if !cluster_ids.is_empty() {
            // Emit IN clause placeholders manually
            let placeholders: Vec<String> =
                std::iter::repeat_n("?".to_string(), cluster_ids.len()).collect();
            let in_clause = placeholders.join(",");
            let query_str = format!(
                r#"SELECT cluster_id, thumb_id, data FROM (
                       SELECT cm.cluster_id, t.id AS thumb_id, t.data,
                           ROW_NUMBER() OVER (PARTITION BY cm.cluster_id ORDER BY cm.hamming_distance) as rn
                       FROM cluster_members cm
                       JOIN images i ON cm.image_id = i.id
                       JOIN media_images mi ON i.id = mi.image_id
                       JOIN media_files mf ON mi.media_id = mf.id
                       JOIN thumbnails t ON i.thumbnail_id = t.id
                       WHERE cm.cluster_id IN ({})
                   ) WHERE rn <= 4"#,
                in_clause
            );

            let mut q = sqlx::query(&query_str);
            for id in &cluster_ids {
                q = q.bind(id);
            }
            let thumb_rows = q.fetch_all(self.get_read_conn()).await?;

            for trow in thumb_rows {
                let cid: i64 = trow.get("cluster_id");
                let data = self
                    .thumb_bytes(trow.get("thumb_id"), trow.get("data"))
                    .await;
                let entry = thumb_map.entry(cid).or_default();
                entry.push(format!(
                    "data:image/jpeg;base64,{}",
                    BASE64_STANDARD.encode(&data)
                ));
            }
        }

        let mut clusters = Vec::new();
        for row in rows {
            let preview_thumbnails = thumb_map.remove(&row.cluster_id).unwrap_or_default();

            if let Ok(rep_id) = uuid::Uuid::from_slice(&row.representative_image_id) {
                clusters.push(ClusterDTO {
                    cluster_id: row.cluster_id,
                    image_count: row.image_count as i32,
                    representative_image_id: rep_id.to_string(),
                    preview_thumbnails,
                    is_resolved: row.is_resolved != 0,
                    created_at: row
                        .created_at
                        .parse()
                        .unwrap_or_else(|_| chrono::Utc::now()),
                });
            }
        }

        Ok((pagination, clusters))
    }

    pub async fn get_cluster_images(
        &self,
        cluster_id: i64,
    ) -> Result<Vec<crate::server::ClusterImageDTO>> {
        use crate::server::ClusterImageDTO;

        let rows = sqlx::query(
            r#"SELECT
                i.id,
                mf.filename,
                cm.hamming_distance,
                cm.is_best_shot,
                i.width,
                i.height,
                t.id as thumbnail_id,
                t.data as thumbnail_data
            FROM cluster_members cm
            JOIN images i ON cm.image_id = i.id
            JOIN media_images mi ON i.id = mi.image_id
            JOIN media_files mf ON mi.media_id = mf.id
            JOIN thumbnails t ON i.thumbnail_id = t.id
            WHERE cm.cluster_id = ?
            ORDER BY cm.is_best_shot DESC, cm.hamming_distance ASC"#,
        )
        .bind(cluster_id)
        .fetch_all(self.get_read_conn())
        .await?;

        let mut images = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(id) = row.try_get::<Uuid, _>("id") else {
                continue;
            };
            let thumbnail = self
                .thumb_bytes(row.get("thumbnail_id"), row.get("thumbnail_data"))
                .await;
            images.push(ClusterImageDTO {
                id: id.to_string(),
                filename: row.get("filename"),
                hamming_distance: row.get::<i64, _>("hamming_distance") as i32,
                is_best_shot: row.get::<i64, _>("is_best_shot") != 0,
                thumbnail: format!(
                    "data:image/jpeg;base64,{}",
                    BASE64_STANDARD.encode(thumbnail)
                ),
                width: row.get::<i64, _>("width") as i32,
                height: row.get::<i64, _>("height") as i32,
            });
        }
        Ok(images)
    }

    pub async fn mark_best_shots(&self, cluster_id: i64, image_ids: &[uuid::Uuid]) -> Result<()> {
        let mut tx = self.get_write_conn().await?.begin().await?;

        // Reset all best_shot flags for this cluster
        sqlx::query!(
            "UPDATE cluster_members SET is_best_shot = 0 WHERE cluster_id = ?",
            cluster_id
        )
        .execute(&mut *tx)
        .await?;

        // Set the new best shots
        let mut updated = 0u64;
        for image_id in image_ids {
            let result = sqlx::query!(
                "UPDATE cluster_members SET is_best_shot = 1 WHERE cluster_id = ? AND image_id = ?",
                cluster_id,
                image_id
            )
            .execute(&mut *tx)
            .await?;
            updated += result.rows_affected();
        }

        if updated == 0 {
            tx.rollback().await?;
            return Err(anyhow::anyhow!(
                "No cluster members matched the provided best shot IDs (cluster {})",
                cluster_id
            ));
        }

        tx.commit().await?;

        Ok(())
    }

    pub async fn resolve_cluster(&self, cluster_id: i64) -> Result<Vec<uuid::Uuid>> {
        let write_conn = self.get_write_conn().await?;
        let mut tx = write_conn.begin().await?;

        // Get all media_file IDs for images in this cluster that are NOT the best shot
        let rows = sqlx::query!(
            r#"SELECT mf.id
               FROM cluster_members cm
               JOIN images i ON cm.image_id = i.id
               JOIN media_images mi ON i.id = mi.image_id
               JOIN media_files mf ON mi.media_id = mf.id
               WHERE cm.cluster_id = ? AND cm.is_best_shot = 0"#,
            cluster_id
        )
        .fetch_all(&mut *tx)
        .await?;

        let media_file_ids: Vec<uuid::Uuid> = rows
            .into_iter()
            .filter_map(|row| uuid::Uuid::from_slice(&row.id).ok())
            .collect();

        // Mark cluster as resolved
        sqlx::query!(
            "UPDATE image_clusters SET is_resolved = 1 WHERE cluster_id = ?",
            cluster_id
        )
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        Ok(media_file_ids)
    }
}

pub async fn ensure_dir(db_path: &str) -> Result<()> {
    let path = Path::new(db_path)
        .parent()
        .ok_or(anyhow::anyhow!("Invalid path"))?;
    if !path.exists() {
        fs::create_dir_all(path).await?;
    }
    // Always run this via a writable connection, even for a pre-existing database
    // file: databases created by older versions of this app are still in WAL mode,
    // and downgrading journal_mode away from WAL requires write access. Doing the
    // migration here, before the read pool's mode=ro connections are established,
    // means those connections only ever observe a database already in the target
    // journal mode (a same-value PRAGMA set, which read-only connections can do).
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?;
    super::apply_rusqlite_pragmas(&conn, true)?;
    Ok(())
}

/// Seeded pseudo-random sort key for `id_expr`, as SQL.
///
/// No longer used at runtime: `listing_index::random_key` is its Rust port and the tests
/// check the two agree, so a seed keeps producing the shuffle it always did.
///
/// An affine round, a quadratic round (so different seeds reshuffle instead of
/// merely rotating one fixed order) and a final multiply, all mod 2^32. The seed
/// is reduced below 1e8 so every intermediate stays under 2^63 for ids up to
/// 2^30; larger seeds would overflow SQLite's int64 and silently turn the math
/// into floating point.
#[cfg(test)]
pub(crate) fn random_order_expr(id_expr: &str, seed: u64) -> String {
    let seed = seed % 100_000_000;
    let mixed = format!("(({id_expr} * 2654435761 + {seed} * 40503) % 4294967296)");
    format!(
        "(((({mixed} * (({mixed} % 65521) + 1)) % 4294967296) * 668265263 + {seed}) % 4294967296)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::AppCache;
    use crate::config::AppConfig;

    fn random_order(conn: &rusqlite::Connection, seed: u64) -> Vec<i64> {
        let sql = format!(
            "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 200) SELECT id FROM ids ORDER BY {}",
            random_order_expr("ids.id", seed)
        );
        let mut stmt = conn.prepare(&sql).unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn random_order_is_shuffled_and_reseeds_differ_for_any_seed() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut orders = Vec::new();
        for seed in [7u64, 424_242, 1_800_000_000, 99_999_999, u64::MAX] {
            let order = random_order(&conn, seed);
            let mut sorted = order.clone();
            sorted.sort();
            assert_eq!(
                sorted,
                (1..=200).collect::<Vec<_>>(),
                "seed {seed}: not a permutation"
            );
            let consecutive = order.windows(2).filter(|w| w[1] == w[0] + 1).count();
            assert!(
                consecutive <= 20,
                "seed {seed}: order is not shuffled ({consecutive} consecutive pairs)"
            );
            orders.push(order);
        }
        // Seeds must reshuffle, not rotate: relabelling ids by a constant shift must not reproduce another seed's order.
        for shift in 1..200i64 {
            let rotated: Vec<i64> = orders[0]
                .iter()
                .map(|id| (id - 1 + shift) % 200 + 1)
                .collect();
            assert_ne!(rotated, orders[1], "seeds only rotate the order");
        }
    }

    #[tokio::test]
    async fn thumbnails_live_in_files_and_are_purged_with_their_media_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Arc::new(AppConfig {
            db_path: format!("{}{}", dir.path().display(), std::path::MAIN_SEPARATOR),
            ..AppConfig::default()
        });
        let repo = MediaRepository::new(AppCache::new(1), config).await?;

        let thumb = Thumbnail::new(Uuid::now_v7(), 4, 3, b"jpeg".to_vec());
        let image = Image::new(
            Uuid::now_v7(),
            8,
            6,
            &PerceptualFeatures::default(),
            thumb.clone(),
        );
        let now = Utc::now();
        let file = FilledMediaFile {
            id: Uuid::now_v7(),
            hash: "h".into(),
            created_at: now,
            filename: "a.jpg".into(),
            size: 1,
            media_type: MediaType::Image,
            last_modified: now,
            media: Media::Image(image),
            mime_type: "image/jpeg".into(),
            is_favorite: false,
        };
        let file_id = file.id;
        repo.insert_file(file).await?;

        // The bytes are in the store, not in the row, and still come back through the repository.
        assert_eq!(repo.thumbs.get(&thumb.id).await?.as_deref(), Some(&b"jpeg"[..]));
        let stored: i64 = sqlx::query_scalar("SELECT length(data) FROM thumbnails WHERE id = ?")
            .bind(thumb.id)
            .fetch_one(repo.get_read_conn())
            .await?;
        assert_eq!(stored, 0);
        let MediaFile::Filled(filled) = repo.get_file_by_id(file_id, true).await? else {
            panic!("expected a filled media file");
        };
        let Media::Image(read_back) = filled.media else {
            panic!("expected an image");
        };
        assert_eq!(read_back.thumbnail.data, b"jpeg");

        // Deleting the file must not leave the image row, thumbnail row or thumbnail file behind.
        repo.batch_delete_files(vec![file_id]).await?;
        assert!(repo.thumbs.get(&thumb.id).await?.is_none());
        for table in ["thumbnails", "images"] {
            let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(repo.get_read_conn())
                .await?;
            assert_eq!(n, 0, "{table} should be empty after the only file is deleted");
        }
        Ok(())
    }

    #[tokio::test]
    async fn opening_a_pre_existing_wal_database_migrates_it_to_delete_mode() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let db_path = tempdir.path().join("picshow.db");

        // Simulate a database created by an older version of the app, still in WAL mode.
        {
            let conn = rusqlite::Connection::open(&db_path)?;
            conn.execute_batch("PRAGMA journal_mode = WAL;")?;
            let journal_mode: String =
                conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        }

        let config = Arc::new(AppConfig {
            db_path: format!("{}{}", tempdir.path().display(), std::path::MAIN_SEPARATOR),
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);

        // MediaRepository::new must migrate the file to DELETE mode (via a writable
        // connection in `ensure_dir`) before the read-only pool ever connects to it.
        let repo = MediaRepository::new(cache, config).await?;
        repo.check_database_integrity().await?;

        let conn = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        assert_eq!(journal_mode.to_ascii_lowercase(), "delete");

        Ok(())
    }

    #[tokio::test]
    async fn startup_restores_from_latest_verified_backup_when_primary_is_corrupt() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let backup_dir = tempfile::tempdir()?;

        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let backup_path = format!(
            "{}{}",
            backup_dir.path().display(),
            std::path::MAIN_SEPARATOR
        );
        let db_path = format!("{}picshow.db", data_path);

        // Simulate a burked database (e.g. left mid-write by an unexpected shutdown).
        fs::write(&db_path, b"not a sqlite database at all").await?;

        // Seed one verified-good backup for startup to find and restore from.
        let backup_file = format!("{}picshow.2026-01-01_00-00-00.bak", backup_path);
        rusqlite::Connection::open(&backup_file)?;

        let config = Arc::new(AppConfig {
            db_path: data_path.clone(),
            backup_folder_path: backup_path,
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);

        let repo = MediaRepository::new(cache, config).await?;
        repo.check_database_integrity().await?;

        let corrupt_preserved = std::fs::read_dir(&data_dir)?
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("picshow.db.corrupt-")
            });
        assert!(
            corrupt_preserved,
            "expected the original corrupt db to be preserved, not deleted"
        );

        Ok(())
    }

    #[tokio::test]
    async fn startup_fails_closed_when_no_verified_backup_exists() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let backup_dir = tempfile::tempdir()?;

        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let backup_path = format!(
            "{}{}",
            backup_dir.path().display(),
            std::path::MAIN_SEPARATOR
        );
        let db_path = format!("{}picshow.db", data_path);

        fs::write(&db_path, b"not a sqlite database at all").await?;

        let config = Arc::new(AppConfig {
            db_path: data_path,
            backup_folder_path: backup_path,
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);

        let err = MediaRepository::new(cache, config)
            .await
            .expect_err("startup should refuse to proceed with no good backup available");
        assert!(!err.to_string().is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn lock_writes_does_not_leak_permits() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let backup_dir = tempfile::tempdir()?;
        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let backup_path = format!(
            "{}{}",
            backup_dir.path().display(),
            std::path::MAIN_SEPARATOR
        );
        let config = Arc::new(AppConfig {
            db_path: data_path,
            backup_folder_path: backup_path,
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);
        let repo = MediaRepository::new(cache, config).await?;

        // Run 5 lock/unlock cycles; permits must stay at 1 (no leak).
        for _ in 0..5 {
            repo.lock_writes().await?;
            assert_eq!(
                repo.lock_semaphore.available_permits(),
                0,
                "lock should hold permit (0 available)"
            );
            repo.unlock_writes().await?;
            assert_eq!(
                repo.lock_semaphore.available_permits(),
                1,
                "unlock should restore permit to 1"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn get_write_conn_waits_during_backup_instead_of_failing() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let backup_dir = tempfile::tempdir()?;
        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let backup_path = format!(
            "{}{}",
            backup_dir.path().display(),
            std::path::MAIN_SEPARATOR
        );
        let config = Arc::new(AppConfig {
            db_path: data_path,
            backup_folder_path: backup_path,
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);
        let repo = Arc::new(MediaRepository::new(cache, config).await?);

        // Hold backup lock
        repo.lock_writes().await?;

        // Spawn a writer that should wait (not fail) while lock is held
        let repo_clone = repo.clone();
        let writer = tokio::spawn(async move {
            // Should block until unlock and then succeed within timeout
            repo_clone.get_write_conn().await
        });

        // Give writer time to enter wait loop
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !writer.is_finished(),
            "writer should be waiting, not failed"
        );

        // Unlock - writer should now succeed
        repo.unlock_writes().await?;
        let result = tokio::time::timeout(Duration::from_secs(2), writer)
            .await
            .expect("writer should complete after unlock")?;
        assert!(
            result.is_ok(),
            "get_write_conn should succeed after unlock, got {:?}",
            result.err()
        );

        Ok(())
    }

    #[tokio::test]
    async fn get_write_conn_survives_backup_longer_than_30s() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let config = Arc::new(AppConfig {
            db_path: data_path,
            ..AppConfig::default()
        });
        let repo = Arc::new(MediaRepository::new(AppCache::new(1), config).await?);

        // Freeze the clock only after the DB is open: sqlx does its IO on worker
        // threads, and auto-advance would fire its 30s pool timeouts during setup.
        // From here on nothing touches the DB, so sleeps complete instantly.
        tokio::time::pause();

        repo.lock_writes().await?;
        let r2 = repo.clone();
        let writer = tokio::spawn(async move { r2.get_write_conn().await.map(|_| ()) });

        // A backup of a multi-GB database holding the lock for minutes
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert!(!writer.is_finished(), "writer gave up while the backup held the lock");
        repo.unlock_writes().await?;

        let result = writer.await?;
        assert!(
            result.is_ok(),
            "writer failed during long backup: {:?}",
            result.err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_lock_writes_are_serialized() -> Result<()> {
        let data_dir = tempfile::tempdir()?;
        let backup_dir = tempfile::tempdir()?;
        let data_path = format!("{}{}", data_dir.path().display(), std::path::MAIN_SEPARATOR);
        let backup_path = format!(
            "{}{}",
            backup_dir.path().display(),
            std::path::MAIN_SEPARATOR
        );
        let config = Arc::new(AppConfig {
            db_path: data_path,
            backup_folder_path: backup_path,
            ..AppConfig::default()
        });
        let cache = AppCache::new(1);
        let repo = Arc::new(MediaRepository::new(cache, config).await?);

        // First lock holds the permit
        repo.lock_writes().await?;

        // Second lock attempt should block until first unlocks
        let repo2 = repo.clone();
        let second_lock = tokio::spawn(async move { repo2.lock_writes().await });

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !second_lock.is_finished(),
            "second lock_writes should block while first holds lock"
        );

        repo.unlock_writes().await?;
        let result = tokio::time::timeout(Duration::from_secs(1), second_lock)
            .await
            .expect("second lock should complete after unlock")?;
        assert!(
            result.is_ok(),
            "second lock should succeed after first unlock"
        );
        // Cleanup second lock
        repo.unlock_writes().await?;

        Ok(())
    }
}
