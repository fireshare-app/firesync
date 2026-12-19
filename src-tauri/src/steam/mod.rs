//! Steam Game Recording, as a folder Firesync can watch.
//!
//! Every other recorder Firesync knows writes a clip as one file. Steam does
//! not. A clip is a folder, and inside it the recording is kept the way Steam's
//! own player streams it: MPEG-DASH, one `init-stream<N>.m4s` per stream and a
//! `chunk-stream<N>-<n>.m4s` for every few seconds of it. Nothing but Steam
//! plays that, and Fireshare does not take it.
//!
//! ```text
//! <recording folder>\clips\
//!     clip_730_20261219_201533\           one clip: the game's app id, and when
//!         video\
//!             bg_730_20261219_201533\     one session of recording
//!                 session.mpd
//!                 init-stream0.m4s        video
//!                 init-stream1.m4s        audio
//!                 chunk-stream0-00001.m4s
//!                 chunk-stream1-00001.m4s
//!                 ...
//! ```
//!
//! So a Steam folder is watched differently from the others in three places,
//! and the same as them everywhere else:
//!
//! - What counts as one thing to upload is a *session* folder, not a file. A
//!   clip that crossed a game restart has two, and goes up as two videos,
//!   part1 and part2, because the two recordings need not share a resolution
//!   or even a codec.
//! - It is ready when nothing in it has changed for a while, rather than when
//!   one file has stopped growing. Steam writes a chunk every few seconds for as
//!   long as it records.
//! - Before it is sent, each stream is put back together (its init segment and
//!   then every chunk, in order) and the streams are muxed into one MP4 with
//!   ffmpeg, copying rather than re-encoding. That file is what is uploaded, and
//!   it is deleted afterwards however the upload went. See `remux`.
//!
//! A session folder has a ledger row like any file, keyed on its path, so it is
//! uploaded once, survives restarts, and sits in the backlog when it was there
//! before the folder was added. The game comes from the clip's name: its app id
//! goes to Fireshare, which finds the game on SteamGridDB, and its name, from
//! Steam itself, goes into the title. See `library`.

pub mod library;
pub mod remux;

use std::path::{Component, Path, PathBuf};

/// What the upload queue needs to send a Steam recording: where names come
/// from, and where recordings are made into MP4s.
pub struct Steam {
    pub names: library::Names,
    pub staging: PathBuf,
}

impl Steam {
    pub fn new(app_data_dir: &Path) -> Steam {
        Steam { names: library::Names::new(app_data_dir), staging: remux::staging_root() }
    }

    /// Steam read from `steam`, or nowhere; the store at `store`; recordings
    /// staged under `staging`.
    #[cfg(test)]
    pub fn for_tests(steam: Option<PathBuf>, store: &str, staging: PathBuf) -> Steam {
        Steam { names: library::Names::for_tests(steam, store), staging }
    }
}

use crate::config::WatchedFolder;
use crate::watcher::Found;

/// Steam's own name for the folder of saved clips, inside a recording folder.
pub const CLIPS: &str = "clips";

/// The folder inside a clip that holds its sessions.
const VIDEO: &str = "video";

/// Non-Steam games added to Steam as shortcuts have no app id of their own.
/// Steam files their clips under a 64-bit game id instead: the shortcut's
/// 32-bit id in the top half, and this in the bottom. See `Clip::steam_app`.
pub const SHORTCUT_LOW_BITS: u64 = 0x0200_0000;

/// One clip, from its folder's name: `clip_<appid>_<yyyyMMdd>_<HHmmss>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    /// The app id for a Steam game; the 64-bit game id for a shortcut.
    pub app_id: u64,
    /// When Steam says the clip was recorded, in local time, as it names it.
    pub recorded: chrono::NaiveDateTime,
}

