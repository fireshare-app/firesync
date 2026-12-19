pub mod catchup;
pub mod network;
pub mod settle;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_full::{new_debouncer, DebouncedEvent, Debouncer, RecommendedCache};
use serde::Serialize;

use crate::config::{WatchMode, WatchedFolder};
use crate::error::{AppError, Result};
use crate::ledger::{Ledger, Outcome};
use crate::queue::rules::{self, SupportedTypes};
use settle::{wait_until_settled, SettleConfig, Settled};

/// Recorders emit a storm of write events per file; without this the settle loop
/// would be started dozens of times for one clip.
const DEBOUNCE: Duration = Duration::from_secs(2);

type Deb = Debouncer<notify::RecommendedWatcher, RecommendedCache>;

/// What the watcher decided, published to the UI so "why didn't my clip upload"
/// has an answer that is visible rather than buried in a log.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub folder_id: String,
    pub path: String,
    pub outcome: String,
    pub reason: Option<String>,
    pub size: u64,
    pub at: i64,
}

/// Where a watched folder stands, for its card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Watching,
    /// Enabled, but its path is not there: an unplugged drive, a share that is
    /// down, a folder moved away. Retried until it comes back.
    Unavailable,
    Paused,
}

/// What `sync` changed.
#[derive(Default)]
pub struct Synced {
    /// Folders a watch was started on just now. Each has a gap behind it to
    /// catch up on.
    pub attached: Vec<String>,
    pub problems: Vec<(String, AppError)>,
}

struct Running {
    /// Held, never read: the watch lasts exactly as long as this does. None
    /// for a folder that is scanned on a timer instead of watched.
    _debouncer: Option<Deb>,
    /// What it was started watching, so a change to it restarts the watch.
    /// Without this, turning on "Watch subfolders" did nothing until relaunch.
    recursive: bool,
    scanning: bool,
}

/// Whether a folder is scanned on a timer rather than watched for changes:
/// because it asked to be, or because it is on a network drive, where change
/// events cannot be relied on.
pub fn scans(folder: &WatchedFolder) -> bool {
    match folder.watch_mode {
        WatchMode::Scan => true,
        WatchMode::Events => false,
        WatchMode::Auto => network::is_network_path(&folder.path),
    }
}

pub struct Watchers {
    running: HashMap<String, Running>,
    tx: tokio::sync::mpsc::UnboundedSender<(String, PathBuf)>,
    debounce: Duration,
    /// Folders whose watch reported that it may have missed events — a
    /// change buffer overflowing, or an error from the watch itself. They get a
    /// catch-up scan at the next opportunity.
    rescan: Arc<Mutex<HashSet<String>>>,
    /// The last problem logged per folder. `sync` runs whenever the folders
    /// page refreshes, and a folder whose drive is unplugged would otherwise
    /// write the same warning into the log on every one of those.
    reported: HashMap<String, String>,
}

impl Watchers {
    pub fn new(tx: tokio::sync::mpsc::UnboundedSender<(String, PathBuf)>) -> Self {
        Self { running: HashMap::new(), tx, debounce: DEBOUNCE, rescan: Arc::default(), reported: HashMap::new() }
    }

    /// Tests need the debounce shorter than the two seconds a real recorder
    /// warrants, or every case costs a wall-clock eternity.
    #[cfg(test)]
    pub fn with_debounce(
        tx: tokio::sync::mpsc::UnboundedSender<(String, PathBuf)>,
        debounce: Duration,
    ) -> Self {
        Self { running: HashMap::new(), tx, debounce, rescan: Arc::default(), reported: HashMap::new() }
    }

    /// Bring the running watchers in line with the configured folders. Called on
    /// startup and after any folder is added, removed, paused or resumed.
    #[cfg(test)]
    pub fn sync(&mut self, folders: &[WatchedFolder]) -> Synced {
        self.sync_with(folders, &HashSet::new())
    }

