//! Turning a Steam recording into one MP4 that Fireshare will take.
//!
//! Each stream is put back together first: its init segment, then every chunk
//! in order, written end to end into one file. That is a valid fragmented MP4
//! of one stream, because that is all DASH ever was. ffmpeg then puts the
//! streams side by side in one file, copying rather than re-encoding, so it is
//! lossless and takes seconds, and moves the index to the front so the video
//! starts playing in a browser before it has all arrived.
//!
//! Nothing here touches Steam's folder. Everything is written into a folder of
//! its own under the system's temp directory, which is removed when the upload
//! is done with it, whatever became of the upload. See `Staged`.
//!
//! ffmpeg is not bundled. It is found where it is usually installed, or where
//! somebody has said it is, and when it is not found the upload says so in a
//! way that says what to do.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Why an upload is waiting: ffmpeg could not be found. A prefix, so the rows
/// it marks can be found again and sent once it has been set in Settings.
/// Holds no `%` or `_`, which the ledger's LIKE would read as wildcards.
pub const FFMPEG_MISSING: &str = "Firesync could not find ffmpeg";

/// Where staged recordings go, under the system's temp directory.
const STAGING: &str = "firesync-steam";

/// How much of ffmpeg's complaint is kept for the reason shown. Its last lines
/// say what went wrong; everything before them is what it was doing at the time.
const STDERR_KEPT: usize = 600;

/// ffmpeg's file name on this platform.
fn exe_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

/// What to say when ffmpeg cannot be found, and how to fix it.
pub fn missing_reason(configured: Option<&str>) -> String {
    match configured.map(str::trim).filter(|c| !c.is_empty()) {
        Some(path) => format!(
            "{FFMPEG_MISSING} at {path}, where Settings says it is. Point Settings at ffmpeg.exe, \
             or clear it to look on PATH."
        ),
        None => format!(
            "{FFMPEG_MISSING}, which turns Steam recordings into MP4s. Install it (winget install \
             Gyan.FFmpeg), or say where it is in Settings."
        ),
    }
}

/// Where ffmpeg is: the path set in Settings when there is one, and otherwise
/// the first found on PATH or where winget puts it.
///
/// winget's links folder is looked in by name because PATH is read once, when
/// Firesync starts — at login, usually. Somebody who installs ffmpeg after
/// that would otherwise be told it is missing until they next sign in.
pub fn locate(configured: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = configured.map(str::trim).filter(|c| !c.is_empty()) {
        let path = PathBuf::from(path.trim_matches('"'));
        // A folder is taken to mean the ffmpeg inside it, since that is what
        // somebody who unzipped a build and pointed at `bin` meant.
        let path = if path.is_dir() { path.join(exe_name()) } else { path };
        return if path.is_file() { Ok(path) } else { Err(missing_reason(configured)) };
    }

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut places: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            places.push(PathBuf::from(local).join("Microsoft").join("WinGet").join("Links"));
        }
        places.push(PathBuf::from(r"C:\ffmpeg\bin"));
    }
    places
        .into_iter()
        .map(|dir| dir.join(exe_name()))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| missing_reason(None))
}

/// ffmpeg with no console window. Without this, every recording uploaded
/// while a game has the screen would flash a terminal over it.
fn command(ffmpeg: &Path) -> tokio::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = tokio::process::Command::new(ffmpeg);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// The first line of `ffmpeg -version`, for Settings to show which one was
/// found. None when it will not run, which is as good as not being there.
pub async fn version(ffmpeg: &Path) -> Option<String> {
    let run = command(ffmpeg)
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(10), run).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).lines().next().map(|l| l.trim().to_string())
}

/// What went wrong turning a recording into an MP4, split by what to do about
/// it, as `UploadError` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemuxError {
    /// ffmpeg is not where it was looked for. Nothing about the recording is
    /// wrong, and setting the path in Settings sends it.
    Missing(String),
    /// The recording itself cannot be made into a video: no streams, or ffmpeg
    /// refused what was put together. Another try would only refuse again.
    Broken(String),
    /// Something on this machine got in the way: a full disk, the temp folder,
    /// a file held open for a moment. Worth trying again.
    Local(String),
}

impl std::fmt::Display for RemuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemuxError::Missing(m) | RemuxError::Broken(m) | RemuxError::Local(m) => f.write_str(m),
        }
    }
}

/// A recording made into an MP4, in a folder of its own that goes when this
/// does.
///
/// Removal on drop rather than a cleanup call at the end, because an upload
/// can end in a dozen places — and one of them is somebody pressing Stop,
/// which drops the whole upload where it stands and runs nothing after it.
#[derive(Debug)]
pub struct Staged {
    dir: PathBuf,
    pub file: PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Could not remove {}: {e}", self.dir.display());
            }
        }
    }
}

