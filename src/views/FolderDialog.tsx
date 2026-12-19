import { useEffect, useRef, useState } from 'react'
import { open } from '@tauri-apps/plugin-dialog'
import { Select } from '../components/Select'
import { TagPicker } from '../components/TagPicker'
import {
  api,
  asAppError,
  DEFAULT_FILE_NAME_PATTERN,
  folders as foldersApi,
  type AfterUpload,
  type FileNameGames,
  type FolderSummary,
  type MediaKind,
  type SubfolderGame,
  type SubfolderStatus,
  type TitlePreview,
  type WatchMode,
} from '../lib/ipc'
import { pickerStatus, useUploadOptions } from '../lib/useUploadOptions'

const MB = 1024 * 1024
const GB = 1024 * MB

/** Blank means "no limit", which is not the same as zero. */
function parseLimit(value: string, unit: number): number | null {
  const trimmed = value.trim()
  if (!trimmed) return null
  const n = Number(trimmed)
  return Number.isFinite(n) && n > 0 ? Math.round(n * unit) : null
}

function formatLimit(bytes: number | null | undefined, unit: number): string {
  if (!bytes) return ''
  const n = bytes / unit
  return Number.isInteger(n) ? String(n) : n.toFixed(1)
}

/** What a title template can say, in the order the chips offer them. */
const TOKENS = ['{game}', '{date}', '{time}', '{filename}', '{folder}']

/** The name a file would be titled by when there is no template: its stem. */
function stem(name: string) {
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(0, dot) : name
}

/** The two choices for a subfolder that are not a game. */
const MATCH_BY_NAME = 'auto'
const NO_GAME = 'none'
const GAME = 'game:'

/** What a subfolder's row shows selected: the choice made for it, or none. */
function choiceValue(s: SubfolderStatus) {
  if (s.how === 'chosen' && s.game) return GAME + s.game
  if (s.how === 'none') return NO_GAME
  return MATCH_BY_NAME
}

interface Props {
  /** Editing an existing folder, or undefined when adding one. */
  folder?: FolderSummary
  onClose: () => void
  onSaved: () => void
}

