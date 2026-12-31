import { useCallback, useEffect, useState } from 'react'
import { listen } from '@tauri-apps/api/event'
import {
  ClockIcon,
  PauseIcon,
  PencilIcon,
  PlayIcon,
  PlusIcon,
  TrashIcon,
  UploadIcon,
  WarningTriangleIcon,
} from '../components/Icons'
import { humanRate } from '../lib/format'
import { Backlog } from './Backlog'
import { FolderDialog } from './FolderDialog'
import {
  asAppError,
  backlog as backlogApi,
  folders as foldersApi,
  type FolderSummary,
  type UploadEvent,
} from '../lib/ipc'

const MB = 1024 * 1024
const GB = 1024 * MB

function humanSize(bytes: number) {
  if (bytes >= GB) return `${(bytes / GB).toFixed(1)} GB`
  if (bytes >= MB) return `${(bytes / MB).toFixed(1)} MB`
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`
  return `${bytes} bytes`
}

function ago(unixSeconds: number) {
  if (!unixSeconds) return null
  const seconds = Math.max(0, Math.floor(Date.now() / 1000) - unixSeconds)
  if (seconds < 90) return 'just now'
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `${minutes} minutes ago`
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return `${hours} hour${hours === 1 ? '' : 's'} ago`
  return `${Math.floor(hours / 24)} days ago`
}

function countOf(folder: FolderSummary, state: string) {
  return folder.counts.find(([s]) => s === state)?.[1] ?? 0
}

/** The game chip for a folder that keeps one subfolder per game. */
function gamesChip(folder: FolderSummary) {
  const from = folder.game_from_subfolder ? 'subfolders' : 'file names'
  const named = folder.subfolders.filter((s) => s.game).length
  if (named === 0) return `Games from ${from}`
  return `${named} game${named === 1 ? '' : 's'} from ${from}`
}

/** "A", "A and B", "A, B and C", "A, B, C and 2 more". */
function listed(names: string[]) {
  const shown = names.slice(0, 3)
  const more = names.length - shown.length
  const tail = more > 0 ? `${more} more` : shown.pop()
  return shown.length ? `${shown.join(', ')} and ${tail}` : tail
}

function sizeRule(folder: FolderSummary) {
  const min = folder.min_size_bytes
  const max = folder.max_size_bytes
  if (min && max) return `${humanSize(min)} – ${humanSize(max)}`
  if (min) return `Over ${humanSize(min)}`
  if (max) return `Under ${humanSize(max)}`
  return null
}

interface Props {
  onChanged?: () => void
}

/**
 * An upload in flight, keyed by the file's path.
 *
 * Keyed by path rather than by folder because the queue sends several files at
 * once: a per-folder key meant each tick overwrote the last, and the card
 * flickered between whichever files happened to report most recently.
 */
interface InFlight {
  folderId: string
  name: string
  fraction: number
  /** Bytes per second, as measured by the queue. */
  rate: number | null
}

export function Folders({ onChanged }: Props) {
  const [list, setList] = useState<FolderSummary[]>([])
  const [error, setError] = useState<string | null>(null)
  const [editing, setEditing] = useState<FolderSummary | 'new' | null>(null)
  const [backlogFor, setBacklogFor] = useState<FolderSummary | null>(null)
  const [sending, setSending] = useState<string | null>(null)
  const [inFlight, setInFlight] = useState<Record<string, InFlight>>({})

  const refresh = useCallback(async () => {
    try {
      setList(await foldersApi.list())
      onChanged?.()
    } catch (e) {
      setError(asAppError(e).message)
    }
  }, [onChanged])

  useEffect(() => {
    void refresh()
  }, [refresh])

  /**
   * Queue everything a folder is holding, as its rules stand now. Not the files
   * that were there when it was added: those are only ever picked by hand.
   */
  async function uploadWaiting(folder: FolderSummary) {
    setSending(folder.id)
    setError(null)
    try {
      const files = await backlogApi.list(folder.id)
      const ready = files.filter((f) => f.held && !f.excluded).map((f) => f.path)
      // Held, but every one is now against the folder's rules. The list says
      // which rule, where a button that did nothing would not.
      if (ready.length === 0) setBacklogFor(folder)
      else await backlogApi.queue(folder.id, ready)
      await refresh()
    } catch (e) {
      setError(asAppError(e).message)
    } finally {
      setSending(null)
    }
  }

  // The design shows the file being sent on the card it came from, so progress
  // is tracked per folder here rather than only in the activity feed.
  useEffect(() => {
    const stop = listen<UploadEvent>('firesync://upload', (event) => {
      const { path, state, sent, size, bytesPerSecond } = event.payload
      const folder = list.find((f) => path.startsWith(f.path))
      if (!folder) return
      if (state === 'uploading') {
        setInFlight((prev) => ({
          ...prev,
          [path]: {
            folderId: folder.id,
            name: path.split(/[\\/]/).pop() ?? path,
            fraction: size > 0 ? sent / size : 0,
            rate: bytesPerSecond,
          },
        }))
        return
      }
      setInFlight((prev) => {
        const next = { ...prev }
        delete next[path]
        return next
      })
      void refresh()
    })
    return () => {
      void stop.then((fn) => fn())
    }
  }, [list, refresh])

  useEffect(() => {
    const stop = listen('firesync://decision', () => void refresh())
    return () => {
      void stop.then((fn) => fn())
    }
  }, [refresh])

  return (
    <div className="page">
      <header className="page__head">
        <div className="page__headtext">
          <h1 className="page__title">Watched folders</h1>
          <p className="page__sub">
            New clips and screenshots dropped in these folders get uploaded on their own.
          </p>
        </div>
        <button
          type="button"
          className="btn btn--primary btn--icon"
          onClick={() => setEditing('new')}
        >
          <PlusIcon />
          Add folder
        </button>
      </header>

      {error && <div className="banner banner--bad">{error}</div>}

      {list.length === 0 && !error && (
        <div className="empty">
          <p>No folders watched yet. Add the folder your recorder writes into.</p>
        </div>
      )}

      <div className="cards">
        {list.map((folder) => {
          const flights = Object.entries(inFlight)
            .filter(([, f]) => f.folderId === folder.id)
            .sort(([a], [b]) => a.localeCompare(b))
          const live = flights.length > 0
          const failed = countOf(folder, 'failed')
          const lastUpload = ago(folder.lastUploadAt ?? 0)
          // Enabled, but its path is not there: a drive unplugged, a share
          // down. Said on the card it belongs to rather than across the page.
          const away = folder.availability === 'unavailable'
          const unmatched = folder.subfolders.filter((s) => s.how === 'unmatched' && s.present)
          return (
            <article
              key={folder.id}
              className={`fcard ${live ? 'fcard--live' : ''} ${away ? 'fcard--away' : ''}`}
            >
              <div className="fcard__head">
                <span
                  className={`dot ${
                    !folder.enabled ? 'dot--off' : away ? 'dot--warn' : live ? 'dot--live' : 'dot--ok'
                  }`}
                />
                <span className="mono fcard__path">{folder.path}</span>
                <span
                  className={`pill ${
                    !folder.enabled ? '' : away ? 'pill--warn' : live ? 'pill--live' : 'pill--ok'
                  }`}
                >
                  {!folder.enabled ? 'Paused' : away ? 'Not reachable' : live ? 'Uploading' : 'Watching'}
                </span>
                <span className="spacer" />
                <button
                  type="button"
                  className="iconbtn"
                  aria-label={folder.enabled ? 'Pause this folder' : 'Resume this folder'}
                  onClick={() =>
                    foldersApi.setEnabled(folder.id, !folder.enabled).then(refresh).catch(() => {})
                  }
                >
                  {folder.enabled ? <PauseIcon /> : <PlayIcon />}
                </button>
                <button
                  type="button"
                  className="iconbtn"
                  aria-label="Folder settings"
                  onClick={() => setEditing(folder)}
                >
                  <PencilIcon />
                </button>
                {(folder.presentCount > 0 || folder.held > 0) && (
                  <button
                    type="button"
                    className="iconbtn"
                    aria-label={
                      folder.manual_upload
                        ? 'Choose files to upload'
                        : 'Upload files already in this folder'
                    }
                    onClick={() => setBacklogFor(folder)}
                  >
                    <UploadIcon />
                  </button>
                )}
                <button
                  type="button"
                  className="iconbtn"
                  aria-label="Stop watching this folder"
                  onClick={() => foldersApi.remove(folder.id).then(refresh).catch(() => {})}
                >
                  <TrashIcon />
                </button>
              </div>

              <div className="chips chips--tight">
                {folder.dest_folder && <span className="tag mono">{folder.dest_folder}</span>}
                {folder.game_from_subfolder || folder.game_from_file_name ? (
                  <span className="tag tag--game">{gamesChip(folder)}</span>
                ) : (
                  folder.game && <span className="tag tag--game">{folder.game}</span>
                )}
                {folder.collection && (
                  <span className="tag" title="Every video from this folder is added to this collection">
                    {folder.collectionTitle ?? 'A collection'}
                  </span>
                )}
                <span className="tag">
                  {folder.media.includes('image') && folder.media.includes('video')
                    ? 'Video + images'
                    : folder.media.includes('image')
                      ? 'Images only'
                      : 'Video only'}
                </span>
                {folder.manual_upload && (
                  <span className="tag" title="New files wait here until you upload them">
                    Uploads when you say so
                  </span>
                )}
                {sizeRule(folder) && <span className="tag">{sizeRule(folder)}</span>}
                {folder.include_subfolders && !folder.game_from_subfolder && (
                  <span className="tag">Subfolders</span>
                )}
                {folder.scannedEvery && (
                  <span className="tag" title="On a network drive, or set to scan: listed on a timer rather than watched">
                    Checked every {folder.scannedEvery} s
                  </span>
                )}
                {folder.after_upload !== 'keep' && (
                  <span className="tag">
                    {folder.after_upload === 'trash' ? 'Trash after upload' : 'Delete after upload'}
                  </span>
                )}
              </div>

              {away ? (
                <div className="fcard__warn">
                  <WarningTriangleIcon />
                  <span>
                    {folder.problem ?? 'This folder is not reachable.'} Watching starts again by
                    itself when it is back, and anything recorded into it meanwhile is uploaded then.
                  </span>
                </div>
              ) : flights.length > 0 ? (
                <div className="fcard__flights">
                  {flights.map(([path, flight]) => {
                    const pct = Math.min(100, Math.round(flight.fraction * 100))
                    return (
                      <div key={path} className="fcard__progress">
                        <div className="fcard__progresshead">
                          <span className="mono fcard__flightname" title={flight.name}>
                            {flight.name}
                          </span>
                          <span className="spacer" />
                          {flight.rate !== null && flight.rate > 0 && (
                            <span className="mono fcard__rate">{humanRate(flight.rate)}</span>
                          )}
                          <span>{pct}%</span>
                        </div>
                        <div className="fcard__bar">
                          <div className="fcard__bar-fill" style={{ width: `${pct}%` }} />
                        </div>
                      </div>
                    )
                  })}
                </div>
              ) : failed > 0 ? (
                <div className="fcard__warn">
                  <WarningTriangleIcon />
                  <span>
                    {failed} upload{failed === 1 ? '' : 's'} need{failed === 1 ? 's' : ''} attention.
                  </span>
                </div>
              ) : null}

              {!away && unmatched.length > 0 && (
                <div className="fcard__warn">
                  <WarningTriangleIcon />
                  <span>
                    No game in your library is named like {listed(unmatched.map((s) => s.name))}.
                    Clips from {unmatched.length === 1 ? 'it' : 'them'} wait until you choose one.
                  </span>
                  <span className="spacer" />
                  <button type="button" className="linkbtn" onClick={() => setEditing(folder)}>
                    Choose
                  </button>
                </div>
              )}

              {!away && folder.collectionGone && (
                <div className="fcard__warn">
                  <WarningTriangleIcon />
                  <span>
                    Fireshare no longer offers the collection this folder adds its videos to. They
                    wait until you choose another, or none.
                  </span>
                  <span className="spacer" />
                  <button type="button" className="linkbtn" onClick={() => setEditing(folder)}>
                    Choose
                  </button>
                </div>
              )}

              {folder.held > 0 && (
                <div className="fcard__held">
                  <ClockIcon size={15} />
                  <span>
                    <strong>
                      {folder.held} file{folder.held === 1 ? '' : 's'}
                    </strong>{' '}
                    {folder.manual_upload ? (
                      <>waiting for you to upload {folder.held === 1 ? 'it' : 'them'}.</>
                    ) : (
                      <>
                        held for review
                        {folder.heldReason ? ` (${folder.heldReason.toLowerCase()})` : ''}. They wait
                        for you rather than uploading on their own.
                      </>
                    )}
                  </span>
                  <span className="spacer" />
                  <button type="button" className="linkbtn" onClick={() => setBacklogFor(folder)}>
                    {folder.manual_upload ? 'Choose' : 'Review'}
                  </button>
                  {folder.manual_upload && (
                    <button
                      type="button"
                      className="btn btn--primary btn--sm"
                      disabled={away || sending === folder.id}
                      onClick={() => void uploadWaiting(folder)}
                    >
                      {sending === folder.id ? 'Queueing…' : folder.held === 1 ? 'Upload' : 'Upload all'}
                    </button>
                  )}
                </div>
              )}

              <div className="fcard__foot">
                <span>
                  <strong>{countOf(folder, 'done')}</strong> uploaded
                </span>
                <span>
                  <strong>{countOf(folder, 'queued')}</strong> queued
                </span>
                <span>
                  <strong>{countOf(folder, 'skipped')}</strong> skipped
                </span>
                <span>
                  <strong>{away ? '—' : folder.presentCount}</strong> here now
                </span>
                <span className="spacer" />
                {lastUpload && <span>Last upload {lastUpload}</span>}
              </div>
            </article>
          )
        })}
      </div>

      {editing && (
        <FolderDialog
          folder={editing === 'new' ? undefined : editing}
          onClose={() => setEditing(null)}
          onSaved={refresh}
        />
      )}

      {backlogFor && (
        <Backlog folder={backlogFor} onClose={() => setBacklogFor(null)} onQueued={refresh} />
      )}
    </div>
  )
}