/// Where recordings are staged: the system's temp folder, so whatever is left
/// by a crash is the kind of thing a disk cleanup clears too.
pub fn staging_root() -> PathBuf {
    std::env::temp_dir().join(STAGING)
}

/// Remove whatever a previous run left in the staging folder. Run once at
/// launch, before anything is staged: nothing in there can be in use yet, and
/// a few gigabytes of a recording from a crash should not sit there forever.
pub fn sweep(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries.flatten().filter(|e| std::fs::remove_dir_all(e.path()).is_ok()).count()
}

/// Copy files end to end into `out`, a megabyte at a time.
///
/// Async, rather than `std::io::copy` on a blocking thread, so a Stop that
/// drops the upload stops the copy too instead of leaving it writing into a
/// folder being removed.
async fn join(files: &[PathBuf], out: &Path) -> Result<(), RemuxError> {
    let mut writer = tokio::fs::File::create(out)
        .await
        .map_err(|e| RemuxError::Local(format!("Could not write {}: {e}", out.display())))?;
    let mut buffer = vec![0u8; 1 << 20];
    for file in files {
        // A chunk that has gone is the recording changing under us, which is
        // worth another look; one that is there and unreadable is the same.
        let mut reader = tokio::fs::File::open(file)
            .await
            .map_err(|e| RemuxError::Local(format!("Could not read {}: {e}", file.display())))?;
        loop {
            let n = reader
                .read(&mut buffer)
                .await
                .map_err(|e| RemuxError::Local(format!("Could not read {}: {e}", file.display())))?;
            if n == 0 {
                break;
            }
            writer
                .write_all(&buffer[..n])
                .await
                .map_err(|e| RemuxError::Local(format!("Could not write {}: {e}", out.display())))?;
        }
    }
    writer.flush().await.map_err(|e| RemuxError::Local(format!("Could not write {}: {e}", out.display())))
}

/// The end of what ffmpeg said, which is where it says what went wrong.
fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let start = text.char_indices().rev().nth(STDERR_KEPT).map_or(0, |(i, _)| i);
    text[start..].trim().to_string()
}

/// The arguments that mux `inputs` into `out`, copying every stream.
///
/// `-fflags +bitexact` leaves ffmpeg's version out of the file. Without it the
/// same recording made into an MP4 by two versions of ffmpeg is two different
/// files, and a chunked upload interrupted by an ffmpeg update would resume
/// with the bytes of one onto the parts of the other.
pub fn mux_args(inputs: &[PathBuf], out: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> =
        ["-hide_banner", "-loglevel", "error", "-nostdin", "-y"].iter().map(Into::into).collect();
    for input in inputs {
        args.push("-i".into());
        args.push(input.into());
    }
    for i in 0..inputs.len() {
        args.push("-map".into());
        args.push(i.to_string().into());
    }
    for arg in ["-c", "copy", "-movflags", "+faststart", "-fflags", "+bitexact"] {
        args.push(arg.into());
    }
    args.push(out.into());
    args
}

