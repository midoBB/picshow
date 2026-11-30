//! In-memory index of the whole library, used to serve gallery pages.
//!
//! The library's metadata is a few MB even at tens of thousands of files, so every page
//! is served as a slice of an already-sorted snapshot instead of a database query.
//! Writes bump a generation counter (via `AppCache::invalidate_files_cache`); the next
//! read that sees a newer generation rebuilds the snapshot with a single query.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::{Mutex, RwLock};

use uuid::Uuid;

use super::{FilledMediaFile, Media, MediaType};
use crate::server::{FileQueryType, FilledFileQuery};

pub(crate) struct Entry {
    /// `media_files.rowid`, the id the seeded shuffle has always been keyed on.
    pub rowid: i64,
    pub file: FilledMediaFile,
}

/// Immutable view of every media file, sorted by `created_at` ascending.
pub(crate) struct Snapshot {
    pub generation: u64,
    /// Shared so a patched copy of the snapshot only clones pointers, not files.
    entries: Vec<Arc<Entry>>,
    by_id: HashMap<Uuid, u32>,
    images: Vec<u32>,
    videos: Vec<u32>,
    favorites: Vec<u32>,
}

impl Snapshot {
    /// `entries` must already be sorted by (created_at, rowid) ascending.
    pub fn from_sorted(generation: u64, entries: Vec<Entry>) -> Self {
        Self::from_shared(generation, entries.into_iter().map(Arc::new).collect())
    }

    fn from_shared(generation: u64, entries: Vec<Arc<Entry>>) -> Self {
        let mut by_id = HashMap::with_capacity(entries.len());
        let mut images = Vec::new();
        let mut videos = Vec::new();
        let mut favorites = Vec::new();
        for (pos, entry) in entries.iter().enumerate() {
            let pos = pos as u32;
            by_id.insert(entry.file.id, pos);
            match entry.file.media_type {
                MediaType::Image => images.push(pos),
                MediaType::Video => videos.push(pos),
            }
            if entry.file.is_favorite {
                favorites.push(pos);
            }
        }
        Self {
            generation,
            entries,
            by_id,
            images,
            videos,
            favorites,
        }
    }

    /// The id of the thumbnail file belonging to media file `id`.
    pub fn thumbnail_id(&self, id: &Uuid) -> Option<Uuid> {
        let entry = self.entries.get(*self.by_id.get(id)? as usize)?;
        Some(match &entry.file.media {
            Media::Image(image) => image.thumbnail.id,
            Media::Video(video) => video.thumbnail.id,
        })
    }

    /// A copy of this snapshot with one file's favourite flag changed, or `None` if the
    /// file isn't in it. Sorting is unaffected, so only the favourites list is rebuilt.
    pub fn with_favorite(&self, generation: u64, id: &Uuid, favorite: bool) -> Option<Self> {
        let pos = *self.by_id.get(id)? as usize;
        let mut file = self.entries[pos].file.clone();
        file.is_favorite = favorite;
        let mut entries = self.entries.clone();
        entries[pos] = Arc::new(Entry {
            rowid: self.entries[pos].rowid,
            file,
        });
        Some(Self::from_shared(generation, entries))
    }

    /// A copy of this snapshot without the files in `ids`.
    pub fn without(&self, generation: u64, ids: &HashSet<Uuid>) -> Self {
        let entries = self
            .entries
            .iter()
            .filter(|e| !ids.contains(&e.file.id))
            .cloned()
            .collect();
        Self::from_shared(generation, entries)
    }

    /// Positions (into `entries`) of the files matching `kind`; `None` means all of them.
    fn matching(&self, kind: &FileQueryType) -> Option<&[u32]> {
        match kind {
            FileQueryType::Image => Some(&self.images),
            FileQueryType::Video => Some(&self.videos),
            FileQueryType::Favorite => Some(&self.favorites),
            _ => None,
        }
    }