impl Clip {
    /// Read a clip folder's name. None for anything else: Steam keeps other
    /// things beside its clips, and a folder somebody made by hand is not one.
    ///
    /// Anything after the time is allowed and ignored, so a suffix Steam adds
    /// to keep two clips from the same second apart does not hide either.
    pub fn parse(name: &str) -> Option<Clip> {
        let rest = name.strip_prefix("clip_")?;
        let mut parts = rest.split('_');
        let app_id: u64 = parts.next()?.parse().ok()?;
        let date = parts.next()?;
        let time = parts.next()?;
        if date.len() != 8 || time.len() != 6 {
            return None;
        }
        let number = |s: &str| -> Option<u32> {
            s.chars().all(|c| c.is_ascii_digit()).then(|| s.parse().ok()).flatten()
        };
        let day = chrono::NaiveDate::from_ymd_opt(
            number(&date[..4])? as i32,
            number(&date[4..6])?,
            number(&date[6..])?,
        )?;
        let recorded = day.and_hms_opt(number(&time[..2])?, number(&time[2..4])?, number(&time[4..])?)?;
        Some(Clip { app_id, recorded })
    }

    /// The Steam app id to send Fireshare, for a game Steam sells. None for a
    /// shortcut: its id is Steam's invention on this one machine, and asking
    /// SteamGridDB for it would only be told there is no such game, which
    /// fails the upload.
    pub fn steam_app(&self) -> Option<u32> {
        u32::try_from(self.app_id).ok().filter(|id| *id != 0)
    }

    /// Whether this is a non-Steam game added as a shortcut.
    pub fn is_shortcut(&self) -> bool {
        self.app_id > u32::MAX as u64 && self.app_id & 0xFFFF_FFFF == SHORTCUT_LOW_BITS
    }

    /// The shortcut's own 32-bit id, which is how `shortcuts.vdf` knows it.
    pub fn shortcut_id(&self) -> Option<u32> {
        self.is_shortcut().then_some((self.app_id >> 32) as u32)
    }

    /// When it was recorded, as this machine's clock reads it.
    pub fn recorded_local(&self) -> chrono::DateTime<chrono::Local> {
        use chrono::TimeZone;
        chrono::Local
            .from_local_datetime(&self.recorded)
            .earliest()
            // A time that never happened here, in the hour a clock springs
            // forward. Read as UTC rather than dropped: it is still the right
            // day, and the title only shows it.
            .unwrap_or_else(|| chrono::Local.from_utc_datetime(&self.recorded))
    }
}

/// The folder a Steam folder's clips are in. Somebody may choose the recording
/// folder Steam was pointed at, or the `clips` folder inside it; both mean the
/// same clips.
pub fn clips_dir(chosen: &Path) -> PathBuf {
    let inside = chosen.join(CLIPS);
    if inside.is_dir() {
        inside
    } else {
        chosen.to_path_buf()
    }
}

fn is(component: &Component<'_>, name: &str) -> bool {
    matches!(component, Component::Normal(n) if n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
}

/// The session folder a path is in, or is: what a change anywhere inside a
/// clip is about. None for anything that is not inside a session — the clip
/// folder itself, its thumbnail, or a folder that is not a clip at all.
///
/// Tried against the root as stored and as the filesystem resolves it, since
/// the watcher reports resolved paths, the same as `games::subfolder_of`.
pub fn session_of(root: &Path, path: &Path) -> Option<PathBuf> {
    let (base, relative) = match path.strip_prefix(root) {
        Ok(relative) => (root.to_path_buf(), relative),
        Err(_) => {
            let resolved = crate::watcher::canonical(root);
            let relative = path.strip_prefix(&resolved).ok()?;
            (resolved, relative)
        }
    };
    let mut parts: Vec<Component<'_>> = relative.components().collect();
    // A folder added before Steam saved its first clip had no clips folder to
    // be pointed at, so it is the recording folder, and the clips folder
    // appears inside it later. Its clips are still clips.
    let base = match parts.first() {
        Some(first) if is(first, CLIPS) => {
            let Component::Normal(name) = parts.remove(0) else { return None };
            base.join(name)
        }
        _ => base,
    };
    let [clip, video, session, ..] = parts.as_slice() else {
        return None;
    };
    let Component::Normal(clip_name) = clip else { return None };
    Clip::parse(clip_name.to_str()?)?;
    if !is(video, VIDEO) {
        return None;
    }
    let Component::Normal(session_name) = session else { return None };
    if session_name.to_str().is_some_and(|n| n.starts_with('.')) {
        return None;
    }
    Some(base.join(clip_name).join(VIDEO).join(session_name))
}

/// The clip a session folder belongs to.
pub fn clip_of(session: &Path) -> Option<(PathBuf, Clip)> {
    let clip_dir = session.parent()?.parent()?;
    let clip = Clip::parse(clip_dir.file_name()?.to_str()?)?;
    Some((clip_dir.to_path_buf(), clip))
}

/// A clip's sessions, oldest first. Steam names each after when it began, so
/// the order of their names is the order they were recorded in.
pub fn sessions_in(clip_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(clip_dir.join(VIDEO)) else {
        return Vec::new();
    };
    let mut sessions: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_str().is_some_and(|n| !n.starts_with('.')))
        .map(|e| e.path())
        .collect();
    sessions.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    sessions
}

