//! What Steam knows about this machine: where it is installed, where it keeps
//! recordings, and what each game is called.
//!
//! Fireshare is sent a clip's app id and finds the game itself. The name is
//! for the title and the file name, which a person reads, so it should be the
//! one Steam shows them. In order, it comes from:
//!
//! 1. The `appmanifest_<id>.acf` Steam keeps for every installed game, in each
//!    of its libraries. No network, and right for anything played recently.
//! 2. `shortcuts.vdf`, for a non-Steam game added as a shortcut. Its clips are
//!    filed under a 64-bit game id that nothing outside this machine knows.
//! 3. Steam's store, for a game since uninstalled. Remembered once found, so it
//!    is asked once per game rather than once per clip.
//!
//! Every name is cleaned on the way out. Store names carry trademark signs
//! that make poor file names, and some arrive double-encoded — `â„¢` where
//! `™` was meant — which is worse than no sign at all.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// How long the store is given to answer. A title is not worth holding up an
/// upload for.
const STORE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the store's answers are remembered, in Firesync's data folder.
const CACHE_FILE: &str = "steam-names.json";

// ---------------------------------------------------------------------------
// Steam's install
// ---------------------------------------------------------------------------

/// Where Steam is installed, from what Steam itself wrote down, then the
/// places it installs to unasked. None on a machine without it.
pub fn steam_install() -> Option<PathBuf> {
    candidates().into_iter().find(|p| p.join("steamapps").is_dir() || p.join("userdata").is_dir())
}

#[cfg(windows)]
fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    // Steam records itself here on every launch, wherever it was put, so this
    // is right even for a Steam moved to another drive.
    if let Some(path) = registry_string(r"Software\Valve\Steam", "SteamPath") {
        out.push(PathBuf::from(path.replace('/', "\\")));
    }
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(base) = std::env::var(var) {
            out.push(PathBuf::from(base).join("Steam"));
        }
    }
    out
}

#[cfg(not(windows))]
fn candidates() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join(".steam").join("steam"),
        home.join(".local").join("share").join("Steam"),
        home.join("Library").join("Application Support").join("Steam"),
    ]
}

/// One string value under HKEY_CURRENT_USER.
#[cfg(windows)]
fn registry_string(key: &str, value: &str) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (key, value) = (wide(key), wide(value));
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: both names are NUL-terminated, and the buffer is as long as the
    // byte count says. RegGetValueW NUL-terminates what it writes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<core::ffi::c_void>()),
            Some(&mut bytes as *mut u32),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = (bytes as usize / 2).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..len]);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

// ---------------------------------------------------------------------------
// VDF, the text kind
// ---------------------------------------------------------------------------

/// The quoted strings in a text VDF file, in order, unescaped.
///
/// VDF is nested `"key" "value"` pairs and braces. Everything read from it here
/// is a pair whose key is unique enough to find by looking at what follows it,
/// so the braces can be ignored, and a tokenizer is all the parser needed.
pub fn vdf_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut s = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') => s.push('\n'),
                    Some('t') => s.push('\t'),
                    Some(other) => s.push(other),
                    None => break,
                },
                c => s.push(c),
            }
        }
        out.push(s);
    }
    out
}

/// The value after the first `key`, matched without regard to case.
fn vdf_value<'a>(strings: &'a [String], key: &str) -> Option<&'a str> {
    strings
        .windows(2)
        .find(|pair| pair[0].eq_ignore_ascii_case(key))
        .map(|pair| pair[1].as_str())
}

/// The app id and name in an `appmanifest_*.acf`.
pub fn parse_manifest(text: &str) -> Option<(u64, String)> {
    let strings = vdf_strings(text);
    let id = vdf_value(&strings, "appid")?.trim().parse().ok()?;
    let name = vdf_value(&strings, "name")?.trim();
    (!name.is_empty()).then(|| (id, name.to_string()))
}