    /// `sync`, told which enabled folders were found missing.
    ///
    /// Reachability is asked by the caller, before this is locked, because on a
    /// network share that has gone away the question can take as long as the
    /// network's timeout — and the folders page waits on this lock.
    pub fn sync_with(&mut self, folders: &[WatchedFolder], unreachable: &HashSet<String>) -> Synced {
        let wanted: HashMap<&str, (bool, bool)> = folders
            .iter()
            .filter(|f| f.enabled)
            .map(|f| (f.id.as_str(), (f.include_subfolders, scans(f))))
            .collect();

        // Stopped when no longer wanted, and restarted when what it should
        // cover, or how, has changed.
        self.running
            .retain(|id, r| wanted.get(id.as_str()) == Some(&(r.recursive, r.scanning)));
        self.reported.retain(|id, _| wanted.contains_key(id.as_str()));

        // A folder whose path has gone — a drive pulled out, a share down — is
        // stopped rather than left watching nothing and looking fine. The next
        // sync tries it again.
        for folder in folders.iter().filter(|f| unreachable.contains(&f.id)) {
            if self.running.remove(&folder.id).is_some() {
                log::warn!("{} is no longer reachable", folder.path.display());
            }
        }

        let mut synced = Synced::default();
        for folder in folders.iter().filter(|f| f.enabled) {
            if self.running.contains_key(&folder.id) {
                continue;
            }
            let scanning = wanted.get(folder.id.as_str()).is_some_and(|(_, scanning)| *scanning);
            let started = if unreachable.contains(&folder.id) {
                Err(not_reachable(folder))
            } else if scanning {
                Ok(None)
            } else {
                self.start_one(folder).map(Some)
            };
            match started {
                Ok(debouncer) => {
                    log::info!(
                        "{} {}{}",
                        if scanning { "Scanning" } else { "Watching" },
                        folder.path.display(),
                        if folder.include_subfolders { " and its subfolders" } else { "" }
                    );
                    self.reported.remove(&folder.id);
                    self.running.insert(
                        folder.id.clone(),
                        Running {
                            _debouncer: debouncer,
                            recursive: folder.include_subfolders,
                            scanning,
                        },
                    );
                    synced.attached.push(folder.id.clone());
                }
                Err(e) => {
                    let message = e.to_string();
                    if self.reported.get(&folder.id) != Some(&message) {
                        log::warn!("Not watching {}: {message}", folder.path.display());
                        self.reported.insert(folder.id.clone(), message);
                    }
                    synced.problems.push((folder.id.clone(), e));
                }
            }
        }
        synced
    }

    /// Folders that asked for a rescan since the last call.
    pub fn take_rescans(&self) -> Vec<String> {
        self.rescan.lock().expect("rescan mutex").drain().collect()
    }

    pub fn is_running(&self, folder_id: &str) -> bool {
        self.running.contains_key(folder_id)
    }

    /// Whether this folder is being scanned on a timer rather than watched.
    pub fn is_scanning(&self, folder_id: &str) -> bool {
        self.running.get(folder_id).is_some_and(|r| r.scanning)
    }

    pub fn availability(&self, folder: &WatchedFolder) -> Availability {
        if !folder.enabled {
            Availability::Paused
        } else if self.running.contains_key(&folder.id) {
            Availability::Watching
        } else {
            Availability::Unavailable
        }
    }

    /// Why this folder is not being watched, if it is not.
    pub fn problem(&self, folder_id: &str) -> Option<&str> {
        self.reported.get(folder_id).map(String::as_str)
    }

    /// Where the watchers send the paths they hear about. A catch-up scan
    /// sends into the same place, so what it finds is settled and ruled on
    /// exactly as a live event would be.
    pub fn sender(&self) -> tokio::sync::mpsc::UnboundedSender<(String, PathBuf)> {
        self.tx.clone()
    }