/// Which part of its clip a session is, and of how many. None for a clip
/// recorded in one go, which is most of them and needs no part in its name.
pub fn part_of(session: &Path) -> Option<(usize, usize)> {
    let (clip_dir, _) = clip_of(session)?;
    let sessions = sessions_in(&clip_dir);
    if sessions.len() < 2 {
        return None;
    }
    let name = session.file_name()?;
    let index = sessions.iter().position(|s| s.file_name() == Some(name))?;
    Some((index + 1, sessions.len()))
}

/// What a session is called where a person reads it: its clip's folder, and
/// its part when the clip has more than one. Steam's name for the session
/// itself says nothing the clip's does not. None for a path not in a clip.
pub fn display_name(session: &Path) -> Option<String> {
    let (clip_dir, _) = clip_of(session)?;
    let clip = clip_dir.file_name()?.to_string_lossy().to_string();
    Some(format!("{clip}{}", part_suffix(part_of(session))))
}

/// What a session folder holds, in the terms the ledger keeps for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measure {
    /// Every file in it, added up.
    pub size: u64,
    /// The newest of their modification times, in Unix seconds.
    pub mtime: i64,
    pub files: usize,
}

fn unix_secs(time: std::io::Result<std::time::SystemTime>) -> i64 {
    time.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Add a session folder up. Its size and newest time stand in for a file's:
/// the settle loop waits for them to stop changing, and the ledger keys
/// "already seen" on them, so a session Steam adds to later is noticed as
/// changed rather than missed.
///
/// None when it is not there to measure.
pub fn measure(session: &Path) -> Option<Measure> {
    let entries = std::fs::read_dir(session).ok()?;
    let mut out = Measure { size: 0, mtime: 0, files: 0 };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        out.size += meta.len();
        out.mtime = out.mtime.max(unix_secs(meta.modified()));
        out.files += 1;
    }
    Some(out)
}

/// Every session in a Steam folder, as the scans see files. Each clip folder
/// that is not named like one is passed over, and so is anything that is not
/// a folder: the clips folder is Steam's, and it keeps other things there.
///
/// The clips folder is looked for afresh each time, for a folder added before
/// Steam had made one: see `session_of`.
pub fn scan(folder: &WatchedFolder) -> Vec<Found> {
    let root = crate::watcher::canonical(&clips_dir(&folder.path));
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if entry.file_name().to_str().and_then(Clip::parse).is_none() {
            continue;
        }
        for session in sessions_in(&entry.path()) {
            let Some(measured) = measure(&session) else { continue };
            // A session Steam has made and not yet written anything into is
            // not a recording yet. Its first chunk brings it back.
            if measured.files == 0 {
                continue;
            }
            let created = std::fs::metadata(&session).map(|m| unix_secs(m.created())).unwrap_or(0);
            out.push(Found {
                path: session.to_string_lossy().to_string(),
                size: measured.size as i64,
                mtime: measured.mtime,
                created,
            });
        }
    }
    out
}

