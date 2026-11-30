use std::sync::Arc;

use anyhow::Result;

use crate::{
    cache::AppCache, config::AppConfig, data::repository::MediaRepository,
    files::processor::Processor,
};

/// Renders again any thumbnail whose file is missing, from the original media file.
/// The server does this itself after every scan; this runs it on demand.
pub async fn handle_regenerate_thumbnails(config: AppConfig) -> Result<()> {
    if std::net::TcpListener::bind(("0.0.0.0", config.port)).is_err() {
        return Err(anyhow::anyhow!(
            "Port {} is in use: stop the running server first (it regenerates missing thumbnails after each scan anyway)",
            config.port
        ));
    }
    let config = Arc::new(config);
    let repo = Arc::new(MediaRepository::new(AppCache::new(1), config.clone()).await?);
    Processor::new(config, repo)
        .regenerate_missing_thumbnails()
        .await?;
    Ok(())
}