    pub fn count(&self, kind: &FileQueryType) -> u32 {
        self.matching(kind)
            .map_or(self.entries.len(), <[u32]>::len) as u32
    }

    /// Returns the requested page and the total number of matching files.
    pub fn page(&self, query: &FilledFileQuery) -> (u32, Vec<FilledMediaFile>) {
        let matching = self.matching(&query.file_type);
        let total = self.count(&query.file_type) as usize;
        let offset = (query.page.saturating_sub(1) as usize).saturating_mul(query.page_size as usize);
        let end = offset.saturating_add(query.page_size as usize).min(total);
        if offset >= end {
            return (total as u32, Vec::new());
        }
        let position_of = |k: usize| matching.map_or(k, |m| m[k] as usize);

        let positions: Vec<usize> = if query.order == "random" {
            let seed = query.seed.unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos() as u64 ^ d.as_secs())
            });
            let mut keyed: Vec<(u64, usize)> = (0..total)
                .map(|k| {
                    let pos = position_of(k);
                    (random_key(self.entries[pos].rowid, seed), pos)
                })
                .collect();
            keyed.sort_unstable();
            keyed[offset..end].iter().map(|&(_, pos)| pos).collect()
        } else if query.direction.eq_ignore_ascii_case("asc") {
            (offset..end).map(position_of).collect()
        } else {
            (offset..end).map(|k| position_of(total - 1 - k)).collect()
        };

        (
            total as u32,
            positions
                .into_iter()
                .map(|pos| self.entries[pos].file.clone())
                .collect(),
        )
    }
}

/// Rust port of `repository::random_order_expr`, so a seed yields the same shuffle as it
/// did when the database computed it.
pub(crate) fn random_key(rowid: i64, seed: u64) -> u64 {
    let seed = seed % 100_000_000;
    let mixed = (rowid as u64)
        .wrapping_mul(2_654_435_761)
        .wrapping_add(seed * 40_503)
        % 4_294_967_296;
    (((mixed * ((mixed % 65_521) + 1)) % 4_294_967_296) * 668_265_263 + seed) % 4_294_967_296
}

#[derive(Default)]
pub(crate) struct ListingIndex {
    current: RwLock<Option<Arc<Snapshot>>>,
    rebuild: Mutex<()>,
}

impl fmt::Debug for ListingIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListingIndex").finish_non_exhaustive()
    }
}

impl ListingIndex {
    async fn fresh(&self, generation: u64) -> Option<Arc<Snapshot>> {
        self.current
            .read()
            .await
            .as_ref()
            .filter(|s| s.generation == generation)
            .cloned()
    }

    /// Replaces the stored snapshot with `patch(stored)` if it is exactly the generation
    /// before `to`, i.e. nothing else has changed since. Any other state is left alone: the
    /// next read sees the generation mismatch and rebuilds, which is always correct.
    pub async fn apply(&self, to: u64, patch: impl FnOnce(&Snapshot) -> Option<Snapshot>) {
        let mut current = self.current.write().await;
        if let Some(next) = current
            .as_ref()
            .filter(|s| s.generation + 1 == to)
            .and_then(|s| patch(s))
        {
            *current = Some(Arc::new(next));
        }
    }

    /// The snapshot for `current_generation`, building it with `build` if the stored one is
    /// older. Concurrent readers wait for one rebuild instead of each running their own.
    pub async fn get<F, Fut>(
        &self,
        current_generation: impl Fn() -> u64,
        build: F,
    ) -> anyhow::Result<Arc<Snapshot>>
    where
        F: FnOnce(u64) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<Snapshot>>,
    {
        if let Some(snapshot) = self.fresh(current_generation()).await {
            return Ok(snapshot);
        }
        let _guard = self.rebuild.lock().await;
        // Read the generation before querying: a write that lands mid-build bumps it,
        // so the next read sees a mismatch and rebuilds again.
        let generation = current_generation();
        if let Some(snapshot) = self.fresh(generation).await {
            return Ok(snapshot);
        }
        let snapshot = Arc::new(build(generation).await?);
        *self.current.write().await = Some(snapshot.clone());
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Image, Media, Thumbnail};
    use chrono::{TimeZone, Utc};
    use std::sync::atomic::{AtomicU64, Ordering};
    use uuid::Uuid;