/// One stream of a session, as Steam keeps it: the segment that describes it,
/// and its chunks in the order they play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub index: u32,
    pub init: PathBuf,
    pub chunks: Vec<PathBuf>,
}

/// `init-stream<N>.m4s` -> N.
fn init_index(name: &str) -> Option<u32> {
    name.strip_prefix("init-stream")?.strip_suffix(".m4s")?.parse().ok()
}

/// `chunk-stream<N>-<n>.m4s` -> (N, n).
fn chunk_index(name: &str) -> Option<(u32, u64)> {
    let rest = name.strip_prefix("chunk-stream")?.strip_suffix(".m4s")?;
    let (stream, n) = rest.split_once('-')?;
    Some((stream.parse().ok()?, n.parse().ok()?))
}

/// The streams in a session folder, each with its chunks in playing order.
///
/// By number rather than by name: Steam pads the chunk numbers, but nothing
/// promises it pads them wide enough, and `chunk-stream0-10000` sorted as text
/// comes before `chunk-stream0-9999`. A stream put back together in the wrong
/// order is a video that jumps about, and it would upload without complaint.
pub fn streams(session: &Path) -> std::io::Result<Vec<Stream>> {
    let mut inits: Vec<(u32, PathBuf)> = Vec::new();
    let mut chunks: Vec<(u32, u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(session)?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let lower = name.to_ascii_lowercase();
        if let Some(index) = init_index(&lower) {
            inits.push((index, entry.path()));
        } else if let Some((stream, n)) = chunk_index(&lower) {
            chunks.push((stream, n, entry.path()));
        }
    }
    inits.sort_by_key(|(index, _)| *index);
    chunks.sort_by_key(|(stream, n, _)| (*stream, *n));
    Ok(inits
        .into_iter()
        .map(|(index, init)| Stream {
            index,
            init,
            chunks: chunks.iter().filter(|(s, _, _)| *s == index).map(|(_, _, p)| p.clone()).collect(),
        })
        .collect())
}

/// The Steam counterpart of `rules::evaluate`: None to send the session,
/// `Some(reason)` to skip it, with the reason shown.
///
/// The extension and media checks have nothing to say about a folder, so what
/// is left is what a session can actually be wrong in: not being in a clip, not
/// holding a recording, and the folder's size limits, which apply to the
/// session's bytes as they would to a file's.
pub fn evaluate(folder: &WatchedFolder, session: &Path, size: u64) -> Option<String> {
    if clip_of(session).is_none() {
        return Some("Not inside a Steam clip folder".into());
    }
    match streams(session) {
        Ok(found) if found.iter().any(|s| !s.chunks.is_empty()) => {}
        Ok(_) => return Some("No recording in this folder".into()),
        Err(e) => return Some(format!("Could not read the recording: {e}")),
    }
    if let Some(min) = folder.min_size_bytes {
        if size < min {
            return Some(format!("Under {}", crate::queue::rules::human_size(min)));
        }
    }
    if let Some(max) = folder.max_size_bytes {
        if size > max {
            return Some(format!("Over {}", crate::queue::rules::human_size(max)));
        }
    }
    None
}

/// Characters Windows will not have in a file name, and Fireshare would only
/// have to replace.
fn unsafe_in_name(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
}

/// A name made fit to be a file's: unsafe characters dropped, runs of spaces
/// closed up, and no trailing dot or space, which Windows quietly strips and
/// so would leave two names for one file.
pub fn safe_file_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !unsafe_in_name(*c))
        .collect();
    let tidy = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    tidy.trim_end_matches(['.', ' ']).to_string()
}

/// What a game with no name to go by is called: the id Steam knows it by,
/// spelled out, so the file still says which game it was.
pub fn unnamed(clip: &Clip) -> String {
    if clip.is_shortcut() {
        format!("Non-Steam game {}", clip.shortcut_id().unwrap_or_default())
    } else {
        format!("Steam app {}", clip.app_id)
    }
}

