pub mod retry;
pub mod rules;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::api::upload::{
    chunk_count, upload_chunk, upload_single, ChunkOutcome, ChunkPolicy, Progress, UploadError,
    UploadMeta, UploadResult,
};
use crate::api::discovery::FolderRules;
use crate::config::{AfterUpload, MediaKind, Settings};
use crate::games::{self, How};
use crate::ledger::{ChunkState, Claim, Ledger};
use crate::options::{OptionsCache, RULES_MAX_AGE};
use crate::secrets::TokenCache;

/// How long the loop waits when there is nothing due. Short enough that a clip
/// finishing feels immediate, long enough to be free when idle.
const IDLE_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadEvent {
    pub id: i64,
    pub path: String,
    pub size: i64,
    pub state: String,
    pub reason: Option<String>,
    pub url: Option<String>,
    /// Bytes handed to the socket so far, on an `uploading` event.
    pub sent: i64,
    /// Where the server filed it, which is not always where we asked: it
    /// suffixes the name when something is already sitting on it.
    pub landed_as: Option<String>,
    /// Set when the local copy was removed afterwards, so the UI can say so
    /// rather than leaving somebody to notice their folder emptying by itself.
    pub removed_local: Option<String>,
    /// How fast this file is currently going up, on an `uploading` event.
    ///
    /// Measured here rather than in the webview because two views show it and
    /// both should agree, and because the raw figure needs smoothing before it
    /// is fit to read.
    pub bytes_per_second: Option<i64>,
    /// Why this upload is going slower than it could, on an `uploading` event:
    /// `limit` for the speed limit, `playing` for a game having the screen.
    pub limit: Option<String>,
}

/// Shared run/stop control for the whole queue.
///
/// A rejected token pauses everything rather than failing file by file: the
/// account behind it has lost upload rights or the token is gone, so every
/// subsequent request would fail identically — and the server's failed-token
/// throttle would lock this address out for five minutes as a reward.
pub struct QueueControl {
    paused: AtomicBool,
    pause_reason: Mutex<Option<String>>,
    /// One per upload in flight, by ledger id, for "Stop".
    stops: Mutex<std::collections::HashMap<i64, tokio_util::sync::CancellationToken>>,
    /// The speed limit every upload shares.
    pub throttle: Arc<crate::api::throttle::Throttle>,
    /// Nothing new starts: a game has the screen and the setting says to wait.
    /// A third reason alongside a pause and a refused token, and kept apart
    /// from them so the window never offers "Resume" for a pause nobody made.
    held: AtomicBool,
    /// A game has the screen and uploads are being held back for it, by
    /// waiting or by a lower limit.
    for_game: AtomicBool,
}