/// Every Steam library on this machine: Steam's own folder, and each one
/// `libraryfolders.vdf` lists, which is where games on other drives are.
pub fn libraries(steam: &Path) -> Vec<PathBuf> {
    let mut out = vec![steam.to_path_buf()];
    if let Ok(text) = std::fs::read_to_string(steam.join("steamapps").join("libraryfolders.vdf")) {
        let strings = vdf_strings(&text);
        for pair in strings.windows(2) {
            if pair[0].eq_ignore_ascii_case("path") {
                let path = PathBuf::from(&pair[1]);
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// The name of every installed game, by app id.
pub fn installed_names(steam: &Path) -> HashMap<u64, String> {
    let mut out = HashMap::new();
    for library in libraries(steam) {
        let Ok(entries) = std::fs::read_dir(library.join("steamapps")) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !(name.starts_with("appmanifest_") && name.ends_with(".acf")) {
                continue;
            }
            // Lossy: a manifest is UTF-8, and one that is not should still
            // give its app id up.
            let Ok(bytes) = std::fs::read(entry.path()) else { continue };
            if let Some((id, game)) = parse_manifest(&String::from_utf8_lossy(&bytes)) {
                out.insert(id, game);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// shortcuts.vdf, the binary kind
// ---------------------------------------------------------------------------

/// Where `needle` next appears in `hay` from `from`, without regard to ASCII
/// case: Steam has written `AppName` and `appname` both, in different years.
fn find_ci(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

/// Each shortcut's id and name, from the bytes of a `shortcuts.vdf`.
///
/// Binary VDF marks each field with its type: 0x02 for a 32-bit number, 0x01
/// for a string, both followed by the key and a NUL. A shortcut's name is the
/// first `appname` after its `appid`, and before the next shortcut's.
pub fn parse_shortcuts(bytes: &[u8]) -> Vec<(u32, String)> {
    const APPID: &[u8] = b"\x02appid\x00";
    const APPNAME: &[u8] = b"\x01appname\x00";
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = find_ci(bytes, APPID, at) {
        let value = found + APPID.len();
        let Some(id) = bytes.get(value..value + 4) else { break };
        let id = u32::from_le_bytes([id[0], id[1], id[2], id[3]]);
        let next = find_ci(bytes, APPID, value + 4).unwrap_or(bytes.len());
        at = value + 4;
        let Some(name_at) = find_ci(&bytes[..next], APPNAME, at) else { continue };
        let start = name_at + APPNAME.len();
        let end = bytes[start..next].iter().position(|&b| b == 0).map_or(next, |n| start + n);
        let name = String::from_utf8_lossy(&bytes[start..end]).trim().to_string();
        if !name.is_empty() {
            out.push((id, name));
        }
    }
    out
}

/// A shortcut's clips are filed under this, not under its own id.
pub fn shortcut_game_id(short: u32) -> u64 {
    ((short as u64) << 32) | super::SHORTCUT_LOW_BITS
}

/// Every shortcut's name, by the game id its clips are filed under, from
/// every Steam account that has signed in on this machine.
pub fn shortcut_names(steam: &Path) -> HashMap<u64, String> {
    let mut out = HashMap::new();
    let Ok(users) = std::fs::read_dir(steam.join("userdata")) else {
        return out;
    };
    for user in users.flatten() {
        let Ok(bytes) = std::fs::read(user.path().join("config").join("shortcuts.vdf")) else {
            continue;
        };
        for (short, name) in parse_shortcuts(&bytes) {
            out.insert(shortcut_game_id(short), name);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Recording folders
// ---------------------------------------------------------------------------

/// Whether a folder holds at least one Steam clip.
fn holds_clips(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.file_type().is_ok_and(|t| t.is_dir())
                && e.file_name().to_str().and_then(super::Clip::parse).is_some()
        })
    })
}

/// Whether a string from Steam's settings is an absolute path: `E:\...` on
/// Windows, `/...` elsewhere.
fn looks_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with('/')
}

/// Every Steam clips folder on this machine that has clips in it, for the
/// add dialog to offer.
///
/// Steam records to `userdata\<account>\gamerecordings` until it is told
/// otherwise, and keeps the folder it was told in its settings files. Rather
/// than depend on the name of that setting, which Steam has changed before,
/// every absolute path in them is tried, and kept if it holds clips. A path
/// that holds none is not offered: a folder Steam could record to and has not
/// is not one anybody is looking for.
pub fn recording_folders(steam: &Path) -> Vec<PathBuf> {
    let mut tried: Vec<PathBuf> = Vec::new();
    if let Ok(users) = std::fs::read_dir(steam.join("userdata")) {
        for user in users.flatten() {
            tried.push(user.path().join("gamerecordings"));
            if let Ok(text) = std::fs::read_to_string(user.path().join("config").join("localconfig.vdf")) {
                tried.extend(vdf_strings(&text).into_iter().filter(|s| looks_absolute(s)).map(PathBuf::from));
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(steam.join("config").join("config.vdf")) {
        tried.extend(vdf_strings(&text).into_iter().filter(|s| looks_absolute(s)).map(PathBuf::from));
    }

    let mut out: Vec<PathBuf> = Vec::new();
    for path in tried {
        let clips = super::clips_dir(&path);
        if !clips.is_dir() || !holds_clips(&clips) {
            continue;
        }
        let clips = crate::watcher::canonical(&clips);
        if !out.contains(&clips) {
            out.push(clips);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// The character Windows-1252 decodes byte 0x80..=0x9F to. Five bytes are
/// undefined there, and decoders pass those through unchanged, which is why
/// they map to themselves.
const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}', '\u{178}',
];

/// The Windows-1252 byte for a character, when it has one.
fn cp1252_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if code < 0x80 || (0xA0..=0xFF).contains(&code) {
        return Some(code as u8);
    }
    CP1252_HIGH.iter().position(|&h| h == c).map(|i| 0x80 + i as u8)
}

/// Undo UTF-8 that was read as Windows-1252 somewhere on its way here.
///
/// Only tried where the telltale lead characters are, and only kept when the
/// bytes really do read back as UTF-8. A name that legitimately has an `â` in
/// it, like Château, makes bytes that are not UTF-8, so it is left alone.
fn undo_mojibake(name: &str) -> Option<String> {
    if !name.contains(['Ã', 'Â', 'â']) {
        return None;
    }
    let bytes: Option<Vec<u8>> = name.chars().map(cp1252_byte).collect();
    let fixed = String::from_utf8(bytes?).ok()?;
    (fixed != name).then_some(fixed)
}

/// A game's name as it should be read: double-encoding undone, the trademark,
/// registered and copyright signs taken out, and spacing tidied.
pub fn clean_name(name: &str) -> String {
    let name = undo_mojibake(name).unwrap_or_else(|| name.to_string());
    let kept: String = name.chars().filter(|c| !matches!(c, '™' | '®' | '©' | '℠')).collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the store said about an app id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(String),
    /// The store answered, and has no such app: a delisted game, or a test
    /// app. Asking again will not change that.
    Unknown,
    /// No answer worth acting on. Another try might do better.
    Unreachable(String),
}

/// The name in an `appdetails` answer, or what its absence means.
pub fn read_store_answer(app_id: u32, body: &str) -> Lookup {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return Lookup::Unreachable("Steam's store answered with something that is not JSON.".into());
    };
    let Some(entry) = parsed.get(app_id.to_string()) else {
        return Lookup::Unknown;
    };
    if entry.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Lookup::Unknown;
    }
    match entry.pointer("/data/name").and_then(|v| v.as_str()).map(clean_name) {
        Some(name) if !name.is_empty() => Lookup::Found(name),
        _ => Lookup::Unknown,
    }
}

/// Ask Steam's store for one app's name.
async fn ask_store(base: &str, app_id: u32) -> Lookup {
    let client = match reqwest::Client::builder()
        .timeout(STORE_TIMEOUT)
        .user_agent(concat!("Firesync/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(e) => return Lookup::Unreachable(format!("Could not start the HTTP client: {e}")),
    };
    let url = format!("{base}/api/appdetails?appids={app_id}&filters=basic");
    let response = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) => return Lookup::Unreachable(format!("Could not reach Steam's store: {e}")),
    };
    if !response.status().is_success() {
        return Lookup::Unreachable(format!("Steam's store answered {}.", response.status().as_u16()));
    }
    // As bytes and then UTF-8, rather than whatever the headers claim: a
    // wrong charset is how the double-encoded names got started.
    match response.bytes().await {
        Ok(bytes) => read_store_answer(app_id, &String::from_utf8_lossy(&bytes)),
        Err(e) => Lookup::Unreachable(format!("Steam's store stopped answering: {e}")),
    }
}

/// A game's name, wherever it was found, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Found(String),
    /// Nothing has a name for it, and nothing will.
    Unknown,
    /// The store could not be asked, and it is the only place left to ask.
    Unreachable(String),
}

/// Names for app ids: Steam's own files first, then the store, whose answers
/// are kept in Firesync's data folder.
pub struct Names {
    cache_path: Option<PathBuf>,
    cache: Mutex<Option<HashMap<u64, String>>>,
    steam: Where,
    store: String,
}

/// Where Steam's own files are read from.
#[derive(Debug, Clone)]
enum Where {
    /// Wherever `steam_install` finds it.
    Installed,
    /// A folder laid out like Steam's, for tests.
    #[cfg(test)]
    At(Option<PathBuf>),
}

impl Where {
    fn path(&self) -> Option<PathBuf> {
        match self {
            Where::Installed => steam_install(),
            #[cfg(test)]
            Where::At(path) => path.clone(),
        }
    }
}

/// The name Steam's own files have for an id, read afresh each time: they are
/// small, and a game installed a minute ago should be known.
fn local_name(steam: &Path, app_id: u64) -> Option<String> {
    if app_id > u32::MAX as u64 {
        shortcut_names(steam).remove(&app_id)
    } else {
        installed_names(steam).remove(&app_id)
    }
}

impl Names {
    pub fn new(app_data_dir: &Path) -> Names {
        Names {
            cache_path: Some(app_data_dir.join(CACHE_FILE)),
            cache: Mutex::new(None),
            steam: Where::Installed,
            store: "https://store.steampowered.com".into(),
        }
    }

    /// A copy that reads Steam at `steam`, or nowhere, asks the store at
    /// `store`, and remembers nothing between runs.
    #[cfg(test)]
    pub fn for_tests(steam: Option<PathBuf>, store: &str) -> Names {
        Names { cache_path: None, cache: Mutex::new(None), steam: Where::At(steam), store: store.into() }
    }

    /// The store's answers so far, read from disk the first time they are
    /// needed. Both reading and adding go through here, so adding the first
    /// answer of a run can never write over the ones from runs before.
    fn with_cache<T>(&self, f: impl FnOnce(&mut HashMap<u64, String>) -> T) -> T {
        let mut cache = self.cache.lock().expect("names mutex");
        let map = cache.get_or_insert_with(|| {
            self.cache_path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|raw| serde_json::from_str::<HashMap<String, String>>(&raw).ok())
                .map(|m| m.into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect())
                .unwrap_or_default()
        });
        f(map)
    }

    fn remembered(&self, app_id: u64) -> Option<String> {
        self.with_cache(|map| map.get(&app_id).cloned())
    }

    /// Kept through a temp file and a rename, as the settings are, so a crash
    /// cannot leave half a cache.
    fn remember(&self, app_id: u64, name: &str) {
        let body = self.with_cache(|map| {
            map.insert(app_id, name.to_string());
            let as_text: HashMap<String, &String> = map.iter().map(|(k, v)| (k.to_string(), v)).collect();
            serde_json::to_string_pretty(&as_text).ok()
        });
        let (Some(path), Some(body)) = (&self.cache_path, body) else { return };
        let staging = path.with_extension("json.tmp");
        if std::fs::write(&staging, body).and_then(|_| std::fs::rename(&staging, path)).is_err() {
            log::warn!("Could not save Steam game names to {}", path.display());
        }
    }

    /// The name of the game a clip was recorded in.
    pub async fn name_for(&self, clip: &super::Clip) -> Named {
        let app_id = clip.app_id;
        let steam = self.steam.clone();
        let local = tokio::task::spawn_blocking(move || local_name(&steam.path()?, app_id))
            .await
            .ok()
            .flatten();
        if let Some(name) = local.map(|n| clean_name(&n)).filter(|n| !n.is_empty()) {
            return Named::Found(name);
        }
        if let Some(name) = self.remembered(app_id) {
            return Named::Found(clean_name(&name));
        }
        // A shortcut's id means nothing to the store.
        let Some(steam_app) = clip.steam_app() else {
            return Named::Unknown;
        };
        match ask_store(&self.store, steam_app).await {
            Lookup::Found(name) => {
                self.remember(app_id, &name);
                Named::Found(name)
            }
            Lookup::Unknown => Named::Unknown,
            Lookup::Unreachable(why) => Named::Unreachable(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_gives_its_app_id_and_name() {
        let acf = r#""AppState"
{
	"appid"		"730"
	"universe"		"1"
	"name"		"Counter-Strike 2"
	"StateFlags"		"4"
	"installdir"		"Counter-Strike Global Offensive"
}"#;
        assert_eq!(parse_manifest(acf), Some((730, "Counter-Strike 2".into())));
    }

    #[test]
    fn quotes_and_backslashes_in_vdf_are_read_as_what_they_escape() {
        let text = r#""path"		"D:\\SteamLibrary"  "name" "The \"Quoted\" Game""#;
        assert_eq!(vdf_strings(text), vec!["path", "D:\\SteamLibrary", "name", "The \"Quoted\" Game"]);
    }

    #[test]
    fn every_library_steam_lists_is_looked_in() {
        let dir = std::env::temp_dir().join(format!("firesync-steamlib-{}", uuid::Uuid::new_v4()));
        let other = dir.join("other-drive");
        std::fs::create_dir_all(dir.join("steamapps")).unwrap();
        std::fs::create_dir_all(other.join("steamapps")).unwrap();
        let other_escaped = other.to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            dir.join("steamapps").join("libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{other_escaped}\"\n\t}}\n}}",
                dir.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("steamapps").join("appmanifest_570.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"570\"\n\t\"name\"\t\t\"Dota 2\"\n}",
        )
        .unwrap();
        std::fs::write(
            other.join("steamapps").join("appmanifest_1086940.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"1086940\"\n\t\"name\"\t\t\"Baldur's Gate 3\"\n}",
        )
        .unwrap();

        let names = installed_names(&dir);
        assert_eq!(names.get(&570).map(String::as_str), Some("Dota 2"));
        assert_eq!(names.get(&1086940).map(String::as_str), Some("Baldur's Gate 3"), "from the other drive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bytes Steam writes for two shortcuts, one with its name keyed
    /// `AppName` and one `appname`.
    fn shortcuts_vdf() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"\x00shortcuts\x00");
        for (index, id, key, name) in
            [(b"0", 3_456_789_012u32, &b"AppName"[..], "Minecraft Launcher"), (b"1", 42u32, &b"appname"[..], "Pokémon Showdown")]
        {
            b.push(0x00);
            b.extend_from_slice(index);
            b.push(0x00);
            b.extend_from_slice(b"\x02appid\x00");
            b.extend_from_slice(&id.to_le_bytes());
            b.push(0x01);
            b.extend_from_slice(key);
            b.push(0x00);
            b.extend_from_slice(name.as_bytes());
            b.push(0x00);
            b.extend_from_slice(b"\x01Exe\x00\"C:\\Games\\x.exe\"\x00");
            b.extend_from_slice(b"\x08");
        }
        b.extend_from_slice(b"\x08\x08");
        b
    }

    #[test]
    fn each_shortcut_is_read_with_its_own_name() {
        assert_eq!(
            parse_shortcuts(&shortcuts_vdf()),
            vec![(3_456_789_012, "Minecraft Launcher".into()), (42, "Pokémon Showdown".into())]
        );
    }

    /// A shortcut with no name must not take the next one's.
    #[test]
    fn a_shortcut_without_a_name_is_left_out_rather_than_given_another_s() {
        let mut b = Vec::new();
        b.extend_from_slice(b"\x02appid\x00");
        b.extend_from_slice(&7u32.to_le_bytes());
        b.extend_from_slice(b"\x02appid\x00");
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(b"\x01appname\x00Eight\x00");
        assert_eq!(parse_shortcuts(&b), vec![(8, "Eight".into())]);
    }

    #[test]
    fn a_shortcut_s_clips_are_filed_under_its_id_shifted_up() {
        assert_eq!(shortcut_game_id(1), (1u64 << 32) | 0x0200_0000);
        let clip = crate::steam::Clip::parse(&format!("clip_{}_20261219_201533", shortcut_game_id(42))).unwrap();
        assert_eq!(clip.shortcut_id(), Some(42));
    }

    #[test]
    fn names_lose_their_trademark_signs_and_double_encoding() {
        assert_eq!(clean_name("Battlefield™ 6"), "Battlefield 6");
        assert_eq!(clean_name("Battlefieldâ„¢ 6"), "Battlefield 6", "™ read as Windows-1252");
        assert_eq!(clean_name("PokÃ©mon Legends"), "Pokémon Legends");
        assert_eq!(clean_name("Tom Clancy’s Rainbow Six® Siege"), "Tom Clancy’s Rainbow Six Siege");
        assert_eq!(clean_name("  DOOM©   Eternal "), "DOOM Eternal");
    }

    /// An accented name that was never garbled must come through as it is.
    #[test]
    fn a_name_that_was_never_garbled_is_left_alone() {
        assert_eq!(clean_name("Château Défense"), "Château Défense");
        assert_eq!(clean_name("Âge"), "Âge");
    }

    #[test]
    fn the_store_s_answer_gives_a_clean_name_or_says_there_is_none() {
        assert_eq!(
            read_store_answer(2807960, r#"{"2807960":{"success":true,"data":{"name":"Battlefield™ 6"}}}"#),
            Lookup::Found("Battlefield 6".into())
        );
        assert_eq!(read_store_answer(1, r#"{"1":{"success":false}}"#), Lookup::Unknown);
        assert_eq!(read_store_answer(1, r#"{}"#), Lookup::Unknown);
        assert!(matches!(read_store_answer(1, "<html>"), Lookup::Unreachable(_)));
    }

    #[test]
    fn a_recording_folder_is_offered_only_when_it_holds_clips() {
        let steam = std::env::temp_dir().join(format!("firesync-steamrec-{}", uuid::Uuid::new_v4()));
        let user = steam.join("userdata").join("12345");
        let default_clips = user.join("gamerecordings").join("clips");
        std::fs::create_dir_all(default_clips.join("clip_730_20261219_201533")).unwrap();
        let custom = steam.join("SteamRecordings");
        std::fs::create_dir_all(custom.join("clips").join("clip_570_20261219_201533")).unwrap();
        let empty = steam.join("NothingHere");
        std::fs::create_dir_all(empty.join("clips")).unwrap();
        std::fs::create_dir_all(user.join("config")).unwrap();
        let escape = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            user.join("config").join("localconfig.vdf"),
            format!(
                "\"UserLocalConfigStore\"\n{{\n\t\"GameRecording\"\n\t{{\n\t\t\"BackgroundRecordPath\"\t\t\"{}\"\n\t\t\"Other\"\t\t\"{}\"\n\t}}\n}}",
                escape(&custom),
                escape(&empty)
            ),
        )
        .unwrap();

        let found = recording_folders(&steam);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&crate::watcher::canonical(&default_clips)));
        assert!(found.contains(&crate::watcher::canonical(&custom.join("clips"))));
        let _ = std::fs::remove_dir_all(&steam);
    }

    /// A one-shot server for the store's appdetails route.
    fn store(status: u16, body: &'static str) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = crate::queue::tests::read_request(&mut stream);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_game_steam_has_installed_is_named_without_asking_the_store() {
        let steam = std::env::temp_dir().join(format!("firesync-steamnames-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(steam.join("steamapps")).unwrap();
        std::fs::write(
            steam.join("steamapps").join("appmanifest_730.acf"),
            "\"AppState\"{\"appid\" \"730\" \"name\" \"Counter-Strike 2\"}",
        )
        .unwrap();
        // Nothing listens here: asking the store would be Unreachable.
        let names = Names::for_tests(Some(steam.clone()), "http://127.0.0.1:9");
        let clip = crate::steam::Clip::parse("clip_730_20261219_201533").unwrap();
        assert_eq!(names.name_for(&clip).await, Named::Found("Counter-Strike 2".into()));
        let _ = std::fs::remove_dir_all(&steam);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_game_since_uninstalled_is_asked_of_the_store_once() {
        let url = store(200, r#"{"1172470":{"success":true,"data":{"name":"Apex Legendsâ„¢"}}}"#);
        let names = Names::for_tests(None, &url);
        let clip = crate::steam::Clip::parse("clip_1172470_20261219_201533").unwrap();
        assert_eq!(names.name_for(&clip).await, Named::Found("Apex Legends".into()));
        // The one-shot server has gone; only the remembered answer is left.
        assert_eq!(names.name_for(&clip).await, Named::Found("Apex Legends".into()));
    }

    /// The first name found in a run is added to the ones already kept, not
    /// written over them.
    #[tokio::test(flavor = "multi_thread")]
    async fn names_found_on_earlier_runs_are_kept_when_a_new_one_is_added() {
        let dir = std::env::temp_dir().join(format!("firesync-namecache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CACHE_FILE), r#"{"570":"Dota 2"}"#).unwrap();
        let url = store(200, r#"{"1172470":{"success":true,"data":{"name":"Apex Legends"}}}"#);
        let names = Names { store: url, steam: Where::At(None), ..Names::new(&dir) };
        names.remember(1172470, "Apex Legends");

        let kept: HashMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(dir.join(CACHE_FILE)).unwrap()).unwrap();
        assert_eq!(kept.get("570").map(String::as_str), Some("Dota 2"));
        assert_eq!(kept.get("1172470").map(String::as_str), Some("Apex Legends"));

        let again = Names { steam: Where::At(None), store: "http://127.0.0.1:9".into(), ..Names::new(&dir) };
        let clip = crate::steam::Clip::parse("clip_570_20261219_201533").unwrap();
        assert_eq!(again.name_for(&clip).await, Named::Found("Dota 2".into()), "read back on the next run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_that_cannot_be_reached_says_so_rather_than_inventing_a_name() {
        let names = Names::for_tests(None, "http://127.0.0.1:9");
        let clip = crate::steam::Clip::parse("clip_1172470_20261219_201533").unwrap();
        assert!(matches!(names.name_for(&clip).await, Named::Unreachable(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shortcut_is_never_asked_of_the_store() {
        let names = Names::for_tests(None, "http://127.0.0.1:9");
        let clip =
            crate::steam::Clip::parse(&format!("clip_{}_20261219_201533", shortcut_game_id(5))).unwrap();
        assert_eq!(names.name_for(&clip).await, Named::Unknown);
    }
}