    fn entry(rowid: i64, minute: u32, video: bool, favorite: bool) -> Entry {
        let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, minute, 0).unwrap();
        let media = Media::Image(Image {
            thumbnail: Thumbnail::default(),
            ..Image::default()
        });
        Entry {
            rowid,
            file: FilledMediaFile {
                id: Uuid::from_u128(rowid as u128),
                hash: rowid.to_string(),
                created_at: at,
                filename: format!("{rowid}.jpg"),
                size: 1,
                media_type: if video {
                    MediaType::Video
                } else {
                    MediaType::Image
                },
                last_modified: at,
                media,
                mime_type: "image/jpeg".into(),
                is_favorite: favorite,
            },
        }
    }

    fn query(kind: FileQueryType, page: u32, size: u32, order: &str, dir: &str, seed: Option<u64>) -> FilledFileQuery {
        FilledFileQuery {
            page,
            page_size: size,
            order: order.into(),
            direction: dir.into(),
            seed,
            file_type: kind,
        }
    }

    fn snapshot() -> Snapshot {
        // rowid 1..=6 created one minute apart; evens are videos, 3 and 6 are favourites.
        Snapshot::from_sorted(
            0,
            (1..=6)
                .map(|i| entry(i, i as u32, i % 2 == 0, i == 3 || i == 6))
                .collect(),
        )
    }

    fn ids(files: &[FilledMediaFile]) -> Vec<i64> {
        files.iter().map(|f| f.hash.parse().unwrap()).collect()
    }

    #[test]
    fn created_at_pages_in_both_directions_and_past_the_end() {
        let s = snapshot();
        let (total, page) = s.page(&query(FileQueryType::All, 1, 4, "created_at", "desc", None));
        assert_eq!((total, ids(&page)), (6, vec![6, 5, 4, 3]));
        let (_, page) = s.page(&query(FileQueryType::All, 2, 4, "created_at", "desc", None));
        assert_eq!(ids(&page), vec![2, 1]);
        let (_, page) = s.page(&query(FileQueryType::All, 1, 4, "created_at", "asc", None));
        assert_eq!(ids(&page), vec![1, 2, 3, 4]);
        let (total, page) = s.page(&query(FileQueryType::All, 3, 4, "created_at", "desc", None));
        assert_eq!((total, page.len()), (6, 0));
        let (_, page) = s.page(&query(FileQueryType::All, 0, 4, "created_at", "desc", None));
        assert_eq!(ids(&page), vec![6, 5, 4, 3], "page 0 behaves like page 1");
    }

    #[test]
    fn filters_apply_before_paging() {
        let s = snapshot();
        let (total, page) = s.page(&query(FileQueryType::Video, 1, 10, "created_at", "desc", None));
        assert_eq!((total, ids(&page)), (3, vec![6, 4, 2]));
        let (total, page) = s.page(&query(FileQueryType::Image, 1, 2, "created_at", "asc", None));
        assert_eq!((total, ids(&page)), (3, vec![1, 3]));
        let (total, page) = s.page(&query(FileQueryType::Favorite, 1, 10, "created_at", "desc", None));
        assert_eq!((total, ids(&page)), (2, vec![6, 3]));
    }

    #[test]
    fn random_order_is_a_stable_permutation_per_seed() {
        let s = snapshot();
        let all = |seed| {
            let (_, p) = s.page(&query(FileQueryType::All, 1, 100, "random", "desc", Some(seed)));
            ids(&p)
        };
        let mut sorted = all(7);
        assert_eq!(all(7), sorted, "same seed, same order");
        sorted.sort();
        assert_eq!(sorted, vec![1, 2, 3, 4, 5, 6]);
        // Paging a shuffle must partition it, with no overlap between pages.
        let (_, p1) = s.page(&query(FileQueryType::All, 1, 4, "random", "desc", Some(7)));
        let (_, p2) = s.page(&query(FileQueryType::All, 2, 4, "random", "desc", Some(7)));
        assert_eq!([ids(&p1), ids(&p2)].concat(), all(7));
    }

    #[test]
    fn random_key_matches_the_sql_expression() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for seed in [0u64, 7, 42, 424_242, 99_999_999, 1_800_000_000, u64::MAX] {
            for rowid in [1i64, 2, 3, 17, 255, 12_345, 1_000_003, 1 << 29] {
                let sql = format!(
                    "SELECT {}",
                    crate::data::repository::random_order_expr(&rowid.to_string(), seed)
                );
                let expected: i64 = conn.query_row(&sql, [], |r| r.get(0)).unwrap();
                assert_eq!(random_key(rowid, seed), expected as u64, "rowid {rowid} seed {seed}");
            }
        }
    }

    #[test]
    fn with_favorite_and_without_patch_every_view() {
        let s = snapshot();
        let id = |i: u128| Uuid::from_u128(i);
        let patched = s.with_favorite(1, &id(2), true).unwrap();
        let (total, page) = patched.page(&query(FileQueryType::Favorite, 1, 10, "created_at", "desc", None));
        assert_eq!((total, ids(&page)), (3, vec![6, 3, 2]));
        let patched = patched.with_favorite(2, &id(3), false).unwrap();
        let (_, page) = patched.page(&query(FileQueryType::Favorite, 1, 10, "created_at", "desc", None));
        assert_eq!(ids(&page), vec![6, 2]);
        assert!(s.with_favorite(1, &id(99), true).is_none());
        // The original is untouched: readers holding it keep a consistent view.
        assert_eq!(s.count(&FileQueryType::Favorite), 2);

        let gone: HashSet<Uuid> = [id(2), id(3)].into();
        let trimmed = s.without(1, &gone);
        let (total, page) = trimmed.page(&query(FileQueryType::All, 1, 10, "created_at", "asc", None));
        assert_eq!((total, ids(&page)), (4, vec![1, 4, 5, 6]));
        assert_eq!(trimmed.count(&FileQueryType::Video), 2);
        assert_eq!(trimmed.count(&FileQueryType::Favorite), 1);
        assert!(trimmed.thumbnail_id(&id(2)).is_none());
        assert!(trimmed.thumbnail_id(&id(4)).is_some());
    }

    #[tokio::test]
    async fn apply_only_patches_the_directly_preceding_generation() {
        let index = ListingIndex::default();
        index.get(|| 1, |g| async move { Ok(snapshot_at(g)) }).await.unwrap();
        let bump = |s: &Snapshot| Some(Snapshot::from_sorted(s.generation + 1, vec![]));
        index.apply(3, bump).await; // skips a generation: ignored
        assert_eq!(index.current.read().await.as_ref().unwrap().generation, 1);
        index.apply(2, bump).await;
        assert_eq!(index.current.read().await.as_ref().unwrap().generation, 2);
    }

    fn snapshot_at(generation: u64) -> Snapshot {
        Snapshot::from_sorted(generation, vec![entry(1, 1, false, false)])
    }

    #[tokio::test]
    async fn rebuilds_only_when_the_generation_moves() {
        let index = ListingIndex::default();
        let generation = AtomicU64::new(1);
        let builds = AtomicU64::new(0);
        let builds_ref = &builds;
        let get = || async {
            index
                .get(
                    || generation.load(Ordering::SeqCst),
                    |g| async move {
                        builds_ref.fetch_add(1, Ordering::SeqCst);
                        Ok(Snapshot::from_sorted(g, vec![]))
                    },
                )
                .await
                .unwrap()
        };
        get().await;
        get().await;
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        generation.store(2, Ordering::SeqCst);
        assert_eq!(get().await.generation, 2);
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }
}