/// `part2`, for the second of a clip's sessions; nothing for a clip in one.
fn part_suffix(part: Option<(usize, usize)>) -> String {
    part.map(|(n, _)| format!(" part{n}")).unwrap_or_default()
}

/// The name the uploaded MP4 has: the game, when the clip was recorded, and
/// its part. The same as the export script wrote, so a library that has both
/// reads as one series. Fireshare files the upload under this, and titles it
/// so when there is no title.
pub fn upload_name(game: Option<&str>, clip: &Clip, part: Option<(usize, usize)>) -> String {
    let game = game.map(safe_file_name).filter(|g| !g.is_empty()).unwrap_or_else(|| unnamed(clip));
    let stamp = clip.recorded.format("%Y-%m-%d %H-%M-%S");
    let name = safe_file_name(&format!("{game} {stamp}{}", part_suffix(part)));
    format!("{name}.mp4")
}

/// What a Steam folder titles a clip with when it has no template of its own.
/// A Steam clip's name is a number and a timestamp, so leaving the title to
/// Fireshare is never what anybody wants here.
pub const DEFAULT_TITLE: &str = "{game} {date} {time}";

/// A clip's title: the folder's template, or `DEFAULT_TITLE`, rendered the way
/// any other upload's is, with the clip's own time rather than a file's, and
/// its part after it.
pub fn title(
    template: Option<&str>,
    game: Option<&str>,
    folder: &Path,
    clip: &Clip,
    part: Option<(usize, usize)>,
) -> Option<String> {
    let template = template.filter(|t| !t.trim().is_empty()).unwrap_or(DEFAULT_TITLE);
    let fallback = unnamed(clip);
    let game = game.filter(|g| !g.trim().is_empty()).unwrap_or(&fallback);
    let stem = upload_name(Some(game), clip, part);
    let stem = stem.strip_suffix(".mp4").unwrap_or(&stem);
    // The clips folder is Steam's; the folder somebody chose is the one above.
    let shown = if folder.file_name().is_some_and(|n| n.eq_ignore_ascii_case(CLIPS)) {
        folder.parent().unwrap_or(folder)
    } else {
        folder
    };
    let rendered = crate::titles::render(
        template,
        &crate::titles::Facts {
            file_stem: stem,
            game: Some(game),
            folder: shown.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
            finished: clip.recorded_local(),
        },
    )?;
    // A template that already names the file has its part in it.
    if part.is_some() && !template.contains("{filename}") {
        Some(format!("{rendered}{}", part_suffix(part)))
    } else {
        Some(rendered)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{AfterUpload, MediaKind, WatchMode};

    pub(crate) fn steam_folder(path: &Path) -> WatchedFolder {
        WatchedFolder {
            id: "steam".into(),
            path: path.to_path_buf(),
            enabled: true,
            include_subfolders: true,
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
            watch_mode: WatchMode::Auto,
            steam_recordings: true,
        }
    }

    /// A clips folder in the temp directory, removed when dropped.
    pub(crate) struct Clips(pub PathBuf);

    impl Drop for Clips {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn clips() -> Clips {
        let dir = std::env::temp_dir().join(format!("firesync-steam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Clips(crate::watcher::canonical(&dir))
    }

    /// Write a session the way Steam lays one out, with made-up bytes: each
    /// file holds its own name, so a stream put back together can be read to
    /// see what order it went in.
    pub(crate) fn write_session(clips: &Path, clip: &str, session: &str, chunks: u32) -> PathBuf {
        let dir = clips.join(clip).join("video").join(session);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.mpd"), b"<MPD/>").unwrap();
        for stream in 0..2 {
            let init = format!("init-stream{stream}.m4s");
            std::fs::write(dir.join(&init), init.as_bytes()).unwrap();
            for n in 1..=chunks {
                let chunk = format!("chunk-stream{stream}-{n:05}.m4s");
                std::fs::write(dir.join(&chunk), chunk.as_bytes()).unwrap();
            }
        }
        dir
    }

    /// Record `seconds` of test pattern and tone as DASH into `session`.
    pub(crate) fn record(ffmpeg: &Path, session: &Path, seconds: u32, size: &str) {
        std::fs::create_dir_all(session).unwrap();
        let status = std::process::Command::new(ffmpeg)
            .current_dir(session)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate=30:duration={seconds}")])
            .args(["-f", "lavfi", "-i", &format!("sine=frequency=440:duration={seconds}")])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "30", "-c:a", "aac"])
            .args(["-f", "dash", "-seg_duration", "1", "-use_template", "1", "-use_timeline", "0"])
            .arg("session.mpd")
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg could not make the test recording");
    }

    #[test]
    fn a_clip_s_name_says_its_game_and_when_it_was_recorded() {
        let clip = Clip::parse("clip_730_20261219_201533").unwrap();
        assert_eq!(clip.app_id, 730);
        assert_eq!(clip.recorded.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-12-19 20:15:33");
        assert_eq!(clip.steam_app(), Some(730));
        assert!(!clip.is_shortcut());
    }

    #[test]
    fn anything_not_named_like_a_clip_is_not_one() {
        for name in [
            "clip_730_2026121_201533",
            "clip_730_20261219",
            "clip_abc_20261219_201533",
            "clip_730_20261332_201533",
            "clip_730_20261219_256100",
            "bg_730_20261219_201533",
            "clips",
            "",
        ] {
            assert_eq!(Clip::parse(name), None, "{name}");
        }
        assert!(Clip::parse("clip_730_20261219_201533_1").is_some(), "a suffix after the time");
    }

    /// A non-Steam game's clips are filed under (appid << 32) | 0x02000000,
    /// which no Steam app id can be. Sending it to SteamGridDB would only fail
    /// the upload.
    #[test]
    fn a_shortcut_s_clip_has_its_own_id_and_no_steam_app() {
        let short: u32 = 3_456_789_012;
        let game_id = ((short as u64) << 32) | SHORTCUT_LOW_BITS;
        let clip = Clip::parse(&format!("clip_{game_id}_20261219_201533")).unwrap();
        assert!(clip.is_shortcut());
        assert_eq!(clip.shortcut_id(), Some(short));
        assert_eq!(clip.steam_app(), None);
        assert_eq!(unnamed(&clip), format!("Non-Steam game {short}"));
    }

    #[test]
    fn a_change_anywhere_in_a_session_is_about_that_session() {
        let root = Path::new("/rec/clips");
        let session = PathBuf::from("/rec/clips/clip_730_20261219_201533/video/bg_730_20261219_201533");
        assert_eq!(session_of(root, &session.join("chunk-stream0-00001.m4s")), Some(session.clone()));
        assert_eq!(session_of(root, &session.join("session.mpd")), Some(session.clone()));
        assert_eq!(session_of(root, &session), Some(session.clone()), "the session folder itself");
        assert_eq!(
            session_of(root, Path::new("/rec/clips/clip_730_20261219_201533/VIDEO/s1/x.m4s")),
            Some(PathBuf::from("/rec/clips/clip_730_20261219_201533/video/s1")),
            "Windows does not regard case, and nor does this"
        );
    }

    /// Added before Steam had saved a clip, the folder is the recording
    /// folder. The clips folder Steam makes in it later is still watched,
    /// and Steam's background recording beside it is not.
    #[test]
    fn a_recording_folder_added_before_its_first_clip_still_finds_its_clips() {
        let root = Path::new("/rec");
        assert_eq!(
            session_of(root, Path::new("/rec/clips/clip_730_20261219_201533/video/s1/c.m4s")),
            Some(PathBuf::from("/rec/clips/clip_730_20261219_201533/video/s1"))
        );
        assert_eq!(session_of(root, Path::new("/rec/video/bg_730_20261219_201533/chunk.m4s")), None);

        let c = clips();
        write_session(&c.0.join("clips"), "clip_730_20261219_201533", "bg", 1);
        assert_eq!(scan(&steam_folder(&c.0)).len(), 1);
    }

    #[test]
    fn what_is_not_inside_a_session_is_about_nothing() {
        let root = Path::new("/rec/clips");
        for path in [
            "/rec/clips/clip_730_20261219_201533",
            "/rec/clips/clip_730_20261219_201533/thumbnail.jpg",
            "/rec/clips/clip_730_20261219_201533/video",
            "/rec/clips/clip_730_20261219_201533/timelines/x.json",
            "/rec/clips/not_a_clip/video/s1/x.m4s",
            "/rec/clips/clip_730_20261219_201533/video/.hidden/x.m4s",
            "/elsewhere/clip_730_20261219_201533/video/s1/x.m4s",
        ] {
            assert_eq!(session_of(root, Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn the_clips_folder_is_found_from_the_recording_folder_above_it() {
        let c = clips();
        std::fs::create_dir_all(c.0.join("clips")).unwrap();
        assert_eq!(clips_dir(&c.0), c.0.join("clips"));
        assert_eq!(clips_dir(&c.0.join("clips")), c.0.join("clips"), "or chosen itself");
    }

    #[test]
    fn a_clip_recorded_in_one_go_has_no_parts_and_one_in_two_has_two() {
        let c = clips();
        let only = write_session(&c.0, "clip_730_20261219_201533", "bg_730_20261219_201533", 1);
        assert_eq!(part_of(&only), None);

        let first = write_session(&c.0, "clip_570_20261219_210000", "bg_570_20261219_210000", 1);
        let second = write_session(&c.0, "clip_570_20261219_210000", "bg_570_20261219_211500", 1);
        assert_eq!(part_of(&first), Some((1, 2)));
        assert_eq!(part_of(&second), Some((2, 2)));

        assert_eq!(display_name(&only).as_deref(), Some("clip_730_20261219_201533"));
        assert_eq!(display_name(&second).as_deref(), Some("clip_570_20261219_210000 part2"));
        assert_eq!(display_name(Path::new("/clips/loose.mp4")), None);
    }

    #[test]
    fn a_scan_finds_each_session_with_its_bytes_added_up() {
        let c = clips();
        write_session(&c.0, "clip_730_20261219_201533", "bg_730_20261219_201533", 3);
        write_session(&c.0, "clip_570_20261219_210000", "bg_570_20261219_210000", 1);
        write_session(&c.0, "clip_570_20261219_210000", "bg_570_20261219_211500", 1);
        std::fs::create_dir_all(c.0.join("clip_1_20261219_000000").join("video").join("empty")).unwrap();
        std::fs::create_dir_all(c.0.join("not a clip").join("video").join("s")).unwrap();
        std::fs::write(c.0.join("loose.mp4"), b"x").unwrap();

        let mut found = scan(&steam_folder(&c.0));
        found.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(found.len(), 3, "three sessions; the empty one and the stray folders are not");
        let one = found.iter().find(|f| f.path.contains("bg_730")).unwrap();
        let expected: u64 = std::fs::read_dir(&one.path)
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert_eq!(one.size as u64, expected);
        assert!(one.mtime > 0);
    }

    /// Text order puts chunk 10000 before chunk 9999. The video would play
    /// its last few seconds in the middle.
    #[test]
    fn chunks_go_in_the_order_of_their_numbers_not_their_names() {
        let c = clips();
        let dir = c.0.join("s");
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "init-stream0.m4s",
            "init-stream1.m4s",
            "chunk-stream0-10000.m4s",
            "chunk-stream0-9999.m4s",
            "chunk-stream0-00002.m4s",
            "chunk-stream1-00001.m4s",
            "session.mpd",
            "thumbnail.jpg",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let found = streams(&dir).unwrap();
        assert_eq!(found.len(), 2);
        let names: Vec<String> = found[0]
            .chunks
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["chunk-stream0-00002.m4s", "chunk-stream0-9999.m4s", "chunk-stream0-10000.m4s"]);
        assert_eq!(found[1].index, 1);
        assert_eq!(found[1].chunks.len(), 1);
    }

    #[test]
    fn a_session_with_nothing_recorded_in_it_is_skipped_and_says_why() {
        let c = clips();
        let session = c.0.join("clip_730_20261219_201533").join("video").join("s");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("session.mpd"), b"<MPD/>").unwrap();
        let folder = steam_folder(&c.0);
        assert_eq!(evaluate(&folder, &session, 6).as_deref(), Some("No recording in this folder"));

        let good = write_session(&c.0, "clip_730_20261219_201533", "bg", 2);
        assert_eq!(evaluate(&folder, &good, 1 << 20), None);
    }

    #[test]
    fn a_steam_folder_s_size_limits_apply_to_the_session_s_bytes() {
        let c = clips();
        let session = write_session(&c.0, "clip_730_20261219_201533", "bg", 2);
        let mut folder = steam_folder(&c.0);
        folder.min_size_bytes = Some(5 << 20);
        assert_eq!(evaluate(&folder, &session, 1 << 20).as_deref(), Some("Under 5.0 MB"));
        folder.min_size_bytes = None;
        folder.max_size_bytes = Some(1 << 30);
        assert_eq!(evaluate(&folder, &session, 2 << 30).as_deref(), Some("Over 1.0 GB"));
    }

    #[test]
    fn the_upload_is_named_after_the_game_and_the_moment_with_its_part() {
        let clip = Clip::parse("clip_730_20261219_201533").unwrap();
        assert_eq!(upload_name(Some("Counter-Strike 2"), &clip, None), "Counter-Strike 2 2026-12-19 20-15-33.mp4");
        assert_eq!(
            upload_name(Some("Counter-Strike 2"), &clip, Some((2, 2))),
            "Counter-Strike 2 2026-12-19 20-15-33 part2.mp4"
        );
        assert_eq!(upload_name(None, &clip, None), "Steam app 730 2026-12-19 20-15-33.mp4");
        assert_eq!(
            upload_name(Some("S.T.A.L.K.E.R. 2: Heart of Chornobyl"), &clip, None),
            "S.T.A.L.K.E.R. 2 Heart of Chornobyl 2026-12-19 20-15-33.mp4",
            "a colon cannot be in a Windows file name"
        );
        assert_eq!(upload_name(Some(" ?? "), &clip, None), "Steam app 730 2026-12-19 20-15-33.mp4");
    }

    #[test]
    fn a_name_ends_without_the_dot_windows_would_drop() {
        assert_eq!(safe_file_name("Hello. "), "Hello");
        assert_eq!(safe_file_name("a  b\tc"), "a b c");
    }

    #[test]
    fn a_clip_is_titled_with_its_game_and_time_unless_the_folder_says_otherwise() {
        let clip = Clip::parse("clip_730_20261219_201533").unwrap();
        let folder = Path::new("/rec/SteamRecordings/clips");
        assert_eq!(
            title(None, Some("Counter-Strike 2"), folder, &clip, None).as_deref(),
            Some("Counter-Strike 2 2026-12-19 20:15")
        );
        assert_eq!(
            title(None, Some("Counter-Strike 2"), folder, &clip, Some((1, 2))).as_deref(),
            Some("Counter-Strike 2 2026-12-19 20:15 part1")
        );
        assert_eq!(
            title(Some("{game} — {folder}"), Some("Dota 2"), folder, &clip, None).as_deref(),
            Some("Dota 2 — SteamRecordings"),
            "the folder somebody chose, not Steam's clips folder inside it"
        );
        assert_eq!(
            title(Some("{filename}"), Some("Dota 2"), folder, &clip, Some((2, 2))).as_deref(),
            Some("Dota 2 2026-12-19 20-15-33 part2"),
            "the part once, from the file name"
        );
        assert_eq!(
            title(None, None, folder, &clip, None).as_deref(),
            Some("Steam app 730 2026-12-19 20:15"),
            "with no name, the id it was recorded under"
        );
    }
}