/// Make one session into one MP4 named `name`, staged under `root`.
pub async fn remux(ffmpeg: &Path, session: &Path, root: &Path, name: &str) -> Result<Staged, RemuxError> {
    let streams = super::streams(session)
        .map_err(|e| RemuxError::Local(format!("Could not read the recording: {e}")))?;
    let streams: Vec<super::Stream> = streams.into_iter().filter(|s| !s.chunks.is_empty()).collect();
    if streams.is_empty() {
        return Err(RemuxError::Broken("The recording has no streams to put back together.".into()));
    }

    let dir = root.join(uuid::Uuid::new_v4().simple().to_string());
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| RemuxError::Local(format!("Could not make {}: {e}", dir.display())))?;
    // From here on, whatever happens, the folder goes with this.
    let staged = Staged { file: dir.join(name), dir };

    let mut inputs = Vec::with_capacity(streams.len());
    for stream in &streams {
        let joined = staged.dir.join(format!("stream{}.mp4", stream.index));
        let mut files = Vec::with_capacity(stream.chunks.len() + 1);
        files.push(stream.init.clone());
        files.extend(stream.chunks.iter().cloned());
        join(&files, &joined).await?;
        inputs.push(joined);
    }

    let output = command(ffmpeg)
        .args(mux_args(&inputs, &staged.file))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        // A Stop drops this future mid-mux, and the ffmpeg it started must not
        // carry on writing into a folder that is being removed.
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => RemuxError::Missing(missing_reason(None)),
            _ => RemuxError::Local(format!("Could not run ffmpeg: {e}")),
        })?;

    // The joined streams are only ffmpeg's input. Gone now, so a large clip
    // takes its own size in temp space while it uploads rather than twice it.
    for input in &inputs {
        let _ = tokio::fs::remove_file(input).await;
    }

    if !output.status.success() {
        let said = tail(&output.stderr);
        return Err(RemuxError::Broken(if said.is_empty() {
            format!("ffmpeg could not make an MP4 of this recording ({}).", output.status)
        } else {
            format!("ffmpeg could not make an MP4 of this recording: {said}")
        }));
    }
    match tokio::fs::metadata(&staged.file).await {
        Ok(meta) if meta.len() > 0 => Ok(staged),
        _ => Err(RemuxError::Broken("ffmpeg finished without writing anything.".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steam::tests::{clips, write_session};

    #[test]
    fn a_path_set_in_settings_is_used_and_a_folder_means_the_ffmpeg_in_it() {
        let c = clips();
        let bin = c.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(exe_name());
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(locate(Some(exe.to_str().unwrap())).unwrap(), exe);
        assert_eq!(locate(Some(bin.to_str().unwrap())).unwrap(), exe);
        assert_eq!(locate(Some(&format!("\"{}\"", exe.display()))).unwrap(), exe, "pasted with quotes");
    }

    /// A path that is set and wrong must say so, rather than quietly use some
    /// other ffmpeg from PATH that is not the one somebody chose.
    #[test]
    fn a_path_set_in_settings_that_is_wrong_says_so_and_how_to_fix_it() {
        let wrong = locate(Some("/nowhere/ffmpeg.exe")).unwrap_err();
        assert!(wrong.starts_with(FFMPEG_MISSING));
        assert!(wrong.contains("/nowhere/ffmpeg.exe"));
        assert!(missing_reason(None).contains("winget install Gyan.FFmpeg"));
        assert!(missing_reason(Some("  ")).contains("winget"), "blank is no path at all");
    }

    #[test]
    fn the_reason_can_be_found_again_by_the_ledger() {
        assert!(!FFMPEG_MISSING.contains(['%', '_']));
    }

    #[test]
    fn every_stream_is_mapped_and_copied_with_the_index_at_the_front() {
        let args: Vec<String> = mux_args(&[PathBuf::from("a.mp4"), PathBuf::from("b.mp4")], Path::new("out.mp4"))
            .into_iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-i a.mp4 -i b.mp4 -map 0 -map 1 -c copy -movflags +faststart"));
        assert!(joined.contains("-fflags +bitexact"));
        assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_stream_is_its_init_segment_then_its_chunks_in_order() {
        let c = clips();
        let session = write_session(&c.0, "clip_730_20261219_201533", "bg", 3);
        let out = c.0.join("joined.mp4");
        let stream = &crate::steam::streams(&session).unwrap()[0];
        let mut files = vec![stream.init.clone()];
        files.extend(stream.chunks.iter().cloned());
        join(&files, &out).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "init-stream0.m4schunk-stream0-00001.m4schunk-stream0-00002.m4schunk-stream0-00003.m4s"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_with_no_streams_is_broken_and_leaves_nothing_behind() {
        let c = clips();
        let session = c.0.join("clip_730_20261219_201533").join("video").join("s");
        std::fs::create_dir_all(&session).unwrap();
        let root = c.0.join("staging");
        let err = remux(Path::new("ffmpeg"), &session, &root, "x.mp4").await.unwrap_err();
        assert!(matches!(err, RemuxError::Broken(_)), "{err:?}");
        assert_eq!(std::fs::read_dir(&root).map(|d| d.count()).unwrap_or(0), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_ffmpeg_that_is_not_there_is_missing_not_broken() {
        let c = clips();
        let session = write_session(&c.0, "clip_730_20261219_201533", "bg", 1);
        let root = c.0.join("staging");
        let err = remux(&c.0.join("no-such-ffmpeg"), &session, &root, "x.mp4").await.unwrap_err();
        assert!(matches!(err, RemuxError::Missing(ref m) if m.starts_with(FFMPEG_MISSING)), "{err:?}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "the staging folder went with it");
    }

    /// What ffmpeg says when given segments that are not video at all must
    /// reach the person, and must not be retried.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_ffmpeg_refuses_is_broken_in_its_own_words() {
        let Ok(ffmpeg) = locate(None) else {
            eprintln!("ffmpeg is not on PATH here; skipping");
            return;
        };
        let c = clips();
        let session = write_session(&c.0, "clip_730_20261219_201533", "bg", 2);
        let err = remux(&ffmpeg, &session, &c.0.join("staging"), "x.mp4").await.unwrap_err();
        let RemuxError::Broken(message) = err else { panic!("{err:?}") };
        assert!(message.starts_with("ffmpeg could not make an MP4"), "{message}");
    }

    #[test]
    fn a_sweep_clears_what_a_crash_left() {
        let c = clips();
        std::fs::create_dir_all(c.0.join("a")).unwrap();
        std::fs::write(c.0.join("a").join("big.mp4"), b"x").unwrap();
        std::fs::create_dir_all(c.0.join("b")).unwrap();
        assert_eq!(sweep(&c.0), 2);
        assert_eq!(sweep(&c.0.join("not-there")), 0);
    }

    #[test]
    fn the_staged_folder_goes_when_it_is_dropped() {
        let c = clips();
        let dir = c.0.join("one");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clip.mp4"), b"x").unwrap();
        drop(Staged { file: dir.join("clip.mp4"), dir: dir.clone() });
        assert!(!dir.exists());
    }

    #[test]
    fn only_the_end_of_what_ffmpeg_said_is_kept() {
        let long = format!("{}\nInvalid data found when processing input", "noise ".repeat(500));
        let kept = tail(long.as_bytes());
        assert!(kept.chars().count() <= STDERR_KEPT + 1);
        assert!(kept.ends_with("Invalid data found when processing input"));
    }
}

/// A real recording, made the way Steam makes one, and made back into an MP4.
///
/// ffmpeg's own DASH muxer names its segments exactly as Steam does, which is
/// no coincidence, so it can stand in for Steam here. Skipped where there is
/// no ffmpeg to make the recording with.
#[cfg(test)]
mod end_to_end {
    use super::*;
    use crate::steam::tests::{clips, record};

    /// Streams and duration, from ffprobe beside ffmpeg.
    fn probe(ffmpeg: &Path, file: &Path) -> (Vec<String>, f64) {
        let beside = ffmpeg.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
        let ffprobe = if beside.is_file() { beside } else { PathBuf::from("ffprobe") };
        let out = std::process::Command::new(ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type:format=duration", "-of", "csv=p=0"])
            .arg(file)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let mut kinds = Vec::new();
        let mut duration = 0.0;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match line.parse::<f64>() {
                Ok(d) => duration = d,
                Err(_) => kinds.push(line.trim_end_matches(',').to_string()),
            }
        }
        kinds.sort();
        (kinds, duration)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_steam_recording_becomes_one_mp4_with_both_streams_and_its_full_length() {
        let Ok(ffmpeg) = locate(None) else {
            eprintln!("ffmpeg is not on PATH here; skipping");
            return;
        };
        let c = clips();
        let session = c.0.join("clip_730_20261219_201533").join("video").join("bg_730_20261219_201533");
        record(&ffmpeg, &session, 4, "320x240");
        let chunks = crate::steam::streams(&session).unwrap();
        assert_eq!(chunks.len(), 2, "video and audio, as Steam records");
        assert!(chunks.iter().all(|s| s.chunks.len() >= 3), "several chunks each");

        let root = c.0.join("staging");
        let staged = remux(&ffmpeg, &session, &root, "Counter-Strike 2 2026-12-19 20-15-33.mp4").await.unwrap();
        assert_eq!(staged.file.file_name().unwrap(), "Counter-Strike 2 2026-12-19 20-15-33.mp4");
        let (kinds, duration) = probe(&ffmpeg, &staged.file);
        assert_eq!(kinds, vec!["audio", "video"]);
        assert!((3.5..=4.6).contains(&duration), "{duration}s of a 4s recording");

        // The index at the front, so a browser can start playing at once.
        let bytes = std::fs::read(&staged.file).unwrap();
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap();
        let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap();
        assert!(moov < mdat, "faststart puts moov before mdat");

        let folder = staged.file.parent().unwrap().to_path_buf();
        let others: Vec<_> = std::fs::read_dir(&folder).unwrap().flatten().collect();
        assert_eq!(others.len(), 1, "the joined streams are gone once muxed");
        drop(staged);
        assert!(!folder.exists(), "and everything else once the upload is done with it");
        assert!(session.join("session.mpd").exists(), "Steam's own folder is never touched");
    }

    /// Made twice, the same recording must be the same bytes: the content
    /// hash is worked out once and kept, and a chunked upload resumes onto it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_recording_always_becomes_the_same_bytes() {
        let Ok(ffmpeg) = locate(None) else {
            eprintln!("ffmpeg is not on PATH here; skipping");
            return;
        };
        let c = clips();
        let session = c.0.join("clip_730_20261219_201533").join("video").join("bg");
        record(&ffmpeg, &session, 2, "160x120");
        let root = c.0.join("staging");
        let one = remux(&ffmpeg, &session, &root, "a.mp4").await.unwrap();
        let two = remux(&ffmpeg, &session, &root, "a.mp4").await.unwrap();
        assert_eq!(std::fs::read(&one.file).unwrap(), std::fs::read(&two.file).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_version_found_is_reported() {
        let Ok(ffmpeg) = locate(None) else {
            eprintln!("ffmpeg is not on PATH here; skipping");
            return;
        };
        assert!(version(&ffmpeg).await.is_some_and(|v| v.starts_with("ffmpeg version")));
        assert_eq!(version(Path::new("/nowhere/ffmpeg")).await, None);
    }
}