impl QueueControl {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            pause_reason: Mutex::new(None),
            stops: Mutex::new(std::collections::HashMap::new()),
            throttle: Arc::new(crate::api::throttle::Throttle::new()),
            held: AtomicBool::new(false),
            for_game: AtomicBool::new(false),
        }
    }

    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn set_held(&self, held: bool) {
        self.held.store(held, Ordering::Relaxed);
    }

    /// Whether a game is the reason uploads are slower than they could be.
    pub fn for_game(&self) -> bool {
        self.for_game.load(Ordering::Relaxed)
    }

    fn watch_for_stop(&self, id: i64) -> tokio_util::sync::CancellationToken {
        let token = tokio_util::sync::CancellationToken::new();
        self.stops.lock().expect("stops mutex").insert(id, token.clone());
        token
    }

    fn forget_stop(&self, id: i64) {
        self.stops.lock().expect("stops mutex").remove(&id);
    }

    /// Stop the upload of this file, if it is going. False when it is not —
    /// it finished, or never started — which the caller reads as "nothing to
    /// do" rather than as a failure.
    pub fn stop(&self, id: i64) -> bool {
        match self.stops.lock().expect("stops mutex").get(&id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn pause(&self, reason: Option<String>) {
        *self.pause_reason.lock().expect("pause reason mutex") = reason;
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        *self.pause_reason.lock().expect("pause reason mutex") = None;
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn reason(&self) -> Option<String> {
        self.pause_reason.lock().expect("pause reason mutex").clone()
    }
}

impl Default for QueueControl {
    fn default() -> Self {
        Self::new()
    }
}

pub struct QueueDeps<F: Fn(UploadEvent) + Send + Sync + 'static> {
    pub ledger: Arc<Ledger>,
    pub settings: Arc<Mutex<Settings>>,
    pub control: Arc<QueueControl>,
    pub token: Arc<TokenCache>,
    pub options: Arc<OptionsCache>,
    pub types: Arc<Mutex<rules::SupportedTypes>>,
    pub steam: Arc<crate::steam::Steam>,
    pub on_event: Arc<F>,
}

/// Run the upload queue until the app exits.
pub fn spawn<F>(deps: QueueDeps<F>)
where
    F: Fn(UploadEvent) + Send + Sync + 'static,
{
    // Anything left mid-upload was interrupted by a quit or a crash, not by a
    // decision, so it goes back in the queue rather than sitting as a lie.
    if let Err(e) = deps.ledger.requeue_interrupted() {
        log::error!("Could not requeue interrupted uploads: {e}");
    }

    tauri::async_runtime::spawn(async move {
        // One task per file in flight, and a slot that frees is filled straight
        // away. The loop used to claim a batch and wait for all of it, so with
        // two slots a three-gigabyte clip left the other slot idle until it
        // finished — "uploads at once: 2" was only true for files the same size.
        let mut running: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        loop {
            while running.try_join_next().is_some() {}

            if deps.control.is_paused() || deps.control.is_held() {
                idle(&mut running).await;
                continue;
            }

            let (base_url, concurrency, paused_folders) = {
                let settings = deps.settings.lock().expect("settings mutex");
                let paused: Vec<String> = settings
                    .folders
                    .iter()
                    .filter(|f| !f.enabled)
                    .map(|f| f.id.clone())
                    .collect();
                (
                    settings.server_url.clone(),
                    settings.transfers.max_concurrent.max(1) as i64,
                    paused,
                )
            };

            let Some(base_url) = base_url else {
                idle(&mut running).await;
                continue;
            };
            // From memory. This loop runs every couple of seconds; asking the
            // OS credential store each time is what made macOS prompt for a
            // password on repeat.
            let Some(token) = deps.token.get() else {
                idle(&mut running).await;
                continue;
            };

            let free = concurrency - running.len() as i64;
            if free <= 0 {
                idle(&mut running).await;
                continue;
            }

            let claims = match deps.ledger.claim(free, &paused_folders) {
                Ok(c) => c,
                Err(e) => {
                    log::error!("Could not claim uploads: {e}");
                    idle(&mut running).await;
                    continue;
                }
            };

            if claims.is_empty() {
                idle(&mut running).await;
                continue;
            }

            for claim in claims {
                let ledger = deps.ledger.clone();
                let settings = deps.settings.clone();
                let options = deps.options.clone();
                let control = deps.control.clone();
                let on_event = deps.on_event.clone();
                let base_url = base_url.clone();
                let token = token.clone();
                let types = deps.types.clone();
                let steam = deps.steam.clone();
                let stop = deps.control.watch_for_stop(claim.id);

                running.spawn(async move {
                    let id = claim.id;
                    let (stopped_claim, stopped_ledger, stopped_events) =
                        (claim.clone(), ledger.clone(), on_event.clone());
                    let forget = control.clone();
                    // Dropping the upload's future is the stop: the request is
                    // abandoned where it stands. What it had finished — the
                    // chunks the server acknowledged — stays in the ledger.
                    tokio::select! {
                        _ = run_one(
                            claim,
                            &base_url,
                            &token,
                            ledger,
                            settings,
                            control,
                            on_event,
                            ChunkPolicy::default(),
                            options,
                            types,
                            steam,
                        ) => {}
                        _ = stop.cancelled() => {
                            stopped(&stopped_claim, &stopped_ledger, &stopped_events);
                        }
                    }
                    forget.forget_stop(id);
                });
            }
        }
    });
}

/// A task that is aborted when this is dropped.
struct AbortOnDrop(tauri::async_runtime::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Record an upload somebody stopped. A no-op if it finished first: the
/// ledger only moves a row that is still uploading.
fn stopped<F>(claim: &Claim, ledger: &Ledger, on_event: &Arc<F>)
where
    F: Fn(UploadEvent) + Send + Sync + 'static,
{
    let reason = match ledger.chunk_state(claim.id) {
        Ok(ChunkState { chunks_total: Some(total), chunks_done, .. }) if chunks_done > 0 => {
            format!("Stopped by you · {chunks_done} of {total} parts sent")
        }
        _ => "Stopped by you".to_string(),
    };
    if let Ok(true) = ledger.stop_by_user(claim.id, &reason) {
        log::info!("#{} stopped by the user", claim.id);
        emit(on_event, claim, "skipped", Some(&reason), None);
    }
}

/// A single-shot upload going when a game takes the screen goes on at this,
/// rather than stopping: idle for longer than a proxy's body timeout (nginx's
/// is a minute) and the whole request fails.
const TRICKLE: u64 = 256 * 1024;

/// The in-game limit when "slow down" was chosen without a speed: 5 Mbps.
const DEFAULT_GAME_CAP: u64 = 625_000;

/// The lower of two limits, where 0 means none.
fn lower_limit(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
    }
}

/// What the transfers settings and the screen come to: the rate every upload
/// shares (0 for none), whether nothing new should start, and whether a game
/// is the reason for either.
fn govern(t: &crate::config::TransferSettings, playing: bool) -> (u64, bool, bool) {
    use crate::config::WhilePlaying;
    let normal = t.speed_cap.unwrap_or(0);
    if !playing {
        return (normal, false, false);
    }
    match t.while_playing {
        WhilePlaying::Full => (normal, false, false),
        WhilePlaying::Limit => {
            (lower_limit(normal, t.while_playing_cap.unwrap_or(DEFAULT_GAME_CAP)), false, true)
        }
        WhilePlaying::Pause => (lower_limit(normal, TRICKLE), true, true),
    }
}

/// Once a second, set the speed limit and the hold from the settings and from
/// whether a game has the screen. Only Windows can say whether one does; on
/// the others the in-game setting never applies, and the window says so.
pub fn spawn_governor(settings: Arc<Mutex<Settings>>, control: Arc<QueueControl>) {
    tauri::async_runtime::spawn(async move {
        loop {
            let transfers = settings.lock().expect("settings mutex").transfers.clone();
            let playing = crate::notify::screen_is_busy();
            let (rate, held, for_game) = govern(&transfers, playing);
            control.throttle.set_rate(rate);
            if control.held.swap(held, Ordering::Relaxed) != held {
                if held {
                    log::info!("A game has the screen; new uploads wait until it lets go");
                } else {
                    log::info!("The screen is free again; uploads carry on");
                }
            }
            control.for_game.store(for_game, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

/// Wait until a slot frees or `IDLE_POLL` passes, whichever comes first.
///
/// The poll is needed even with every slot busy: a pause, or a lower "uploads
/// at once", has to take effect without waiting for a file to finish.
async fn idle(running: &mut tokio::task::JoinSet<()>) {
    if running.is_empty() {
        tokio::time::sleep(IDLE_POLL).await;
    } else {
        tokio::select! {
            _ = running.join_next() => {}
            _ = tokio::time::sleep(IDLE_POLL) => {}
        }
    }
}

/// The game one file is sent as.
enum Picked {
    /// Settled, including on no game at all.
    Game(Option<String>),
    /// Not settled yet for a reason another try could fix: the library could
    /// not be asked which games it has.
    Wait(String),
    /// Not settled, and no try will change that: the name the game is read
    /// from names no game the library has, and nobody has chosen one for it.
    Unmatched(String),
}

/// The game for this file: the folder's, or — in a folder that keeps one
/// subfolder per game, or names each file after its game — the one that name
/// points at, decided afresh for every upload so a choice made since it was
/// queued applies.
///
/// A choice made by hand needs nothing from the server. Matching by name needs
/// the library's list, which is asked for the way the folder rules are: a copy
/// too old to trust is refreshed first, and no copy at all means waiting
/// rather than sending the clip without the game it would have had.
async fn pick_game(
    folder: &crate::config::WatchedFolder,
    path: &std::path::Path,
    options: &OptionsCache,
    base_url: &str,
    token: &str,
) -> Picked {
    if !games::reads_names(folder) {
        return Picked::Game(folder.game.clone());
    }
    // In the root itself, where no subfolder says what it is, or named unlike
    // the folder's pattern.
    let Some(name) = games::name_for(folder, path) else {
        return Picked::Game(None);
    };
    let by_choice = games::resolve(folder, &name, None);
    if by_choice.settled() {
        return Picked::Game(by_choice.game);
    }
    let library = match options.fresh(base_url, token, RULES_MAX_AGE).await {
        Ok(library) => library,
        Err(e) => {
            return Picked::Wait(format!(
                "Could not ask Fireshare which games it has, to find the one for {}. {e}",
                games::describe(folder, &name)
            ))
        }
    };
    let resolved = games::resolve(folder, &name, Some(&library));
    match resolved.how {
        How::Unmatched => Picked::Unmatched(games::unmatched_reason_for(folder, &name)),
        _ => Picked::Game(resolved.game),
    }
}

/// Why an upload is waiting: the collection its folder adds to is no longer
/// offered. A prefix, so the rows it marks can be found again once the
/// folder's collection is changed.
pub const COLLECTION_GONE: &str = "The collection this folder adds its videos to";

fn collection_gone_reason() -> String {
    format!(
        "{COLLECTION_GONE} is no longer offered by Fireshare: it was deleted, or this account can \
         no longer manage collections. Choose another in the folder's settings, or none."
    )
}

/// The collection to add this file to, or why it cannot go yet.
///
/// Only a video, since collections hold nothing else. Checked against a copy
/// of Fireshare's list no older than the rules would be, because a collection
/// that is not public is what keeps its videos private: one deleted since it
/// was chosen must hold the clip back for somebody to decide, not let it go
/// up public without it. With no list to check against, it is sent and the
/// server checks it, refusing it in words if it is gone.
async fn collection_to_send(
    folder: &crate::config::WatchedFolder,
    is_video: bool,
    options: &OptionsCache,
    base_url: &str,
    token: &str,
) -> std::result::Result<Option<String>, String> {
    let Some(uuid) = folder.collection.as_deref().filter(|u| !u.trim().is_empty()) else {
        return Ok(None);
    };
    if !is_video {
        return Ok(None);
    }
    let Ok(library) = options.fresh(base_url, token, RULES_MAX_AGE).await else {
        return Ok(Some(uuid.to_string()));
    };
    // A Fireshare too old to list collections could not have offered this one
    // either; whatever it makes of the field is its own business.
    if library.collections.is_none() || library.collection(uuid).is_some() {
        Ok(Some(uuid.to_string()))
    } else {
        Err(collection_gone_reason())
    }
}

/// Where an upload goes, and what it says about itself.
///
/// With auto-sort on, the file is filed in whichever folder Fireshare already
/// associates with this folder's game, and the game is *not* sent: the server
/// tags anything scanned there with that folder's game anyway, so naming it
/// again adds nothing and reintroduces the one failure a name can cause — a
/// game the library does not have, which fails every upload from the folder
/// until somebody notices.
///
/// When the game has no folder of its own, the explicit destination is used and
/// the game name is sent as before. A guess would be worse than the choice
/// somebody already made.
fn destination_for(
    folder: &crate::config::WatchedFolder,
    game: Option<&str>,
    rules: &FolderRules,
    path: &std::path::Path,
) -> UploadMeta {
    if folder.auto_sort_by_game {
        if let Some(game) = game.filter(|g| !g.trim().is_empty()) {
            if let Some(sorted) = rules.folder_for(game, is_image(folder, path)) {
                return UploadMeta { folder: Some(sorted), game: None, ..UploadMeta::default() };
            }
        }
    }

    UploadMeta {
        folder: folder.dest_folder.clone(),
        game: game.map(str::to_string),
        ..UploadMeta::default()
    }
}

/// Whether a file goes to Fireshare's images rather than its videos: by its
/// extension, or because its folder sends nothing else.
fn is_image(folder: &crate::config::WatchedFolder, path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            crate::queue::rules::SupportedTypes::default().image.iter().any(|t| *t == e)
        })
        .unwrap_or(false)
        || (folder.media.contains(&MediaKind::Image) && !folder.media.contains(&MediaKind::Video))
}

/// What sending a file came to. `Restart` is the chunked path's own case: the
/// parts are gone from the server and there is nothing left to resume from, so
/// the file has to begin again under a fresh id.
enum SendOutcome {
    Ok(UploadResult),
    Err(UploadError),
    Restart(String),
    /// Stopped at a chunk boundary because a game has the screen. Nothing
    /// went wrong, and the parts sent so far are kept.
    Held,
}

/// Why a file that stopped for a game is waiting.
const WAITING_FOR_GAME: &str = "Waiting for you to tab out";

/// Send a large file in pieces, picking up wherever the last attempt stopped.
///
/// Chunks go one at a time. The server reassembles as soon as it sees a full
/// set, so two requests that both observe one would both try — and the one that
/// loses finds the parts already consumed and answers 500. Sending several
/// *files* at once is fine; it is within a file that order matters.
async fn send_chunked(
    claim: &Claim,
    base_url: &str,
    token: &str,
    path: &std::path::Path,
    meta: &UploadMeta,
    file_size: u64,
    ledger: &Arc<Ledger>,
    policy: ChunkPolicy,
    progress: Progress,
    control: &QueueControl,
) -> SendOutcome {
    let total = chunk_count(file_size, policy.size);
    let state = ledger.chunk_state(claim.id).unwrap_or_default();

    // Resume only onto a set that describes this same file. A clip re-recorded
    // under the same name has a different length and therefore a different
    // number of chunks, and pouring its bytes into the old set would assemble a
    // file that never existed.
    let (check_sum, mut done) = match (state.check_sum, state.chunks_total) {
        (Some(cs), Some(t)) if t == total && state.chunks_done < total => (cs, state.chunks_done),
        _ => {
            let fresh = uuid::Uuid::new_v4().simple().to_string();
            if let Err(e) = ledger.begin_chunks(claim.id, &fresh, total) {
                return SendOutcome::Err(UploadError::Retryable(format!(
                    "Could not record the upload's progress: {e}"
                )));
            }
            (fresh, 0)
        }
    };

    for index in (done + 1)..=total {
        // The one safe place to stop for a game: between requests, with every
        // acknowledged part recorded, so carrying on later re-sends nothing.
        if control.is_held() {
            return SendOutcome::Held;
        }
        match upload_chunk(
            base_url,
            token,
            path,
            meta,
            &check_sum,
            index,
            total,
            file_size,
            policy.size,
            progress.clone(),
            control.throttle.clone(),
        )
        .await
        {
            Ok(ChunkOutcome::Complete(result)) => {
                let _ = ledger.clear_chunks(claim.id);
                return SendOutcome::Ok(result);
            }

            Ok(ChunkOutcome::Partial { received }) => {
                // `received` is what the server is holding, which is not the
                // same as what we have sent. Fewer means its parts were swept
                // out from under us — a restart of Fireshare, or a media
                // directory cleared — and every remaining chunk we send would
                // answer 202 forever against a set that can never complete.
                if received >= 0 && received < index {
                    return SendOutcome::Restart(format!(
                        "The server has {received} of the {index} parts sent so far, so the \
                         earlier ones are gone."
                    ));
                }

                done = index;
                let _ = ledger.advance_chunks(claim.id, done);

                // The same conclusion without needing the count, for a Fireshare
                // old enough to answer 202 with an empty body: every chunk sent
                // and still not complete can only mean parts are missing.
                if index == total {
                    return SendOutcome::Restart(
                        "Every part was sent and the server still has not assembled the file."
                            .into(),
                    );
                }
            }

            // A failure on the request that completes the set is not resumable.
            // Reassembly consumes each part as it goes, so whatever it got
            // through is already gone, and a size mismatch deletes the staged
            // file too. There is nothing left to continue from.
            Err(UploadError::Retryable(message)) if index == total => {
                return SendOutcome::Restart(format!("{message} The assembled parts are gone."));
            }

            Err(e) => return SendOutcome::Err(e),
        }
    }

    SendOutcome::Restart("Ran out of parts to send without the file completing.".into())
}

/// A Steam recording that cannot go yet, split as every other wait is: by
/// whether trying again could change anything.
enum Hold {
    /// Another try might go: the store did not answer, the disk was busy.
    Wait(String),
    /// No try will, until somebody does something: ffmpeg is missing, or the
    /// recording cannot be made into a video.
    Attention(String),
}

/// What a Steam recording is: its clip, the game's name, and which part of
/// the clip it is.
struct Recording {
    clip: crate::steam::Clip,
    name: Option<String>,
    part: Option<(usize, usize)>,
}

/// Read a Steam session's clip and find its game's name.
///
/// The name is only for the title and the file name; Fireshare finds the game
/// from the app id whatever it is called. So a store that cannot be reached is
/// waited on once, which covers the network not being up yet at login, and
/// after that the clip goes with the id spelled out rather than not at all.
async fn recording_facts(
    claim: &Claim,
    session: &std::path::Path,
    steam: &crate::steam::Steam,
) -> std::result::Result<Recording, Hold> {
    use crate::steam::library::Named;
    let Some((_, clip)) = crate::steam::clip_of(session) else {
        return Err(Hold::Attention("This is not inside a Steam clip folder any more.".into()));
    };
    let name = match steam.names.name_for(&clip).await {
        Named::Found(name) => Some(name),
        Named::Unknown => None,
        Named::Unreachable(why) if claim.attempts == 0 => {
            return Err(Hold::Wait(format!(
                "Could not ask Steam what app {} is called, for the title. {why}",
                clip.app_id
            )))
        }
        Named::Unreachable(why) => {
            log::info!("#{} goes without its game's name: {why}", claim.id);
            None
        }
    };
    let part = crate::steam::part_of(session);
    Ok(Recording { clip, name, part })
}

/// Make the recording into the MP4 that is sent.
async fn stage(
    facts: &Recording,
    session: &std::path::Path,
    ffmpeg_path: Option<&str>,
    steam: &crate::steam::Steam,
) -> std::result::Result<crate::steam::remux::Staged, Hold> {
    use crate::steam::remux::{self, RemuxError};
    let ffmpeg = remux::locate(ffmpeg_path).map_err(Hold::Attention)?;
    let name = crate::steam::upload_name(facts.name.as_deref(), &facts.clip, facts.part);
    let started = std::time::Instant::now();
    match remux::remux(&ffmpeg, session, &steam.staging, &name).await {
        Ok(staged) => {
            log::info!("Made {} into {name} in {:.1?}", session.display(), started.elapsed());
            Ok(staged)
        }
        Err(RemuxError::Missing(m) | RemuxError::Broken(m)) => Err(Hold::Attention(m)),
        Err(RemuxError::Local(m)) => Err(Hold::Wait(m)),
    }
}

/// Clear the local copy away once the server has it: the file, or for a Steam
/// recording, its clip. See `reclaim_space` for when this may run at all.
async fn reclaim(
    source: &std::path::Path,
    recording: bool,
    claim: &Claim,
    ledger: &Ledger,
    action: AfterUpload,
) -> Option<String> {
    if recording {
        reclaim_clip(source, &claim.folder_id, ledger, action).await
    } else {
        reclaim_space(source, action).await
    }
}

/// Remove a Steam clip, but only once every one of its sessions is on the
/// server. A clip in two parts loses nothing when its first part lands, since
/// removing the clip then would take the second part with it unsent.
///
/// The whole clip folder rather than the session: a clip with a session
/// missing is one Steam shows as broken, and its thumbnail and timeline are
/// nobody's once the video has gone.
async fn reclaim_clip(
    session: &std::path::Path,
    folder_id: &str,
    ledger: &Ledger,
    action: AfterUpload,
) -> Option<String> {
    use crate::ledger::FileState;
    if matches!(action, AfterUpload::Keep) {
        return None;
    }
    let (clip_dir, _) = crate::steam::clip_of(session)?;
    let all_sent = crate::steam::sessions_in(&clip_dir).iter().all(|s| {
        matches!(
            ledger.state_of(folder_id, &s.to_string_lossy()),
            Ok(Some(FileState::Done | FileState::Duplicate))
        )
    });
    if !all_sent {
        log::info!("Keeping {} until every part of it is uploaded", clip_dir.display());
        return None;
    }
    tokio::task::spawn_blocking(move || match action {
        AfterUpload::Keep => None,
        AfterUpload::Trash => match trash::delete(&clip_dir) {
            Ok(()) => Some("Clip moved to trash".to_string()),
            Err(e) => {
                log::warn!("Could not trash {}: {e}", clip_dir.display());
                None
            }
        },
        AfterUpload::Delete => match std::fs::remove_dir_all(&clip_dir) {
            Ok(()) => Some("Clip deleted locally".to_string()),
            Err(e) => {
                log::warn!("Could not delete {}: {e}", clip_dir.display());
                None
            }
        },
    })
    .await
    .unwrap_or(None)
}

async fn run_one<F>(
    claim: Claim,
    base_url: &str,
    token: &str,
    ledger: Arc<Ledger>,
    settings: Arc<Mutex<Settings>>,
    control: Arc<QueueControl>,
    on_event: Arc<F>,
    policy: ChunkPolicy,
    options: Arc<OptionsCache>,
    types: Arc<Mutex<rules::SupportedTypes>>,
    steam: Arc<crate::steam::Steam>,
) where
    F: Fn(UploadEvent) + Send + Sync + 'static,
{
    let path = std::path::PathBuf::from(&claim.path);

    let (folder, ffmpeg_path) = {
        let settings = settings.lock().expect("settings mutex");
        let folder = settings.folders.iter().find(|f| f.id == claim.folder_id).cloned();
        (folder, settings.ffmpeg_path.clone())
    };
    let Some(folder) = folder else {
        // The folder was removed while this file was in flight.
        let _ = ledger.release(claim.id);
        return;
    };

    // The file may have been moved or deleted between being queued and being
    // sent. That is not a failure worth retrying. A Steam recording is a
    // folder, and the same goes for it.
    let on_disk = if folder.steam_recordings { path.is_dir() } else { path.is_file() };
    if !on_disk {
        let reason = if folder.steam_recordings {
            "The recording is no longer on disk."
        } else {
            "The file is no longer on disk."
        };
        log::warn!("#{} {} is no longer on disk", claim.id, claim.path);
        let _ = ledger.mark_failed(claim.id, reason);
        emit(&on_event, &claim, "failed", Some(reason), None);
        return;
    }

    // What a Steam recording is, before anything is decided about where it
    // goes: its game's name is what it is filed and titled by.
    let recording = if folder.steam_recordings {
        match recording_facts(&claim, &path, &steam).await {
            Ok(facts) => Some(facts),
            Err(Hold::Wait(message)) => {
                retry_later(&claim, &ledger, &on_event, &message);
                return;
            }
            Err(Hold::Attention(reason)) => {
                log::warn!("#{} waiting: {reason}", claim.id);
                let _ = ledger.mark_failed(claim.id, &reason);
                emit(&on_event, &claim, "failed", Some(&reason), None);
                return;
            }
        }
    } else {
        None
    };

    let picked = match &recording {
        Some(facts) => Picked::Game(facts.name.clone()),
        None => pick_game(&folder, &path, &options, base_url, token).await,
    };
    let game = match picked {
        Picked::Game(game) => game,
        Picked::Wait(message) => {
            retry_later(&claim, &ledger, &on_event, &message);
            return;
        }
        // Nothing to send it as, and no guess worth making. It is marked as
        // needing attention rather than retried: the next try would find the
        // same library, and what changes that — a game added there, or a
        // choice made in the folder's settings — puts it back itself.
        Picked::Unmatched(reason) => {
            log::warn!("#{} waiting: {reason}", claim.id);
            let _ = ledger.mark_failed(claim.id, &reason);
            emit(&on_event, &claim, "failed", Some(&reason), None);
            return;
        }
    };

    // Filing by game needs Fireshare's word on where that game lives. Sending
    // without it is how auto-sort used to lose a whole session's clips to the
    // default folder, after one failed fetch at login. So a copy too old to
    // trust is refreshed first, and having no copy at all waits, like any other
    // failure to reach the server, rather than guessing.
    let rules = if sorts_by_game(&folder, game.as_deref()) {
        match options.rules_for_upload(base_url, token, RULES_MAX_AGE).await {
            Ok(rules) => rules,
            Err(e) if worth_waiting_for(&e) => {
                let game = game.as_deref().unwrap_or_default();
                retry_later(
                    &claim,
                    &ledger,
                    &on_event,
                    &format!("Could not ask Fireshare which folder {game} uses. {e}"),
                );
                return;
            }
            // Fireshare answered, just not usefully. Waiting will not change
            // that, so file it as a folder with no rules, which is exactly what
            // the explicit destination is for — and a rejected token then meets
            // the upload's own 401 handling, which pauses everything.
            Err(_) => FolderRules::default(),
        }
    } else {
        FolderRules::default()
    };
    // Anything not known to be an image: a video left out of its collection
    // would go up public where the collection would have kept it private.
    let is_video = !is_image(&folder, &path)
        && types.lock().expect("types mutex").viewer_for(&path)
            != Some(crate::api::identity::Viewer::Image);
    let collection = match collection_to_send(&folder, is_video, &options, base_url, token).await {
        Ok(collection) => collection,
        // Marked as needing attention, like a game that matches nothing:
        // trying again finds the same list, and choosing another collection
        // in the folder's settings puts it back itself.
        Err(reason) => {
            log::warn!("#{} waiting: {reason}", claim.id);
            let _ = ledger.mark_failed(claim.id, &reason);
            emit(&on_event, &claim, "failed", Some(&reason), None);
            return;
        }
    };

    let mut meta = destination_for(&folder, game.as_deref(), &rules, &path);
    meta.title = match &recording {
        Some(facts) => crate::steam::title(
            folder.title_template.as_deref(),
            game.as_deref(),
            &folder.path,
            &facts.clip,
            facts.part,
        ),
        None => crate::titles::for_file(folder.title_template.as_deref(), game.as_deref(), &folder.path, &path),
    };
    if let Some(facts) = &recording {
        // The app id, not the name, says which game it is. The name is only
        // ever sent for a shortcut, which has no app id, and then only when it
        // is the name of a game the library already has: anything else is the
        // `unknown_game` refusal that fails the upload.
        meta.steam_appid = facts.clip.steam_app();
        meta.game = match (meta.steam_appid, game.as_deref()) {
            (None, Some(name)) => options
                .fresh(base_url, token, RULES_MAX_AGE)
                .await
                .ok()
                .and_then(|library| games::auto_match(name, &library)),
            _ => None,
        };
    }
    meta.tag_ids = tags_to_send(&folder, &options, base_url, token).await;
    meta.collection = collection;
    let after_upload = folder.after_upload;

    // A Steam recording is sent as the MP4 made of it, and everything from
    // here on is about that file. `source` stays the recording, for the
    // ledger and for clearing it away afterwards. The MP4 is deleted when
    // `staged` goes, at the end of this upload however it ends.
    let source = path;
    let staged = match &recording {
        Some(facts) => match stage(facts, &source, ffmpeg_path.as_deref(), &steam).await {
            Ok(staged) => Some(staged),
            Err(Hold::Wait(message)) => {
                retry_later(&claim, &ledger, &on_event, &message);
                return;
            }
            Err(Hold::Attention(reason)) => {
                log::warn!("#{} failed: {reason}", claim.id);
                let _ = ledger.mark_failed(claim.id, &reason);
                emit(&on_event, &claim, "failed", Some(&reason), None);
                return;
            }
        },
        None => None,
    };
    let path = staged.as_ref().map(|s| s.file.clone()).unwrap_or_else(|| source.clone());

    let file_size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
    // Progress is out of what is sent, which for a recording is the MP4, a
    // little smaller than the segments it was made from.
    let mut claim = claim;
    if staged.is_some() {
        claim.size = file_size as i64;
    }
    let started = std::time::Instant::now();
    log::info!(
        "#{} starting {} ({} bytes, attempt {}) to {}{}",
        claim.id,
        claim.path,
        file_size,
        claim.attempts + 1,
        meta.folder.as_deref().unwrap_or("the default folder"),
        meta.game.as_deref().map(|g| format!(" as {g}")).unwrap_or_default()
    );

    // Fireshare's id for these bytes, worked out before a single one is sent.
    // The order matters twice over: it is what lets us ask whether the server
    // already has this file, and "remove after upload" trashes the local copy
    // the moment the server confirms, so anything computed from its contents
    // has to already exist by then. Reading the 16 MB header is cheap next to
    // the upload that follows.
    //
    // A recording's MP4 is made afresh for every attempt, so its hash is too.
    // It should come out the same each time; if it does not — a new ffmpeg in
    // between — parts sent of the old one must not be resumed onto.
    let known_hash = if staged.is_some() { None } else { claim.content_hash.clone() };
    let hash = match known_hash {
        Some(hash) => Some(hash),
        None => {
            let for_hash = path.clone();
            match tokio::task::spawn_blocking(move || crate::api::identity::video_id(&for_hash))
                .await
            {
                Ok(Ok(hash)) => {
                    if claim.content_hash.as_deref().is_some_and(|old| old != hash) {
                        log::info!("#{} is not the same file it was last time; starting it over", claim.id);
                        let _ = ledger.clear_chunks(claim.id);
                    }
                    let _ = ledger.record_hash(claim.id, &hash);
                    Some(hash)
                }
                _ => None,
            }
        }
    };

    // Where it will be watched once it is there. Carried on the finished event
    // so the tray, the clipboard and the notification all use one answer, the
    // same one Activity builds from the ledger.
    let link = hash.as_deref().and_then(|h| {
        let viewer = types.lock().expect("types mutex").viewer_for(&path)?;
        Some(crate::api::identity::media_url(base_url, h, viewer))
    });

    // Ask before sending. A video would otherwise cross the network in full
    // before its 409 came back, and an image is never rejected at all — the
    // server accepts it and folds it into the row it already has, so without
    // asking there is no way to find out. Any failure here means "not known to
    // be present" and falls through to the upload: a server too old to have the
    // route must not stop anything being sent.
    if let Some(hash) = hash.as_deref() {
        let viewer = types.lock().expect("types mutex").viewer_for(&path);
        if let Some(viewer) = viewer {
            if let Ok(answer) =
                crate::api::discovery::media_exists(base_url, token, hash, viewer).await
            {
                if answer.exists {
                    log::info!("#{} is already in the library; nothing sent", claim.id);
                    let _ = ledger.mark_duplicate(claim.id, answer.url.as_deref());
                    let removed = reclaim(&source, recording.is_some(), &claim, &ledger, after_upload).await;
                    on_event(UploadEvent {
                        id: claim.id,
                        path: claim.path.clone(),
                        size: claim.size,
                        sent: claim.size,
                        state: "duplicate".into(),
                        reason: Some("Already in your library".into()),
                        url: answer.url.or_else(|| link.clone()),
                        landed_as: None,
                        removed_local: removed,
                        bytes_per_second: None,
                        limit: None,
                    });
                    return;
                }
            }
        }
    }

    // Reported from the side rather than from inside the transfer: the sender
    // only adds to this counter, and a ticker reads it on its own schedule. A
    // three gigabyte upload should not be deciding how often the UI redraws,
    // and a small one should not be paying for progress it does not need.
    let progress: Progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Aborted when this function ends however it ends — including by being
    // dropped when somebody stops the upload, when a plain abort at the bottom
    // would never run and the ticker would report progress forever.
    let _ticker = AbortOnDrop({
        let progress = progress.clone();
        let control = control.clone();
        let on_event = on_event.clone();
        let path_str = claim.path.clone();
        let id = claim.id;
        let size = claim.size;
        tauri::async_runtime::spawn(async move {
            let mut last_sent = 0u64;
            let mut last_at = std::time::Instant::now();
            // Half a second of a real network is far too noisy to put in front
            // of somebody: a chunk boundary or a stalled window would have the
            // number leaping about. Smoothed towards the latest reading rather
            // than averaged over the whole upload, so it still follows a genuine
            // change in speed within a second or two.
            let mut smoothed: Option<f64> = None;

            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;

                let sent = progress.load(std::sync::atomic::Ordering::Relaxed);
                let now = std::time::Instant::now();
                let elapsed = now.duration_since(last_at).as_secs_f64();
                if elapsed > 0.0 {
                    let rate = sent.saturating_sub(last_sent) as f64 / elapsed;
                    smoothed = Some(match smoothed {
                        Some(previous) => previous * 0.7 + rate * 0.3,
                        None => rate,
                    });
                }
                last_sent = sent;
                last_at = now;

                on_event(UploadEvent {
                    id,
                    path: path_str.clone(),
                    size,
                    sent: sent as i64,
                    state: "uploading".into(),
                    reason: None,
                    url: None,
                    landed_as: None,
                    removed_local: None,
                    bytes_per_second: smoothed.map(|r| r.round() as i64),
                    limit: if control.for_game() {
                        Some("playing".into())
                    } else if control.throttle.rate() > 0 {
                        Some("limit".into())
                    } else {
                        None
                    },
                });
            }
        })
    });

    let outcome = if file_size > policy.threshold {
        send_chunked(
            &claim, base_url, token, &path, &meta, file_size, &ledger, policy, progress, &control,
        )
        .await
    } else {
        match upload_single(base_url, token, &path, &meta, progress.clone(), control.throttle.clone())
            .await
        {
            Ok(r) => SendOutcome::Ok(r),
            // Under the threshold but still refused for its size: something
            // between here and Fireshare caps how big one request may be, and
            // it is lower than we assumed. The same bytes in 32 MiB pieces are
            // each well under any such cap, so send it that way rather than
            // failing a file that the library would have been happy to take.
            Err(UploadError::TooLarge(_)) => {
                // The abandoned attempt already counted its bytes.
                progress.store(0, Ordering::Relaxed);
                send_chunked(
                    &claim, base_url, token, &path, &meta, file_size, &ledger, policy, progress,
                    &control,
                )
                .await
            }
            Err(e) => SendOutcome::Err(e),
        }
    };

    let result = match outcome {
        SendOutcome::Ok(r) => Ok(r),
        SendOutcome::Err(e) => Err(e),
        SendOutcome::Held => {
            log::info!("#{} waiting at a chunk boundary while a game has the screen", claim.id);
            let _ = ledger.hold_back(claim.id, WAITING_FOR_GAME);
            emit(&on_event, &claim, "waiting", Some(WAITING_FOR_GAME), None);
            return;
        }
        SendOutcome::Restart(message) => {
            // Start the file again from nothing: a new id, and no progress to
            // resume onto. Counted as an attempt so a server that keeps losing
            // sets cannot hold one file in a loop forever.
            let _ = ledger.clear_chunks(claim.id);
            log::warn!("#{} starting over: {message}", claim.id);
            if retry::should_retry(claim.attempts) {
                let wait = retry::backoff(claim.attempts);
                let reason = retry::waiting_reason(
                    &format!("{message} Starting this file again."),
                    claim.attempts,
                    wait,
                );
                let due = unix_now() + wait.as_secs() as i64;
                let _ = ledger.reschedule(claim.id, &reason, due);
                emit(&on_event, &claim, "waiting", Some(&reason), None);
            } else {
                let reason = format!("{message} Gave up after {} attempts.", retry::MAX_ATTEMPTS);
                let _ = ledger.mark_failed(claim.id, &reason);
                emit(&on_event, &claim, "failed", Some(&reason), None);
            }
            return;
        }
    };

    match result {
        Ok(UploadResult::Accepted { filename, folder }) => {
            let landed = if folder.is_empty() {
                filename.clone()
            } else {
                format!("{folder}/{filename}")
            };
            log::info!("#{} uploaded in {:.1?} as {landed}", claim.id, started.elapsed());
            let _ = ledger.mark_done(claim.id, None);
            let removed = reclaim(&source, recording.is_some(), &claim, &ledger, after_upload).await;
            on_event(UploadEvent {
                id: claim.id,
                path: claim.path.clone(),
                size: claim.size,
                sent: claim.size,
                state: "done".into(),
                reason: None,
                url: link.clone(),
                landed_as: Some(landed),
                removed_local: removed,
                bytes_per_second: None,
                limit: None,
            });
        }

        // Not a failure. The library already has it, so there is nothing to fix
        // and nothing to try again.
        // The server already has these bytes, which is the same confirmation a
        // 201 gives — so the local copy is just as safe to clear, and a folder
        // being re-scanned after an earlier upload is exactly when it helps.
        Ok(UploadResult::Duplicate { url }) => {
            log::info!("#{} was already in the library ({:.1?})", claim.id, started.elapsed());
            let _ = ledger.mark_duplicate(claim.id, url.as_deref());
            let removed = reclaim(&source, recording.is_some(), &claim, &ledger, after_upload).await;
            on_event(UploadEvent {
                id: claim.id,
                path: claim.path.clone(),
                size: claim.size,
                sent: claim.size,
                state: "duplicate".into(),
                reason: Some("Already in your library".into()),
                url: url.or(link),
                landed_as: None,
                removed_local: removed,
                bytes_per_second: None,
                limit: None,
            });
        }

        Err(UploadError::Unauthorized(message)) => {
            // Put this file back untouched — it did nothing wrong, and charging
            // it an attempt for a credential problem would burn its retries.
            log::warn!("#{} refused: {message} Pausing every upload.", claim.id);
            let _ = ledger.release(claim.id);
            control.pause(Some(message.clone()));
            emit(&on_event, &claim, "paused", Some(&message), None);
        }

        // Chunking was the way out of a 413 and it did not help, so the cap is
        // below the chunk size or the refusal was never about size.
        Err(UploadError::TooLarge(message)) => {
            log::warn!("#{} failed: {message}", claim.id);
            let _ = ledger.mark_failed(claim.id, &message);
            emit(&on_event, &claim, "failed", Some(&message), None);
        }

        Err(UploadError::Permanent(message)) => {
            log::warn!("#{} failed: {message}", claim.id);
            let _ = ledger.mark_failed(claim.id, &message);
            emit(&on_event, &claim, "failed", Some(&message), None);
        }

        // The server named a wait. Honour it exactly rather than stacking our
        // own backoff on top of a number it already chose.
        Err(UploadError::RetryAfter { message, seconds }) => {
            let due = unix_now() + seconds as i64;
            let reason = format!("{message} Waiting {seconds}s as asked.");
            log::info!("#{} {reason}", claim.id);
            let _ = ledger.reschedule(claim.id, &reason, due);
            emit(&on_event, &claim, "waiting", Some(&reason), None);
        }

        Err(UploadError::Retryable(message)) => retry_later(&claim, &ledger, &on_event, &message),
    }
}

/// The folder's tags, less any Fireshare no longer offers.
///
/// Fireshare stores whatever tag ids an upload names without checking them, so
/// a tag deleted since the folder chose it would leave a link to nothing.
/// Checked against a copy no older than the rules would be; sent unchecked
/// only when there is no list to check against, which is also a Fireshare too
/// old to have offered tags to choose from in the first place.
async fn tags_to_send(
    folder: &crate::config::WatchedFolder,
    options: &OptionsCache,
    base_url: &str,
    token: &str,
) -> Vec<i64> {
    if folder.tag_ids.is_empty() {
        return Vec::new();
    }
    let offered = options.fresh(base_url, token, RULES_MAX_AGE).await.ok().and_then(|o| o.tags);
    let Some(offered) = offered else {
        return folder.tag_ids.clone();
    };
    let (kept, dropped): (Vec<i64>, Vec<i64>) =
        folder.tag_ids.iter().partition(|id| offered.iter().any(|t| t.id == **id));
    if !dropped.is_empty() {
        log::info!("Leaving off tags Fireshare no longer offers: {dropped:?}");
    }
    kept
}

/// Whether this upload is filed by its game, and so needs the rules.
fn sorts_by_game(folder: &crate::config::WatchedFolder, game: Option<&str>) -> bool {
    folder.auto_sort_by_game && game.is_some_and(|g| !g.trim().is_empty())
}

/// Failures to get the rules that another try could fix: the server was not
/// reachable, was busy, or broke. Anything else is Fireshare giving an answer.
fn worth_waiting_for(e: &crate::error::AppError) -> bool {
    use crate::error::AppError;
    matches!(e, AppError::Unreachable(_) | AppError::Throttled(_) | AppError::Server(_))
}

/// Back in the queue with backoff, until the attempts run out.
fn retry_later<F>(claim: &Claim, ledger: &Ledger, on_event: &Arc<F>, message: &str)
where
    F: Fn(UploadEvent) + Send + Sync + 'static,
{
    if retry::should_retry(claim.attempts) {
        let wait = retry::backoff(claim.attempts);
        let reason = retry::waiting_reason(message, claim.attempts, wait);
        log::info!("#{} {reason}", claim.id);
        let due = unix_now() + wait.as_secs() as i64;
        let _ = ledger.reschedule(claim.id, &reason, due);
        emit(on_event, claim, "waiting", Some(&reason), None);
    } else {
        let reason = format!("{message} Gave up after {} attempts.", retry::MAX_ATTEMPTS);
        log::warn!("#{} {reason}", claim.id);
        let _ = ledger.mark_failed(claim.id, &reason);
        emit(on_event, claim, "failed", Some(&reason), None);
    }
}

/// Remove the local file, but only ever on the path where the server has said
/// it holds the bytes.
///
/// A 201 is issued after the upload is written to the server's media directory,
/// and a 409 means it was already there, so both are real confirmations rather
/// than optimism. Nothing else in this function's callers reaches it: a
/// retryable failure, a permanent one and a paused queue all leave the file
/// alone, because the whole point of keeping it is that the upload might still
/// need it.
///
/// A removal that fails is reported and otherwise ignored. The upload
/// succeeded, which is what the person asked for; a file left behind is untidy,
/// not lost.
///
/// Both removals run on a blocking thread. Trashing is not a quick unlink — it
/// is a round trip through the OS, and on a volume that has no trash directory
/// yet macOS has been measured taking nearly two minutes to make one. Doing
/// that on an async worker would park a whole upload slot for the duration.
async fn reclaim_space(path: &std::path::Path, action: AfterUpload) -> Option<String> {
    if matches!(action, AfterUpload::Keep) {
        return None;
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || match action {
        AfterUpload::Keep => None,
        AfterUpload::Trash => match trash::delete(&path) {
            Ok(()) => Some("Moved to trash".to_string()),
            Err(e) => {
                log::warn!("Could not trash {}: {e}", path.display());
                None
            }
        },
        AfterUpload::Delete => match std::fs::remove_file(&path) {
            Ok(()) => Some("Deleted locally".to_string()),
            Err(e) => {
                log::warn!("Could not delete {}: {e}", path.display());
                None
            }
        },
    })
    .await
    .unwrap_or(None)
}

fn emit<F>(on_event: &Arc<F>, claim: &Claim, state: &str, reason: Option<&str>, url: Option<String>)
where
    F: Fn(UploadEvent) + Send + Sync + 'static,
{
    on_event(UploadEvent {
        id: claim.id,
        path: claim.path.clone(),
        size: claim.size,
        sent: 0,
        state: state.to_string(),
        reason: reason.map(str::to_string),
        url,
        landed_as: None,
        removed_local: None,
        bytes_per_second: None,
        limit: None,
    });
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{MediaKind, WatchedFolder};
    use crate::ledger::FileState;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;

    /// A one-shot HTTP server that answers every request the same way.
    ///
    /// Real sockets rather than a mocked client: the point of these tests is the
    /// status-to-disposition table, and that is only meaningful against a
    /// response that actually crossed a connection.
    /// Read a whole request: headers, then the body.
    ///
    /// Reading only the headers and then answering is what made these tests
    /// flaky. The server would respond and close while the client was still
    /// writing its multipart body, the client would see the reset instead of
    /// the status, and reqwest classifies that as a transport failure — so a
    /// deliberate 400 arrived as "retryable" and the test asserting `Failed`
    /// saw `Queued`. Whether it lost that race depended on machine load, which
    /// is why it failed a few runs in twenty-five and never the same test.
    pub(crate) fn read_request(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
        let mut headers = Vec::new();
        let mut byte = [0u8; 1];
        while !headers.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).ok()? == 0 {
                return None;
            }
            headers.push(byte[0]);
        }

        let text = String::from_utf8_lossy(&headers).to_lowercase();
        let length: Option<usize> = text
            .split("content-length:")
            .nth(1)
            .and_then(|rest| rest.split("\r\n").next())
            .and_then(|v| v.trim().parse().ok());

        let mut body = Vec::new();
        match length {
            Some(len) => {
                body.resize(len, 0);
                stream.read_exact(&mut body).ok()?;
            }
            // Chunked transfer encoding, which reqwest uses when a part's
            // length is unknown. Rather than decode it, read until the client
            // stops talking — enough to be sure it is no longer writing.
            None => {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(300)));
                let mut buf = [0u8; 8192];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                let _ = stream.set_read_timeout(None);
            }
        }
        Some(body)
    }

    pub(crate) fn serve(status: u16, extra_headers: &str, body: &'static str) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let headers = extra_headers.to_string();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // The whole request, body included, before answering.
                let _ = read_request(&mut stream);

                let reason = match status {
                    201 => "CREATED",
                    400 => "BAD REQUEST",
                    401 => "UNAUTHORIZED",
                    409 => "CONFLICT",
                    413 => "PAYLOAD TOO LARGE",
                    429 => "TOO MANY REQUESTS",
                    503 => "SERVICE UNAVAILABLE",
                    _ => "ERROR",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// A Steam context for uploads that are not Steam recordings: it is never
    /// asked anything.
    pub(crate) fn no_steam() -> Arc<crate::steam::Steam> {
        Arc::new(crate::steam::Steam::for_tests(None, "http://127.0.0.1:9", std::env::temp_dir()))
    }

    pub(crate) struct Fixture {
        pub dir: PathBuf,
        pub ledger: Arc<Ledger>,
        pub settings: Arc<Mutex<Settings>>,
        pub claim: Claim,
        pub events: Arc<Mutex<Vec<UploadEvent>>>,
    }

    pub(crate) fn fixture() -> Fixture {
        fixture_with(AfterUpload::Keep)
    }

    pub(crate) fn fixture_with(after_upload: AfterUpload) -> Fixture {
        fixture_in(std::env::temp_dir(), after_upload)
    }

    /// A watched folder lives where a person keeps their clips, not on the
    /// system temp volume — and for anything touching the trash that
    /// distinction is the difference between 200ms and two minutes.
    pub(crate) fn fixture_in_home(after_upload: AfterUpload) -> Fixture {
        let home = std::path::PathBuf::from(std::env::var("HOME").expect("HOME"));
        fixture_in(home, after_upload)
    }

    pub(crate) fn fixture_in(base: std::path::PathBuf, after_upload: AfterUpload) -> Fixture {
        let dir = base.join(format!(".firesync-q-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, vec![0u8; 4096]).unwrap();

        let folder = WatchedFolder {
            id: "f1".into(),
            path: dir.clone(),
            enabled: true,
            include_subfolders: false,
            media: vec![MediaKind::Video],
            dest_folder: Some("clips".into()),
            game: Some("VALORANT".into()),
            min_size_bytes: None,
            max_size_bytes: None,
            after_upload,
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

        let ledger = Arc::new(Ledger::open(&dir.join("l.sqlite")).unwrap());
        ledger
            .observe("f1", clip.to_str().unwrap(), 4096, 0, None)
            .unwrap();
        let claim = ledger.claim(1, &[]).unwrap().pop().expect("one queued file");

        Fixture {
            dir,
            ledger,
            settings: Arc::new(Mutex::new(Settings { folders: vec![folder], ..Settings::default() })),
            claim,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Run an upload with the pre-flight existence check switched off.
    ///
    /// Empty type lists mean `viewer_for` has no answer, so the queue cannot
    /// name a parameter for the exists route and skips it. These tests are about
    /// the status-to-disposition table and the one-shot server answers exactly
    /// one request; a pre-flight would eat it. The check has its own tests
    /// below, against a server that expects it.
    pub(crate) async fn run_against(f: &Fixture, url: &str, control: Arc<QueueControl>) {
        let no_types = rules::SupportedTypes { video: vec![], image: vec![] };
        run_one_with(f, url, control, no_types).await
    }

    /// Run an upload with the server's real type lists, so the pre-flight runs.
    pub(crate) async fn run_checking(f: &Fixture, url: &str, control: Arc<QueueControl>) {
        run_one_with(f, url, control, rules::SupportedTypes::default()).await
    }

    async fn run_one_with(
        f: &Fixture,
        url: &str,
        control: Arc<QueueControl>,
        types: rules::SupportedTypes,
    ) {
        let events = f.events.clone();
        run_one(
            f.claim.clone(),
            url,
            "fsk_test",
            f.ledger.clone(),
            f.settings.clone(),
            control,
            Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
            ChunkPolicy::default(),
            Arc::new(OptionsCache::new()),
            Arc::new(Mutex::new(types)),
            crate::queue::tests::no_steam(),
        )
        .await;
    }

    pub(crate) fn state_of(f: &Fixture) -> FileState {
        f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap().state
    }

    /// A server that answers the pre-flight check, then the upload if one comes.
    ///
    /// The accept count is exact on purpose: the test joins this thread, so a
    /// server waiting for a request the client was never going to make would
    /// hang rather than fail. That makes "was the upload skipped?" something the
    /// test proves structurally instead of asserting after the fact.
    fn serve_preflight(
        exists_status: u16,
        exists_body: &'static str,
        upload: Option<(u16, &'static str)>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut answers: Vec<(u16, &'static str)> = vec![(exists_status, exists_body)];
            answers.extend(upload);
            for (status, body) in answers {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let _ = read_request(&mut stream);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// The whole point: the bytes never leave. The server is told to expect one
    /// request and one only, so an upload here would hang the join below.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_the_library_already_has_is_never_uploaded() {
        let f = fixture();
        let (url, server) =
            serve_preflight(200, r#"{"exists":true,"url":"/w/abc123"}"#, None);
        run_checking(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Duplicate);
        let ev = f.events.lock().unwrap();
        assert_eq!(ev[0].state, "duplicate");
        assert_eq!(ev[0].url.as_deref(), Some("/w/abc123"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_the_library_does_not_have_is_uploaded() {
        let f = fixture();
        let (url, server) = serve_preflight(
            200,
            r#"{"exists":false}"#,
            Some((201, r#"{"filename":"clip.mp4","folder":"clips"}"#)),
        );
        run_checking(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// The finished event says where the clip can be watched, so the tray and
    /// the clipboard need not work it out again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_upload_carries_its_link() {
        let f = fixture();
        let (url, server) = serve_preflight(
            200,
            r#"{"exists":false}"#,
            Some((201, r#"{"filename":"clip.mp4","folder":"clips"}"#)),
        );
        run_checking(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        let hash = f.ledger.recent(1).unwrap()[0].content_hash.clone().expect("hashed before sending");
        let events = f.events.lock().unwrap();
        let done = events.iter().find(|e| e.state == "done").expect("a done event");
        assert_eq!(done.url.as_deref(), Some(format!("{url}/w/{hash}").as_str()));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A server too old to have the route must not stop anything being sent.
    /// "Not known to be present" is the only safe reading of a failed check.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_without_the_exists_route_still_uploads() {
        let f = fixture();
        let (url, server) = serve_preflight(
            404,
            r#"{"error":"not found"}"#,
            Some((201, r#"{"filename":"clip.mp4","folder":"clips"}"#)),
        );
        run_checking(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Skipping the transfer must not skip the tidying that a 409 would have
    /// done — the server has the bytes either way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skipped_upload_still_reclaims_the_local_file() {
        let f = fixture_in_home(AfterUpload::Delete);
        let clip = f.dir.join("clip.mp4");
        let (url, server) = serve_preflight(200, r#"{"exists":true}"#, None);
        run_checking(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Duplicate);
        assert!(!clip.exists(), "the local copy should have been reclaimed");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_201_is_done() {
        let f = fixture();
        let (url, server) = serve(201, "", r#"{"filename":"clip.mp4","folder":"clips"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Done);
        let ev = f.events.lock().unwrap();
        assert_eq!(ev[0].state, "done");
        assert_eq!(ev[0].landed_as.as_deref(), Some("clips/clip.mp4"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_409_is_a_duplicate_and_never_a_failure() {
        let f = fixture();
        let (url, server) = serve(409, "", r#"{"error":"duplicate","url":"/w/abc123"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Duplicate);
        let ev = f.events.lock().unwrap();
        assert_eq!(ev[0].state, "duplicate");
        assert_eq!(ev[0].url.as_deref(), Some("/w/abc123"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_401_pauses_the_whole_queue_and_charges_no_attempt() {
        let f = fixture();
        let control = Arc::new(QueueControl::new());
        let (url, server) = serve(401, "", "unauthorized");
        run_against(&f, &url, control.clone()).await;
        server.join().unwrap();

        assert!(control.is_paused(), "a rejected token must stop every queue");
        assert!(control.reason().is_some());

        // Back in the queue untouched: the file did nothing wrong, and burning
        // its retries on a credential problem would be charging the wrong thing.
        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued);
        assert_eq!(row.attempts, 0);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_game_fails_permanently_with_the_server_s_own_words() {
        let f = fixture();
        let (url, server) = serve(
            400,
            "",
            r#"{"error":"unknown_game","message":"No game named \"Apex Legends\" exists in this library. Add it first, or pass game_id."}"#,
        );
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Failed);
        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert!(row.reason.as_deref().unwrap().starts_with("No game named"), "{row:?}");
        // Permanent means permanent: no backoff was scheduled.
        assert_eq!(row.attempts, 0);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn images_being_off_is_permanent_not_retryable() {
        let f = fixture();
        let (url, server) = serve(503, "", "IMAGE_DIRECTORY is not configured.");
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Failed);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A gateway saying 503 while Fireshare restarts is the opposite of a
    /// permanent answer, and must not be read as one — nor blamed on images.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gateway_503_is_retryable_and_says_nothing_about_images() {
        let f = fixture();
        let (url, server) = serve(
            503,
            "",
            "<html><head><title>503 Service Temporarily Unavailable</title></head></html>",
        );
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Queued, "a restarting server is worth waiting for");
        let ev = f.events.lock().unwrap();
        let reason = ev[0].reason.clone().unwrap_or_default();
        assert!(!reason.to_lowercase().contains("image"), "blamed images: {reason}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }


    #[tokio::test(flavor = "multi_thread")]
    async fn a_429_waits_exactly_as_long_as_the_server_asked() {
        let f = fixture();
        let (url, server) = serve(429, "Retry-After: 120\r\n", "slow down");
        let before = unix_now();
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued);
        assert!(row.reason.as_deref().unwrap().contains("120s"), "{row:?}");

        // Due ~120s out, not on our own backoff curve.
        let due = f
            .ledger
            .claim(1, &[])
            .unwrap()
            .len();
        assert_eq!(due, 0, "a file told to wait 120s must not be claimable now");
        assert!(unix_now() - before < 10, "the wait must be scheduled, not slept through");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_500_backs_off_and_stays_queued() {
        let f = fixture();
        let (url, server) = serve(500, "", "boom");
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued);
        assert_eq!(row.attempts, 1, "a retryable failure should count an attempt");
        assert!(row.reason.as_deref().unwrap().contains("attempt 1 of 8"), "{row:?}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreachable_server_is_retryable_not_fatal() {
        let f = fixture();
        // Nothing is listening here.
        run_against(&f, "http://127.0.0.1:1", Arc::new(QueueControl::new())).await;

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued);
        assert_eq!(row.attempts, 1);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_vanished_fails_without_burning_retries() {
        let f = fixture();
        std::fs::remove_file(&f.claim.path).unwrap();
        run_against(&f, "http://127.0.0.1:1", Arc::new(QueueControl::new())).await;

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Failed);
        assert_eq!(row.attempts, 0);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_crash_mid_upload_puts_the_file_back() {
        let f = fixture();
        // `claim` in the fixture already marked it uploading.
        assert_eq!(state_of(&f), FileState::Uploading);
        assert_eq!(f.ledger.requeue_interrupted().unwrap(), 1);
        assert_eq!(state_of(&f), FileState::Queued);
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}

#[cfg(test)]
mod removal_tests {
    use super::tests::*;
    use super::*;
    use crate::config::AfterUpload;
    use crate::ledger::FileState;

    /// The whole feature in one assertion: the bytes are on the server, so the
    /// local copy can go.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_successful_upload_can_delete_the_local_file() {
        let f = fixture_with(AfterUpload::Delete);
        let path = std::path::PathBuf::from(&f.claim.path);
        assert!(path.exists());

        let (url, server) = serve(201, "", r#"{"filename":"clip.mp4","folder":"clips"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert!(!path.exists(), "the local file should be gone after a confirmed upload");
        assert_eq!(state_of(&f), FileState::Done);
        assert_eq!(f.events.lock().unwrap()[0].removed_local.as_deref(), Some("Deleted locally"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// The setting is off by default and stays off unless asked for.
    #[tokio::test(flavor = "multi_thread")]
    async fn keep_is_the_default_and_leaves_the_file_alone() {
        let f = fixture();
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(201, "", r#"{"filename":"clip.mp4","folder":"clips"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert!(path.exists(), "nothing should be removed unless the folder asked for it");
        assert_eq!(f.events.lock().unwrap()[0].removed_local, None);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// The one that matters. A file that did not make it is the only copy there
    /// is, and deleting it would be destroying the thing we were asked to send.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_permanent_failure_never_removes_the_local_file() {
        let f = fixture_with(AfterUpload::Delete);
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(400, "", "Unsupported file type.");
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Failed);
        assert!(path.exists(), "a failed upload must leave the only copy where it is");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_retryable_failure_never_removes_the_local_file() {
        let f = fixture_with(AfterUpload::Delete);
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(500, "", "boom");
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Queued);
        assert!(path.exists(), "a file waiting to be retried still needs its bytes");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_token_never_removes_the_local_file() {
        let f = fixture_with(AfterUpload::Delete);
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(401, "", "unauthorized");
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert!(path.exists(), "a paused queue has uploaded nothing, so it may delete nothing");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A 409 means the server holds these bytes already, which is the same
    /// confirmation a 201 gives — and re-scanning a folder that was uploaded
    /// before is exactly when clearing it out is useful.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_duplicate_counts_as_the_server_having_it() {
        let f = fixture_with(AfterUpload::Delete);
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(409, "", r#"{"error":"duplicate","url":"/w/abc"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert_eq!(state_of(&f), FileState::Duplicate);
        assert!(!path.exists(), "the library already has it, so the local copy can go");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn trash_removes_it_from_the_folder_but_recoverably() {
        let f = fixture_in_home(AfterUpload::Trash);
        let path = std::path::PathBuf::from(&f.claim.path);

        let (url, server) = serve(201, "", r#"{"filename":"clip.mp4","folder":"clips"}"#);
        run_against(&f, &url, Arc::new(QueueControl::new())).await;
        server.join().unwrap();

        assert!(!path.exists(), "trashing should clear it out of the watched folder");
        assert_eq!(f.events.lock().unwrap()[0].removed_local.as_deref(), Some("Moved to trash"));
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}

#[cfg(test)]
mod chunked_tests {
    use super::tests::*;
    use super::*;
    use crate::api::upload::ChunkPolicy;
    use crate::config::AfterUpload;
    use crate::ledger::FileState;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// How a fake Fireshare behaves while a set is being assembled.
    #[derive(Clone, Copy, PartialEq)]
    enum Behaviour {
        /// Keeps every part and completes when it has them all.
        Honest,
        /// Forgets everything it holds after this many chunks, the way a
        /// restart of Fireshare sweeps the part files.
        LoseAfter(usize),
        /// Answers 202 with no body, the way a Fireshare predating the
        /// informative-202 change does. The client cannot see a shortfall and
        /// has to notice it by running out of chunks.
        Silent,
        /// Refuses a whole-file upload as too large but takes chunks happily,
        /// the way a proxy with a request-body cap in front of Fireshare does.
        RefuseWholeFile,
        /// Refuses everything as too large, including chunks. Nothing the client
        /// can do differently will help.
        RefuseEverything,
    }

    struct FakeServer {
        url: String,
        /// chunkPart values in the order they arrived.
        seen: Arc<Mutex<Vec<i64>>>,
        requests: Arc<AtomicUsize>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeServer {
        fn start(behaviour: Behaviour) -> FakeServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let requests = Arc::new(AtomicUsize::new(0));

            let seen_t = seen.clone();
            let requests_t = requests.clone();
            let handle = std::thread::spawn(move || {
                // What the server is "holding". Cleared when it loses its parts.
                let mut held: Vec<i64> = Vec::new();
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let Some(body) = read_request(&mut stream) else { break };
                    requests_t.fetch_add(1, AtomicOrdering::Relaxed);

                    if behaviour == Behaviour::RefuseEverything {
                        let _ = respond(&mut stream, 413, "too large");
                        continue;
                    }

                    let part = field(&body, "chunkPart").and_then(|v| v.parse::<i64>().ok());
                    let total = field(&body, "totalChunks").and_then(|v| v.parse::<i64>().ok());
                    let (Some(part), Some(total)) = (part, total) else {
                        let status =
                            if behaviour == Behaviour::RefuseWholeFile { 413 } else { 400 };
                        let _ = respond(&mut stream, status, "not a chunk request");
                        continue;
                    };
                    seen_t.lock().unwrap().push(part);

                    if !held.contains(&part) {
                        held.push(part);
                    }

                    if let Behaviour::LoseAfter(n) = behaviour {
                        if held.len() > n {
                            held.clear();
                            held.push(part);
                        }
                    }

                    if held.len() as i64 == total && behaviour != Behaviour::Silent {
                        let _ = respond(
                            &mut stream,
                            201,
                            r#"{"filename":"clip.mp4","folder":"clips"}"#,
                        );
                        break;
                    }

                    let body = if behaviour == Behaviour::Silent {
                        String::new()
                    } else {
                        format!(
                            r#"{{"status":"partial","received":{},"total":{}}}"#,
                            held.len(),
                            total
                        )
                    };
                    let _ = respond(&mut stream, 202, &body);
                }
            });

            FakeServer { url, seen, requests, handle: Some(handle) }
        }

        fn chunks_seen(&self) -> Vec<i64> {
            self.seen.lock().unwrap().clone()
        }

        fn request_count(&self) -> usize {
            self.requests.load(AtomicOrdering::Relaxed)
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            // The listener closes with the thread; nothing to join deterministically
            // once a test has stopped sending.
            if let Some(h) = self.handle.take() {
                drop(h);
            }
        }
    }

    /// Pull a multipart text field out of a raw body. Crude, and enough: these
    /// are fields this client wrote moments earlier.
    fn field(body: &[u8], name: &str) -> Option<String> {
        let text = String::from_utf8_lossy(body);
        let marker = format!("name=\"{name}\"");
        let start = text.find(&marker)? + marker.len();
        let rest = &text[start..];
        let value_start = rest.find("\r\n\r\n")? + 4;
        let rest = &rest[value_start..];
        let value_end = rest.find("\r\n")?;
        Some(rest[..value_end].to_string())
    }

    fn respond(stream: &mut std::net::TcpStream, status: u16, body: &str) -> std::io::Result<()> {
        let reason = match status {
            201 => "CREATED",
            202 => "ACCEPTED",
            _ => "ERROR",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes())?;
        stream.flush()
    }

    /// 10 KB file, 1 KB chunks, threshold 1 KB: ten real chunk requests.
    fn tiny_policy() -> ChunkPolicy {
        ChunkPolicy { threshold: 1024, size: 1024 }
    }

    fn big_fixture() -> Fixture {
        let f = fixture_with(AfterUpload::Keep);
        std::fs::write(&f.claim.path, vec![7u8; 10 * 1024]).unwrap();
        f
    }

    async fn run_chunked(f: &Fixture, url: &str, control: Arc<QueueControl>) {
        let events = f.events.clone();
        let mut claim = f.claim.clone();
        claim.size = 10 * 1024;
        run_one(
            claim,
            url,
            "fsk_test",
            f.ledger.clone(),
            f.settings.clone(),
            control,
            Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
            tiny_policy(),
            Arc::new(OptionsCache::new()),
            // No pre-flight: the fake server counts chunk requests, and an
            // exists check it does not understand would be counted as one.
            Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            crate::queue::tests::no_steam(),
        )
        .await;
    }

    /// A game taking the screen stops a chunked upload between chunks, with no
    /// attempt charged and every acknowledged part kept for later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chunked_upload_waits_for_a_game_at_a_chunk_boundary() {
        let f = Arc::new(big_fixture());
        let server = FakeServer::start(Behaviour::Honest);
        let control = Arc::new(QueueControl::new());
        // Slow enough to be caught part-way: 2 KiB/s against 1 KiB chunks.
        control.throttle.set_rate(2048);

        let run = {
            let (f, url, control) = (f.clone(), server.url.clone(), control.clone());
            tokio::spawn(async move { run_chunked(&f, &url, control).await })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.chunks_seen().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "the upload never got going");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        control.set_held(true);
        run.await.unwrap();

        let row = f.ledger.file(f.claim.id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Queued, "back in the queue, to carry on later");
        assert_eq!(row.attempts, 0, "a game is not the file's fault");
        assert_eq!(row.reason.as_deref(), Some(WAITING_FOR_GAME));
        let sent = f.ledger.chunk_state(f.claim.id).unwrap().chunks_done;
        assert!((2..10).contains(&sent), "stopped part-way, parts kept: {sent} of 10");
        assert!(server.chunks_seen().len() < 10, "the rest were not sent");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_large_file_goes_up_in_order_and_completes() {
        let f = big_fixture();
        let server = FakeServer::start(Behaviour::Honest);
        run_chunked(&f, &server.url, Arc::new(QueueControl::new())).await;

        assert_eq!(server.chunks_seen(), (1..=10).collect::<Vec<_>>(), "chunks must go in order");
        assert_eq!(
            f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap().state,
            FileState::Done
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// The whole point of the endpoint: an interrupted upload does not start over.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_resumes_from_where_it_stopped() {
        let f = big_fixture();

        // Stand in for a previous run that got four chunks in before dying.
        f.ledger.begin_chunks(f.claim.id, "prevrun", 10).unwrap();
        f.ledger.advance_chunks(f.claim.id, 4).unwrap();

        let server = FakeServer::start(Behaviour::Honest);
        run_chunked(&f, &server.url, Arc::new(QueueControl::new())).await;

        let seen = server.chunks_seen();
        assert_eq!(seen.first(), Some(&5), "should resume at chunk 5, not restart at 1");
        assert!(!seen.contains(&1), "chunk 1 was already sent and must not go again");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Fireshare restarting sweeps its part files. Every chunk we send after
    /// that answers 202 against a set that can never complete, so the client has
    /// to notice and begin again rather than hang.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_loses_its_parts_makes_the_file_start_again() {
        let f = big_fixture();
        let server = FakeServer::start(Behaviour::LoseAfter(3));
        run_chunked(&f, &server.url, Arc::new(QueueControl::new())).await;

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued, "it should be waiting for another go");
        assert_eq!(row.attempts, 1);
        assert!(
            row.reason.as_deref().unwrap().contains("Starting this file again"),
            "{row:?}"
        );

        // And the progress is discarded, so the retry mints a fresh set.
        let state = f.ledger.chunk_state(f.claim.id).unwrap();
        assert_eq!(state.check_sum, None);
        assert_eq!(state.chunks_done, 0);

        // It gave up quickly rather than sending all ten into a lost set.
        assert!(server.request_count() <= 5, "sent {} chunks before noticing", server.request_count());
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A Fireshare without the informative 202 gives no count to compare
    /// against, so the only signal is running out of chunks with no completion.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_server_with_a_bare_202_is_still_caught() {
        let f = big_fixture();
        let server = FakeServer::start(Behaviour::Silent);
        run_chunked(&f, &server.url, Arc::new(QueueControl::new())).await;

        assert_eq!(server.chunks_seen(), (1..=10).collect::<Vec<_>>(), "all ten get sent first");

        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        assert_eq!(row.state, FileState::Queued);
        assert!(row.reason.as_deref().unwrap().contains("Starting this file again"), "{row:?}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A re-recorded clip under the same name has a different length, so the
    /// stored progress describes a file that no longer exists. Resuming onto it
    /// would assemble something that never did.
    #[tokio::test(flavor = "multi_thread")]
    async fn progress_from_a_differently_sized_file_is_not_resumed_onto() {
        let f = big_fixture();
        f.ledger.begin_chunks(f.claim.id, "stale", 3).unwrap();
        f.ledger.advance_chunks(f.claim.id, 2).unwrap();

        let server = FakeServer::start(Behaviour::Honest);
        run_chunked(&f, &server.url, Arc::new(QueueControl::new())).await;

        assert_eq!(
            server.chunks_seen().first(),
            Some(&1),
            "a set recorded for a different chunk count must be abandoned, not resumed"
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_small_file_never_touches_the_chunked_route() {
        let f = fixture_with(AfterUpload::Keep); // 4 KB, under the 1 KB... no, over it
        std::fs::write(&f.claim.path, vec![1u8; 512]).unwrap();

        let server = FakeServer::start(Behaviour::Honest);
        let events = f.events.clone();
        let mut claim = f.claim.clone();
        claim.size = 512;
        run_one(
            claim,
            &server.url,
            "fsk_test",
            f.ledger.clone(),
            f.settings.clone(),
            Arc::new(QueueControl::new()),
            Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
            tiny_policy(),
            Arc::new(OptionsCache::new()),
            // No pre-flight: the fake server counts chunk requests, and an
            // exists check it does not understand would be counted as one.
            Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            crate::queue::tests::no_steam(),
        )
        .await;

        // The fake server only understands chunk requests, so a single-shot
        // upload reaches it as a 400 — which is itself the proof that the
        // chunked route was not used.
        assert!(server.chunks_seen().is_empty(), "a file under the threshold must go in one request");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// When chunking is no escape either, the file has genuinely been refused
    /// and saying so beats retrying forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_that_survives_chunking_is_permanent() {
        let f = fixture_with(AfterUpload::Keep);
        std::fs::write(&f.claim.path, vec![1u8; 2048]).unwrap();

        let server = FakeServer::start(Behaviour::RefuseEverything);
        let events = f.events.clone();
        let mut claim = f.claim.clone();
        claim.size = 2048;
        run_one(
            claim,
            &server.url,
            "fsk_test",
            f.ledger.clone(),
            f.settings.clone(),
            Arc::new(QueueControl::new()),
            Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
            ChunkPolicy { threshold: 4096, size: 1024 },
            Arc::new(OptionsCache::new()),
            Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            crate::queue::tests::no_steam(),
        )
        .await;

        assert_eq!(state_of(&f), FileState::Failed);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A body cap lower than our chunk threshold must not fail the file.
    ///
    /// Whatever sits in front of Fireshare gets to decide how big one request
    /// may be, and it does not tell us in advance. Finding out the hard way is
    /// fine as long as the answer is "send it differently" rather than "this
    /// file can never be uploaded" — the same bytes in chunks are each far
    /// below any such cap.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_file_refused_as_too_large_goes_up_in_chunks_instead() {
        let f = fixture_with(AfterUpload::Keep);
        std::fs::write(&f.claim.path, vec![1u8; 2048]).unwrap();

        let server = FakeServer::start(Behaviour::RefuseWholeFile);
        let events = f.events.clone();
        let mut claim = f.claim.clone();
        claim.size = 2048;
        run_one(
            claim,
            &server.url,
            "fsk_test",
            f.ledger.clone(),
            f.settings.clone(),
            Arc::new(QueueControl::new()),
            Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
            // Threshold above the file, so it starts as a single request and
            // only reaches the chunked route by being refused.
            ChunkPolicy { threshold: 4096, size: 1024 },
            Arc::new(OptionsCache::new()),
            Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            crate::queue::tests::no_steam(),
        )
        .await;

        assert_eq!(state_of(&f), FileState::Done, "the fallback should have landed it");
        assert!(!server.chunks_seen().is_empty(), "it should have fallen back to chunks");
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::api::discovery::{FolderRule, FolderRules};
    use crate::config::{MediaKind, WatchedFolder};
    use std::path::{Path, PathBuf};

    fn rules() -> FolderRules {
        FolderRules {
            video: vec![
                FolderRule { folder: "valorant".into(), game_id: Some(1), game: Some("VALORANT".into()) },
                FolderRule { folder: "ow2".into(), game_id: Some(2), game: Some("Overwatch 2".into()) },
            ],
            image: vec![FolderRule {
                folder: "shots-valorant".into(),
                game_id: Some(1),
                game: Some("VALORANT".into()),
            }],
        }
    }

    /// The folder's own game, as a folder with one game for everything sends it.
    fn destination_for(folder: &WatchedFolder, rules: &FolderRules, path: &Path) -> UploadMeta {
        super::destination_for(folder, folder.game.as_deref(), rules, path)
    }

    fn folder(game: Option<&str>, auto: bool, media: Vec<MediaKind>) -> WatchedFolder {
        WatchedFolder {
            id: "f".into(),
            path: PathBuf::from("/tmp/w"),
            enabled: true,
            include_subfolders: false,
            media,
            dest_folder: Some("uploads".into()),
            game: game.map(str::to_string),
            min_size_bytes: None,
            max_size_bytes: None,
            after_upload: AfterUpload::Keep,
            auto_sort_by_game: auto,
            game_from_subfolder: false,
            subfolder_games: Vec::new(),
            title_template: None,
            game_from_file_name: false,
            file_name_pattern: None,
            collection: None,
            tag_ids: Vec::new(),
            watch_mode: crate::config::WatchMode::Auto,
            steam_recordings: false,
        }
    }

    /// The point of the feature: the clip goes where the game already lives, and
    /// the game is not named — the server tags it from the folder.
    #[test]
    fn auto_sort_files_a_clip_in_its_game_s_folder() {
        let meta = destination_for(
            &folder(Some("VALORANT"), true, vec![MediaKind::Video]),
            &rules(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("valorant"));
        assert_eq!(meta.game, None, "the folder does the tagging, so naming the game adds nothing");
    }

    /// Game names are matched the way the server matches them elsewhere.
    #[test]
    fn game_names_match_without_regard_to_case() {
        let meta = destination_for(
            &folder(Some("valorant"), true, vec![MediaKind::Video]),
            &rules(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("valorant"));
    }

    /// Images live in a different tree, so they follow the image rule.
    #[test]
    fn an_image_follows_the_image_rule_not_the_video_one() {
        let meta = destination_for(
            &folder(Some("VALORANT"), true, vec![MediaKind::Video, MediaKind::Image]),
            &rules(),
            Path::new("/tmp/w/shot.png"),
        );
        assert_eq!(meta.folder.as_deref(), Some("shots-valorant"));
    }

    /// A guess would be worse than the choice somebody already made.
    #[test]
    fn a_game_with_no_folder_falls_back_to_the_explicit_one() {
        let meta = destination_for(
            &folder(Some("Helldivers 2"), true, vec![MediaKind::Video]),
            &rules(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("uploads"));
        assert_eq!(meta.game.as_deref(), Some("Helldivers 2"), "the name is still worth sending");
    }

    #[test]
    fn no_game_means_there_is_nothing_to_sort_by() {
        let meta = destination_for(
            &folder(None, true, vec![MediaKind::Video]),
            &rules(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("uploads"));
        assert_eq!(meta.game, None);
    }

    /// Turning it off means the explicit destination wins, game name included.
    #[test]
    fn switching_it_off_restores_the_manual_choice() {
        let meta = destination_for(
            &folder(Some("VALORANT"), false, vec![MediaKind::Video]),
            &rules(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("uploads"));
        assert_eq!(meta.game.as_deref(), Some("VALORANT"));
    }

    /// An instance without the folder-rules field behaves as it did before.
    #[test]
    fn an_instance_with_no_rules_is_not_broken_by_the_setting() {
        let meta = destination_for(
            &folder(Some("VALORANT"), true, vec![MediaKind::Video]),
            &FolderRules::default(),
            Path::new("/tmp/w/clip.mp4"),
        );
        assert_eq!(meta.folder.as_deref(), Some("uploads"));
        assert_eq!(meta.game.as_deref(), Some("VALORANT"));
    }
}

#[cfg(test)]
mod sorting_tests {
    use super::tests::{fixture, read_request, run_against, state_of};
    use super::*;
    use crate::config::WatchedFolder;
    use crate::ledger::FileState;
    use std::io::Write;
    use std::net::TcpListener;

    /// Answers each request in turn with the next of `answers`, and hands back
    /// the body of every request it saw, in order.
    fn serve_sequence(
        answers: Vec<(u16, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for (status, body) in answers {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let seen = read_request(&mut stream).unwrap_or_default();
                bodies.push(String::from_utf8_lossy(&seen).to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            bodies
        });
        (format!("http://{addr}"), handle)
    }

    fn sorting_by_game(f: &tests::Fixture) {
        f.settings.lock().unwrap().folders[0].auto_sort_by_game = true;
    }

    /// The value sent for one multipart field, if it was sent at all.
    fn field<'a>(body: &'a str, name: &str) -> Option<&'a str> {
        let marker = format!("name=\"{name}\"");
        let after = &body[body.find(&marker)? + marker.len()..];
        after.split("\r\n").map(str::trim).find(|line| !line.is_empty())
    }

    /// The failure this fixes: with no rules, the clip used to go to the
    /// folder's saved destination and be lost from its game's folder for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_auto_sorted_clip_waits_rather_than_guessing_where_it_goes() {
        let f = fixture();
        sorting_by_game(&f);
        let refused = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };

        run_against(&f, &refused, Arc::new(QueueControl::new())).await;

        assert_eq!(state_of(&f), FileState::Queued, "it should be waiting to try again");
        let row = f.ledger.recent(10).unwrap().into_iter().find(|r| r.id == f.claim.id).unwrap();
        let reason = row.reason.unwrap_or_default();
        assert!(reason.contains("which folder VALORANT uses"), "unexpected reason: {reason}");
        assert_eq!(row.attempts, 1, "a server that cannot be reached costs an attempt, as usual");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_auto_sorted_clip_asks_for_the_rules_it_does_not_have() {
        let f = fixture();
        sorting_by_game(&f);
        let (url, server) = serve_sequence(vec![
            (
                200,
                r#"{"default_folder":"uploads","folders":{"video":["uploads","valorant"],"image":[]},
                    "games":[{"id":1,"name":"VALORANT"}],
                    "folder_rules":{"video":[{"folder":"valorant","game_id":1,"game":"VALORANT"}],"image":[]}}"#,
            ),
            (201, r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"valorant"}"#),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2, "one request for the rules, then the upload");
        assert_eq!(field(&bodies[1], "folder"), Some("valorant"));
        assert_eq!(field(&bodies[1], "game"), None, "the folder does the tagging");
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Tags are checked against Fireshare before they go, and the folder's
    /// title template is rendered for the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_upload_carries_its_title_and_only_the_tags_that_still_exist() {
        let f = fixture();
        {
            let mut settings = f.settings.lock().unwrap();
            let folder = &mut settings.folders[0];
            folder.tag_ids = vec![1, 2, 99];
            folder.title_template = Some("{game} — {filename}".into());
        }
        let (url, server) = serve_sequence(vec![
            (200, r##"{"tags":[{"id":1,"name":"Clutch","color":"#ff5733"},{"id":2,"name":"Ranked"}]}"##),
            (201, r#"{"status":"accepted","filename":"clip.mp4","folder":"clips"}"#),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2, "one request for the tags, then the upload");
        assert_eq!(field(&bodies[1], "tag_ids"), Some("1,2"), "99 was deleted in Fireshare");
        assert_eq!(field(&bodies[1], "title"), Some("VALORANT — clip"));
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    const COLLECTIONS: &str =
        r#"{"collections":[{"uuid":"c-ranked","title":"Ranked run","access":"private"}]}"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_is_sent_with_its_folder_s_collection() {
        let f = fixture();
        f.settings.lock().unwrap().folders[0].collection = Some("c-ranked".into());
        let (url, server) = serve_sequence(vec![
            (200, COLLECTIONS),
            (201, r#"{"status":"accepted","filename":"clip.mp4","folder":"clips","collection":"c-ranked"}"#),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2, "the list once, then the upload");
        assert_eq!(field(&bodies[1], "collection"), Some("c-ranked"));
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A collection that is not public is what keeps its videos private. One
    /// deleted since it was chosen holds the clip back, rather than letting it
    /// go up public without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_collection_gone_from_fireshare_holds_the_video_back() {
        let f = fixture();
        f.settings.lock().unwrap().folders[0].collection = Some("c-deleted".into());
        let (url, server) = serve_sequence(vec![(200, COLLECTIONS)]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        assert_eq!(server.join().unwrap().len(), 1, "only the list was asked; nothing was sent");
        let row = f.ledger.file(f.claim.id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Failed);
        assert!(row.reason.unwrap_or_default().starts_with(COLLECTION_GONE));
        assert_eq!(row.attempts, 0, "nothing was tried, so nothing is charged");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Collections hold videos only, and Fireshare refuses an image that names
    /// one, so an image from the same folder goes without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_is_never_sent_with_a_collection() {
        let f = fixture();
        let shot = f.dir.join("shot.png");
        std::fs::write(&shot, vec![0u8; 512]).unwrap();
        {
            let mut settings = f.settings.lock().unwrap();
            settings.folders[0].collection = Some("c-ranked".into());
            settings.folders[0].media = vec![MediaKind::Video, MediaKind::Image];
        }
        f.ledger.observe("f1", shot.to_str().unwrap(), 512, 0, None).unwrap();
        let claim = f.ledger.claim(1, &[]).unwrap().pop().expect("the image");
        let f = tests::Fixture { claim, ..f };
        let (url, server) = serve_sequence(vec![(
            201,
            r#"{"status":"accepted","media_type":"image","filename":"shot.png","folder":"clips"}"#,
        )]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 1, "no list needed for an image");
        assert_eq!(field(&bodies[0], "collection"), None);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// Fireshare's own words for a refusal reach the person, and the file is
    /// not retried: the collection will not come back by itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_collection_the_server_refuses_fails_in_its_words() {
        let f = fixture();
        f.settings.lock().unwrap().folders[0].collection = Some("c-ranked".into());
        let (url, server) = serve_sequence(vec![
            (200, COLLECTIONS),
            (403, "This token's account cannot add videos to collections."),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        server.join().unwrap();
        let row = f.ledger.file(f.claim.id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Failed);
        assert_eq!(
            row.reason.as_deref(),
            Some("This token's account cannot add videos to collections.")
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A folder that is not sorted by game never needed the rules, so an
    /// unreachable options route must not hold it up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_does_not_sort_never_asks() {
        let f = fixture();
        let (url, server) = serve_sequence(vec![(
            201,
            r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"clips"}"#,
        )]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(field(&bodies[0], "folder"), Some("clips"));
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A clip in a folder that keeps one subfolder per game, with the clip in
    /// `subfolder` and nothing but `choices` said about any of them.
    fn fixture_per_game(subfolder: &str, choices: Vec<crate::config::SubfolderGame>) -> tests::Fixture {
        let dir = std::env::temp_dir().join(format!(".firesync-q-{}", uuid::Uuid::new_v4()));
        let game_dir = dir.join(subfolder);
        std::fs::create_dir_all(&game_dir).unwrap();
        let clip = game_dir.join("clip.mp4");
        std::fs::write(&clip, vec![0u8; 4096]).unwrap();

        let folder = WatchedFolder {
            id: "f1".into(),
            path: dir.clone(),
            enabled: true,
            include_subfolders: true,
            media: vec![MediaKind::Video],
            dest_folder: Some("clips".into()),
            game: None,
            min_size_bytes: None,
            max_size_bytes: None,
            after_upload: AfterUpload::Keep,
            auto_sort_by_game: true,
            game_from_subfolder: true,
            subfolder_games: choices,
            title_template: None,
            game_from_file_name: false,
            file_name_pattern: None,
            collection: None,
            tag_ids: Vec::new(),
            watch_mode: crate::config::WatchMode::Auto,
            steam_recordings: false,
        };
        let ledger = Arc::new(Ledger::open(&dir.join("l.sqlite")).unwrap());
        ledger.observe("f1", clip.to_str().unwrap(), 4096, 0, None).unwrap();
        let claim = ledger.claim(1, &[]).unwrap().pop().expect("one queued file");
        tests::Fixture {
            dir,
            ledger,
            settings: Arc::new(Mutex::new(Settings { folders: vec![folder], ..Settings::default() })),
            claim,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    const LIBRARY: &str = r#"{"default_folder":"uploads","folders":{"video":["uploads","valorant"],"image":[]},
        "games":[{"id":1,"name":"VALORANT"}],
        "folder_rules":{"video":[{"folder":"valorant","game_id":1,"game":"VALORANT"}],"image":[]}}"#;

    /// The point of a folder per game: the clip is filed where its own
    /// subfolder's game lives, with nothing chosen by hand and the name not
    /// even spelled the library's way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_is_filed_by_the_game_its_subfolder_is_named_after() {
        let f = fixture_per_game("Valorant", vec![]);
        let (url, server) = serve_sequence(vec![
            (200, LIBRARY),
            (201, r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"valorant"}"#),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2, "the library once, then the upload");
        assert_eq!(field(&bodies[1], "folder"), Some("valorant"));
        assert_eq!(field(&bodies[1], "game"), None, "the folder does the tagging");
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// No guess: a subfolder named like nothing in the library holds its clip
    /// back, says why, and sends nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subfolder_named_like_no_game_holds_its_clip_rather_than_guessing() {
        let f = fixture_per_game("Mystery Game", vec![]);
        let (url, server) = serve_sequence(vec![(200, LIBRARY)]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        assert_eq!(server.join().unwrap().len(), 1, "only the library was asked");
        assert_eq!(state_of(&f), FileState::Failed);
        let row = f.ledger.file(f.claim.id).unwrap().unwrap();
        let reason = row.reason.unwrap_or_default();
        assert!(reason.starts_with(games::UNMATCHED), "unexpected reason: {reason}");
        assert!(reason.contains("\"Mystery Game\""), "it should name the folder: {reason}");
        assert_eq!(row.attempts, 0, "nothing was tried, so nothing is charged");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A choice made by hand needs nothing from the library, "no game"
    /// included, and is found however the subfolder is cased.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subfolder_chosen_to_have_no_game_sends_its_clip_plainly() {
        let f = fixture_per_game(
            "Desktop",
            vec![crate::config::SubfolderGame { subfolder: "desktop".into(), game: None }],
        );
        let (url, server) = serve_sequence(vec![(
            201,
            r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"clips"}"#,
        )]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 1, "the library was not asked");
        assert_eq!(field(&bodies[0], "folder"), Some("clips"), "the explicit destination");
        assert_eq!(field(&bodies[0], "game"), None);
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// The library cannot be asked, so the match cannot be made: the clip
    /// waits to try again, like anything else the server's absence holds up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subfolder_s_game_waits_for_the_library_rather_than_going_without() {
        let f = fixture_per_game("Valorant", vec![]);
        let refused = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };

        run_against(&f, &refused, Arc::new(QueueControl::new())).await;

        assert_eq!(state_of(&f), FileState::Queued);
        let reason = f.ledger.file(f.claim.id).unwrap().unwrap().reason.unwrap_or_default();
        assert!(reason.contains("which games it has"), "unexpected reason: {reason}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A clip in a folder that names each file after its game, `file_name`,
    /// read with the default pattern.
    fn fixture_by_file_name(file_name: &str) -> tests::Fixture {
        let f = fixture_per_game("unused", vec![]);
        let clip = f.dir.join(file_name);
        std::fs::write(&clip, vec![0u8; 4096]).unwrap();
        {
            let mut settings = f.settings.lock().unwrap();
            let folder = &mut settings.folders[0];
            folder.game_from_subfolder = false;
            folder.game_from_file_name = true;
            folder.include_subfolders = false;
        }
        f.ledger.observe("f1", clip.to_str().unwrap(), 4096, 0, None).unwrap();
        let claim = f.ledger.claim(1, &[]).unwrap().pop().expect("the named clip");
        tests::Fixture { claim, ..f }
    }

    /// The report that asked for this: everything before " - " is the game,
    /// and the clip is filed where that game lives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_is_filed_by_the_game_its_name_starts_with() {
        let f = fixture_by_file_name("Valorant - ace on ascent.mp4");
        let (url, server) = serve_sequence(vec![
            (200, LIBRARY),
            (201, r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"valorant"}"#),
        ]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(field(&bodies[1], "folder"), Some("valorant"));
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_from_a_file_that_matches_no_game_holds_its_clip() {
        let f = fixture_by_file_name("Mystery Game - what.mp4");
        let (url, server) = serve_sequence(vec![(200, LIBRARY)]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        assert_eq!(server.join().unwrap().len(), 1, "only the library was asked");
        let reason = f.ledger.file(f.claim.id).unwrap().unwrap().reason.unwrap_or_default();
        assert!(reason.starts_with(games::UNMATCHED), "unexpected reason: {reason}");
        assert!(reason.contains("\"Mystery Game\", from the file's name"), "{reason}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    /// A name the pattern cannot read has no game, as a clip in the root of a
    /// folder per game has none: it goes, plainly, to the explicit folder.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_named_unlike_the_pattern_goes_without_a_game() {
        let f = fixture_by_file_name("Replay 2026-10-21 20-15-33.mp4");
        let (url, server) = serve_sequence(vec![(
            201,
            r#"{"status":"accepted","media_type":"video","filename":"clip.mp4","folder":"clips"}"#,
        )]);

        run_against(&f, &url, Arc::new(QueueControl::new())).await;

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 1, "the library was not asked");
        assert_eq!(field(&bodies[0], "folder"), Some("clips"));
        assert_eq!(field(&bodies[0], "game"), None);
        assert_eq!(state_of(&f), FileState::Done);
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}

#[cfg(test)]
mod logging_tests {
    use super::tests::{fixture, read_request, state_of};
    use super::*;
    use crate::ledger::FileState;
    use std::io::Write;
    use std::net::TcpListener;

    const SECRET: &str = "fsk_do_not_ever_log_this_31337";

    fn serve(answers: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for (status, body) in answers {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let _ = read_request(&mut stream);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), handle)
    }

    async fn upload(f: &tests::Fixture, url: &str) {
        run_one(
            f.claim.clone(),
            url,
            SECRET,
            f.ledger.clone(),
            f.settings.clone(),
            Arc::new(QueueControl::new()),
            Arc::new(|_: UploadEvent| {}),
            ChunkPolicy::default(),
            Arc::new(OptionsCache::new()),
            Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            crate::queue::tests::no_steam(),
        )
        .await;
    }

    /// The token is the one thing a log must never hold: a log is exactly what
    /// somebody attaches to a public issue. Every level is captured here, the
    /// HTTP layer's included, across a sorted upload that fetches options and an
    /// upload the server refuses.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_token_never_reaches_the_log() {
        let lines = crate::logging::capture::lines();

        let sorted = fixture();
        sorted.settings.lock().unwrap().folders[0].auto_sort_by_game = true;
        let (url, server) = serve(vec![
            (200, r#"{"folder_rules":{"video":[{"folder":"valorant","game":"VALORANT"}],"image":[]}}"#),
            (201, r#"{"status":"accepted","filename":"clip.mp4","folder":"valorant"}"#),
        ]);
        upload(&sorted, &url).await;
        server.join().unwrap();
        assert_eq!(state_of(&sorted), FileState::Done);

        let refused = fixture();
        let (url, server) = serve(vec![(401, "Invalid upload token.")]);
        upload(&refused, &url).await;
        server.join().unwrap();

        let lines = lines.lock().unwrap();
        let ours = format!("#{} starting", sorted.claim.id);
        assert!(lines.iter().any(|l| l.contains(&ours)), "the capture should have seen the upload");
        let leaked: Vec<&String> = lines.iter().filter(|l| l.contains(SECRET)).collect();
        assert!(leaked.is_empty(), "the token was logged: {leaked:?}");

        let _ = std::fs::remove_dir_all(&sorted.dir);
        let _ = std::fs::remove_dir_all(&refused.dir);
    }
}

#[cfg(test)]
mod slot_tests {
    use super::tests::read_request;
    use super::*;
    use crate::config::{MediaKind, WatchedFolder};
    use crate::ledger::FileState;
    use std::io::Write;
    use std::net::TcpListener;
    use std::path::PathBuf;

    /// Answers every upload with a 201, taking `slow` over any request bigger
    /// than `big` bytes — a large clip on a slow upstream — and answering the
    /// rest at once. Each connection gets its own thread, so a slow answer does
    /// not hold up the others.
    fn serve(big: usize, slow: std::time::Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let body = read_request(&mut stream).unwrap_or_default();
                    if body.len() > big {
                        std::thread::sleep(slow);
                    }
                    let reply = r#"{"status":"accepted","filename":"x.mp4","folder":"clips"}"#;
                    let response = format!(
                        "HTTP/1.1 201 CREATED\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        format!("http://{addr}")
    }

    fn state_of(ledger: &Ledger, path: &std::path::Path) -> FileState {
        ledger
            .recent(50)
            .unwrap()
            .into_iter()
            .find(|r| r.path == path.to_string_lossy())
            .unwrap()
            .state
    }

    /// The case the old batch loop got wrong: with two slots, one big slow file
    /// and four small ones, the small ones should go through beside the big
    /// one rather than wait for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn small_files_go_through_beside_a_big_one() {
        let dir = std::env::temp_dir().join(format!("firesync-slots-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = Arc::new(Ledger::open(&dir.join("l.sqlite")).unwrap());

        // Queued big first, so it is claimed first and takes a slot.
        let big = dir.join("big.mp4");
        std::fs::write(&big, vec![0u8; 256 << 10]).unwrap();
        ledger.observe("f1", big.to_str().unwrap(), 256 << 10, 0, None).unwrap();
        let small: Vec<PathBuf> = (0..4)
            .map(|i| {
                let path = dir.join(format!("small-{i}.mp4"));
                std::fs::write(&path, vec![0u8; 2048]).unwrap();
                ledger.observe("f1", path.to_str().unwrap(), 2048, 0, None).unwrap();
                path
            })
            .collect();

        let folder = WatchedFolder {
            id: "f1".into(),
            path: dir.clone(),
            enabled: true,
            include_subfolders: false,
            media: vec![MediaKind::Video],
            dest_folder: Some("clips".into()),
            game: None,
            min_size_bytes: None,
            max_size_bytes: None,
            after_upload: AfterUpload::Keep,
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
        let mut settings = Settings { folders: vec![folder], ..Settings::default() };
        settings.server_url = Some(serve(64 << 10, std::time::Duration::from_secs(4)));
        settings.transfers.max_concurrent = 2;

        spawn(QueueDeps {
            ledger: ledger.clone(),
            settings: Arc::new(Mutex::new(settings)),
            control: Arc::new(QueueControl::new()),
            token: Arc::new(crate::secrets::TokenCache::holding("fsk_test")),
            options: Arc::new(OptionsCache::new()),
            // No pre-flight: this server answers uploads and nothing else.
            types: Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            steam: crate::queue::tests::no_steam(),
            on_event: Arc::new(|_: UploadEvent| {}),
        });

        // Well inside the big file's four seconds.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
        while std::time::Instant::now() < deadline
            && !small.iter().all(|p| state_of(&ledger, p) == FileState::Done)
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        for path in &small {
            assert_eq!(state_of(&ledger, path), FileState::Done, "{} waited", path.display());
        }
        assert_eq!(state_of(&ledger, &big), FileState::Uploading, "the big one is still going");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stop abandons the transfer where it stands, records who stopped it,
    /// and leaves nothing behind still reporting progress.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_upload_stops_and_says_so() {
        let dir = std::env::temp_dir().join(format!("firesync-stop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = Arc::new(Ledger::open(&dir.join("l.sqlite")).unwrap());
        let clip = dir.join("long.mp4");
        std::fs::write(&clip, vec![0u8; 256 << 10]).unwrap();
        ledger.observe("f1", clip.to_str().unwrap(), 256 << 10, 0, None).unwrap();

        let folder = WatchedFolder {
            id: "f1".into(),
            path: dir.clone(),
            enabled: true,
            include_subfolders: false,
            media: vec![MediaKind::Video],
            dest_folder: None,
            game: None,
            min_size_bytes: None,
            max_size_bytes: None,
            after_upload: AfterUpload::Keep,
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
        let mut settings = Settings { folders: vec![folder], ..Settings::default() };
        // Slow enough that the stop certainly lands mid-upload.
        settings.server_url = Some(serve(64 << 10, std::time::Duration::from_secs(10)));

        let events: Arc<Mutex<Vec<(String, std::time::Instant)>>> = Arc::default();
        let sink = events.clone();
        let control = Arc::new(QueueControl::new());
        spawn(QueueDeps {
            ledger: ledger.clone(),
            settings: Arc::new(Mutex::new(settings)),
            control: control.clone(),
            token: Arc::new(crate::secrets::TokenCache::holding("fsk_test")),
            options: Arc::new(OptionsCache::new()),
            types: Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
            steam: crate::queue::tests::no_steam(),
            on_event: Arc::new(move |e: UploadEvent| {
                sink.lock().unwrap().push((e.state, std::time::Instant::now()))
            }),
        });

        let id = ledger.recent(1).unwrap()[0].id;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !control.stop(id) {
            assert!(std::time::Instant::now() < deadline, "the upload never started");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let stopped_at = std::time::Instant::now();
        // Long enough for a leaked ticker to have reported at least twice.
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;

        let row = ledger.file(id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Skipped);
        assert_eq!(row.reason.as_deref(), Some("Stopped by you"));
        let events = events.lock().unwrap();
        assert!(events.iter().any(|(state, _)| state == "skipped"), "the window is told");
        let late: Vec<_> = events
            .iter()
            .filter(|(state, at)| state == "uploading" && *at > stopped_at + std::time::Duration::from_millis(100))
            .collect();
        assert!(late.is_empty(), "progress kept arriving after the stop: {} events", late.len());
        assert!(!control.stop(id), "nothing left to stop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod playing_tests {
    use super::*;
    use crate::config::{TransferSettings, WhilePlaying};

    fn transfers(cap: Option<u64>, mode: WhilePlaying, game_cap: Option<u64>) -> TransferSettings {
        TransferSettings { max_concurrent: 2, speed_cap: cap, while_playing: mode, while_playing_cap: game_cap }
    }

    #[test]
    fn with_no_game_the_normal_limit_applies() {
        assert_eq!(govern(&transfers(None, WhilePlaying::Pause, None), false), (0, false, false));
        assert_eq!(govern(&transfers(Some(3_125_000), WhilePlaying::Limit, None), false), (3_125_000, false, false));
    }

    #[test]
    fn keep_uploading_ignores_the_game() {
        assert_eq!(govern(&transfers(Some(1_000), WhilePlaying::Full, None), true), (1_000, false, false));
    }

    #[test]
    fn slowing_down_takes_the_lower_of_the_two_limits() {
        assert_eq!(govern(&transfers(None, WhilePlaying::Limit, Some(625_000)), true), (625_000, false, true));
        assert_eq!(govern(&transfers(Some(100_000), WhilePlaying::Limit, Some(625_000)), true), (100_000, false, true));
        assert_eq!(govern(&transfers(None, WhilePlaying::Limit, None), true).0, DEFAULT_GAME_CAP);
    }

    #[test]
    fn pausing_holds_new_work_and_trickles_what_is_already_going() {
        assert_eq!(govern(&transfers(None, WhilePlaying::Pause, None), true), (TRICKLE, true, true));
        assert_eq!(govern(&transfers(Some(1_000), WhilePlaying::Pause, None), true), (1_000, true, true));
    }
}

#[cfg(test)]
mod steam_tests {
    use super::tests::read_request;
    use super::*;
    use crate::ledger::FileState;
    use crate::steam::remux::{locate, FFMPEG_MISSING};
    use crate::steam::tests::{clips, record, steam_folder, write_session, Clips};
    use std::io::Write;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};

    /// Answers each request in turn, and hands back what each one asked for
    /// and sent, so a test can see the route and every field.
    fn serve(answers: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in answers {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let request = read_request(&mut stream).unwrap_or_default();
                seen.push(String::from_utf8_lossy(&request).to_string());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    fn field<'a>(body: &'a str, name: &str) -> Option<&'a str> {
        let marker = format!("name=\"{name}\"");
        let after = &body[body.find(&marker)? + marker.len()..];
        after.split("\r\n").map(str::trim).find(|line| !line.is_empty())
    }

    /// The file name the upload went up as.
    fn sent_as(body: &str) -> Option<String> {
        let at = body.find("filename=\"")? + "filename=\"".len();
        Some(body[at..].split('"').next()?.to_string())
    }

    struct World {
        clips: Clips,
        staging: PathBuf,
        steam: Arc<crate::steam::Steam>,
        ledger: Arc<Ledger>,
        settings: Arc<Mutex<Settings>>,
        events: Arc<Mutex<Vec<UploadEvent>>>,
    }

    /// A Steam folder, and a Steam install beside it that knows Counter-Strike
    /// 2 by its manifest and one shortcut by `shortcuts.vdf`.
    fn world(after_upload: AfterUpload, ffmpeg_path: Option<String>) -> World {
        let clips = clips();
        let steam_dir = clips.0.join("Steam");
        std::fs::create_dir_all(steam_dir.join("steamapps")).unwrap();
        std::fs::write(
            steam_dir.join("steamapps").join("appmanifest_730.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike™ 2\"\n}",
        )
        .unwrap();
        let config = steam_dir.join("userdata").join("1").join("config");
        std::fs::create_dir_all(&config).unwrap();
        let mut vdf = b"\x00shortcuts\x00\x000\x00\x02appid\x00".to_vec();
        vdf.extend_from_slice(&42u32.to_le_bytes());
        vdf.extend_from_slice(b"\x01AppName\x00Minecraft Launcher\x00\x08\x08\x08");
        std::fs::write(config.join("shortcuts.vdf"), vdf).unwrap();

        let recordings = clips.0.join("clips");
        std::fs::create_dir_all(&recordings).unwrap();
        let mut folder = steam_folder(&recordings);
        folder.after_upload = after_upload;
        let staging = clips.0.join("staging");
        World {
            steam: Arc::new(crate::steam::Steam::for_tests(Some(steam_dir), "http://127.0.0.1:9", staging.clone())),
            staging,
            ledger: Arc::new(Ledger::open(&clips.0.join("l.sqlite")).unwrap()),
            settings: Arc::new(Mutex::new(Settings { folders: vec![folder], ffmpeg_path, ..Settings::default() })),
            events: Arc::new(Mutex::new(Vec::new())),
            clips,
        }
    }

    impl World {
        fn recordings(&self) -> PathBuf {
            self.clips.0.join("clips")
        }

        /// Record a session as the watcher would: settled, and in the queue.
        fn queue(&self, session: &Path) {
            let measured = crate::steam::measure(session).unwrap();
            self.ledger
                .observe("steam", &session.to_string_lossy(), measured.size as i64, measured.mtime, None)
                .unwrap();
        }

        fn claim(&self, session: &Path) -> Claim {
            let claims = self.ledger.claim(10, &[]).unwrap();
            let wanted = session.to_string_lossy();
            for other in claims.iter().filter(|c| c.path != wanted) {
                self.ledger.release(other.id).unwrap();
            }
            claims.into_iter().find(|c| c.path == wanted).expect("the session is queued")
        }

        async fn send(&self, session: &Path, url: &str) {
            let claim = self.claim(session);
            let events = self.events.clone();
            run_one(
                claim,
                url,
                "fsk_test",
                self.ledger.clone(),
                self.settings.clone(),
                Arc::new(QueueControl::new()),
                Arc::new(move |e: UploadEvent| events.lock().unwrap().push(e)),
                ChunkPolicy::default(),
                Arc::new(OptionsCache::new()),
                // No pre-flight: these servers answer uploads, and options.
                Arc::new(Mutex::new(rules::SupportedTypes { video: vec![], image: vec![] })),
                self.steam.clone(),
            )
            .await;
        }

        fn row(&self, session: &Path) -> crate::ledger::FileRow {
            let wanted = session.to_string_lossy();
            self.ledger.recent(50).unwrap().into_iter().find(|r| r.path == wanted).unwrap()
        }

        fn staged_left(&self) -> usize {
            std::fs::read_dir(&self.staging).map(|d| d.count()).unwrap_or(0)
        }
    }

    const ACCEPTED: &str = r#"{"filename":"clip.mp4","folder":"uploads"}"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_steam_recording_goes_up_as_one_mp4_with_its_app_id_and_a_title() {
        let Ok(_) = locate(None) else { return eprintln!("no ffmpeg here; skipping") };
        let w = world(AfterUpload::Keep, None);
        let session = w.recordings().join("clip_730_20261219_201533").join("video").join("bg_730_20261219_201533");
        record(&locate(None).unwrap(), &session, 2, "160x120");
        w.queue(&session);

        let (url, server) = serve(vec![(201, ACCEPTED)]);
        w.send(&session, &url).await;
        let seen = server.join().unwrap();

        assert_eq!(w.row(&session).state, FileState::Done);
        let body = &seen[0];
        assert_eq!(seen.len(), 1, "one request: the upload");
        assert_eq!(field(body, "steam_appid"), Some("730"));
        assert_eq!(field(body, "title"), Some("Counter-Strike 2 2026-12-19 20:15"), "named by Steam, signs taken out");
        assert_eq!(sent_as(body).as_deref(), Some("Counter-Strike 2 2026-12-19 20-15-33.mp4"));
        assert_eq!(field(body, "game"), None, "the app id says which game; a name could only be refused");
        assert!(body.contains("ftyp"), "an MP4 went up, not the segments");

        assert_eq!(w.staged_left(), 0, "the MP4 is gone once it is sent");
        assert!(session.join("session.mpd").exists(), "and Steam's folder is left as it was");
        let done = w.events.lock().unwrap().iter().find(|e| e.state == "done").cloned().unwrap();
        assert_eq!(done.path, session.to_string_lossy(), "reported as the recording it came from");
    }

    /// Nothing about the recording is wrong, and retrying will not find
    /// ffmpeg either. It waits, says how to fix it, and stages nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_ffmpeg_a_recording_waits_and_says_what_to_do() {
        let w = world(AfterUpload::Keep, Some("/nowhere/ffmpeg.exe".into()));
        let session = write_session(&w.recordings(), "clip_730_20261219_201533", "bg", 2);
        w.queue(&session);

        // Nothing listens: the upload must not get as far as sending.
        w.send(&session, "http://127.0.0.1:9").await;

        let row = w.row(&session);
        assert_eq!(row.state, FileState::Failed);
        let reason = row.reason.unwrap();
        assert!(reason.starts_with(FFMPEG_MISSING), "{reason}");
        assert!(reason.contains("/nowhere/ffmpeg.exe"));
        assert_eq!(row.attempts, 0, "not the recording's fault, so no attempt is spent");
        assert_eq!(w.staged_left(), 0);
        assert_eq!(w.ledger.failed_for_reason("steam", FFMPEG_MISSING).unwrap().len(), 1, "found again to release");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_ffmpeg_cannot_read_fails_in_ffmpeg_s_words_and_is_not_retried() {
        let Ok(ffmpeg) = locate(None) else { return eprintln!("no ffmpeg here; skipping") };
        let w = world(AfterUpload::Keep, Some(ffmpeg.to_string_lossy().to_string()));
        // Segments that are not video at all.
        let session = write_session(&w.recordings(), "clip_730_20261219_201533", "bg", 2);
        w.queue(&session);
        w.send(&session, "http://127.0.0.1:9").await;

        let row = w.row(&session);
        assert_eq!(row.state, FileState::Failed);
        assert!(row.reason.unwrap().starts_with("ffmpeg could not make an MP4"));
        assert_eq!(w.staged_left(), 0);
    }

    /// Removing the clip when its first part lands would take the second
    /// with it, unsent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_clip_in_two_parts_is_removed_only_once_both_are_up() {
        let Ok(ffmpeg) = locate(None) else { return eprintln!("no ffmpeg here; skipping") };
        let w = world(AfterUpload::Delete, None);
        let clip = w.recordings().join("clip_730_20261219_201533");
        let first = clip.join("video").join("bg_730_20261219_201533");
        let second = clip.join("video").join("bg_730_20261219_203000");
        record(&ffmpeg, &first, 1, "160x120");
        record(&ffmpeg, &second, 1, "160x120");
        w.queue(&first);
        w.queue(&second);

        let (url, server) = serve(vec![(201, ACCEPTED)]);
        w.send(&first, &url).await;
        let seen = server.join().unwrap();
        assert_eq!(w.row(&first).state, FileState::Done);
        assert!(clip.exists(), "kept while part 2 is still to go");
        assert_eq!(sent_as(&seen[0]).as_deref(), Some("Counter-Strike 2 2026-12-19 20-15-33 part1.mp4"));
        assert_eq!(field(&seen[0], "title"), Some("Counter-Strike 2 2026-12-19 20:15 part1"));

        let (url, server) = serve(vec![(201, ACCEPTED)]);
        w.send(&second, &url).await;
        let seen = server.join().unwrap();
        assert_eq!(sent_as(&seen[0]).as_deref(), Some("Counter-Strike 2 2026-12-19 20-15-33 part2.mp4"));
        assert_eq!(w.row(&second).state, FileState::Done);
        assert!(!clip.exists(), "gone once both parts are up");
        let done = w.events.lock().unwrap().iter().filter(|e| e.state == "done").cloned().collect::<Vec<_>>();
        assert_eq!(done[0].removed_local, None);
        assert_eq!(done[1].removed_local.as_deref(), Some("Clip deleted locally"));
    }

    /// A shortcut's id means nothing to SteamGridDB. Its name goes as the
    /// game only when the library already has a game called that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_non_steam_game_sends_no_app_id_and_its_name_only_if_the_library_has_it() {
        let Ok(ffmpeg) = locate(None) else { return eprintln!("no ffmpeg here; skipping") };
        let w = world(AfterUpload::Keep, None);
        let id = crate::steam::library::shortcut_game_id(42);
        let session = w.recordings().join(format!("clip_{id}_20261219_201533")).join("video").join("bg");
        record(&ffmpeg, &session, 1, "160x120");
        w.queue(&session);

        let (url, server) = serve(vec![
            (200, r#"{"games":[{"id":3,"name":"Minecraft Launcher"}]}"#),
            (201, ACCEPTED),
        ]);
        w.send(&session, &url).await;
        let seen = server.join().unwrap();

        assert_eq!(seen.len(), 2, "the library's games were asked for, then the upload");
        let body = &seen[1];
        assert_eq!(field(body, "steam_appid"), None);
        assert_eq!(field(body, "game"), Some("Minecraft Launcher"));
        assert_eq!(sent_as(body).as_deref(), Some("Minecraft Launcher 2026-12-19 20-15-33.mp4"));
        assert_eq!(w.row(&session).state, FileState::Done);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_deleted_before_it_was_sent_fails_without_retrying() {
        let w = world(AfterUpload::Keep, None);
        let session = write_session(&w.recordings(), "clip_730_20261219_201533", "bg", 1);
        w.queue(&session);
        std::fs::remove_dir_all(session.parent().unwrap().parent().unwrap()).unwrap();
        w.send(&session, "http://127.0.0.1:9").await;
        let row = w.row(&session);
        assert_eq!(row.state, FileState::Failed);
        assert_eq!(row.reason.as_deref(), Some("The recording is no longer on disk."));
    }

    /// The store not answering is worth one wait, at login say. It is not
    /// worth a clip never going up: after that it goes, named by its id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_game_steam_cannot_name_waits_once_then_goes_by_its_id() {
        let Ok(_) = locate(None) else { return eprintln!("no ffmpeg here; skipping") };
        let w = world(AfterUpload::Keep, None);
        let session = w.recordings().join("clip_1172470_20261219_201533").join("video").join("bg");
        record(&locate(None).unwrap(), &session, 1, "160x120");
        w.queue(&session);

        w.send(&session, "http://127.0.0.1:9").await;
        let row = w.row(&session);
        assert_eq!(row.state, FileState::Queued);
        assert!(row.reason.unwrap().starts_with("Could not ask Steam what app 1172470 is called"));
        assert_eq!(w.staged_left(), 0, "nothing was made while it waited");

        // Due now, its wait counted, as the backoff would leave it.
        w.ledger.reschedule(row.id, "waiting", 0).unwrap();
        let (url, server) = serve(vec![(201, ACCEPTED)]);
        w.send(&session, &url).await;
        let seen = server.join().unwrap();
        assert_eq!(w.row(&session).state, FileState::Done);
        assert_eq!(field(&seen[0], "steam_appid"), Some("1172470"));
        assert_eq!(sent_as(&seen[0]).as_deref(), Some("Steam app 1172470 2026-12-19 20-15-33.mp4"));
    }
}
