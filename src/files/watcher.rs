//! Watches the media folder and turns what happens in it into
//! `ProcessorCommand::ProcessPaths`, so new files show up without waiting for a scan.
//!
//! Two things make this more than "forward every event":
//!
//! * A file that is still being copied or downloaded must not be processed half-written.
//!   Paths are held back until they have been quiet for a while *and* their size and
//!   modification time stop changing ([`Settler`]).
//! * The app's own activity must not feed back into itself. Reading a file raises access
//!   events, and the app moves files into `trash`/`duplicates` and keeps its database in
//!   places that may sit in the folder. Only content-changing event kinds are accepted
//!   ([`is_content_event`]) and only media files directly in the folder ([`PathFilter`]).
//!
//! The periodic scan stays as the safety net for whatever this misses (network mounts
//! raise no events, for one).

use crate::{config::AppConfig, ipc::ProcessorCommand};
use anyhow::{Context, Result};
use notify::{
    event::{AccessKind, AccessMode, ModifyKind},
    Event, EventKind, RecursiveMode, Watcher,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::{sync::broadcast, time};
use tracing::{debug, info, warn};

/// How long a path must see no events before it is even looked at.
const QUIET_PERIOD: Duration = Duration::from_secs(2);
/// How often paths that may be ready are checked.
const CHECK_EVERY: Duration = Duration::from_millis(750);

/// Runs until `shutdown_rx` fires. Fails only if the watch can't be set up; the caller
/// then carries on with periodic scans alone.
pub async fn run_watcher(
    config: Arc<AppConfig>,
    command_tx: broadcast::Sender<ProcessorCommand>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> Result<()> {
    let folder = PathBuf::from(config.folder_path.as_str());
    let filter = PathFilter::new(&config);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |event| {
        let _ = event_tx.send(event);
    })
    .context("creating the file watcher")?;
    watcher
        .watch(&folder, RecursiveMode::NonRecursive)
        .with_context(|| format!("watching {}", folder.display()))?;
    info!("Watching {} for new files", folder.display());

    let mut settler = Settler::new(QUIET_PERIOD);
    let mut check = time::interval(CHECK_EVERY);
    check.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                debug!("Stopping the file watcher");
                return Ok(());
            }
            Some(event) = event_rx.recv() => match event {
                Ok(event) => {
                    if event.need_rescan() {
                        // The kernel dropped events; only a scan can catch up.
                        warn!("File watcher lost events, scheduling a full scan");
                        let _ = command_tx.send(ProcessorCommand::TriggerScan);
                    }
                    observe(&event, &filter, &mut settler);
                }
                Err(e) => warn!("File watcher error: {}", e),
            },
            _ = check.tick(), if !settler.is_empty() => {
                let ready = settler.take_ready(Instant::now(), probe);
                if !ready.is_empty() {
                    debug!("{} file(s) settled", ready.len());
                    let _ = command_tx.send(ProcessorCommand::ProcessPaths(ready));
                }
            }
        }
    }
}

fn observe(event: &Event, filter: &PathFilter, settler: &mut Settler) {
    if !is_content_event(&event.kind) {
        return;
    }
    let now = Instant::now();
    for path in event.paths.iter().filter(|p| filter.wants(p)) {
        settler.observe(path.clone(), now);
    }
}

/// Events that mean the content or the existence of a name changed. Access events
/// (open, read, close-after-read) are what the app itself causes by reading a file to hash
/// it, so they must not count; neither do metadata-only changes.
fn is_content_event(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        _ => false,
    }
}

/// Which paths are worth looking at: media files directly in the folder, and nothing the
/// app itself puts there.
#[derive(Debug, Clone)]
struct PathFilter {
    folder: PathBuf,
    /// The database file; its `-wal`/`-shm`/`-journal` companions share it as a prefix.
    db_file: String,
    /// Folders the app moves files into.
    own_dirs: [PathBuf; 2],
}

impl PathFilter {
    fn new(config: &AppConfig) -> Self {
        let folder = PathBuf::from(config.folder_path.as_str());
        Self {
            own_dirs: [folder.join("trash"), folder.join("duplicates")],
            // Same construction the repository uses to open it.
            db_file: format!("{}picshow.db", config.db_path),
            folder,
        }
    }