    fn start_one(&self, folder: &WatchedFolder) -> Result<Deb> {
        if !folder.path.is_dir() {
            return Err(not_reachable(folder));
        }

        let tx = self.tx.clone();
        let folder_id = folder.id.clone();
        let rescan = self.rescan.clone();

        let mut debouncer = new_debouncer(
            self.debounce,
            None,
            move |result: std::result::Result<Vec<DebouncedEvent>, Vec<notify::Error>>| {
                let events = match result {
                    Ok(events) => events,
                    // An error from the watch means it may have missed things.
                    // Rather than guess what, look at the whole folder again.
                    Err(errors) => {
                        log::warn!("The watch reported {} error(s); rescanning", errors.len());
                        rescan.lock().expect("rescan mutex").insert(folder_id.clone());
                        return;
                    }
                };
                for event in events {
                    // The platform's change buffer overflowed and events were
                    // dropped: the same answer.
                    if event.need_rescan() {
                        rescan.lock().expect("rescan mutex").insert(folder_id.clone());
                        continue;
                    }
                    // Creates, writes and renames-into-the-folder all mean "look
                    // at this path". Removals are ignored: the ledger keeps its
                    // row so a file that comes back is not treated as new.
                    if !matches!(
                        event.kind,
                        notify::EventKind::Create(_) | notify::EventKind::Modify(_)
                    ) {
                        continue;
                    }
                    for path in &event.paths {
                        let _ = tx.send((folder_id.clone(), path.clone()));
                    }
                }
            },
        )
        .map_err(describe_watch_error)?;

        let mode = if folder.include_subfolders {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        debouncer.watch(&folder.path, mode).map_err(describe_watch_error)?;

        Ok(debouncer)
    }
}

fn not_reachable(folder: &WatchedFolder) -> AppError {
    AppError::Storage(format!(
        "{} is not a folder, or is not reachable from this machine.",
        folder.path.display()
    ))
}

/// Resolve a path to the form the ledger keys on.
///
/// The baseline scan walks the folder as configured, but notify reports paths
/// with symlinks already resolved — on macOS `/var/folders/…` comes back as
/// `/private/var/folders/…`, and a home directory behind a symlink does the same
/// on Linux. Keying the ledger on the raw string would file one file under two
/// identities, so a clip that was present when the folder was added would be
/// recorded as baseline and then queued anyway by the watcher, which is exactly
/// the promise this feature exists to keep.
///
/// On Windows this also drops the `\\?\` extended-length prefix that
/// `std::fs::canonicalize` adds unconditionally. Nothing here wants it: it
/// showed up verbatim in the interface, and it makes two spellings of the same
/// folder that every path comparison then has to know about. It is kept only
/// for the paths that genuinely require it — ones past the old length limit —
/// which is exactly the distinction `dunce` draws.
///
/// Falls back to the original path when the file has already gone: an identity
/// for something that no longer exists is not worth failing over.
pub fn canonical(path: &std::path::Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The same tidying, for a path that is already recorded and need not exist.
pub fn simplified(path: &std::path::Path) -> PathBuf {
    dunce::simplified(path).to_path_buf()
}

/// notify's errors are accurate and unreadable. The inotify limit in particular
/// is a real thing people hit with a recursive watch on a deep tree, and it
/// deserves to say what to do rather than "os error 28".
fn describe_watch_error(e: notify::Error) -> AppError {
    let detail = e.to_string();
    match e.kind {
        notify::ErrorKind::MaxFilesWatch => AppError::Storage(
            "This machine has run out of filesystem watches. On Linux, raise \
             fs.inotify.max_user_watches — a recursive watch on a deep folder can exhaust the \
             default of 8192."
                .into(),
        ),
        notify::ErrorKind::PathNotFound => {
            AppError::Storage("That folder no longer exists on this machine.".into())
        }
        notify::ErrorKind::Io(ref io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            AppError::Storage("Firesync is not allowed to read that folder.".into())
        }
        _ => AppError::Storage(format!("Could not watch that folder: {detail}")),
    }
}

/// Consume watcher events: wait for each file to finish, apply the folder's
/// rules, and record the verdict.
///
/// A Steam folder's paths are about the session folder they are in rather
/// than about themselves: a chunk being written is that session still being
/// recorded. So each is turned into its session first, and it is the session
/// that is waited on, ruled on and recorded, with `steam_settle`.
pub fn spawn_event_loop<F>(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(String, PathBuf)>,
    ledger: Arc<Ledger>,
    settings: Arc<Mutex<crate::config::Settings>>,
    types: Arc<Mutex<SupportedTypes>>,
    settle_cfg: SettleConfig,
    steam_settle: SettleConfig,
    on_decision: F,
) where
    F: Fn(Decision) + Send + Sync + 'static,
{
    let in_flight: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    let on_decision = Arc::new(on_decision);

    tauri::async_runtime::spawn(async move {
        while let Some((folder_id, path)) = rx.recv().await {
            let current_types = types.lock().expect("types mutex").clone();
            let steam_root = settings
                .lock()
                .expect("settings mutex")
                .folders
                .iter()
                .find(|f| f.id == folder_id && f.steam_recordings)
                .map(|f| f.path.clone());
            let (path, steam) = match steam_root {
                Some(root) => match crate::steam::session_of(&root, &path) {
                    Some(session) => (session, true),
                    // The clip folder itself, its thumbnail, or something of
                    // Steam's that is not a clip. Nothing to upload.
                    None => continue,
                },
                None if rules::worth_settling(&path, &current_types) => (path, false),
                None => continue,
            };

            // One waiter per path. A clip being written produces events for the
            // whole time it is being written; without this each one starts its
            // own settle loop.
            {
                let mut flight = in_flight.lock().expect("in_flight mutex");
                if !flight.insert(path.clone()) {
                    continue;
                }
            }

            let ledger = ledger.clone();
            let settings = settings.clone();
            let in_flight = in_flight.clone();
            let on_decision = on_decision.clone();
            let settle_cfg = if steam { steam_settle.clone() } else { settle_cfg.clone() };

            tauri::async_runtime::spawn(async move {
                let settled = if steam {
                    settle::wait_until_session_settled(&path, &settle_cfg).await
                } else {
                    wait_until_settled(&path, &settle_cfg).await
                };
                in_flight.lock().expect("in_flight mutex").remove(&path);

                let Settled::Ready { size, mtime } = settled else {
                    return;
                };

                let folder = settings
                    .lock()
                    .expect("settings mutex")
                    .folders
                    .iter()
                    .find(|f| f.id == folder_id)
                    .cloned();
                let Some(folder) = folder else { return };

                let verdict = if folder.steam_recordings {
                    crate::steam::evaluate(&folder, &path, size)
                } else {
                    rules::evaluate(&folder, &path, size, &current_types)
                };
                // Same identity the baseline scan used, or the two disagree.
                let path_str = canonical(&path).to_string_lossy().to_string();

                let outcome = match ledger.observe(
                    &folder_id,
                    &path_str,
                    size as i64,
                    mtime,
                    verdict.as_deref(),
                ) {
                    Ok(o) => o,
                    Err(e) => {
                        log::error!("Could not record {path_str}: {e}");
                        return;
                    }
                };

                // Nothing changed and nothing to say — do not spam the UI.
                if matches!(outcome, Outcome::Unchanged | Outcome::Held) {
                    return;
                }

                match &verdict {
                    Some(reason) => log::info!("Skipped {path_str} ({size} bytes): {reason}"),
                    None => log::info!("{outcome:?}: {path_str} ({size} bytes)"),
                }

                on_decision(Decision {
                    folder_id,
                    path: path_str,
                    outcome: format!("{outcome:?}").to_lowercase(),
                    reason: verdict,
                    size,
                    at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                });
            });
        }
    });
}

/// One file found by a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    pub size: i64,
    pub mtime: i64,
    /// When this copy of the file came into being, where the filesystem knows.
    /// Zero where it does not.
    pub created: i64,
}

impl Found {
    /// When the file appeared in the folder, as well as that can be told.
    ///
    /// The later of the two times, because each covers what the other misses.
    /// A recording's mtime is when it finished. A copy keeps its original
    /// mtime on Windows but gets a fresh creation time, and a copy is as new
    /// to the folder as anything recorded into it.
    pub fn appeared(&self) -> i64 {
        self.mtime.max(self.created)
    }
}

fn unix_secs(time: std::io::Result<std::time::SystemTime>) -> i64 {
    time.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Every file in a folder the rules could ever accept, with its times. A
/// folder full of `.log` noise should not produce thousands of rows.
///
/// For a Steam folder, every session in it, each standing for one file.
pub fn scan_found(folder: &WatchedFolder, types: &SupportedTypes) -> Vec<Found> {
    if folder.steam_recordings {
        return crate::steam::scan(folder);
    }
    let mut out = Vec::new();
    // Start canonical so every path below is too, matching what the watcher
    // records for the same file.
    let mut stack = vec![canonical(&folder.path)];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };

            if meta.is_dir() {
                if folder.include_subfolders {
                    stack.push(path);
                }
                continue;
            }
            if !meta.is_file() || !rules::worth_settling(&path, types) {
                continue;
            }
            out.push(Found {
                path: path.to_string_lossy().to_string(),
                size: meta.len() as i64,
                mtime: unix_secs(meta.modified()),
                created: unix_secs(meta.created()),
            });
        }
    }
    out
}

