//! Thumbnails live on disk, one immutable file per id, instead of as blobs in SQLite.
//!
//! They are ~70 KB each and make up nearly all of the database, yet are only ever
//! fetched by id. Keeping them out of the database keeps it small enough to stay in
//! the page cache, makes the integrity check and backups cheap, and lets the OS
//! serve them straight from its own cache.

use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct ThumbnailStore {
    root: PathBuf,
}

impl ThumbnailStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn path_for(&self, id: &Uuid) -> PathBuf {
        let name = id.simple().to_string();
        // UUIDv7 ids share their leading digits within a timestamp window, so shard on
        // the random tail to spread files evenly over 256 directories.
        self.root.join(&name[30..]).join(format!("{name}.jpg"))
    }

    /// Writes the thumbnail durably: the file is fsynced and renamed into place, then
    /// the directory is fsynced, so a row that references it never outlives its bytes.
    pub async fn put(&self, id: &Uuid, data: &[u8]) -> Result<()> {
        let path = self.path_for(id);
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || write_durably(&path, &data)).await?
    }

    pub async fn get(&self, id: &Uuid) -> Result<Option<Vec<u8>>> {
        match tokio::fs::read(self.path_for(id)).await {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("reading thumbnail file"),
        }
    }

    pub async fn remove(&self, id: &Uuid) -> Result<()> {
        match tokio::fs::remove_file(self.path_for(id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context("removing thumbnail file"),
        }
    }

    /// The ids among `ids` that have no (or an empty) file.
    pub async fn retain_missing(&self, ids: Vec<Uuid>) -> Result<Vec<Uuid>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            ids.into_iter()
                .filter(|id| {
                    fs::metadata(store.path_for(id)).map_or(true, |m| m.len() == 0)
                })
                .collect()
        })
        .await
        .map_err(Into::into)
    }

    /// Deletes thumbnail files whose id is not in `keep`, and stale temp files left by
    /// an interrupted write. Anything newer than `min_age` is left alone: a file is
    /// written before the row that references it commits.
    pub async fn sweep(&self, keep: HashSet<Uuid>, min_age: Duration) -> Result<usize> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || sweep_blocking(&root, &keep, min_age)).await?
    }
}

fn write_durably(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("thumbnail path has no parent")?;
    fs::create_dir_all(dir).context("creating thumbnail directory")?;
    let tmp = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&tmp).context("creating thumbnail temp file")?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path).context("moving thumbnail into place")?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn sweep_blocking(root: &Path, keep: &HashSet<Uuid>, min_age: Duration) -> Result<usize> {
    let mut removed = 0;
    let Ok(shards) = fs::read_dir(root) else {
        return Ok(0);
    };
    let now = SystemTime::now();
    for shard in shards.flatten() {
        let Ok(files) = fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in files.flatten() {
            let path = entry.path();
            let old_enough = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= min_age);
            if !old_enough {
                continue;
            }
            let orphan = match path.extension().and_then(|e| e.to_str()) {
                Some("tmp") => true,
                Some("jpg") => path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .is_some_and(|id| !keep.contains(&id)),
                _ => false,
            };
            if orphan && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_then_get_round_trips_and_missing_is_none() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ThumbnailStore::new(dir.path());
        let id = Uuid::now_v7();
        assert!(store.get(&id).await?.is_none());
        store.put(&id, b"jpeg bytes").await?;
        assert_eq!(store.get(&id).await?.as_deref(), Some(&b"jpeg bytes"[..]));
        store.put(&id, b"replaced").await?;
        assert_eq!(store.get(&id).await?.as_deref(), Some(&b"replaced"[..]));
        Ok(())
    }

    #[tokio::test]
    async fn remove_is_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ThumbnailStore::new(dir.path());
        let id = Uuid::now_v7();
        store.put(&id, b"x").await?;
        store.remove(&id).await?;
        store.remove(&id).await?;
        assert!(store.get(&id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn sweep_removes_only_unreferenced_files_old_enough() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ThumbnailStore::new(dir.path());
        let (kept, orphan) = (Uuid::now_v7(), Uuid::now_v7());
        store.put(&kept, b"k").await?;
        store.put(&orphan, b"o").await?;
        let keep: HashSet<Uuid> = [kept].into();

        // Fresh files are never touched, even orphans: their row may not have committed yet.
        assert_eq!(store.sweep(keep.clone(), Duration::from_secs(3600)).await?, 0);
        assert!(store.get(&orphan).await?.is_some());

        assert_eq!(store.sweep(keep, Duration::ZERO).await?, 1);
        assert!(store.get(&orphan).await?.is_none());
        assert!(store.get(&kept).await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn retain_missing_reports_absent_and_empty_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ThumbnailStore::new(dir.path());
        let (present, empty, absent) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        store.put(&present, b"x").await?;
        store.put(&empty, b"").await?;
        let mut missing = store.retain_missing(vec![present, empty, absent]).await?;
        missing.sort();
        let mut expected = vec![empty, absent];
        expected.sort();
        assert_eq!(missing, expected);
        Ok(())
    }

    #[test]
    fn path_shards_on_the_random_tail() {
        let store = ThumbnailStore::new("/t");
        let id = Uuid::parse_str("01a214be-ed51-76bc-bd71-29944f01ce5f").unwrap();
        assert_eq!(
            store.path_for(&id),
            PathBuf::from("/t/5f/01a214beed5176bcbd7129944f01ce5f.jpg")
        );
    }
}