    fn wants(&self, path: &Path) -> bool {
        if path.parent() != Some(self.folder.as_path()) {
            return false; // inside trash/, duplicates/ or any other subfolder
        }
        if self.own_dirs.iter().any(|d| d == path) {
            return false;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if name.starts_with('.') || is_partial_download(name) {
            return false;
        }
        if path.to_string_lossy().starts_with(&self.db_file) {
            return false;
        }
        is_media_name(path)
    }
}

/// Same rule the scan uses to pick a media type: the extension has to say image or video.
fn is_media_name(path: &Path) -> bool {
    mime_guess::from_path(path)
        .iter()
        .any(|m| m.type_() == mime_guess::mime::IMAGE || m.type_() == mime_guess::mime::VIDEO)
}

/// Names that download managers and editors use for work in progress.
fn is_partial_download(name: &str) -> bool {
    const SUFFIXES: [&str; 6] = [".part", ".crdownload", ".tmp", ".temp", ".partial", "~"];
    let lower = name.to_ascii_lowercase();
    SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// What a path looks like right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    Missing,
    Dir,
    File { len: u64, modified: Option<SystemTime> },
}

fn probe(path: &Path) -> Probe {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Probe::Dir,
        Ok(m) => Probe::File {
            len: m.len(),
            modified: m.modified().ok(),
        },
        Err(_) => Probe::Missing,
    }
}

struct Pending {
    last_event: Instant,
    /// What the path looked like at the previous check, once it had been quiet.
    last_probe: Option<Probe>,
}

/// Holds paths back until they have stopped changing.
///
/// A path becomes ready when it has seen no event for `quiet` *and* two consecutive
/// checks after that find it identical (same size and modification time, or still missing).
/// A writer that pauses longer than `quiet` but keeps growing the file is caught by the
/// second condition; a new event for the path starts the wait over.
pub(crate) struct Settler {
    quiet: Duration,
    pending: HashMap<PathBuf, Pending>,
}