/// Everything already in a folder, for the baseline snapshot taken when it is
/// added.
pub fn scan_existing(folder: &WatchedFolder, types: &SupportedTypes) -> Vec<(String, i64, i64)> {
    scan_found(folder, types).into_iter().map(|f| (f.path, f.size, f.mtime)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MediaKind, Settings};
    use std::io::Write;

    struct Harness {
        dir: PathBuf,
        _watchers: Watchers,
        ledger: Arc<Ledger>,
        folder_id: String,
        decisions: Arc<Mutex<Vec<Decision>>>,
    }

    fn write_sized(path: &PathBuf, bytes: usize) {
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }

    /// A folder with two files already in it, watched with a 5 MB floor.
    async fn harness() -> Harness {
        let dir = std::env::temp_dir().join(format!("firesync-watch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Already present before the folder is added.
        write_sized(&dir.join("already-here.mp4"), 6 << 20);
        write_sized(&dir.join("also-here.mp4"), 7 << 20);

        let folder = WatchedFolder {
            id: "f-test".into(),
            path: dir.clone(),
            enabled: true,
            include_subfolders: false,
            media: vec![MediaKind::Video],
            dest_folder: None,
            game: None,
            min_size_bytes: Some(5 << 20),
            max_size_bytes: None,
            after_upload: crate::config::AfterUpload::Keep,
            auto_sort_by_game: false,
            game_from_subfolder: false,
            subfolder_games: Vec::new(),
            title_template: None,
            game_from_file_name: false,
            file_name_pattern: None,
            collection: None,
            tag_ids: Vec::new(),
            watch_mode: crate::config::WatchMode::Auto,
            steam_recordings: false,
        };

        let types = SupportedTypes::default();
        let ledger =
            Arc::new(Ledger::open(&dir.join("ledger.sqlite")).expect("ledger opens"));

        let present = scan_existing(&folder, &types);
        assert_eq!(present.len(), 2, "baseline scan should see both existing clips");
        ledger.record_baseline(&folder.id, &present, None).unwrap();

        let settings = Arc::new(Mutex::new(Settings {
            folders: vec![folder.clone()],
            ..Settings::default()
        }));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut watchers = Watchers::with_debounce(tx, Duration::from_millis(120));
        assert!(watchers.sync(&[folder.clone()]).problems.is_empty(), "watch should start cleanly");

        let decisions = Arc::new(Mutex::new(Vec::new()));
        let sink = decisions.clone();
        spawn_event_loop(
            rx,
            ledger.clone(),
            settings,
            Arc::new(Mutex::new(types)),
            SettleConfig {
                poll_interval: Duration::from_millis(60),
                stable_polls: 3,
                max_wait: Duration::from_secs(15),
            },
            SettleConfig {
                poll_interval: Duration::from_millis(60),
                stable_polls: 4,
                max_wait: Duration::from_secs(15),
            },
            move |d| sink.lock().unwrap().push(d),
        );

        Harness { dir, _watchers: watchers, ledger, folder_id: folder.id, decisions }
    }

    async fn decision_for(h: &Harness, name: &str, within: Duration) -> Option<Decision> {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if let Some(d) =
                h.decisions.lock().unwrap().iter().find(|d| d.path.ends_with(name)).cloned()
            {
                return Some(d);
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        None
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_still_being_written_is_not_queued_until_it_stops_growing() {
        let h = harness().await;
        let path = h.dir.join("recording.mp4");

        // A recorder: creates the file, then keeps appending for a while.
        write_sized(&path, 1 << 20);
        let writer = {
            let path = path.clone();
            tokio::spawn(async move {
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(70)).await;
                    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
                    f.write_all(&vec![0u8; 1 << 20]).unwrap();
                }
            })
        };

        // While it is still growing, nothing about it should have been decided.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            h.decisions.lock().unwrap().iter().all(|d| !d.path.ends_with("recording.mp4")),
            "queued a clip that was still being written"
        );

        writer.await.unwrap();
        let decision = decision_for(&h, "recording.mp4", Duration::from_secs(10))
            .await
            .expect("the finished clip should be decided on");

        assert_eq!(decision.outcome, "queued");
        assert_eq!(decision.reason, None);
        // 1 MB + 10 x 1 MB: proof it did not settle at the size it started at.
        assert_eq!(decision.size, 11 << 20, "settled before the writer finished");

        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_that_predate_the_folder_are_never_queued() {
        let h = harness().await;

        // Touching an existing file must not promote it out of baseline: it was
        // here before the folder was added, so it is the user's to send or not.
        let existing = h.dir.join("already-here.mp4");
        let meta = std::fs::metadata(&existing).unwrap();
        std::fs::File::options().append(true).open(&existing).unwrap();
        drop(meta);

        tokio::time::sleep(Duration::from_millis(900)).await;

        let rows = h.ledger.recent(100).unwrap();
        for name in ["already-here.mp4", "also-here.mp4"] {
            let row = rows.iter().find(|r| r.path.ends_with(name)).expect("row exists");
            assert_eq!(
                row.state,
                crate::ledger::FileState::Baseline,
                "{name} left baseline without being asked"
            );
        }

        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_under_the_floor_is_skipped_with_the_reason_kept() {
        let h = harness().await;
        write_sized(&h.dir.join("thumb.mp4"), 200 << 10);

        let decision = decision_for(&h, "thumb.mp4", Duration::from_secs(10))
            .await
            .expect("small file should still be decided on");

        assert_eq!(decision.outcome, "skipped");
        assert_eq!(decision.reason.as_deref(), Some("Under 5.0 MB"));

        let _ = std::fs::remove_dir_all(&h.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_does_not_requeue_what_was_already_decided() {
        let h = harness().await;
        write_sized(&h.dir.join("clip.mp4"), 9 << 20);
        decision_for(&h, "clip.mp4", Duration::from_secs(10)).await.expect("queued once");

        let before = h.ledger.recent(500).unwrap().len();

        // Reopening the ledger and rescanning is what a relaunch does.
        let reopened = Ledger::open(&h.dir.join("ledger.sqlite")).unwrap();
        let folder = WatchedFolder {
            id: h.folder_id.clone(),
            path: h.dir.clone(),
            enabled: true,
            include_subfolders: false,
            media: vec![MediaKind::Video],
            dest_folder: None,
            game: None,
            min_size_bytes: Some(5 << 20),
            max_size_bytes: None,
            after_upload: crate::config::AfterUpload::Keep,
            auto_sort_by_game: false,
            game_from_subfolder: false,
            subfolder_games: Vec::new(),
            title_template: None,
            game_from_file_name: false,
            file_name_pattern: None,
            collection: None,
            tag_ids: Vec::new(),
            watch_mode: crate::config::WatchMode::Auto,
            steam_recordings: false,
        };
        let present = scan_existing(&folder, &SupportedTypes::default());
        reopened.record_baseline(&folder.id, &present, None).unwrap();

        let rows = reopened.recent(500).unwrap();
        assert_eq!(rows.len(), before, "relaunch created duplicate rows");

        let clip = rows.iter().find(|r| r.path.ends_with("clip.mp4")).unwrap();
        assert_eq!(
            clip.state,
            crate::ledger::FileState::Queued,
            "relaunch demoted a queued clip back to baseline"
        );

        let _ = std::fs::remove_dir_all(&h.dir);
    }
}

#[cfg(test)]
mod steam_tests {
    use super::*;
    use crate::config::Settings;
    use crate::steam::tests::{clips, steam_folder};

    /// Steam saving a clip, as the watcher hears it: a folder, then a session
    /// in it, then chunk after chunk. One decision comes of it, about the
    /// session, once the last chunk is in.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_steam_is_still_saving_is_decided_on_once_as_its_session() {
        let c = clips();
        let folder = steam_folder(&c.0);
        let ledger = Arc::new(Ledger::open(&c.0.join("ledger.sqlite")).unwrap());
        let settings = Arc::new(Mutex::new(Settings { folders: vec![folder.clone()], ..Settings::default() }));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut watchers = Watchers::with_debounce(tx, Duration::from_millis(100));
        assert!(watchers.sync(&[folder]).problems.is_empty());

        let decisions = Arc::new(Mutex::new(Vec::<Decision>::new()));
        let sink = decisions.clone();
        let quick = SettleConfig {
            poll_interval: Duration::from_millis(60),
            stable_polls: 3,
            max_wait: Duration::from_secs(15),
        };
        let steam_quick = SettleConfig { stable_polls: 6, ..quick.clone() };
        spawn_event_loop(
            rx,
            ledger.clone(),
            settings,
            Arc::new(Mutex::new(SupportedTypes::default())),
            quick,
            steam_quick,
            move |d| sink.lock().unwrap().push(d),
        );

        let session = c.0.join("clip_730_20261219_201533").join("video").join("bg_730_20261219_201533");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("session.mpd"), b"<MPD/>").unwrap();
        for stream in 0..2 {
            std::fs::write(session.join(format!("init-stream{stream}.m4s")), vec![0u8; 500]).unwrap();
        }
        for n in 1..=8 {
            tokio::time::sleep(Duration::from_millis(90)).await;
            for stream in 0..2 {
                std::fs::write(session.join(format!("chunk-stream{stream}-{n:05}.m4s")), vec![0u8; 1000]).unwrap();
            }
            assert!(decisions.lock().unwrap().is_empty(), "decided while chunk {n} was being written");
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while decisions.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;

        let decided = decisions.lock().unwrap().clone();
        assert_eq!(decided.len(), 1, "one decision for the whole session: {decided:?}");
        assert_eq!(decided[0].outcome, "queued");
        assert_eq!(decided[0].path, canonical(&session).to_string_lossy());
        assert_eq!(decided[0].size, 6 + 2 * 500 + 2 * 8 * 1000, "everything Steam wrote, added up");
        assert_eq!(ledger.recent(10).unwrap().len(), 1, "and one row");
    }
}
