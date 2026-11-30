use std::sync::Arc;

use anyhow::Result;
use tracing::info;

use crate::{cache::AppCache, config::AppConfig, data::repository::MediaRepository};

/// Moves thumbnail bytes out of the database into the thumbnail store and drops rows
/// that nothing references. Needs exclusive access to the database.
pub async fn handle_migrate_thumbnails(config: AppConfig) -> Result<()> {
    if std::net::TcpListener::bind(("0.0.0.0", config.port)).is_err() {
        return Err(anyhow::anyhow!(
            "Port {} is in use: stop the running server before migrating thumbnails",
            config.port
        ));
    }
    let repo = MediaRepository::new(AppCache::new(1), Arc::new(config)).await?;
    repo.migrate_thumbnails_to_files().await?;
    info!("Thumbnail migration completed");
    Ok(())
}