impl Settler {
    pub(crate) fn new(quiet: Duration) -> Self {
        Self {
            quiet,
            pending: HashMap::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn observe(&mut self, path: PathBuf, now: Instant) {
        self.pending.insert(
            path,
            Pending {
                last_event: now,
                last_probe: None,
            },
        );
    }

    /// Removes and returns the paths that have settled. Directories are dropped.
    pub(crate) fn take_ready(
        &mut self,
        now: Instant,
        probe: impl Fn(&Path) -> Probe,
    ) -> Vec<PathBuf> {
        let mut ready = Vec::new();
        let mut dropped = Vec::new();
        for (path, pending) in self.pending.iter_mut() {
            if now.saturating_duration_since(pending.last_event) < self.quiet {
                continue;
            }
            let current = probe(path);
            if current == Probe::Dir {
                dropped.push(path.clone());
            } else if pending.last_probe.as_ref() == Some(&current) {
                ready.push(path.clone());
            } else {
                pending.last_probe = Some(current);
            }
        }
        for path in ready.iter().chain(&dropped) {
            self.pending.remove(path);
        }
        ready.sort();
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, MetadataKind, RemoveKind, RenameMode};
    use std::cell::RefCell;
    use std::collections::HashMap;

    const QUIET: Duration = Duration::from_secs(2);

    fn file(len: u64) -> Probe {
        Probe::File {
            len,
            modified: None,
        }
    }

    fn filter() -> PathFilter {
        let config = AppConfig {
            folder_path: "/media/pics".into(),
            db_path: "/media/pics/".into(),
            ..AppConfig::default()
        };
        PathFilter::new(&config)
    }

    #[test]
    fn a_file_is_held_until_quiet_and_unchanged_across_two_checks() {
        let t0 = Instant::now();
        let mut settler = Settler::new(QUIET);
        settler.observe("/media/pics/a.jpg".into(), t0);
        let stat = |_: &Path| file(10);

        assert!(settler.take_ready(t0 + Duration::from_secs(1), stat).is_empty());
        // Quiet now, but this is only the first look.
        assert!(settler.take_ready(t0 + Duration::from_secs(3), stat).is_empty());
        assert_eq!(
            settler.take_ready(t0 + Duration::from_secs(4), stat),
            vec![PathBuf::from("/media/pics/a.jpg")]
        );
        assert!(settler.is_empty());
    }

    #[test]
    fn a_file_that_keeps_growing_is_never_ready_even_when_events_stop() {
        let t0 = Instant::now();
        let mut settler = Settler::new(QUIET);
        settler.observe("/media/pics/big.mp4".into(), t0);
        let size = RefCell::new(100);
        let stat = |_: &Path| {
            *size.borrow_mut() += 100; // the copy is still going
            file(*size.borrow())
        };
        for secs in 3..10 {
            assert!(settler.take_ready(t0 + Duration::from_secs(secs), stat).is_empty());
        }
        assert!(!settler.is_empty());
    }

    #[test]
    fn a_new_event_restarts_the_wait() {
        let t0 = Instant::now();
        let mut settler = Settler::new(QUIET);
        let path = PathBuf::from("/media/pics/a.jpg");
        settler.observe(path.clone(), t0);
        let stat = |_: &Path| file(10);
        assert!(settler.take_ready(t0 + Duration::from_secs(3), stat).is_empty());
        settler.observe(path.clone(), t0 + Duration::from_secs(3));
        assert!(settler.take_ready(t0 + Duration::from_secs(4), stat).is_empty());
        assert!(settler.take_ready(t0 + Duration::from_secs(6), stat).is_empty());
        assert_eq!(settler.take_ready(t0 + Duration::from_secs(7), stat), vec![path]);
    }

    #[test]
    fn a_removed_file_settles_as_missing_and_a_directory_is_dropped() {
        let t0 = Instant::now();
        let mut settler = Settler::new(QUIET);
        settler.observe("/media/pics/gone.jpg".into(), t0);
        settler.observe("/media/pics/folder".into(), t0);
        let probes: HashMap<&str, Probe> = HashMap::from([
            ("/media/pics/gone.jpg", Probe::Missing),
            ("/media/pics/folder", Probe::Dir),
        ]);
        let stat = |p: &Path| probes[p.to_str().unwrap()].clone();
        assert!(settler.take_ready(t0 + Duration::from_secs(3), stat).is_empty());
        assert_eq!(
            settler.take_ready(t0 + Duration::from_secs(4), stat),
            vec![PathBuf::from("/media/pics/gone.jpg")]
        );
        assert!(settler.is_empty());
    }

    #[test]
    fn reading_a_file_is_not_a_content_event() {
        use notify::event::AccessKind::*;
        for kind in [Open(AccessMode::Any), Read, Close(AccessMode::Read)] {
            assert!(!is_content_event(&EventKind::Access(kind)));
        }
        assert!(!is_content_event(&EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Any
        ))));
        assert!(is_content_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
        assert!(is_content_event(&EventKind::Create(CreateKind::File)));
        assert!(is_content_event(&EventKind::Remove(RemoveKind::File)));
        assert!(is_content_event(&EventKind::Modify(ModifyKind::Data(
            DataChange::Any
        ))));
        assert!(is_content_event(&EventKind::Modify(ModifyKind::Name(
            RenameMode::Both
        ))));
    }

    #[test]
    fn the_apps_own_files_and_folders_are_ignored() {
        let f = filter();
        assert!(f.wants(Path::new("/media/pics/a.jpg")));
        assert!(f.wants(Path::new("/media/pics/clip.MP4")));
        // moved there by the app
        assert!(!f.wants(Path::new("/media/pics/trash/a.jpg")));
        assert!(!f.wants(Path::new("/media/pics/duplicates/a.jpg")));
        assert!(!f.wants(Path::new("/media/pics/trash")));
        assert!(!f.wants(Path::new("/media/pics/duplicates")));
        // the database sitting in the media folder
        assert!(!f.wants(Path::new("/media/pics/picshow.db")));
        assert!(!f.wants(Path::new("/media/pics/picshow.db-wal")));
    }

    #[test]
    fn unfinished_hidden_and_non_media_names_are_ignored() {
        let f = filter();
        for name in [
            "a.jpg.part",
            "b.mp4.crdownload",
            "c.jpg.tmp",
            ".hidden.jpg",
            "d.jpg~",
            "notes.txt",
            "archive.zip",
            "noext",
        ] {
            assert!(!f.wants(&Path::new("/media/pics").join(name)), "{name}");
        }
    }

    #[test]
    fn the_final_name_after_a_download_finishes_is_wanted() {
        // The download manager renames x.jpg.part to x.jpg: the new name is what matters.
        let f = filter();
        assert!(!f.wants(Path::new("/media/pics/x.jpg.part")));
        assert!(f.wants(Path::new("/media/pics/x.jpg")));
    }

    #[test]
    fn a_trailing_slash_on_the_folder_does_not_hide_events() {
        let config = AppConfig {
            folder_path: "/media/pics/".into(),
            ..AppConfig::default()
        };
        assert!(PathFilter::new(&config).wants(Path::new("/media/pics/a.jpg")));
    }

    /// Real inotify against a temp folder: a slow writer produces one command after it
    /// finishes, and the app's own reads, trash moves and database writes produce none.
    #[tokio::test]
    async fn end_to_end_on_a_real_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_path_buf();
        let config = Arc::new(AppConfig {
            folder_path: folder.to_string_lossy().into_owned(),
            db_path: format!("{}/", folder.display()),
            ..AppConfig::default()
        });
        let (command_tx, mut command_rx) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let task = tokio::spawn(run_watcher(config, command_tx, shutdown_rx));
        time::sleep(Duration::from_millis(300)).await;

        // Written slowly: events keep coming for longer than the quiet period.
        let target = folder.join("new.jpg");
        for chunk in 0..4 {
            let mut data = std::fs::read(&target).unwrap_or_default();
            data.extend_from_slice(&[chunk; 1024]);
            std::fs::write(&target, data).unwrap();
            time::sleep(Duration::from_millis(900)).await;
        }
        let done = Instant::now();
        let paths = match time::timeout(Duration::from_secs(10), command_rx.recv()).await {
            Ok(Ok(ProcessorCommand::ProcessPaths(paths))) => paths,
            other => panic!("expected ProcessPaths, got {other:?}"),
        };
        assert_eq!(paths, vec![target.clone()]);
        assert!(done.elapsed() >= Duration::from_secs(2), "must wait for quiet");

        // What the app does itself: read the file, move one to trash, write its database.
        let _ = std::fs::read(&target).unwrap();
        std::fs::create_dir(folder.join("trash")).unwrap();
        std::fs::create_dir(folder.join("duplicates")).unwrap();
        std::fs::write(folder.join("trash").join("other.jpg"), b"x").unwrap();
        std::fs::write(folder.join("picshow.db"), b"x").unwrap();
        std::fs::write(folder.join("picshow.db-wal"), b"x").unwrap();
        assert!(
            time::timeout(Duration::from_secs(6), command_rx.recv())
                .await
                .is_err(),
            "the app's own activity must not trigger processing"
        );

        // A deletion is reported too.
        std::fs::remove_file(&target).unwrap();
        match time::timeout(Duration::from_secs(10), command_rx.recv()).await {
            Ok(Ok(ProcessorCommand::ProcessPaths(paths))) => assert_eq!(paths, vec![target]),
            other => panic!("expected ProcessPaths for the removal, got {other:?}"),
        }

        shutdown_tx.send(()).unwrap();
        task.await.unwrap().unwrap();
    }

    #[test]
    fn observe_queues_only_wanted_paths_of_content_events() {
        let f = filter();
        let mut settler = Settler::new(QUIET);
        let read = Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read)))
            .add_path("/media/pics/a.jpg".into());
        observe(&read, &f, &mut settler);
        assert!(settler.is_empty());

        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path("/media/pics/old.jpg".into())
            .add_path("/media/pics/trash/old.jpg".into());
        observe(&rename, &f, &mut settler);
        assert_eq!(settler.pending.len(), 1);
        assert!(settler.pending.contains_key(Path::new("/media/pics/old.jpg")));
    }
}
