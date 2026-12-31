//! Every file Firesync has ever seen, and what it decided about it.
//!
//! This table is what makes two of the product's promises fall out of one
//! mechanism: nothing uploads twice, and files that were already sitting in a
//! folder when you added it stay put until you ask for them. Both are just
//! "have I seen this before, and in what state".

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS files (
  id           INTEGER PRIMARY KEY,
  folder_id    TEXT    NOT NULL,
  path         TEXT    NOT NULL,
  size         INTEGER NOT NULL,
  mtime        INTEGER NOT NULL,
  content_hash TEXT,
  state        TEXT    NOT NULL,
  reason       TEXT,
  attempts     INTEGER NOT NULL DEFAULT 0,
  next_try_at  INTEGER,
  remote_url   TEXT,
  check_sum    TEXT,
  chunks_total INTEGER,
  chunks_done  TEXT,
  observed_at  INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL,
  UNIQUE(folder_id, path)
);
CREATE INDEX IF NOT EXISTS idx_files_state    ON files(state);
CREATE INDEX IF NOT EXISTS idx_files_folder   ON files(folder_id);
CREATE INDEX IF NOT EXISTS idx_files_observed ON files(observed_at DESC);

-- How far each folder is known to be complete: every file present when this
-- folder was last scanned is in the ledger. A file dated after it, and not in
-- the ledger, arrived while nothing was watching.
CREATE TABLE IF NOT EXISTS folder_marks (
  folder_id       TEXT    PRIMARY KEY,
  watched_through INTEGER NOT NULL,
  -- Set when the next scan should hold what it finds for review rather than
  -- upload it: after a pause, which was somebody's choice not to upload.
  hold_reason     TEXT
);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    /// Present when the folder was added. Never uploaded unless asked for.
    Baseline,
    /// Waiting to be sent.
    Queued,
    /// Being sent right now.
    Uploading,
    /// On the server.
    Done,
    /// The server already had it — not a failure.
    Duplicate,
    /// Excluded by this folder's rules. `reason` says which one.
    Skipped,
    /// Tried and did not make it. `reason` says why.
    Failed,
}

impl FileState {
    pub fn as_str(self) -> &'static str {
        match self {
            FileState::Baseline => "baseline",
            FileState::Queued => "queued",
            FileState::Uploading => "uploading",
            FileState::Done => "done",
            FileState::Duplicate => "duplicate",
            FileState::Skipped => "skipped",
            FileState::Failed => "failed",
        }
    }

    fn from_str(s: &str) -> FileState {
        match s {
            "queued" => FileState::Queued,
            "uploading" => FileState::Uploading,
            "done" => FileState::Done,
            "duplicate" => FileState::Duplicate,
            "skipped" => FileState::Skipped,
            "failed" => FileState::Failed,
            _ => FileState::Baseline,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    pub id: i64,
    pub folder_id: String,
    pub path: String,
    pub size: i64,
    pub mtime: i64,
    pub state: FileState,
    pub reason: Option<String>,
    pub attempts: i64,
    /// Fireshare's own id for these bytes, once it has been computed. The same
    /// xxh3 the server files media under, so a link can be built without asking
    /// it anything.
    pub content_hash: Option<String>,
    /// When a file waiting to retry is next due. Lets the window offer "try
    /// now" on exactly the rows that are waiting.
    pub next_try_at: Option<i64>,
    pub observed_at: i64,
    pub updated_at: i64,
}

/// The columns every `FileRow` query selects, in the order `file_row` reads.
const ROW_COLUMNS: &str = "id, folder_id, path, size, mtime, state, reason, attempts, \
                           content_hash, next_try_at, observed_at, updated_at";

fn file_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        folder_id: r.get(1)?,
        path: r.get(2)?,
        size: r.get(3)?,
        mtime: r.get(4)?,
        state: FileState::from_str(&r.get::<_, String>(5)?),
        reason: r.get(6)?,
        attempts: r.get(7)?,
        content_hash: r.get(8)?,
        next_try_at: r.get(9)?,
        observed_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

/// What `observe` did with a file, so the caller (and the debug view) can say
/// why rather than just what.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// First time seen, and it passed the rules.
    Queued,
    /// First time seen, and a rule excluded it.
    Skipped,
    /// Seen before with the same size and mtime. Nothing to do.
    Unchanged,
    /// Seen before, but the bytes changed — a recorder reused the name.
    Requeued,
    /// Known, and deliberately left alone (baseline, or already uploaded).
    Held,
    /// New, or changed, in a folder that uploads only when asked. It passed
    /// the rules and is in the backlog until somebody sends it.
    Waiting,
}

pub struct Ledger {
    conn: Mutex<Connection>,
}