export function FolderDialog({ folder, onClose, onSaved }: Props) {
  const editing = Boolean(folder)

  // The lists this dialog offers are asked for again as it opens, and again as
  // each picker opens: somebody who has just added a game in Fireshare and
  // come here to choose it should find it, without reloading anything.
  const fresh = useUploadOptions()
  const { options, refresh } = fresh
  useEffect(() => {
    void refresh()
  }, [refresh])
  const listStatus = pickerStatus(fresh)

  const [path, setPath] = useState(folder?.path ?? '')
  // Fixed once added, like the path: its history in the ledger is of
  // recordings, not files.
  const [steam, setSteam] = useState(folder?.steam_recordings ?? false)
  const [steamFound, setSteamFound] = useState<string[]>([])
  const [ffmpegProblem, setFfmpegProblem] = useState<string | null>(null)
  const [subfolders, setSubfolders] = useState(folder?.include_subfolders ?? false)
  const [perGame, setPerGame] = useState(folder?.game_from_subfolder ?? false)
  const [perName, setPerName] = useState(
    Boolean(folder?.game_from_file_name) && !folder?.game_from_subfolder,
  )
  const [pattern, setPattern] = useState(folder?.file_name_pattern ?? DEFAULT_FILE_NAME_PATTERN)
  const [choices, setChoices] = useState<SubfolderGame[]>(folder?.subfolder_games ?? [])
  const [gameFolders, setGameFolders] = useState<SubfolderStatus[]>(
    folder?.game_from_subfolder ? folder.subfolders : [],
  )
  const [found, setFound] = useState<FileNameGames | null>(
    folder?.game_from_file_name && !folder.game_from_subfolder
      ? { names: folder.subfolders, unfit: [], unfitCount: 0, problem: null }
      : null,
  )
  const [video, setVideo] = useState(folder ? folder.media.includes('video') : true)
  const [images, setImages] = useState(folder?.media.includes('image') ?? false)
  const [dest, setDest] = useState(folder?.dest_folder ?? options?.default_folder ?? '')
  const [game, setGame] = useState(folder?.game ?? '')
  const [minMb, setMinMb] = useState(formatLimit(folder?.min_size_bytes, MB) || (editing ? '' : '5'))
  const [maxGb, setMaxGb] = useState(formatLimit(folder?.max_size_bytes, GB))
  const [after, setAfter] = useState<AfterUpload>(folder?.after_upload ?? 'keep')
  const [autoSort, setAutoSort] = useState(folder?.auto_sort_by_game ?? true)
  const [uploadExisting, setUploadExisting] = useState(false)
  const [template, setTemplate] = useState(folder?.title_template ?? '')
  const [preview, setPreview] = useState<TitlePreview | null>(null)
  const [tagIds, setTagIds] = useState<number[]>(folder?.tag_ids ?? [])
  const [collection, setCollection] = useState(folder?.collection ?? '')
  const [watchMode, setWatchMode] = useState<WatchMode>(folder?.watch_mode ?? 'auto')
  const [network, setNetwork] = useState(folder?.network ?? false)
  const titleRef = useRef<HTMLInputElement>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  // A new folder starts on the server's default. The list may arrive a moment
  // after the dialog does, so the default is filled in when it lands rather
  // than read once at the first render.
  const defaultFolder = options?.default_folder
  useEffect(() => {
    if (!folder && defaultFolder) setDest((current) => current || defaultFolder)
  }, [folder, defaultFolder])

  // Rendered by the core, the way an upload will be, so the two cannot
  // disagree. Settled typing only.
  useEffect(() => {
    // A Steam clip is titled from its clip's name, which the preview, made
    // from a folder's newest file, has no way to show.
    if (!template.trim() || steam) {
      setPreview(null)
      return
    }
    const t = setTimeout(() => {
      foldersApi
        .previewTitle(
          template,
          path,
          game.trim() || null,
          subfolders,
          perGame,
          choices,
          perName,
          pattern.trim() || null,
        )
        .then(setPreview)
        .catch(() => setPreview(null))
    }, 250)
    return () => clearTimeout(t)
  }, [template, path, game, subfolders, perGame, choices, perName, pattern, steam])

  // What each subfolder would send its clips as, from the core, which does
  // the same matching for uploads — so what this shows is what saving means.
  // Asked again as the path, the choices, or the library changes.
  const fetchedAt = fresh.fetchedAt
  useEffect(() => {
    if (!perGame || !path.trim()) {
      setGameFolders([])
      return
    }
    let live = true
    const t = setTimeout(() => {
      foldersApi
        .listSubfolders(path.trim(), choices)
        .then((list) => live && setGameFolders(list))
        .catch(() => live && setGameFolders([]))
    }, 200)
    return () => {
      live = false
      clearTimeout(t)
    }
  }, [perGame, path, choices, fetchedAt])

  // The same, for names read from the files' own names: what the pattern
  // finds in the folder, and what each name would send its clips as.
  useEffect(() => {
    if (!perName || !path.trim()) {
      setFound(null)
      return
    }
    let live = true
    const t = setTimeout(() => {
      foldersApi
        .listFileNameGames(path.trim(), subfolders, pattern.trim() || null, choices)
        .then((list) => live && setFound(list))
        .catch(() => live && setFound(null))
    }, 250)
    return () => {
      live = false
      clearTimeout(t)
    }
  }, [perName, path, subfolders, pattern, choices, fetchedAt])

  // Where Steam keeps its clips on this machine, to choose from rather than
  // browse for. Only asked while adding: a folder being edited has its path.
  useEffect(() => {
    if (!steam || editing) return
    let live = true
    foldersApi
      .detectSteamRecordings()
      .then((found) => {
        if (!live) return
        setSteamFound(found)
        setPath((current) => current || found[0] || '')
      })
      .catch(() => live && setSteamFound([]))
    return () => {
      live = false
    }
  }, [steam, editing])

  // Whether there is an ffmpeg to make the recordings into MP4s with, looked
  // for the way an upload will look, so the warning here is the one it gets.
  useEffect(() => {
    if (!steam) {
      setFfmpegProblem(null)
      return
    }
    let live = true
    api
      .getSettings()
      .then((s) => api.ffmpegStatus(s.ffmpeg_path))
      .then((status) => live && setFfmpegProblem(status.problem))
      .catch(() => live && setFfmpegProblem(null))
    return () => {
      live = false
    }
  }, [steam])

  /** One way of reading names at a time: a subfolder's, or a file's. */
  function readNamesFrom(from: 'subfolder' | 'file', on: boolean) {
    setPerGame(from === 'subfolder' && on)
    setPerName(from === 'file' && on)
  }

  // The rows of the games-by-name list, whichever kind of name it is.
  const byName = (perGame || perName) && !steam
  // Whether each clip brings its own game, by name or by Steam app.
  const perClipGame = byName || steam
  const nameRows = perGame ? gameFolders : (found?.names ?? [])
  const patternProblem = perName ? (found?.problem ?? null) : null
  /** Record what a subfolder's row was set to. "Match by name" is no record. */
  function choose(subfolder: string, value: string) {
    setChoices((prev) => {
      const rest = prev.filter((c) => c.subfolder.toLowerCase() !== subfolder.toLowerCase())
      if (value === MATCH_BY_NAME) return rest
      return [...rest, { subfolder, game: value === NO_GAME ? null : value.slice(GAME.length) }]
    })
  }

  /** Whether a game a folder names is still in the library, on a list fresh enough to say. */
  function inLibrary(name: string | null) {
    if (!name || !options || fresh.checking || fresh.error) return true
    return options.games.some((g) => g.name.toLowerCase() === name.toLowerCase())
  }

  // For a folder being added: whether "automatically" would mean scanning.
  useEffect(() => {
    if (folder || !path.trim()) return
    const t = setTimeout(() => {
      foldersApi
        .detectNetwork(path.trim())
        .then(setNetwork)
        .catch(() => setNetwork(false))
    }, 300)
    return () => clearTimeout(t)
  }, [folder, path])

  /** Put a token where the cursor is, not at the end. */
  function insertToken(token: string) {
    const input = titleRef.current
    const from = input?.selectionStart ?? template.length
    const to = input?.selectionEnd ?? template.length
    const before = template.slice(0, from)
    const after = template.slice(to)
    // A space either side, unless one is already there, so two tokens never
    // run together into something that reads as one.
    const pad = before && !before.endsWith(' ') ? ' ' : ''
    const padAfter = after && !after.startsWith(' ') ? ' ' : ''
    const next = before + pad + token + padAfter + after
    setTemplate(next)
    requestAnimationFrame(() => {
      const at = (before + pad + token).length
      input?.focus()
      input?.setSelectionRange(at, at)
    })
  }

  const watchHint =
    watchMode === 'scan'
      ? 'Firesync lists the folder every 15 seconds and compares it with what it has already seen.'
      : watchMode === 'events'
        ? 'Files are noticed the moment they appear.'
        : network
          ? 'This folder is on a network drive, where change events can’t be relied on, so Firesync lists it every 15 seconds instead. New clips show up within about 20 seconds.'
          : 'Files are noticed the moment they appear. A folder on a network drive would be checked every 15 seconds instead.'

  // Which folder list to offer depends on what this folder sends: the server
  // keeps videos and images in separate trees, so a name valid for one is not
  // necessarily valid for the other.
  const folderChoices = images && !video ? options?.folders.image : options?.folders.video
  const imagesUnavailable = images && (options?.folders.image.length ?? 0) === 0

  const ruleList = images && !video ? options?.folder_rules?.image : options?.folder_rules?.video
  const sortedInto = game
    ? ruleList?.find((r) => r.game?.toLowerCase() === game.toLowerCase())?.folder
    : undefined

  // A game renamed or deleted in Fireshare. Only said on a list this dialog
  // can trust — just fetched, not mid-check and not a failed refresh — because
  // a stale list would miss a game added since and warn about nothing.
  const gameGone = !byName && Boolean(game) && !inLibrary(game)

  // Collections hold videos only, and Fireshare lists them only to an account
  // that may add to them. A collection chosen here and missing from a list
  // this dialog can trust has been deleted, or the account lost the right.
  const collections = options?.collections
  const chosenCollection = collections?.find((c) => c.uuid === collection)
  const collectionGone =
    Boolean(collection) &&
    Boolean(collections) &&
    !chosenCollection &&
    !fresh.checking &&
    !fresh.error
  const startsPrivate = Boolean(chosenCollection?.access && chosenCollection.access !== 'public')

  async function browse() {
    setError(null)
    try {
      const picked = await open({ directory: true, multiple: false, title: 'Watch a folder' })
      if (typeof picked === 'string') setPath(picked)
    } catch (e) {
      setError(`${asAppError(e).message} You can paste the folder path instead.`)
    }
  }

  async function save(event: React.FormEvent) {
    event.preventDefault()
    setBusy(true)
    setError(null)

    const media: MediaKind[] = [
      ...(video ? (['video'] as MediaKind[]) : []),
      ...(images ? (['image'] as MediaKind[]) : []),
    ]
    const rules = {
      includeSubfolders: subfolders || perGame || steam,
      media: steam ? (['video'] as MediaKind[]) : media,
      destFolder: dest.trim() || null,
      game: steam ? null : game.trim() || null,
      minSizeBytes: parseLimit(minMb, MB),
      maxSizeBytes: parseLimit(maxGb, GB),
      afterUpload: after,
      autoSortByGame: autoSort,
      gameFromSubfolder: perGame && !steam,
      gameFromFileName: perName && !steam,
      fileNamePattern:
        pattern.trim() && pattern.trim() !== DEFAULT_FILE_NAME_PATTERN ? pattern.trim() : null,
      // Kept even when the mode is off, so turning it back on finds them.
      subfolderGames: choices,
      titleTemplate: template.trim() || null,
      tagIds,
      collection: collection || null,
      watchMode,
    }

    try {
      if (folder) {
        await foldersApi.update(folder.id, rules)
      } else {
        await foldersApi.add({ path: path.trim(), ...rules, uploadExisting, steamRecordings: steam })
      }
      onSaved()
      onClose()
    } catch (e) {
      setError(asAppError(e).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="modal" role="dialog" aria-modal="true" aria-label={editing ? 'Folder settings' : 'Add a watched folder'}>
      <form className="modal__box modal__box--narrow" onSubmit={save}>
        <header className="modal__head">
          <div>
            <h2 className="modal__title">{editing ? 'Folder settings' : 'Add a watched folder'}</h2>
            <p className="modal__sub">
              {editing
                ? 'Applies to files from now on. Anything already decided keeps its verdict.'
                : 'These settings apply to every file this folder sends.'}
            </p>
          </div>
        </header>

        <div className="modal__body">
          <div className="field">
            {editing ? (
              steam && <p className="field__fixed">Steam Game Recording</p>
            ) : (
              <label className="inline-check" htmlFor="fd-steam">
                <input
                  id="fd-steam"
                  type="checkbox"
                  checked={steam}
                  onChange={(e) => setSteam(e.target.checked)}
                />
                Steam Game Recording clips
              </label>
            )}
            {steam && !editing && (
              <span className="field__hint">
                Steam keeps each clip as a folder of video pieces only it can play. Firesync puts each
                one back together into an MP4 with ffmpeg, without re-encoding, and Fireshare finds
                its game from its Steam app. Choose Steam&rsquo;s recording folder, or the clips
                folder inside it.
              </span>
            )}
            {steam && ffmpegProblem && <span className="field__warn">{ffmpegProblem}</span>}
          </div>

          <div className="field">
            <label className="field__label" htmlFor="fd-path">
              Folder on this machine
            </label>
            {editing ? (
              <p className="field__fixed mono">{path}</p>
            ) : (
              <div className="addbar__row">
                <input
                  id="fd-path"
                  type="text"
                  className="addbar__input mono"
                  placeholder={steam ? 'E:\\SteamRecordings' : 'C:\\Users\\you\\Games\\clips'}
                  spellCheck={false}
                  autoFocus
                  value={path}
                  onChange={(e) => setPath(e.target.value)}
                />
                <button type="button" className="btn btn--ghost" onClick={browse}>
                  Browse…
                </button>
              </div>
            )}
            {steam && !editing && steamFound.length > 0 && (
              <div className="tokens">
                {steamFound.map((found) => (
                  <button
                    key={found}
                    type="button"
                    className={`token mono ${found === path ? 'token--on' : ''}`}
                    onClick={() => setPath(found)}
                  >
                    {found}
                  </button>
                ))}
              </div>
            )}
            {steam && !editing && steamFound.length === 0 && (
              <span className="field__hint">
                No clips found where Steam usually keeps them. Browse to the folder Steam records to,
                as set in Steam&rsquo;s Game Recording settings.
              </span>
            )}
            {editing && (
              <span className="field__hint">
                The path is the folder's identity — every file it has seen is recorded against it.
                Watching somewhere else means adding a folder.
              </span>
            )}
            {!steam && (
              <>
                <label className="inline-check" htmlFor="fd-sub">
                  <input
                    id="fd-sub"
                    type="checkbox"
                    checked={subfolders || perGame}
                    disabled={perGame}
                    onChange={(e) => setSubfolders(e.target.checked)}
                  />
                  Watch subfolders too
                </label>
                <label className="inline-check" htmlFor="fd-pergame">
                  <input
                    id="fd-pergame"
                    type="checkbox"
                    checked={perGame}
                    onChange={(e) => readNamesFrom('subfolder', e.target.checked)}
                  />
                  Each subfolder is a game
                </label>
                {perGame && (
                  <span className="field__hint">
                    For a recorder that keeps a folder per game, such as Segra or ShadowPlay. Each clip
                    is tagged with the game named like the folder it&rsquo;s in, and a game you play for
                    the first time needs nothing added here. Choose the game yourself for any folder
                    that&rsquo;s spelled differently, below.
                  </span>
                )}
                <label className="inline-check" htmlFor="fd-pername">
                  <input
                    id="fd-pername"
                    type="checkbox"
                    checked={perName}
                    onChange={(e) => readNamesFrom('file', e.target.checked)}
                  />
                  Each file&rsquo;s name says its game
                </label>
                {perName && (
                  <span className="field__hint">
                    For a recorder that keeps every game&rsquo;s clips together and names each one after
                    its game. Say where the game is in the name, below, and each clip is tagged with the
                    game it names.
                  </span>
                )}
              </>
            )}
          </div>

          {perName && !steam && (
            <div className="field">
              <label className="field__label" htmlFor="fd-pattern">
                File names look like
              </label>
              <input
                id="fd-pattern"
                type="text"
                className="mono"
                placeholder={DEFAULT_FILE_NAME_PATTERN}
                spellCheck={false}
                value={pattern}
                onChange={(e) => setPattern(e.target.value)}
              />
              {patternProblem ? (
                <span className="field__warn">{patternProblem}</span>
              ) : (
                <span className="field__hint">
                  Write <span className="mono">{'{game}'}</span> where the game&rsquo;s name is,{' '}
                  <span className="mono">*</span> for anything else and{' '}
                  <span className="mono">#</span> for one digit.{' '}
                  <span className="mono">{'{game} - *'}</span> reads &ldquo;VALORANT - ace.mp4&rdquo;
                  as VALORANT; <span className="mono">{'{game} ####-##-## *'}</span> reads
                  &ldquo;Minecraft 2026-10-21 20-15-33.mp4&rdquo; as Minecraft.
                </span>
              )}
            </div>
          )}

          <div className="field">
            <label className="field__label" htmlFor="fd-watch">
              Noticing new files
            </label>
            <Select
              id="fd-watch"
              value={watchMode}
              options={[
                { value: 'auto', label: 'Automatically', note: network ? 'every 15 s here' : undefined },
                { value: 'events', label: 'As soon as the folder changes' },
                { value: 'scan', label: 'Every 15 seconds' },
              ]}
              onChange={(v) => setWatchMode(v as WatchMode)}
            />
            <span className="field__hint">{watchHint}</span>
            {watchMode === 'events' && network && (
              <span className="field__warn">
                Change events over a network drive can miss files. Choose this only if your NAS is
                known to send them.
              </span>
            )}
          </div>

          <div className="row2">
            <div className="field">
              <label className="field__label" htmlFor="fd-dest">
                Fireshare folder
              </label>
              {autoSort && perClipGame ? (
                <p className="field__fixed">By game</p>
              ) : autoSort ? (
                <p className="field__fixed mono">
                  {sortedInto ?? options?.default_folder ?? 'uploads'}
                </p>
              ) : (
                <Select
                  id="fd-dest"
                  mono
                  value={dest}
                  placeholder={options?.default_folder ?? 'uploads'}
                  options={(folderChoices ?? []).map((f) => ({ value: f, label: f }))}
                  onChange={setDest}
                  customLabel="Use a folder that does not exist yet…"
                  onOpen={() => void refresh()}
                  status={listStatus}
                />
              )}
              <span className="field__hint">
                {autoSort && perClipGame
                  ? `Each clip goes to the folder Fireshare keeps for its game. One whose game has no folder of its own goes to ${dest.trim() || options?.default_folder || 'uploads'}.`
                  : autoSort
                    ? sortedInto
                      ? `Chosen by the game. Fireshare keeps ${game} here.`
                      : game
                        ? `${game} has no folder of its own yet, so uploads use the default.`
                        : 'Pick a game, or turn auto-sort off to choose a folder.'
                    : 'One level only — a slash becomes a dash on the server.'}
              </span>
            </div>

            <div className="field">
              <label className="field__label" htmlFor="fd-game">
                Game {!perClipGame && <span className="field__optional">(optional)</span>}
              </label>
              {steam ? (
                <>
                  <p className="field__fixed">From each clip&rsquo;s Steam app</p>
                  <span className="field__hint">
                    Fireshare looks the app up on SteamGridDB and adds the game if your library
                    doesn&rsquo;t have it yet. That needs a SteamGridDB key in Fireshare&rsquo;s
                    settings.
                  </span>
                </>
              ) : byName ? (
                <>
                  <p className="field__fixed">
                    {perGame ? 'From each subfolder’s name' : 'From each file’s name'}
                  </p>
                  <span className="field__hint">Matched against your library, or chosen below.</span>
                </>
              ) : (
                <>
              <Select
                id="fd-game"
                value={game}
                placeholder="No game"
                options={[
                  { value: '', label: 'No game' },
                  ...(options?.games ?? []).map((g) => ({ value: g.name, label: g.name })),
                ]}
                onChange={setGame}
                onOpen={() => void refresh()}
                status={listStatus}
              />
              {gameGone ? (
                <span className="field__warn">
                  {game} isn&rsquo;t in your library any more. It was renamed or deleted in
                  Fireshare, so uploads from this folder would be refused. Pick another game, or
                  No game.
                </span>
              ) : (
                <span className="field__hint">
                  {options
                    ? 'Every game in your library. Firesync never creates new ones.'
                    : 'Connect to load your library’s games.'}
                </span>
              )}
                </>
              )}
              <label className="inline-check" htmlFor="fd-autosort">
                <input
                  id="fd-autosort"
                  type="checkbox"
                  checked={autoSort}
                  onChange={(e) => setAutoSort(e.target.checked)}
                />
                Auto-sort into game folder
              </label>
            </div>
          </div>

          {byName && !patternProblem && (
            <div className="field">
              <span className="field__label">{perGame ? 'Games by subfolder' : 'Games by name'}</span>
              {nameRows.length === 0 ? (
                <span className="field__hint">
                  {!path.trim()
                    ? perGame
                      ? 'Choose the folder above to see its subfolders.'
                      : 'Choose the folder above to see the games its files name.'
                    : perGame
                      ? 'No subfolders here yet. Each one that appears is matched by its name.'
                      : 'No file here names a game that way yet. Each name that appears is matched against your library.'}
                </span>
              ) : (
                <div className="submap">
                  {nameRows.map((s) => {
                    const chosenGone = s.how === 'chosen' && !inLibrary(s.game)
                    const games = options?.games ?? []
                    return (
                      <div key={s.name} className="submap__row">
                        <span className="submap__name">
                          <span className="mono">{s.name}</span>
                          {!s.present && <span className="submap__gone">not here any more</span>}
                        </span>
                        <Select
                          value={choiceValue(s)}
                          options={[
                            { value: MATCH_BY_NAME, label: 'Match by name', note: s.matched ?? 'no match' },
                            { value: NO_GAME, label: 'No game' },
                            ...games.map((g) => ({ value: GAME + g.name, label: g.name })),
                            // A game chosen here but gone from the library still
                            // reads as itself rather than as nothing.
                            ...(chosenGone && s.game ? [{ value: GAME + s.game, label: s.game }] : []),
                          ]}
                          onChange={(v) => choose(s.name, v)}
                          onOpen={() => void refresh()}
                          status={listStatus}
                        />
                        {s.how === 'unmatched' && (
                          <span className="field__warn submap__note">
                            Nothing in your library is named like this, so its clips wait. Choose a
                            game, or add one in Fireshare.
                          </span>
                        )}
                        {chosenGone && (
                          <span className="field__warn submap__note">
                            {s.game} isn&rsquo;t in your library any more, so uploads from here would
                            be refused.
                          </span>
                        )}
                      </div>
                    )
                  })}
                </div>
              )}
              {perName && found && found.unfitCount > 0 && (
                <span className="field__hint">
                  {found.unfitCount === 1
                    ? '1 file here doesn’t fit the pattern'
                    : `${found.unfitCount} files here don’t fit the pattern`}
                  , such as <span className="mono">{found.unfit[0]}</span>, and{' '}
                  {found.unfitCount === 1 ? 'goes' : 'go'} without a game.
                </span>
              )}
              <span className="field__hint">
                {perGame
                  ? 'A subfolder named like nothing in your library'
                  : 'A name that matches nothing in your library'}{' '}
                holds its clips back until you choose a game for it or add one in Fireshare; they go
                on their own once you do.
              </span>
            </div>
          )}

          <div className="field">
            <label className="field__label" htmlFor="fd-title">
              Title <span className="field__optional">(optional)</span>
            </label>
            <input
              id="fd-title"
              ref={titleRef}
              type="text"
              className="mono"
              placeholder={steam ? '{game} {date} {time}' : 'Use the file name'}
              spellCheck={false}
              value={template}
              onChange={(e) => setTemplate(e.target.value)}
            />
            <div className="tokens">
              {TOKENS.map((token) => (
                <button key={token} type="button" className="token" onClick={() => insertToken(token)}>
                  {token}
                </button>
              ))}
            </div>
            {template.trim() && preview ? (
              <span className="preview">
                {preview.from ? 'The newest file here would be titled ' : 'An upload would be titled '}
                <strong>{preview.title ?? (preview.from ? stem(preview.from) : 'its file name')}</strong>
                {preview.from && <span className="mono"> · from {preview.from}</span>}
              </span>
            ) : null}
            <span className="field__hint">
              {steam
                ? 'Date and time are when Steam says the clip was recorded. Leave it empty for the game and that time; a clip recorded in two goes gets part1 and part2.'
                : template.trim()
                  ? 'Date and time are when the recording finished, in your time zone. A token with nothing to fill it is dropped along with its separator.'
                  : 'Leave it empty and Fireshare titles each upload by its file name.'}
            </span>
          </div>

          <div className="field">
            <span className="field__label">
              Tags <span className="field__optional">(optional)</span>
            </span>
            <TagPicker
              offered={options?.tags}
              chosen={tagIds}
              onChange={setTagIds}
              onOpen={() => void refresh()}
              status={listStatus}
            />
            {options?.tags && (
              <span className="field__hint">
                {tagIds.some((id) => !options.tags!.some((t) => t.id === id))
                  ? 'A tag this folder used is no longer offered by Fireshare: deleted, or now only on private media. It is left off uploads.'
                  : 'Every upload from this folder gets these tags.'}
              </span>
            )}
          </div>

          <div className="field">
            <label className="field__label" htmlFor="fd-collection">
              Collection <span className="field__optional">(optional)</span>
            </label>
            {options && !collections ? (
              <>
                <p className="field__fixed">No collections</p>
                <span className="field__hint">
                  This Fireshare doesn&rsquo;t offer collections to upload tokens. It needs version
                  1.10 or newer.
                </span>
              </>
            ) : (
              <>
                <Select
                  id="fd-collection"
                  value={collection}
                  placeholder="No collection"
                  options={[
                    { value: '', label: 'No collection' },
                    ...(collections ?? []).map((c) => ({
                      value: c.uuid,
                      label: c.title,
                      note: c.access && c.access !== 'public' ? 'starts private' : undefined,
                    })),
                    // Still reads as a choice, rather than as its uuid.
                    ...(collection && !chosenCollection
                      ? [{ value: collection, label: 'A collection Fireshare no longer offers' }]
                      : []),
                  ]}
                  onChange={setCollection}
                  onOpen={() => void refresh()}
                  status={listStatus}
                />
                {collectionGone ? (
                  <span className="field__warn">
                    Fireshare no longer offers this collection: it was deleted, or this account can
                    no longer manage collections. Videos from this folder wait until you choose
                    another, or No collection.
                  </span>
                ) : (
                  <span className="field__hint">
                    {collections && collections.length === 0
                      ? 'None to choose from. Adding to a collection takes an account that may manage collections, and at least one collection in Fireshare.'
                      : collection
                        ? `Every video from this folder is added to it${images ? '; images aren’t, since collections hold videos only' : ''}.${startsPrivate ? ' It isn’t public, so uploads into it start private and stay out of your public feeds.' : ''}`
                        : 'Every video from this folder is added to the collection you choose.'}
                  </span>
                )}
              </>
            )}
          </div>

          {!steam && (
            <div className="field">
              <span className="field__label">What to pick up</span>
              <div className="row2">
                <label className={`choice ${video ? 'choice--on' : ''}`} htmlFor="fd-video">
                  <input
                    id="fd-video"
                    type="checkbox"
                    checked={video}
                    onChange={(e) => setVideo(e.target.checked)}
                  />
                  <span>
                    <span className="choice__name">Videos</span>
                    <span className="choice__types mono">mp4 · m4v · mov · webm</span>
                  </span>
                </label>
                <label className={`choice ${images ? 'choice--on' : ''}`} htmlFor="fd-images">
                  <input
                    id="fd-images"
                    type="checkbox"
                    checked={images}
                    onChange={(e) => setImages(e.target.checked)}
                  />
                  <span>
                    <span className="choice__name">Images</span>
                    <span className="choice__types mono">png · jpg · jpeg · webp · gif</span>
                  </span>
                </label>
              </div>
              {!video && !images && (
                <span className="field__warn">Pick at least one, or nothing will ever upload.</span>
              )}
              {imagesUnavailable && (
                <span className="field__warn">
                  This instance has no image directory configured, so images will be refused.
                </span>
              )}
            </div>
          )}

          <div className="field">
            <span className="field__label">Size limits</span>
            <div className="row2">
              <div className="limit">
                <label htmlFor="fd-min">Skip anything smaller than</label>
                <span className="limit__input">
                  <input
                    id="fd-min"
                    type="text"
                    inputMode="decimal"
                    value={minMb}
                    onChange={(e) => setMinMb(e.target.value)}
                  />
                  <span>MB</span>
                </span>
                <span className="field__hint">Keeps out stray thumbnails.</span>
              </div>
              <div className="limit">
                <label htmlFor="fd-max">Skip anything larger than</label>
                <span className="limit__input">
                  <input
                    id="fd-max"
                    type="text"
                    inputMode="decimal"
                    value={maxGb}
                    onChange={(e) => setMaxGb(e.target.value)}
                  />
                  <span>GB</span>
                </span>
                <span className="field__hint">Leave blank for no cap.</span>
              </div>
            </div>
          </div>

          <div className="field">
            <label className="field__label" htmlFor="fd-after">
              After a successful upload
            </label>
            <Select
              id="fd-after"
              value={after}
              options={[
                { value: 'keep', label: 'Keep the local file' },
                { value: 'trash', label: 'Move it to the trash' },
                { value: 'delete', label: 'Delete it' },
              ]}
              onChange={(v) => setAfter(v as AfterUpload)}
            />
            {after !== 'keep' && (
              <span className="field__hint">
                {steam
                  ? 'The whole clip, once Fireshare confirms it has every part of it. Nothing is removed after a failure.'
                  : 'Only once Fireshare confirms it has the file. Nothing is removed after a failure.'}
              </span>
            )}
          </div>

          {!editing && (
            <div className="field">
              <span className="field__label">Files already in this folder</span>
              <label className={`choice ${!uploadExisting ? 'choice--on' : ''}`} htmlFor="fd-skip">
                <input
                  id="fd-skip"
                  type="radio"
                  name="existing"
                  checked={!uploadExisting}
                  onChange={() => setUploadExisting(false)}
                />
                <span>
                  <span className="choice__name">Leave them alone</span>
                  <span className="choice__types">
                    Only files added from now on upload. You can send these later.
                  </span>
                </span>
              </label>
              <label className={`choice ${uploadExisting ? 'choice--on' : ''}`} htmlFor="fd-send">
                <input
                  id="fd-send"
                  type="radio"
                  name="existing"
                  checked={uploadExisting}
                  onChange={() => setUploadExisting(true)}
                />
                <span>
                  <span className="choice__name">Upload all of them now</span>
                  <span className="choice__types">
                    Everything matching the rules above is queued immediately.
                  </span>
                </span>
              </label>
            </div>
          )}

          {error && <div className="banner banner--bad">{error}</div>}
        </div>

        <footer className="modal__foot">
          <span className="spacer" />
          <button type="button" className="btn btn--ghost" onClick={onClose}>
            Cancel
          </button>
          <button
            type="submit"
            className="btn btn--primary"
            disabled={
              busy ||
              (!editing && !path.trim()) ||
              (!steam && !video && !images) ||
              Boolean(patternProblem && !steam)
            }
          >
            {busy ? 'Saving…' : editing ? 'Save changes' : 'Start watching'}
          </button>
        </footer>
      </form>
    </div>
  )
}
