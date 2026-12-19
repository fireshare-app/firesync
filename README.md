# Firesync

**Firesync puts your game clips and screenshots into your own [Fireshare](https://github.com/fireshare-app/fireshare) library, by itself.**

Point it at the folder your recorder saves to. Then stop thinking about it. Record a clip, keep
playing, and by the time you tab out it is already on your server and ready to share — no dragging
files into a browser, no remembering which ones you have already done.

It sits in your system tray, starts with your computer, and stays out of the way.

![The Watched folders screen, showing three folders and several uploads in progress](docs/screenshots/folders.png)

## Why you might want it

- **You record a lot and share a little.** Clips pile up on disk and never make it anywhere. Firesync
  moves them the moment they are written.
- **You do not want to babysit it.** It knows what it has already sent, so nothing goes up twice, and
  a clip that fails at 3am is retried without you.
- **You want your clips on your own server.** Everything goes to your Fireshare instance. Firesync
  talks to nothing else except GitHub, and only to check for its own updates.
- **You are playing.** Notifications stay quiet while a game has the screen and arrive once you tab
  out, and uploads can slow down or wait for you too.

## Getting started

### 1. Install it

Download the installer for your system from the
[latest release](https://github.com/fireshare-app/firesync/releases/latest):

| System | File |
| --- | --- |
| Windows | `Firesync_<version>_x64-setup.exe` |
| Linux (Debian, Ubuntu, Mint) | `Firesync_<version>_amd64.deb` |
| Linux (Fedora, RHEL) | `Firesync-<version>-1.x86_64.rpm` |
| Linux (anything else) | `Firesync_<version>_amd64.AppImage` |

> **Windows will warn you the first time.** The installer is not code-signed — a certificate costs a
> few hundred a year — so SmartScreen shows a blue box. Click **More info**, then **Run anyway**.
> This is expected and will keep happening until enough people install it for Windows to trust it.

### 2. Create an upload token in Fireshare

In Fireshare, go to **Settings → Security → Upload Tokens** and create one. Copy it — it is shown
once and never again.

A token is not your password. It can only upload, it can be revoked on its own, and Firesync never
sees or stores your actual credentials.

### 3. Connect and add a folder

Open Firesync, paste your Fireshare address and the token, then hit **Add folder** and choose where
your recorder saves. That is the whole setup.

Each folder gets its own rules — which Fireshare folder things land in, which game they are tagged
with, what they are titled, which tags they get, which collection its videos join, a minimum and
maximum size, and whether it takes videos, images or both. Tags need a Fireshare recent enough to
offer them to upload tokens, and collections need Fireshare 1.10 and an account allowed to manage
them. Videos added to a collection that isn't public start private, so they stay out of your public
feeds.

If your recorder keeps a subfolder for each game — Segra and ShadowPlay both do — watch the folder
above them and turn on **Each subfolder is a game**. Every clip is tagged with the game named like
its subfolder, matched against your library, and a game you play for the first time needs nothing
added in Firesync. For a subfolder spelled differently from the game in Fireshare, pick the game
yourself in the folder's settings; until you do, its clips wait rather than being filed wrong.

If your recorder keeps every game's clips in one folder and puts the game in the file name instead,
turn on **Each file's name says its game** and say where in the name it is. `{game} - *` reads
`VALORANT - ace.mp4` as VALORANT, and `{game} ####-##-## *` reads
`Minecraft 2026-10-21 20-15-33.mp4` as Minecraft: `*` stands for anything and `#` for one digit. The
name is matched against your library the way a subfolder's is, and a file named some other way goes
up without a game.

If you record with **Steam Game Recording**, tick **Steam Game Recording clips** when you add the
folder. Firesync offers the folders Steam has recorded clips to on this machine, or you can choose
the recording folder you set in Steam (or the `clips` folder inside it). Steam keeps each clip as a
folder of video pieces that only Steam can play, so once a clip has gone a minute without changing,
Firesync puts it back together into one MP4 with ffmpeg, copying rather than re-encoding, uploads
it, and deletes the MP4. A clip recorded across a game restart goes up as two videos, `part1` and
`part2`. Each clip's Steam app id is sent to Fireshare, which finds the game on SteamGridDB and adds
it to your library if it is not there yet; that needs a SteamGridDB key in Fireshare's settings, and
a Fireshare that accepts `steam_appid` on upload tokens. The title is the game's name as Steam knows
it and when the clip was recorded. Firesync uses the ffmpeg on your PATH (`winget install
Gyan.FFmpeg`), or the one you point it at in Settings.

![The folder settings, showing the game, a title template with its preview, and tags](docs/screenshots/folder-rules.png)

> **Files already in the folder are left alone.** When you add a folder, whatever is in it is
> recorded as a starting point rather than uploaded — otherwise adding a folder with three years of
> clips would immediately start sending three years of clips. Any of them you *do* want are one
> button away, under the folder's upload icon.

## What you get

### Everything that happened, in one list

Every file Firesync has seen, what became of it, and why — and something to do about each one. Retry
a failure, try a waiting file now, stop an upload and finish it later, upload a skipped file anyway,
or copy a finished clip's link. Search by file name, or narrow it to one folder.

![The Activity screen, with search, a folder filter, and the actions for a failed upload open](docs/screenshots/activity.png)

### A tray panel for the things you actually need mid-game

Your last few uploads are in it, so a clip's link is one click away without opening the window.
Firesync can also put each new link on your clipboard by itself.

![The tray panel, showing upload progress, recent uploads with one link just copied, and quick actions](docs/screenshots/tray.png)

### Uploads that stay out of your game's way

Set a speed limit so uploads never take your whole connection, and choose what happens while a game
has the screen: carry on, slow down, or wait until you tab out. A big clip stops at a safe point and
carries on afterwards without sending anything twice. Telling that a game has the screen works on
Windows.

![The Transfers settings, with a speed limit and uploads set to wait while a game has the screen](docs/screenshots/playing.png)

### Settings that explain themselves

![The Settings screen, showing connection, notification and update options](docs/screenshots/settings.png)

## How it behaves

- **It waits for the recording to finish.** A file is only sent once it has stopped growing and the
  recorder has let go of it, so you never get a half-written clip on your server.
- **It never sends the same file twice.** It remembers every file it has handled. For anything it
  has *not* seen — a folder you add later, or a fresh install — it works out the file's identity
  locally and asks your library whether it already has it before uploading, so re-sending a folder
  you have already uploaded costs a question rather than a transfer.
- **It catches up.** Clips recorded while Firesync was closed, or while a folder's drive was
  disconnected, are uploaded the next time it sees the folder. Anything that lands while you have paused a folder
  waits for you to review instead.
- **It copes with network drives.** A folder on a NAS or a network share, where change
  notifications cannot be trusted, is checked every 15 seconds instead.
- **Big files go up in pieces.** A clip interrupted halfway resumes rather than starting over, and a
  server that restarts mid-upload does not cost you the whole file.
- **It retries what is worth retrying.** A server that is down or restarting is waited out. A file
  the server will never accept fails clearly and says why, instead of looping forever.
- **It can clean up after itself.** Optionally move a clip to the recycle bin once the server has
  confirmed it — off by default.
- **It updates itself.** New versions install when nothing is uploading, never mid-transfer. The
  **What's new** button in Settings shows what changed, including releases you skipped.

## If something goes wrong

**Settings → Troubleshooting → Copy diagnostics** gives you a report to paste into an
[issue](https://github.com/fireshare-app/firesync/issues/new): what Firesync is doing, how it is set
up, and its recent log. Your home folder and username are masked, and so is your server address
unless you choose to include it. The upload token is never included. The full log files, which are
not masked, are one button away in the same place.

## What you need

- A **Fireshare instance** you can reach, with upload tokens enabled.
- **Windows 10/11**, or a Linux desktop with GTK 3 and WebKitGTK.
- **ffmpeg**, only for Steam Game Recording clips.

Closing the window does not close Firesync, and costs nothing: the window is thrown away entirely,
and only the small background part that watches folders and uploads keeps running.

---

## Development

```bash
npm install
npm run tauri dev
```

Needs Node 20+ and a Rust toolchain ([rustup](https://rustup.rs)). On Linux you will also need the
[Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) — GTK 3, WebKitGTK and libxdo.

| Command | What it does |
| --- | --- |
| `npm run tauri dev` | Run the app against the Vite dev server |
| `npm run typecheck` | Type-check the frontend without emitting |
| `npm run build` | Build the frontend |
| `cd src-tauri && cargo test` | Run the Rust test suite |

### Layout

```
src-tauri/src/     the Rust core — owns all state, outlives the window
  api/             the Fireshare upload-token API
  queue/           the upload queue, its rules and its retry policy
  ledger/          every file ever seen, in SQLite
  steam/           Steam Game Recording: clip folders, game names, ffmpeg
  config.rs        settings and per-folder rules, on disk
  secrets.rs       the upload token, in the OS keychain
  commands.rs      what the webview may call
src/               React + TypeScript
  views/           screens
  lib/ipc.ts       typed wrappers over invoke()
```

The Rust core owns every piece of durable state: the ledger, the upload queue, the watcher and the
token. The webview renders that state and can be destroyed at any moment without interrupting a
transfer — which is why closing the window costs nothing and uploads carry on.

## Releasing

Pushing a tag is the whole process:

```bash
# Bump package.json, src-tauri/Cargo.toml and src-tauri/tauri.conf.json, then:
git commit -am "Release 1.0.1" && git tag v1.0.1 && git push --follow-tags
```

`.github/workflows/release.yml` builds Windows and Linux installers, signs them, writes
`latest.json`, and opens a **draft** release. Publishing that draft is what makes every installed
copy offer the update — so a release can be read before it becomes the thing everyone updates to.

**Write `RELEASE_NOTES.md` before tagging.** The workflow reads it into the release body, and
`tauri-action` writes that into `latest.json`, which is where the in-app update dialog and the
What's new panel get their text. A stale file ships silently and confidently describes the wrong
release.

**The signing key lives only in repo secrets**, as `TAURI_SIGNING_PRIVATE_KEY`. Losing it means no
existing install can ever update again, and the only remedy is asking everybody to reinstall by
hand. Keep a backup somewhere that is not the build machine.

## License

Firesync is free software under the [GNU General Public License v3.0](LICENSE) — the same license as
[Fireshare](https://github.com/fireshare-app/fireshare). Use it, read it, change it, pass it on. The
one condition is that a copy you distribute — modified or not — carries those same freedoms with it.

Copyright © 2026 Shane Israel.