/// How far a folder is known to be complete. See `folder_marks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMark {
    pub watched_through: i64,
    pub hold_reason: Option<String>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn db_err(e: rusqlite::Error) -> AppError {
    AppError::Storage(format!("Ledger: {e}"))
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Ledger> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                AppError::Storage(format!("Could not create {}: {e}", parent.display()))
            })?;
        }
        let conn = Connection::open(path).map_err(db_err)?;

        // WAL so a long write cannot block the watcher thread's reads, and
        // NORMAL because losing the last few observations to a power cut is
        // survivable — the folder gets rescanned.
        conn.pragma_update(None, "journal_mode", "WAL").map_err(db_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL").map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;

        Ok(Ledger { conn: Mutex::new(conn) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("ledger mutex poisoned")
    }

    /// Record everything already in a folder as `baseline`, in one transaction.
    ///
    /// `INSERT OR IGNORE` so re-running a scan over a folder that has live rows
    /// cannot demote an upload back to baseline.
    ///
    /// A `reason` marks the rows as held for review rather than present when
    /// the folder was added: files that turned up while nothing was allowed to
    /// upload them, which somebody should be shown rather than left to find.
    pub fn record_baseline(
        &self,
        folder_id: &str,
        entries: &[(String, i64, i64)],
        reason: Option<&str>,
    ) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let ts = now();
        let mut inserted = 0;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO files
                       (folder_id, path, size, mtime, state, reason, observed_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'baseline', ?5, ?6, ?6)",
                )
                .map_err(db_err)?;
            for (path, size, mtime) in entries {
                inserted +=
                    stmt.execute(params![folder_id, path, size, mtime, reason, ts]).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(inserted)
    }

    /// `observe_with` for a folder that uploads as files arrive, as most of the
    /// tests want.
    #[cfg(test)]
    pub fn observe(
        &self,
        folder_id: &str,
        path: &str,
        size: i64,
        mtime: i64,
        verdict: Option<&str>,
    ) -> Result<Outcome> {
        self.observe_with(folder_id, path, size, mtime, verdict, None)
    }

    /// Decide what to do about a file the watcher just settled on.
    ///
    /// `verdict` is the rules' answer: `None` to accept, `Some(reason)` to skip.
    /// With a `hold`, from a folder that uploads only when asked, a file the
    /// rules accept goes to the backlog for that reason instead of the queue.
    pub fn observe_with(
        &self,
        folder_id: &str,
        path: &str,
        size: i64,
        mtime: i64,
        verdict: Option<&str>,
        hold: Option<&str>,
    ) -> Result<Outcome> {
        let conn = self.lock();
        let ts = now();

        let existing: Option<(i64, String, i64, i64)> = conn
            .query_row(
                "SELECT id, state, size, mtime FROM files WHERE folder_id = ?1 AND path = ?2",
                params![folder_id, path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(db_err)?;

        let (state, reason, outcome) = match (verdict, hold) {
            (Some(_), _) => (FileState::Skipped, verdict, Outcome::Skipped),
            (None, Some(_)) => (FileState::Baseline, hold, Outcome::Waiting),
            (None, None) => (FileState::Queued, None, Outcome::Queued),
        };

        match existing {
            None => {
                conn.execute(
                    "INSERT INTO files
                       (folder_id, path, size, mtime, state, reason, observed_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                    params![folder_id, path, size, mtime, state.as_str(), reason, ts],
                )
                .map_err(db_err)?;
                Ok(outcome)
            }
            Some((id, prev_state, prev_size, prev_mtime)) => {
                if prev_size == size && prev_mtime == mtime {
                    // Same bytes as last time. Baseline and finished uploads are
                    // both deliberately left alone; anything else is just a
                    // duplicate event from the watcher.
                    return Ok(match FileState::from_str(&prev_state) {
                        FileState::Baseline | FileState::Done | FileState::Duplicate => Outcome::Held,
                        _ => Outcome::Unchanged,
                    });
                }

                // Somebody already asked for this one, and its changing before
                // it got there does not take that back.
                let asked = matches!(
                    FileState::from_str(&prev_state),
                    FileState::Queued | FileState::Uploading | FileState::Failed
                );
                let (state, reason, outcome) = match outcome {
                    Outcome::Waiting if asked => (FileState::Queued, None, Outcome::Requeued),
                    Outcome::Waiting => (state, reason, Outcome::Waiting),
                    _ => (state, reason, Outcome::Requeued),
                };

                // The name was reused with different content. A recorder that
                // overwrites its output would otherwise be silently swallowed by
                // the row from last time.
                conn.execute(
                    "UPDATE files
                        SET size = ?1, mtime = ?2, state = ?3, reason = ?4,
                            attempts = 0, next_try_at = NULL, remote_url = NULL,
                            check_sum = NULL, chunks_total = NULL, chunks_done = NULL,
                            updated_at = ?5
                      WHERE id = ?6",
                    params![size, mtime, state.as_str(), reason, ts, id],
                )
                .map_err(db_err)?;
                Ok(outcome)
            }
        }
    }

    /// Flip chosen baseline rows into the queue. This is the whole of the
    /// "upload the files that were already here" feature.
    pub fn promote_baseline(&self, folder_id: &str, paths: &[String]) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let ts = now();
        let mut promoted = 0;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE files SET state = 'queued', reason = NULL, updated_at = ?1
                      WHERE folder_id = ?2 AND path = ?3 AND state = 'baseline'",
                )
                .map_err(db_err)?;
            for path in paths {
                promoted += stmt.execute(params![ts, folder_id, path]).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(promoted)
    }

    /// Every row, newest first. The feed uses `activity_page`; tests use this.
    #[cfg(test)]
    pub fn recent(&self, limit: i64) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                &format!(
                    "SELECT {ROW_COLUMNS}
                   FROM files ORDER BY updated_at DESC, id DESC LIMIT ?1"
                ),
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![limit], file_row)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Per-state counts for one folder, for the folder cards.
    pub fn counts(&self, folder_id: &str) -> Result<Vec<(String, i64)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT state, COUNT(*) FROM files WHERE folder_id = ?1 GROUP BY state")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![folder_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn forget_folder(&self, folder_id: &str) -> Result<usize> {
        let conn = self.lock();
        conn.execute("DELETE FROM folder_marks WHERE folder_id = ?1", params![folder_id])
            .map_err(db_err)?;
        conn.execute("DELETE FROM files WHERE folder_id = ?1", params![folder_id])
            .map_err(db_err)
    }

    /// How far this folder is known to be complete, and whether its next scan
    /// should hold what it finds. None for a folder this version has never
    /// scanned — one added before marks existed.
    pub fn folder_mark(&self, folder_id: &str) -> Result<Option<FolderMark>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT watched_through, hold_reason FROM folder_marks WHERE folder_id = ?1",
            params![folder_id],
            |r| Ok(FolderMark { watched_through: r.get(0)?, hold_reason: r.get(1)? }),
        )
        .optional()
        .map_err(db_err)
    }

    /// Everything present in this folder at `through` is now in the ledger.
    /// Clears any pending hold: the scan that just ran is the one it was for.
    pub fn mark_watched(&self, folder_id: &str, through: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO folder_marks (folder_id, watched_through, hold_reason)
             VALUES (?1, ?2, NULL)
             ON CONFLICT(folder_id) DO UPDATE SET watched_through = ?2, hold_reason = NULL",
            params![folder_id, through],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Have the next scan of this folder hold what it finds, for `reason`.
    pub fn hold_next_scan(&self, folder_id: &str, reason: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO folder_marks (folder_id, watched_through, hold_reason)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(folder_id) DO UPDATE SET hold_reason = ?3",
            params![folder_id, now(), reason],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Every file this folder has a row for, with the size and mtime recorded.
    pub fn known_files(&self, folder_id: &str) -> Result<HashMap<String, (i64, i64)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT path, size, mtime FROM files WHERE folder_id = ?1")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![folder_id], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
            .map_err(db_err)?
            .collect::<std::result::Result<HashMap<_, _>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// The path of each file held for review in this folder, and why.
    pub fn held_files(&self, folder_id: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT path, reason FROM files
                  WHERE folder_id = ?1 AND state = 'baseline' AND reason IS NOT NULL",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![folder_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }
}

/// One queued file, with everything the uploader needs to send it.
#[derive(Debug, Clone)]
pub struct Claim {
    pub id: i64,
    pub folder_id: String,
    pub path: String,
    pub size: i64,
    pub attempts: i64,
    /// Already known for a file coming back for a second attempt, so the header
    /// is read once per file rather than once per try.
    pub content_hash: Option<String>,
}

impl Ledger {
    /// Take up to `limit` files that are due, marking them `uploading` in the
    /// same transaction so two workers cannot claim the same row.
    pub fn claim(&self, limit: i64, exclude_folders: &[String]) -> Result<Vec<Claim>> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let ts = now();

        let claims: Vec<Claim> = {
            let mut stmt = tx
                .prepare(
                    // Work already started finishes before new work begins.
                    //
                    // The previous order put never-tried rows first, which meant
                    // a file part-way through its retries sat behind the entire
                    // backlog — two at a time and a few hundred megabytes each,
                    // that is hours, so "Retrying in 2s" was a promise the queue
                    // could not keep. A retry also has a bounded budget where a
                    // fresh file has made no progress at all, and backoff already
                    // limits how often a failing file can come back round.
                    "SELECT id, folder_id, path, size, attempts, content_hash FROM files
                      WHERE state = 'queued'
                        AND (next_try_at IS NULL OR next_try_at <= ?1)
                      ORDER BY attempts = 0 ASC, COALESCE(next_try_at, 0) ASC, id ASC
                      LIMIT ?2",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![ts, limit + exclude_folders.len() as i64], |r| {
                    Ok(Claim {
                        id: r.get(0)?,
                        folder_id: r.get(1)?,
                        path: r.get(2)?,
                        size: r.get(3)?,
                        attempts: r.get(4)?,
                        content_hash: r.get(5)?,
                    })
                })
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            rows.into_iter()
                .filter(|c| !exclude_folders.contains(&c.folder_id))
                .take(limit as usize)
                .collect()
        };

        for claim in &claims {
            tx.execute(
                "UPDATE files SET state = 'uploading', updated_at = ?1 WHERE id = ?2",
                params![ts, claim.id],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(claims)
    }

    /// Remember Fireshare's id for these bytes.
    ///
    /// Recorded before the upload rather than after it, because "remove after
    /// upload" sends the file to the trash the moment the server confirms —
    /// and by then there is nothing left to hash.
    pub fn record_hash(&self, id: i64, hash: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("UPDATE files SET content_hash = ?1 WHERE id = ?2", params![hash, id])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn mark_done(&self, id: i64, remote_url: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'done', reason = NULL, remote_url = ?1, updated_at = ?2
              WHERE id = ?3",
            params![remote_url, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn mark_duplicate(&self, id: i64, remote_url: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'duplicate', reason = 'Already in your library',
                    remote_url = ?1, updated_at = ?2
              WHERE id = ?3",
            params![remote_url, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// A failure nothing will fix. It stays visible rather than being retried
    /// forever against a server that has already given its answer.
    pub fn mark_failed(&self, id: i64, reason: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'failed', reason = ?1, next_try_at = NULL, updated_at = ?2
              WHERE id = ?3",
            params![reason, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Back to the queue, due at `next_try_at`, with the attempt counted.
    pub fn reschedule(&self, id: i64, reason: &str, next_try_at: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'queued', reason = ?1, attempts = attempts + 1,
                    next_try_at = ?2, updated_at = ?3
              WHERE id = ?4",
            params![reason, next_try_at, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Back to the queue with a reason and no attempt counted: something other
    /// than the file is holding it up, and it should not burn its retries.
    pub fn hold_back(&self, id: i64, reason: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'queued', reason = ?1, updated_at = ?2
              WHERE id = ?3 AND state = 'uploading'",
            params![reason, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Put a claimed row back untouched — used when the whole queue pauses, so a
    /// file in flight at that moment is not charged an attempt for it.
    pub fn release(&self, id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'queued', updated_at = ?1 WHERE id = ?2 AND state = 'uploading'",
            params![now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Anything left `uploading` was interrupted by a crash or a quit, not by a
    /// decision. Put it back so the next run picks it up.
    pub fn requeue_interrupted(&self) -> Result<usize> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'queued', updated_at = ?1 WHERE state = 'uploading'",
            params![now()],
        )
        .map_err(db_err)
    }

    /// A folder's failed files whose reason begins with `prefix`: the ones a
    /// particular kind of failure left behind, to be found again once what
    /// caused it has changed. `prefix` is taken literally, so a caller's `%`
    /// or `_` would need escaping; none passes one.
    pub fn failed_for_reason(&self, folder_id: &str, prefix: &str) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ROW_COLUMNS} FROM files
                  WHERE folder_id = ?1 AND state = 'failed' AND reason LIKE ?2 || '%'
                  ORDER BY id"
            ))
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![folder_id, prefix], file_row)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Clear the backoff on everything that failed, so "Retry failed" means now.
    pub fn retry_failed(&self) -> Result<usize> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET state = 'queued', attempts = 0, next_try_at = NULL, updated_at = ?1
              WHERE state = 'failed'",
            params![now()],
        )
        .map_err(db_err)
    }

    pub fn count_in_state(&self, state: FileState) -> Result<i64> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM files WHERE state = ?1",
            params![state.as_str()],
            |r| r.get(0),
        )
        .map_err(db_err)
    }
}

/// Where a chunked upload got to, so a restart can pick it up rather than
/// sending three gigabytes again.
#[derive(Debug, Clone, Default)]
pub struct ChunkState {
    pub check_sum: Option<String>,
    pub chunks_total: Option<i64>,
    /// Consecutive chunks the server has acknowledged, counting from one.
    pub chunks_done: i64,
}

impl Ledger {
    pub fn chunk_state(&self, id: i64) -> Result<ChunkState> {
        let conn = self.lock();
        conn.query_row(
            "SELECT check_sum, chunks_total, chunks_done FROM files WHERE id = ?1",
            params![id],
            |r| {
                Ok(ChunkState {
                    check_sum: r.get(0)?,
                    chunks_total: r.get(1)?,
                    chunks_done: r
                        .get::<_, Option<String>>(2)?
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0),
                })
            },
        )
        .map_err(db_err)
    }

    pub fn begin_chunks(&self, id: i64, check_sum: &str, total: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET check_sum = ?1, chunks_total = ?2, chunks_done = '0', updated_at = ?3
              WHERE id = ?4",
            params![check_sum, total, now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Record that the server has acknowledged everything up to `done`.
    ///
    /// Written after each chunk rather than at the end: this row is the only
    /// record of progress there is, because the server has no route that reports
    /// which parts it is holding.
    pub fn advance_chunks(&self, id: i64, done: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET chunks_done = ?1, updated_at = ?2 WHERE id = ?3",
            params![done.to_string(), now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Forget a set entirely. Used when the server has lost its parts and the
    /// file has to start again under a new id.
    pub fn clear_chunks(&self, id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files SET check_sum = NULL, chunks_total = NULL, chunks_done = NULL,
                    updated_at = ?1
              WHERE id = ?2",
            params![now(), id],
        )
        .map_err(db_err)?;
        Ok(())
    }
}

impl Ledger {
    /// Files this folder is deliberately not uploading: the ones that were
    /// already there when it was added.
    pub fn baseline_files(&self, folder_id: &str) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                &format!(
                    "SELECT {ROW_COLUMNS}
                   FROM files WHERE folder_id = ?1 AND state = 'baseline'
                  -- Held files first: they turned up recently, and are the
                  -- ones somebody opening this is most likely looking for.
                  ORDER BY reason IS NULL, mtime DESC"
                ),
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![folder_id], file_row)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }
}

impl Ledger {
    /// When this folder last had something land on the server, or None if it
    /// never has. Duplicates count: the library gained nothing, but the folder
    /// did do its job.
    pub fn last_upload_at(&self, folder_id: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT MAX(updated_at) FROM files
              WHERE folder_id = ?1 AND state IN ('done', 'duplicate')",
            params![folder_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .map_err(db_err)
    }
}

impl Ledger {
    /// Move a folder's rows from one path prefix to another.
    ///
    /// Used when a stored folder path is rewritten — dropping Windows'
    /// extended-length prefix, say. Without this the rows would still be keyed
    /// on the old spelling, every file would look unseen, and a folder's
    /// baseline would be re-queued as new: an unasked-for upload of everything
    /// it was deliberately leaving alone.
    pub fn rewrite_path_prefix(&self, folder_id: &str, old: &str, new: &str) -> Result<usize> {
        let conn = self.lock();
        conn.execute(
            "UPDATE files
                SET path = ?1 || substr(path, ?2), updated_at = ?3
              WHERE folder_id = ?4 AND substr(path, 1, ?5) = ?6",
            params![new, old.len() as i64 + 1, now(), folder_id, old.len() as i64, old],
        )
        .map_err(db_err)
    }
}

#[cfg(test)]
mod path_migration_tests {
    use super::*;

    fn ledger() -> (Ledger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("firesync-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Ledger::open(&dir.join("l.sqlite")).unwrap(), dir)
    }

    /// The whole point: after the move the rows are still found under the new
    /// spelling, so nothing looks unseen and no baseline is re-queued.
    #[test]
    fn rows_follow_their_folder_to_a_new_prefix() {
        let (l, dir) = ledger();
        let old = r"\\?\E:\Segra Game Recordings\Clips\WARDOGS";
        let new = r"E:\Segra Game Recordings\Clips\WARDOGS";

        l.record_baseline(
            "f1",
            &[
                (format!(r"{old}\a.mp4"), 10, 1),
                (format!(r"{old}\b.mp4"), 20, 2),
            ],
            None,
        )
        .unwrap();

        assert_eq!(l.rewrite_path_prefix("f1", old, new).unwrap(), 2);

        let paths: Vec<String> = l.recent(10).unwrap().into_iter().map(|r| r.path).collect();
        assert!(paths.contains(&format!(r"{new}\a.mp4")), "{paths:?}");
        assert!(paths.contains(&format!(r"{new}\b.mp4")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with(r"\\?\")), "a row kept the old prefix");

        // Still baseline: a rename is not a reason to upload anything.
        assert!(l.recent(10).unwrap().iter().all(|r| r.state == FileState::Baseline));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another folder's rows are not swept along by a shared prefix.
    #[test]
    fn only_the_named_folder_moves() {
        let (l, dir) = ledger();
        let old = r"\\?\E:\Clips";
        l.record_baseline("f1", &[(format!(r"{old}\one.mp4"), 1, 1)], None).unwrap();
        l.record_baseline("f2", &[(format!(r"{old}\two.mp4"), 1, 1)], None).unwrap();

        assert_eq!(l.rewrite_path_prefix("f1", old, r"E:\Clips").unwrap(), 1);

        let rows = l.recent(10).unwrap();
        let f2 = rows.iter().find(|r| r.folder_id == "f2").unwrap();
        assert!(f2.path.starts_with(r"\\?\"), "f2 should be untouched: {}", f2.path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path that merely contains the prefix elsewhere is not a match.
    #[test]
    fn only_a_real_prefix_counts() {
        let (l, dir) = ledger();
        l.record_baseline("f1", &[(r"D:\other\file.mp4".to_string(), 1, 1)], None).unwrap();
        assert_eq!(l.rewrite_path_prefix("f1", r"\\?\E:\Clips", r"E:\Clips").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod claim_order_tests {
    use super::*;

    fn ledger() -> (Ledger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("firesync-claim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Ledger::open(&dir.join("l.sqlite")).unwrap(), dir)
    }

    /// A file part-way through its retries must not wait behind the whole
    /// backlog.
    ///
    /// The queue tells the person "Retrying in 2s (attempt 1 of 8)", and with a
    /// folder of clips still to send that promise was being broken by the
    /// ordering: never-tried rows sorted first, so a retry sat behind every one
    /// of them. Two at a time and a few hundred megabytes each, that is hours —
    /// long enough that the retry looked like it had simply never fired.
    #[test]
    fn a_due_retry_is_claimed_before_the_untried_backlog() {
        let (l, dir) = ledger();

        // One file that has already been attempted and is due again.
        l.observe("f1", "/w/first.mp4", 10, 1, None).unwrap();
        let first = l.claim(1, &[]).unwrap().pop().unwrap();
        l.reschedule(first.id, "The server answered 502.", now() - 1).unwrap();

        // Then a backlog arrives behind it.
        for i in 0..50 {
            l.observe("f1", &format!("/w/backlog{i}.mp4"), 10, 1, None).unwrap();
        }

        let next = l.claim(1, &[]).unwrap();
        assert_eq!(
            next.first().map(|c| c.path.as_str()),
            Some("/w/first.mp4"),
            "the retry that was already due should go before files never tried"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retry that is not due yet must not be claimed early, backlog or not.
    #[test]
    fn a_retry_that_is_not_due_yet_waits() {
        let (l, dir) = ledger();

        l.observe("f1", "/w/first.mp4", 10, 1, None).unwrap();
        let first = l.claim(1, &[]).unwrap().pop().unwrap();
        l.reschedule(first.id, "backing off", now() + 3600).unwrap();

        l.observe("f1", "/w/fresh.mp4", 10, 1, None).unwrap();

        let next = l.claim(2, &[]).unwrap();
        let paths: Vec<&str> = next.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["/w/fresh.mp4"], "a retry due in an hour is not due now");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod mark_tests {
    use super::*;

    fn ledger() -> (Ledger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("firesync-marks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Ledger::open(&dir.join("l.sqlite")).unwrap(), dir)
    }

    #[test]
    fn a_folder_with_no_mark_says_so() {
        let (l, dir) = ledger();
        assert_eq!(l.folder_mark("f1").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hold_waits_for_the_next_scan_and_the_scan_clears_it() {
        let (l, dir) = ledger();
        l.mark_watched("f1", 100).unwrap();
        l.hold_next_scan("f1", "Arrived while paused").unwrap();
        assert_eq!(
            l.folder_mark("f1").unwrap(),
            Some(FolderMark { watched_through: 100, hold_reason: Some("Arrived while paused".into()) }),
            "holding should not move the mark"
        );

        l.mark_watched("f1", 200).unwrap();
        assert_eq!(
            l.folder_mark("f1").unwrap(),
            Some(FolderMark { watched_through: 200, hold_reason: None })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn held_files_are_told_apart_and_listed_first() {
        let (l, dir) = ledger();
        l.record_baseline("f1", &[("/w/old.mp4".into(), 1, 10)], None).unwrap();
        l.record_baseline(
            "f1",
            &[("/w/new-a.mp4".into(), 1, 5), ("/w/new-b.mp4".into(), 1, 6)],
            Some("Arrived while paused"),
        )
        .unwrap();

        let held = l.held_files("f1").unwrap();
        assert_eq!(held.len(), 2, "{held:?}");
        assert!(held.iter().all(|(_, reason)| reason == "Arrived while paused"));
        let order: Vec<String> = l.baseline_files("f1").unwrap().into_iter().map(|r| r.path).collect();
        assert_eq!(order, vec!["/w/new-b.mp4", "/w/new-a.mp4", "/w/old.mp4"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_file_waits_until_it_is_asked_for_and_stays_asked_for() {
        let (l, dir) = ledger();
        let see = |size, verdict| {
            l.observe_with("f1", "/w/a.mp4", size, 1, verdict, Some("Waiting for you")).unwrap()
        };

        assert_eq!(see(10, None), Outcome::Waiting);
        assert_eq!(see(10, None), Outcome::Held, "the same event twice is not news");
        assert!(l.claim(5, &[]).unwrap().is_empty(), "nothing asked for it");

        // Trimmed in place while it waited: still waiting, at its new size.
        assert_eq!(see(8, None), Outcome::Waiting);
        assert_eq!(l.baseline_files("f1").unwrap()[0].size, 8);

        assert_eq!(l.promote_baseline("f1", &["/w/a.mp4".into()]).unwrap(), 1);
        assert_eq!(see(7, None), Outcome::Requeued, "a change does not take back the asking");
        assert_eq!(l.claim(5, &[]).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rule_still_skips_in_a_folder_that_holds() {
        let (l, dir) = ledger();
        let outcome =
            l.observe_with("f1", "/w/a.mp4", 1, 1, Some("Under 5.0 MB"), Some("Waiting for you"));
        assert_eq!(outcome.unwrap(), Outcome::Skipped);
        assert!(l.held_files("f1").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name reused after an upload is a new clip, and waits like one.
    #[test]
    fn a_new_clip_under_an_uploaded_one_s_name_waits() {
        let (l, dir) = ledger();
        l.observe("f1", "/w/a.mp4", 10, 1, None).unwrap();
        let id = l.claim(1, &[]).unwrap()[0].id;
        l.mark_done(id, None).unwrap();

        let outcome = l.observe_with("f1", "/w/a.mp4", 20, 2, None, Some("Waiting for you"));
        assert_eq!(outcome.unwrap(), Outcome::Waiting);
        assert_eq!(l.file(id).unwrap().unwrap().state, FileState::Baseline);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgetting_a_folder_forgets_its_mark() {
        let (l, dir) = ledger();
        l.mark_watched("f1", 100).unwrap();
        l.forget_folder("f1").unwrap();
        assert_eq!(l.folder_mark("f1").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_files_carry_what_was_recorded() {
        let (l, dir) = ledger();
        l.record_baseline("f1", &[("/w/a.mp4".into(), 42, 7)], None).unwrap();
        let known = l.known_files("f1").unwrap();
        assert_eq!(known.get("/w/a.mp4"), Some(&(42, 7)));
        assert!(l.known_files("f2").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Which part of the activity feed is being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityTab {
    All,
    Progress,
    Attention,
    Finished,
}

impl ActivityTab {
    fn as_str(self) -> &'static str {
        match self {
            ActivityTab::All => "all",
            ActivityTab::Progress => "progress",
            ActivityTab::Attention => "attention",
            ActivityTab::Finished => "finished",
        }
    }
}

/// What narrows the feed besides the tab.
#[derive(Debug, Default, Clone)]
pub struct ActivityFilter {
    /// Part of a file name. Matched case-insensitively, as typed: `%` and `_`
    /// mean themselves.
    pub name: Option<String>,
    pub folder_id: Option<String>,
}

/// Counts for each tab under the current filter, and what has been uploaded.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityCounts {
    pub all: i64,
    pub progress: i64,
    pub attention: i64,
    pub finished: i64,
    pub uploaded_files: i64,
    pub uploaded_bytes: i64,
}

/// A file's name, from its path, in SQL: everything after the last separator.
/// `rtrim(p, x)` strips from the end every character that appears in `x`, and
/// `x` is the path with its separators taken out — so what is left is the
/// directory part, which is then cut off the front.
const NAME_SQL: &str = r"replace(replace(path, '\', '/'), rtrim(replace(path, '\', '/'), replace(replace(path, '\', '/'), '/', '')), '')";

/// The feed never shows baseline rows: those are files that were already in a
/// folder when it was added, or held for review, and they live in the backlog.
/// Listing them here made a folder of old clips look like a folder of uploads.
fn activity_where() -> String {
    format!(
        "state != 'baseline'
         AND (?1 IS NULL OR folder_id = ?1)
         AND (?2 IS NULL OR {NAME_SQL} LIKE ?2 ESCAPE '\\')"
    )
}

fn like_pattern(name: Option<&str>) -> Option<String> {
    let name = name.map(str::trim).filter(|n| !n.is_empty())?;
    let escaped = name.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    Some(format!("%{escaped}%"))
}

impl Ledger {
    /// The newest `limit` rows of one tab of the activity feed.
    ///
    /// No cursor: the window refreshes every few seconds by asking again for as
    /// many rows as it has loaded, so "show more" is a bigger limit.
    pub fn activity_page(
        &self,
        tab: ActivityTab,
        filter: &ActivityFilter,
        limit: i64,
    ) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {ROW_COLUMNS} FROM files
              WHERE {}
                AND (?3 = 'all'
                     OR (?3 = 'progress' AND state IN ('queued', 'uploading'))
                     OR (?3 = 'attention' AND state = 'failed')
                     OR (?3 = 'finished' AND state IN ('done', 'duplicate', 'skipped')))
              ORDER BY updated_at DESC, id DESC
              LIMIT ?4",
            activity_where()
        );
        let mut stmt = conn.prepare(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![
                    filter.folder_id,
                    like_pattern(filter.name.as_deref()),
                    tab.as_str(),
                    limit
                ],
                file_row,
            )
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Every tab's count under `filter`, and the uploaded totals — from the
    /// ledger, rather than summed over whatever page the window has loaded.
    pub fn activity_counts(&self, filter: &ActivityFilter) -> Result<ActivityCounts> {
        let conn = self.lock();
        let sql = format!(
            "SELECT COUNT(*),
                    COALESCE(SUM(state IN ('queued', 'uploading')), 0),
                    COALESCE(SUM(state = 'failed'), 0),
                    COALESCE(SUM(state IN ('done', 'duplicate', 'skipped')), 0),
                    COALESCE(SUM(state = 'done'), 0),
                    COALESCE(SUM(CASE WHEN state = 'done' THEN size ELSE 0 END), 0)
               FROM files WHERE {}",
            activity_where()
        );
        conn.query_row(
            &sql,
            params![filter.folder_id, like_pattern(filter.name.as_deref())],
            |r| {
                Ok(ActivityCounts {
                    all: r.get(0)?,
                    progress: r.get(1)?,
                    attention: r.get(2)?,
                    finished: r.get(3)?,
                    uploaded_files: r.get(4)?,
                    uploaded_bytes: r.get(5)?,
                })
            },
        )
        .map_err(db_err)
    }

    pub fn file(&self, id: i64) -> Result<Option<FileRow>> {
        let conn = self.lock();
        conn.query_row(
            &format!("SELECT {ROW_COLUMNS} FROM files WHERE id = ?1"),
            params![id],
            file_row,
        )
        .optional()
        .map_err(db_err)
    }

    /// Back into the queue now: attempts reset, no wait. For a failed file,
    /// and for one waiting out its backoff. Anything else is refused, which is
    /// the answer `false` gives.
    pub fn retry_now(&self, id: i64) -> Result<bool> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE files SET state = 'queued', attempts = 0, next_try_at = NULL,
                        reason = NULL, updated_at = ?1
                  WHERE id = ?2 AND state IN ('failed', 'queued')",
                params![now(), id],
            )
            .map_err(db_err)?;
        Ok(changed > 0)
    }

    /// Somebody decided this file should not upload.
    pub fn skip_by_user(&self, id: i64, reason: &str) -> Result<bool> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE files SET state = 'skipped', reason = ?1, next_try_at = NULL,
                        updated_at = ?2
                  WHERE id = ?3 AND state IN ('queued', 'failed')",
                params![reason, now(), id],
            )
            .map_err(db_err)?;
        Ok(changed > 0)
    }

    /// An upload somebody stopped part-way. Its chunk progress is kept, so
    /// uploading it anyway later carries on from there.
    pub fn stop_by_user(&self, id: i64, reason: &str) -> Result<bool> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE files SET state = 'skipped', reason = ?1, updated_at = ?2
                  WHERE id = ?3 AND state = 'uploading'",
                params![reason, now(), id],
            )
            .map_err(db_err)?;
        Ok(changed > 0)
    }

    /// Queue a skipped file regardless of why it was skipped. The queue does
    /// not re-check a folder's rules, so this is also how one clip gets past a
    /// size floor.
    pub fn upload_anyway(&self, id: i64) -> Result<bool> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE files SET state = 'queued', attempts = 0, next_try_at = NULL,
                        reason = NULL, updated_at = ?1
                  WHERE id = ?2 AND state = 'skipped'",
                params![now(), id],
            )
            .map_err(db_err)?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    fn ledger() -> (Ledger, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("firesync-activity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Ledger::open(&dir.join("l.sqlite")).unwrap(), dir)
    }

    fn id_of(l: &Ledger, path: &str) -> i64 {
        l.recent(100).unwrap().into_iter().find(|r| r.path == path).unwrap().id
    }

    fn names(rows: Vec<FileRow>) -> Vec<String> {
        rows.into_iter().map(|r| r.path.rsplit(['/', '\\']).next().unwrap().to_string()).collect()
    }

    fn filter(name: Option<&str>, folder: Option<&str>) -> ActivityFilter {
        ActivityFilter { name: name.map(str::to_string), folder_id: folder.map(str::to_string) }
    }

    /// A few of each state, across two folders, one on a Windows path.
    fn populated() -> (Ledger, std::path::PathBuf) {
        let (l, dir) = ledger();
        l.record_baseline("f1", &[("/clips/VALORANT/old_one.mp4".into(), 5, 1)], None).unwrap();
        l.observe("f1", "/clips/VALORANT/ace.mp4", 100, 1, None).unwrap();
        l.observe("f1", "/clips/VALORANT/100%_real.mp4", 200, 1, None).unwrap();
        l.observe("f1", "/clips/VALORANT/thumb.mp4", 1, 1, Some("Under 5.0 MB")).unwrap();
        l.observe("f2", r"E:\Recordings\ARC\extraction.mp4", 300, 1, None).unwrap();
        let ace = id_of(&l, "/clips/VALORANT/ace.mp4");
        l.mark_done(ace, None).unwrap();
        let arc = id_of(&l, r"E:\Recordings\ARC\extraction.mp4");
        l.mark_failed(arc, "No game named that").unwrap();
        (l, dir)
    }

    #[test]
    fn the_feed_leaves_baseline_rows_to_the_backlog() {
        let (l, dir) = populated();
        let all = names(l.activity_page(ActivityTab::All, &ActivityFilter::default(), 100).unwrap());
        assert!(!all.contains(&"old_one.mp4".to_string()), "{all:?}");
        assert_eq!(all.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tabs_hold_what_their_names_say() {
        let (l, dir) = populated();
        let f = ActivityFilter::default();
        assert_eq!(names(l.activity_page(ActivityTab::Attention, &f, 100).unwrap()), vec!["extraction.mp4"]);
        assert_eq!(names(l.activity_page(ActivityTab::Progress, &f, 100).unwrap()), vec!["100%_real.mp4"]);
        let mut finished = names(l.activity_page(ActivityTab::Finished, &f, 100).unwrap());
        finished.sort();
        assert_eq!(finished, vec!["ace.mp4", "thumb.mp4"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches_the_file_name_not_the_folder_it_is_in() {
        let (l, dir) = populated();
        let by = |q| names(l.activity_page(ActivityTab::All, &filter(Some(q), None), 100).unwrap());
        assert!(by("VALORANT").is_empty(), "the folder name is not the file name");
        assert_eq!(by("EXTRACT"), vec!["extraction.mp4"], "Windows paths, any case");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wildcards_typed_into_search_mean_themselves() {
        let (l, dir) = populated();
        let by = |q| names(l.activity_page(ActivityTab::All, &filter(Some(q), None), 100).unwrap());
        assert_eq!(by("100%"), vec!["100%_real.mp4"]);
        assert_eq!(by("%"), vec!["100%_real.mp4"], "a bare % is a percent sign, not everything");
        assert!(by("a_e").is_empty(), "_ is an underscore, not any one character");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_come_from_the_ledger_and_follow_the_filter() {
        let (l, dir) = populated();
        assert_eq!(
            l.activity_counts(&ActivityFilter::default()).unwrap(),
            ActivityCounts { all: 4, progress: 1, attention: 1, finished: 2, uploaded_files: 1, uploaded_bytes: 100 }
        );
        assert_eq!(l.activity_counts(&filter(None, Some("f2"))).unwrap().all, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_action_applies_only_where_it_makes_sense() {
        let (l, dir) = populated();
        let failed = id_of(&l, r"E:\Recordings\ARC\extraction.mp4");
        let done = id_of(&l, "/clips/VALORANT/ace.mp4");
        let skipped = id_of(&l, "/clips/VALORANT/thumb.mp4");

        assert!(!l.retry_now(done).unwrap(), "a finished upload cannot be retried");
        assert!(!l.upload_anyway(done).unwrap());
        assert!(!l.skip_by_user(done, "Skipped by you").unwrap());
        assert!(!l.stop_by_user(failed, "Stopped by you").unwrap(), "only a running upload stops");

        assert!(l.retry_now(failed).unwrap());
        assert_eq!(l.file(failed).unwrap().unwrap().state, FileState::Queued);
        assert!(l.skip_by_user(failed, "Skipped by you").unwrap());
        assert_eq!(l.file(failed).unwrap().unwrap().reason.as_deref(), Some("Skipped by you"));

        assert!(l.upload_anyway(skipped).unwrap());
        let row = l.file(skipped).unwrap().unwrap();
        assert_eq!((row.state, row.reason), (FileState::Queued, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stopped_upload_keeps_its_parts_for_later() {
        let (l, dir) = ledger();
        l.observe("f1", "/clips/big.mp4", 3 << 30, 1, None).unwrap();
        let claim = l.claim(1, &[]).unwrap().pop().unwrap();
        l.begin_chunks(claim.id, "set-1", 96).unwrap();
        l.advance_chunks(claim.id, 40).unwrap();

        assert!(l.stop_by_user(claim.id, "Stopped by you").unwrap());
        assert!(l.upload_anyway(claim.id).unwrap());
        let parts = l.chunk_state(claim.id).unwrap();
        assert_eq!((parts.check_sum.as_deref(), parts.chunks_done), (Some("set-1"), 40));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

impl Ledger {
    /// The newest uploads that have a page to open, for the tray. Duplicates
    /// count: the library already had them, so the page is there.
    pub fn recent_finished(&self, limit: i64) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ROW_COLUMNS} FROM files
                  WHERE state IN ('done', 'duplicate') AND content_hash IS NOT NULL
                  ORDER BY updated_at DESC, id DESC LIMIT ?1"
            ))
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![limit], file_row)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }
}

#[cfg(test)]
mod recent_finished_tests {
    use super::*;

    #[test]
    fn only_finished_uploads_with_a_page_come_back_newest_first() {
        let dir = std::env::temp_dir().join(format!("firesync-recent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let l = Ledger::open(&dir.join("l.sqlite")).unwrap();
        for name in ["a", "b", "c", "d"] {
            l.observe("f1", &format!("/w/{name}.mp4"), 1, 1, None).unwrap();
        }
        let id = |name: &str| l.recent(10).unwrap().into_iter().find(|r| r.path.ends_with(name)).unwrap().id;
        let (a, b, c) = (id("a.mp4"), id("b.mp4"), id("c.mp4"));
        l.record_hash(a, "aaaa").unwrap();
        l.mark_done(a, None).unwrap();
        l.record_hash(b, "bbbb").unwrap();
        l.mark_duplicate(b, None).unwrap();
        // Done, but the hash never got recorded: nothing to link to.
        l.mark_done(c, None).unwrap();
        // d is still queued.

        let paths: Vec<String> = l.recent_finished(10).unwrap().into_iter().map(|r| r.path).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"/w/a.mp4".to_string()) && paths.contains(&"/w/b.mp4".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
