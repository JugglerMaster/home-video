// Database module (SQLite via rusqlite, FTS5 search).
//
// S1: schema (videos, playlists, playlist_items, FTS5 virtual table).
// S2: video insert/list/dedupe helpers.
// S4: FTS5 search wired into Library (sync triggers added there).
//
// See SPEC.md §9.

use std::time::SystemTime;

use rusqlite::{params, Connection};
use rand::Rng;
use serde::Serialize;

/// Normalize a comma-separated tags string into a sorted, deduplicated,
/// lowercase list. Empty/whitespace entries are dropped.
fn normalize_tags(tags: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for part in tags.split(',') {
        let t = part.trim().to_lowercase();
        if !t.is_empty() && seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out.sort();
    out
}

/// A tag term as stored in the taxonomy table.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Tag {
    pub name: String,
    pub count: u64,
}

/// A folder — a named group videos can be filed into (at most one per video).
/// Folders nest: `parent_id` is the containing folder, NULL for top level.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Folder {
    pub id: u64,
    pub name: String,
    pub parent_id: Option<u64>,
    pub created_at: String,
    pub count: u64,
}

/// The SQLite connection for home-video.
pub struct Db {
    conn: Connection,
}

/// A video as stored in the `videos` table.
#[derive(Clone, Debug)]
pub struct Video {
    pub id: u64,
    pub fingerprint: String,
    pub path: String,
    pub title: String,
    pub description: String,
    pub tags: String,
    pub duration: f64,
    pub resolution: String,
    pub codec: String,
    pub size: i64,
    pub bitrate: i64,
    pub created_at: String,
    pub updated_at: String,
    pub hls_m3u8: String,
    pub thumbnail_path: String,
    pub playback_position: f64,
    pub favorite: bool,
    pub audio_path: String,
    pub folder_id: Option<u64>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A remote conversion job — the unit of work a remote helper will lease and run.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RemoteConversionJob {
    pub id: u64,
    pub video_id: u64,
    pub status: String,
    pub worker_id: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub progress_text: Option<String>,
    pub progress_pct: Option<f64>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn now() -> String {
    let t = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{}.{}", t.as_secs(), t.subsec_millis())
}

/// One persisted notification row — the durable, server-side source of truth
/// for "this import finished" / "this import failed" / "this import was
/// cancelled" entries. Exactly one row per video (or per orphan job) is kept
/// in `notifications`, so both notification surfaces (the banner and the
/// Conversion Queue) can load the same list.
#[derive(Clone, Debug, Serialize)]
pub struct Notification {
    pub id: u64,
    pub video_id: Option<u64>,
    pub job_id: Option<u64>,
    /// "done" | "failed" | "cancelled"
    pub kind: String,
    pub title: String,
    pub error: Option<String>,
    pub dismissed_at: Option<String>,
    pub source_path: Option<String>,
    pub source_exists: bool,
    pub playable: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// A playlist as stored in the `playlists` table.
#[derive(Clone, Debug)]
pub struct Playlist {
    pub id: u64,
    pub name: String,
    pub source: String,
    pub youtube_url: Option<String>,
    pub created_at: String,
}


impl Db {
    /// Open (or create) the database at `path`.
    pub fn new(path: &std::path::Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        // Enforce foreign keys.
        conn.execute("PRAGMA foreign_keys = ON", [])?;
        Ok(Db { conn })
    }

    /// Create the schema (idempotent). New columns are added via `ALTER TABLE`
    /// only when absent, so existing databases migrate in place.
    pub fn create_schema(&self) -> anyhow::Result<()> {
        let tables = r#"CREATE TABLE IF NOT EXISTS videos (
                id             INTEGER PRIMARY KEY AUTOINCREMENT,
                fingerprint    TEXT NOT NULL UNIQUE,
                path           TEXT NOT NULL,
                title          TEXT NOT NULL DEFAULT '',
                description    TEXT NOT NULL DEFAULT '',
                tags           TEXT NOT NULL DEFAULT '',
                duration       REAL,
                resolution     TEXT,
                codec          TEXT,
                size           INTEGER,
                bitrate        INTEGER,
                created_at     TEXT NOT NULL,
                updated_at     TEXT NOT NULL,
                hls_m3u8       TEXT,
                thumbnail_path TEXT,
                playback_position REAL NOT NULL DEFAULT 0,
                favorite       INTEGER NOT NULL DEFAULT 0
            ); CREATE TABLE IF NOT EXISTS playlists (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                name        TEXT NOT NULL,
                source      TEXT NOT NULL DEFAULT 'manual',
                youtube_url TEXT,
                created_at  TEXT NOT NULL
            ); CREATE TABLE IF NOT EXISTS playlist_items (
                playlist_id INTEGER NOT NULL,
                video_id    INTEGER NOT NULL,
                position    INTEGER NOT NULL,
                PRIMARY KEY (playlist_id, video_id),
                FOREIGN KEY (playlist_id) REFERENCES playlists(id),
                FOREIGN KEY (video_id) REFERENCES videos(id)
            ); CREATE TABLE IF NOT EXISTS tags (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                name       TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL
            ); CREATE TABLE IF NOT EXISTS folders (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                name       TEXT NOT NULL,
                parent_id  INTEGER,
                created_at TEXT NOT NULL
            ); CREATE TABLE IF NOT EXISTS queue (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id   INTEGER NOT NULL,
                position   INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (video_id) REFERENCES videos(id) ON DELETE CASCADE
            ); CREATE TABLE IF NOT EXISTS conversion_jobs (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id      INTEGER NOT NULL,
                status        TEXT NOT NULL DEFAULT 'pending',
                worker_id     TEXT,
                lease_token   TEXT UNIQUE,
                lease_expires_at INTEGER,
                progress_text TEXT,
                progress_pct  REAL,
                error         TEXT,
                created_at    TEXT NOT NULL,
                updated_at    TEXT NOT NULL,
                FOREIGN KEY (video_id) REFERENCES videos(id) ON DELETE CASCADE
            ); CREATE TABLE IF NOT EXISTS admin_sessions (
                token      TEXT PRIMARY KEY NOT NULL,
                expires_at INTEGER NOT NULL
            ); CREATE TABLE IF NOT EXISTS notifications (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id        INTEGER NULL,
                job_id          INTEGER NULL,
                kind            TEXT NOT NULL,
                title           TEXT NOT NULL DEFAULT '',
                error           TEXT,
                dismissed_at    TEXT,
                source_path     TEXT,
                source_exists   INTEGER NOT NULL DEFAULT 0,
                playable        INTEGER NOT NULL DEFAULT 0,
                created_at      TEXT NOT NULL,
                updated_at      TEXT NOT NULL
            );"#;
        self.conn.execute_batch(tables)?;
        // Migrate existing databases: add new columns if they are missing.
        self.add_column_if_missing("videos", "playback_position", "REAL NOT NULL DEFAULT 0")?;
        self.add_column_if_missing("videos", "favorite", "INTEGER NOT NULL DEFAULT 0")?;
        self.add_column_if_missing("videos", "audio_path", "TEXT")?;
        // Folders: videos.folder_id (NULL = unfiled). A video belongs to at
        // most one folder; the folder row itself lives in `folders`. Folders
        // nest via folders.parent_id (NULL = top level).
        self.add_column_if_missing("videos", "folder_id", "INTEGER")?;
        self.add_column_if_missing("folders", "parent_id", "INTEGER")?;
        // YouTube dedupe: the id a video was imported from. The content
        // fingerprint includes the file mtime, so it cannot recognise a
        // re-downloaded copy — this id can (used by playlist imports to
        // skip videos already in the library before downloading).
        self.add_column_if_missing("videos", "youtube_id", "TEXT")?;
        // Legacy: the old collections feature was replaced by folders.
        self.conn.execute("DROP TABLE IF EXISTS collection_items", [])?;
        self.conn.execute("DROP TABLE IF EXISTS collections", [])?;
        // Create indexes (after migration, so existing DBs have the columns).
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_queue_video ON queue(video_id)", [])?;
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_conversion_jobs_video ON conversion_jobs(video_id)", [])?;
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_conversion_jobs_expires ON conversion_jobs(lease_expires_at)", [])?;
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_videos_favorite ON videos(favorite)", [])?;
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_videos_folder ON videos(folder_id)", [])?;
        self.conn.execute("CREATE INDEX IF NOT EXISTS idx_videos_youtube_id ON videos(youtube_id)", [])?;
        // Notifications: one row per video (or per orphan job) so dismissal is
        // persisted server-side and both notification surfaces load the same
        // list. Partial unique indexes on video_id / job_id keep the rows
        // unique per resource; rows with NULL references are not covered.
        self.conn.execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_notifications_video ON notifications(video_id) WHERE video_id IS NOT NULL", [])?;
        self.conn.execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_notifications_job ON notifications(job_id) WHERE job_id IS NOT NULL", [])?;
        // Orphan rows are keyed by source_path so a stale .part/.ytdl file
        // stays a single durable notification row across restarts.
        self.conn.execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_notifications_source ON notifications(source_path) WHERE source_path IS NOT NULL", [])?;
        // FTS5 virtual table (S4).
        self.conn.execute("DROP TABLE IF EXISTS videos_fts", [])?;
        self.conn.execute(
            "CREATE VIRTUAL TABLE videos_fts USING fts5(title, tags, description)",
            [],
        )?;
        self.conn.execute("DROP TRIGGER IF EXISTS videos_fts_ins", [])?;
        self.conn.execute(
            "CREATE TRIGGER videos_fts_ins AFTER INSERT ON videos FOR EACH ROW BEGIN INSERT INTO videos_fts(rowid, title, tags, description) VALUES (new.id, new.title, new.tags, new.description); END",
            [],
        )?;
        self.conn.execute("DROP TRIGGER IF EXISTS videos_fts_del", [])?;
        self.conn.execute(
            "CREATE TRIGGER videos_fts_del AFTER DELETE ON videos FOR EACH ROW BEGIN DELETE FROM videos_fts WHERE rowid = old.id; END",
            [],
        )?;
        self.conn.execute("DROP TRIGGER IF EXISTS videos_fts_upd", [])?;
        self.conn.execute(
            "CREATE TRIGGER videos_fts_upd AFTER UPDATE ON videos FOR EACH ROW BEGIN DELETE FROM videos_fts WHERE rowid = new.id; INSERT INTO videos_fts(rowid, title, tags, description) VALUES (new.id, new.title, new.tags, new.description); END",
            [],
        )?;
        // Rebuild the FTS index so existing rows are searchable (S4).
        self.backfill_fts()?;
        // Backfill the tags taxonomy from existing free-text tags (S10).
        self.backfill_tags()?;
        Ok(())
    }

    /// Add a column to `table` if it is not already present. No-op (and no
    /// error) when the column already exists, so migrations are idempotent.
    /// Create the tags taxonomy and backfill it from existing free-text tags
    /// (idempotent).
    pub fn backfill_tags(&self) -> anyhow::Result<()> {
        self.sync_tag_rows()?;
        Ok(())
    }

    fn add_column_if_missing(&self, table: &str, column: &str, type_def: &str) -> anyhow::Result<()> {
        let mut stmt = self.conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
        let rows = stmt.query_map([], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        let exists = out.iter().any(|c| c == column);
        if !exists {
            self.conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {type_def}"), [])?;
        }
        Ok(())
    }

    /// Insert a video. Returns the new row id.
    pub fn insert_video(&self, video: &Video) -> anyhow::Result<u64> {
        self.conn.execute(
            "INSERT INTO videos (
                fingerprint, path, title, description, tags,
                duration, resolution, codec, size, bitrate,
                created_at, updated_at, hls_m3u8, thumbnail_path, audio_path
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                video.fingerprint,
                video.path,
                video.title,
                video.description,
                video.tags,
                video.duration,
                video.resolution,
                video.codec,
                video.size,
                video.bitrate,
                video.created_at,
                video.updated_at,
                video.hls_m3u8,
                video.thumbnail_path,
                video.audio_path,
            ],
        )?;
        Ok(self.conn.last_insert_rowid() as u64)
    }

    /// List all videos, optionally sorted by a whitelisted column.
    /// `sort` is one of `date`, `duration`, `size`, `title` (default `date`);
    /// `order` is `asc` or `desc` (default `desc`).
    pub fn get_videos_sorted(&self, sort: &str, order: &str) -> anyhow::Result<Vec<Video>> {
        let col = match sort {
            "date" => "created_at",
            "duration" => "COALESCE(duration, 0)",
            "size" => "COALESCE(size, 0)",
            "title" => "title",
            _ => "created_at",
        };
        let ord = if order == "asc" { "ASC" } else { "DESC" };
        let sql = format!("SELECT * FROM videos ORDER BY {} {}", col, ord);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get(13)?,
                thumbnail_path: row.get(14)?,
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Rebuild the FTS5 index from the `videos` table. Called on schema
    /// upgrade (S4) so existing rows are searchable.
    pub fn backfill_fts(&self) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO videos_fts(rowid, title, tags, description) SELECT id, title, tags, description FROM videos",
            [],
        )?;
        Ok(())
    }

    /// Full-text search over title, tags, description. Returns matching
    /// videos (most-relevant first).
    pub fn search_videos(&self, query: &str) -> anyhow::Result<Vec<Video>> {
        let mut stmt = self.conn.prepare(
            "SELECT v.* FROM videos v JOIN videos_fts fts ON v.id = fts.rowid WHERE videos_fts MATCH ?1 ORDER BY rank",
        )?;
        let rows = stmt.query_map(params![query], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get(13)?,
                thumbnail_path: row.get(14)?,
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return the playlist id a video belongs to (if any).
    pub fn get_playlist_id_for_video(&self, video_id: u64) -> Option<u64> {
        let mut stmt = self.conn.prepare(
            "SELECT playlist_id FROM playlist_items WHERE video_id = ?1 LIMIT 1",
        ).ok()?;
        let mut rows = stmt.query_map(params![video_id], |row| row.get::<_, u64>(0)).ok()?;
        rows.next().and_then(|r| r.ok())
    }

    /// Update a video's title, description, and tags (and `updated_at`).
    pub fn update_video(&self, id: u64, title: &str, description: &str, tags: &str) -> anyhow::Result<()> {
        let mut stmt = self.conn.prepare(
            "UPDATE videos SET title = ?1, description = ?2, tags = ?3, updated_at = ?4 WHERE id = ?5",
        )?;
        stmt.execute(params![title, description, tags, now(), id])?;
        self.sync_tag_rows()?;
        Ok(())
    }

    /// Toggle a video's favorite flag.
    pub fn toggle_favorite(&self, id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET favorite = 1 - favorite, updated_at = ?1 WHERE id = ?2",
            params![now(), id],
        )?;
        Ok(())
    }

    /// Update a video's playback position (and `updated_at`).
    pub fn update_position(&self, id: u64, position: f64) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET playback_position = ?1, updated_at = ?2 WHERE id = ?3",
            params![position, now(), id],
        )?;
        Ok(())
    }

    /// Add a video to the queue (position = next). Returns the new row id.
    pub fn add_to_queue(&self, video_id: u64) -> anyhow::Result<u64> {
        self.conn.execute(
            "INSERT INTO queue (video_id, position, created_at) VALUES (?1, ?2, ?3)",
            params![video_id, self.next_queue_position(), now()],
        )?;
        Ok(self.conn.last_insert_rowid() as u64)
    }

    /// The next position in the queue (max position + 1, or 1 if empty).
    fn next_queue_position(&self) -> i64 {
        let mut stmt = match self.conn.prepare("SELECT COALESCE(MAX(position), 0) FROM queue") {
            Ok(s) => s,
            Err(_) => return 1,
        };
        let max: i64 = stmt.query_row([], |row| row.get(0)).unwrap_or_default();
        max + 1
    }

    /// Get the queue, in position order.
    pub fn get_queue(&self) -> anyhow::Result<Vec<Video>> {
        let mut stmt = self.conn.prepare(
            "SELECT v.* FROM queue q JOIN videos v ON v.id = q.video_id ORDER BY q.position ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get(13)?,
                thumbnail_path: row.get(14)?,
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Remove a queue item by id.
    pub fn remove_from_queue(&self, queue_id: u64) -> anyhow::Result<()> {
        self.conn.execute("DELETE FROM queue WHERE id = ?1", params![queue_id])?;
        Ok(())
    }

    /// Remove all queue rows referencing this video (e.g. once the
    /// conversion completes). Returns the number of rows removed.
    pub fn remove_queue_by_video(&self, video_id: u64) -> anyhow::Result<u64> {
        let n = self.conn.execute(
            "DELETE FROM queue WHERE video_id = ?1",
            params![video_id],
        )?;
        Ok(n as u64)
    }

    /// Create a conversion job for a video (if none is active/pending).
    /// Returns the new row id, or `None` if a live job already exists.
    pub fn create_conversion_job(&self, video_id: u64) -> anyhow::Result<Option<u64>> {
        let existing = self.get_active_conversion_job(video_id);
        if existing.is_some() {
            return Ok(None);
        }
        let now = now();
        self.conn.execute(
            "INSERT INTO conversion_jobs (video_id, status, lease_token, lease_expires_at, created_at, updated_at) VALUES (?1, 'pending', NULL, NULL, ?2, ?2)",
            params![video_id, now],
        )?;
        Ok(Some(self.conn.last_insert_rowid() as u64))
    }

    /// The live (pending or leased) job for a video.
    pub fn get_active_conversion_job(&self, video_id: u64) -> Option<RemoteConversionJob> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE video_id = ?1 AND status IN ('pending','leased')"
        ).ok()?;
        let rows = stmt.query_map(params![video_id], |row| {
            Ok(RemoteConversionJob {
                id: row.get(0)?,
                video_id: row.get(1)?,
                status: row.get(2)?,
                worker_id: row.get::<_, Option<String>>(3)?,
                lease_token: row.get::<_, Option<String>>(4)?,
                lease_expires_at: row.get::<_, Option<i64>>(5)?,
                progress_text: row.get::<_, Option<String>>(6)?,
                progress_pct: row.get::<_, Option<f64>>(7)?,
                error: row.get::<_, Option<String>>(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        }).ok()?;
        let mut out = None;
        for r in rows { out = Some(r.ok()?); }
        out
    }

    /// Claim the oldest pending job for any video — lease it and return it.
    /// Returns `None` when there is no pending job.
    pub fn claim_conversion_job(&self, worker_id: &str, lease_seconds: u64) -> anyhow::Result<Option<RemoteConversionJob>> {
        // Oldest pending job.
        let best: Option<RemoteConversionJob> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE status = 'pending' ORDER BY id ASC LIMIT 1"
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(RemoteConversionJob {
                    id: row.get(0)?,
                    video_id: row.get(1)?,
                    status: row.get(2)?,
                    worker_id: row.get::<_, Option<String>>(3)?,
                    lease_token: row.get::<_, Option<String>>(4)?,
                    lease_expires_at: row.get::<_, Option<i64>>(5)?,
                    progress_text: row.get::<_, Option<String>>(6)?,
                    progress_pct: row.get::<_, Option<f64>>(7)?,
                    error: row.get::<_, Option<String>>(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                })
            })?;
            let mut out = None;
            for r in rows { out = Some(r?); }
            out
        };
        let Some(job) = best else { return Ok(None) };

        // Only claim if the job's video is not already done.
        let done = self.get_video_by_id(job.video_id)?
            .map(|v| !v.hls_m3u8.is_empty())
            .unwrap_or(false);
        if done {
            // Mark it done; don't lease.
            self.conn.execute("UPDATE conversion_jobs SET status = 'done', updated_at = ?2 WHERE id = ?1", params![job.id, now()])?;
            return Ok(None);
        }

        let token = {
            let bytes: [u8; 16] = rand::thread_rng().gen();
            hex::encode(bytes)
        };
        let lease_expires = now_unix() + lease_seconds as i64;
        self.conn.execute(
            "UPDATE conversion_jobs SET status = 'leased', worker_id = ?2, lease_token = ?3, lease_expires_at = ?4, updated_at = ?5 WHERE id = ?1",
            params![job.id, worker_id, token, lease_expires, now()],
        )?;
        Ok(self.get_active_conversion_job(job.video_id))
    }

    /// Validate a lease: return the job if it exists, is leased, and the lease is not expired.
    pub fn leased_job_by_token(&self, id: u64, lease_token: &str) -> anyhow::Result<Option<RemoteConversionJob>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE id = ?1 AND lease_token = ?2 AND status = 'leased'"
        )?;
        let rows = stmt.query_map(params![id, lease_token], |row| {
            Ok(RemoteConversionJob {
                id: row.get(0)?,
                video_id: row.get(1)?,
                status: row.get(2)?,
                worker_id: row.get::<_, Option<String>>(3)?,
                lease_token: row.get::<_, Option<String>>(4)?,
                lease_expires_at: row.get::<_, Option<i64>>(5)?,
                progress_text: row.get::<_, Option<String>>(6)?,
                progress_pct: row.get::<_, Option<f64>>(7)?,
                error: row.get::<_, Option<String>>(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })?;
        let mut out = None;
        for r in rows { out = Some(r?); }
        match out {
            Some(j) if j.lease_expires_at.map(|e| e > now_unix()).unwrap_or(false) => Ok(Some(j)),
            _ => Ok(None),
        }
    }

    /// Refresh the lease. Returns new lease_expires_at (epoch seconds).
    pub fn heartbeat_conversion_job(&self, id: u64, lease_token: &str, lease_seconds: u64) -> anyhow::Result<Option<i64>> {
        if self.leased_job_by_token(id, lease_token)?.is_none() { return Ok(None); }
        let new_expires = now_unix() + lease_seconds as i64;
        self.conn.execute(
            "UPDATE conversion_jobs SET lease_expires_at = ?2, updated_at = ?3 WHERE id = ?1 AND status = 'leased'",
            params![id, new_expires, now()],
        )?;
        Ok(Some(new_expires))
    }

    /// Update progress fields. Returns the updated job (or None if the lease is invalid).
    pub fn update_conversion_job_progress(&self, id: u64, lease_token: &str, progress_text: Option<&str>, progress_pct: Option<f64>) -> anyhow::Result<Option<RemoteConversionJob>> {
        if self.leased_job_by_token(id, lease_token)?.is_none() { return Ok(None); }
        let job = self.get_job_by_id(id)?;
        let Some(job) = job else { return Ok(None) };
        let progress_text = progress_text.map(|s| s.into()).or(job.progress_text);
        let progress_pct = progress_pct.or(job.progress_pct);
        self.conn.execute(
            "UPDATE conversion_jobs SET progress_text = ?2, progress_pct = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, progress_text, progress_pct, now()],
        )?;
        Ok(self.get_job_by_id(id).ok().flatten())
    }

    pub fn get_job_by_id(&self, id: u64) -> anyhow::Result<Option<RemoteConversionJob>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE id = ?1"
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(RemoteConversionJob {
                id: row.get(0)?,
                video_id: row.get(1)?,
                status: row.get(2)?,
                worker_id: row.get::<_, Option<String>>(3)?,
                lease_token: row.get::<_, Option<String>>(4)?,
                lease_expires_at: row.get::<_, Option<i64>>(5)?,
                progress_text: row.get::<_, Option<String>>(6)?,
                progress_pct: row.get::<_, Option<f64>>(7)?,
                error: row.get::<_, Option<String>>(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })?;
        let mut out = None;
        for r in rows { out = Some(r?); }
        Ok(out)
    }

    pub fn get_job_by_video(&self, video_id: u64) -> anyhow::Result<Option<RemoteConversionJob>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE video_id = ?1 ORDER BY id DESC LIMIT 1"
        )?;
        let rows = stmt.query_map(params![video_id], |row| {
            Ok(RemoteConversionJob {
                id: row.get(0)?,
                video_id: row.get(1)?,
                status: row.get(2)?,
                worker_id: row.get::<_, Option<String>>(3)?,
                lease_token: row.get::<_, Option<String>>(4)?,
                lease_expires_at: row.get::<_, Option<i64>>(5)?,
                progress_text: row.get::<_, Option<String>>(6)?,
                progress_pct: row.get::<_, Option<f64>>(7)?,
                error: row.get::<_, Option<String>>(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })?;
        let mut out = None;
        for r in rows { out = Some(r?); }
        Ok(out)
    }

    /// Mark the job done. Returns `Ok(true)` if the lease was valid and the row updated.
    pub fn complete_conversion_job(&self, id: u64, lease_token: &str) -> anyhow::Result<bool> {
        if self.leased_job_by_token(id, lease_token)?.is_none() { return Ok(false); }
        self.conn.execute(
            "UPDATE conversion_jobs SET status = 'done', updated_at = ?2 WHERE id = ?1",
            params![id, now()],
        )?;
        Ok(true)
    }

    /// Mark the job failed. Returns `Ok(true)` if the lease was valid.
    pub fn fail_conversion_job(&self, id: u64, lease_token: &str, error: &str) -> anyhow::Result<bool> {
        if self.leased_job_by_token(id, lease_token)?.is_none() { return Ok(false); }
        self.conn.execute(
            "UPDATE conversion_jobs SET status = 'failed', error = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, error, now()],
        )?;
        Ok(true)
    }

    /// Requeue any leased job with an expired lease back to pending. Returns the number requeued.
    pub fn requeue_expired_jobs(&self) -> anyhow::Result<u64> {
        let n = self.conn.execute(
            "UPDATE conversion_jobs SET status = 'pending', worker_id = NULL, lease_token = NULL, lease_expires_at = NULL, updated_at = ?1 WHERE status = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?2",
            params![now(), now_unix()],
        )?;
        Ok(n as u64)
    }

    /// Delete all conversion job rows for a video (used by delete_video). Returns rows deleted.
    pub fn delete_conversion_jobs_by_video(&self, video_id: u64) -> anyhow::Result<u64> {
        let n = self.conn.execute("DELETE FROM conversion_jobs WHERE video_id = ?1", params![video_id])?;
        Ok(n as u64)
    }

    /// A live job for a video — pending or leased. Used by ingest to decide locally vs remote.
    pub fn has_live_job(&self, video_id: u64) -> anyhow::Result<bool> {
        Ok(self.get_active_conversion_job(video_id).is_some())
    }

    /// List live jobs (pending or leased).
    pub fn list_conversion_jobs(&self) -> anyhow::Result<Vec<RemoteConversionJob>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, status, worker_id, lease_token, lease_expires_at, progress_text, progress_pct, error, created_at, updated_at FROM conversion_jobs WHERE status IN ('pending','leased') ORDER BY id ASC"
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RemoteConversionJob {
                id: row.get(0)?,
                video_id: row.get(1)?,
                status: row.get(2)?,
                worker_id: row.get::<_, Option<String>>(3)?,
                lease_token: row.get::<_, Option<String>>(4)?,
                lease_expires_at: row.get::<_, Option<i64>>(5)?,
                progress_text: row.get::<_, Option<String>>(6)?,
                progress_pct: row.get::<_, Option<f64>>(7)?,
                error: row.get::<_, Option<String>>(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows { out.push(r?); }
        Ok(out)
    }

    /// Delete a video row, its playlist items, and anything in the queue
    /// referencing it. Returns the number of rows removed from `videos`
    /// (0 if the video did not exist).
    pub fn delete_video(&self, id: u64) -> anyhow::Result<u64> {
        // Remove playlist items referencing this video.
        self.conn.execute(
            "DELETE FROM playlist_items WHERE video_id = ?1",
            params![id],
        )?;
        // Remove queue entries referencing this video.
        self.conn.execute(
            "DELETE FROM queue WHERE video_id = ?1",
            params![id],
        )?;
        // Remove the video row (FTS sync triggers handle the search index).
        let mut stmt = self.conn.prepare("DELETE FROM videos WHERE id = ?1")?;
        let n: usize = stmt.execute(params![id])?;
        self.sync_tag_rows()?;
        Ok(n as u64)
    }

    /// Get a video by id. Returns `None` if the video does not exist.
    pub fn get_video_by_id(&self, id: u64) -> anyhow::Result<Option<Video>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, fingerprint, path, title, description, tags, duration, resolution, codec, size, bitrate, created_at, updated_at, hls_m3u8, thumbnail_path, playback_position, favorite, audio_path, folder_id FROM videos WHERE id = ?1",
        )?;
        match stmt.query_row(params![id], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get(13)?,
                thumbnail_path: row.get(14)?,
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        }) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("get_video_by_id: {e}")),
        }
    }

    /// Find a video by fingerprint (dedupe check). Returns `None` if the
    /// fingerprint is not yet in the DB.
    pub fn find_by_fingerprint(&self, fp: &str) -> anyhow::Result<Option<u64>> {
        let mut stmt = self.conn.prepare("SELECT id FROM videos WHERE fingerprint = ?1")?;
        match stmt.query_row(params![fp], |row| row.get::<_, u64>(0)) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("find_by_fingerprint: {e}")),
        }
    }

    /// Record the YouTube video id a video was imported from, so future
    /// imports can recognise it before downloading (the fingerprint includes
    /// the file mtime and cannot match a re-downloaded copy).
    pub fn set_youtube_id(&self, video_id: u64, youtube_id: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET youtube_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![youtube_id, now(), video_id],
        )?;
        Ok(())
    }

    /// The video id this YouTube video was already imported as, if any —
    /// the pre-download dedupe check for playlist imports.
    pub fn find_video_by_youtube_id(&self, youtube_id: &str) -> anyhow::Result<Option<u64>> {
        let mut stmt =
            self.conn.prepare("SELECT id FROM videos WHERE youtube_id = ?1 LIMIT 1")?;
        match stmt.query_row(params![youtube_id], |row| row.get::<_, u64>(0)) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("find_video_by_youtube_id: {e}")),
        }
    }

    /// Return videos whose HLS conversion is missing or failed — i.e. rows
    /// with an empty `hls_m3u8`. These need re-conversion (or a re-ingest)
    /// to become playable. Missing `audio_path`/thumbnail is NOT considered
    /// unplayable; only the HLS is required to play.
    pub fn get_unplayable_videos(&self) -> anyhow::Result<Vec<Video>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, fingerprint, path, title, description, tags, duration, resolution, codec, size, bitrate, created_at, updated_at, hls_m3u8, thumbnail_path, playback_position, favorite, audio_path, folder_id FROM videos WHERE hls_m3u8 = '' ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
                thumbnail_path: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Update the hls_m3u8 and thumbnail_path for a video.
    pub fn update_paths(&self, id: u64, hls_m3u8: &str, thumbnail_path: &str, audio_path: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET hls_m3u8 = ?1, thumbnail_path = ?2, audio_path = ?3, updated_at = ?4 WHERE id = ?5",
            params![hls_m3u8, thumbnail_path, audio_path, now(), id],
        )?;
        Ok(())
    }

    /// Insert or update the notification row for a video (or orphan job).
    ///
    /// - If the row already exists for the target id, it is updated. The
    ///   dismissal is preserved only while the row's kind is "done" (a fresh
    ///   done notification that was previously dismissed stays hidden).
    /// - When a failed/cancelled row is created (or re-created), dismissed_at
    ///   is reset to NULL — failed/cancelled notifications are never
    ///   dismissed.
    ///
    /// Returns the row id.
    pub fn upsert_notification(
        &self,
        video_id: Option<u64>,
        job_id: Option<u64>,
        kind: &str,
        title: &str,
        error: Option<&str>,
        source_path: Option<&str>,
        source_exists: bool,
        playable: bool,
    ) -> anyhow::Result<u64> {
        let existing = if let Some(vid) = video_id {
            self.notification_for_video(vid)?
        } else if let Some(jid) = job_id {
            self.notification_for_job(jid)?
        } else {
            None
        };
        let now = now();
        let source_path = source_path.map(|p| p.to_string());
        let source_exists_i = source_exists as i64;
        let playable_i = playable as i64;
        match existing {
            Some(row) => {
                let preserve_dismissal = row.kind == "done" && kind == "done";
                let dismissed_at: Option<String> = if preserve_dismissal {
                    row.dismissed_at.clone()
                } else {
                    None
                };
                self.conn.execute(
                    "UPDATE notifications SET kind = ?1, title = ?2, error = ?3, dismissed_at = ?4, source_path = ?5, source_exists = ?6, playable = ?7, updated_at = ?8 WHERE id = ?9",
                    params![
                        kind,
                        title,
                        error,
                        dismissed_at,
                        source_path,
                        source_exists_i,
                        playable_i,
                        now,
                        row.id,
                    ],
                )?;
                Ok(row.id)
            }
            None => {
                self.conn.execute(
                    "INSERT INTO notifications (video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10)",
                    params![video_id, job_id, kind, title, error, source_path, source_exists_i, playable_i, now, now],
                )?;
                Ok(self.conn.last_insert_rowid() as u64)
            }
        }
    }

    pub fn notification_for_video(&self, video_id: u64) -> anyhow::Result<Option<Notification>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at FROM notifications WHERE video_id = ?1",
        )?;
        let mut rows = stmt.query_map(params![video_id], |row| {
            Ok(Notification {
                id: row.get(0)?,
                video_id: row.get::<_, Option<u64>>(1)?,
                job_id: row.get::<_, Option<u64>>(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                error: row.get::<_, Option<String>>(5)?,
                dismissed_at: row.get::<_, Option<String>>(6)?,
                source_path: row.get::<_, Option<String>>(7)?,
                source_exists: row.get::<_, i64>(8)? != 0,
                playable: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Find an orphan notification row by its source file path (used for the
    /// stale-download and cancelled-orphan flows).
    pub fn notification_by_source_path(&self, source_path: &str) -> anyhow::Result<Option<Notification>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at FROM notifications WHERE source_path = ?1",
        )?;
        let mut rows = stmt.query_map(params![source_path], |row| {
            Ok(Notification {
                id: row.get(0)?,
                video_id: row.get::<_, Option<u64>>(1)?,
                job_id: row.get::<_, Option<u64>>(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                error: row.get::<_, Option<String>>(5)?,
                dismissed_at: row.get::<_, Option<String>>(6)?,
                source_path: row.get::<_, Option<String>>(7)?,
                source_exists: row.get::<_, i64>(8)? != 0,
                playable: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Upsert an orphan notification row keyed by source_path. The row is
    /// never dismissed and is never overwritten by a video-backed row (an
    /// orphan keyed by source_path and a video row never share a path).
    pub fn upsert_notification_by_source_path(
        &self,
        source_path: &str,
        kind: &str,
        title: &str,
        error: Option<&str>,
        source_exists: bool,
        playable: bool,
    ) -> anyhow::Result<u64> {
        let existing = self.notification_by_source_path(source_path)?;
        let now = now();
        let source_exists_i = source_exists as i64;
        let playable_i = playable as i64;
        match existing {
            Some(row) => {
                let preserve_dismissal = row.kind == "done" && kind == "done";
                let dismissed_at: Option<String> = if preserve_dismissal {
                    row.dismissed_at.clone()
                } else {
                    None
                };
                self.conn.execute(
                    "UPDATE notifications SET kind = ?1, title = ?2, error = ?3, dismissed_at = ?4, source_path = ?5, source_exists = ?6, playable = ?7, updated_at = ?8 WHERE id = ?9",
                    params![kind, title, error, dismissed_at, source_path, source_exists_i, playable_i, now, row.id],
                )?;
                Ok(row.id)
            }
            None => {
                self.conn.execute(
                    "INSERT INTO notifications (video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at) VALUES (NULL, NULL, ?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8)",
                    params![kind, title, error, source_path, source_exists_i, playable_i, now, now],
                )?;
                Ok(self.conn.last_insert_rowid() as u64)
            }
        }
    }

    pub fn notification_for_job(&self, job_id: u64) -> anyhow::Result<Option<Notification>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at FROM notifications WHERE job_id = ?1",
        )?;
        let mut rows = stmt.query_map(params![job_id], |row| {
            Ok(Notification {
                id: row.get(0)?,
                video_id: row.get::<_, Option<u64>>(1)?,
                job_id: row.get::<_, Option<u64>>(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                error: row.get::<_, Option<String>>(5)?,
                dismissed_at: row.get::<_, Option<String>>(6)?,
                source_path: row.get::<_, Option<String>>(7)?,
                source_exists: row.get::<_, i64>(8)? != 0,
                playable: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// All notification rows, newest first.
    pub fn list_notifications(&self) -> anyhow::Result<Vec<Notification>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, video_id, job_id, kind, title, error, dismissed_at, source_path, source_exists, playable, created_at, updated_at FROM notifications ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Notification {
                id: row.get(0)?,
                video_id: row.get::<_, Option<u64>>(1)?,
                job_id: row.get::<_, Option<u64>>(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                error: row.get::<_, Option<String>>(5)?,
                dismissed_at: row.get::<_, Option<String>>(6)?,
                source_path: row.get::<_, Option<String>>(7)?,
                source_exists: row.get::<_, i64>(8)? != 0,
                playable: row.get::<_, i64>(9)? != 0,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Dismiss a done notification. Returns true if it was dismissed.
    pub fn dismiss_done_notification(&self, notification_id: u64) -> anyhow::Result<bool> {
        let now = now();
        let changed = self.conn.execute(
            "UPDATE notifications SET dismissed_at = ?1, updated_at = ?2 WHERE id = ?3 AND kind = 'done' AND dismissed_at IS NULL",
            params![now, now, notification_id],
        )?;
        Ok(changed > 0)
    }

    /// Delete a notification row for a video (used on delete / full removal).
    pub fn delete_notification_for_video(&self, video_id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM notifications WHERE video_id = ?1",
            params![video_id],
        )?;
        Ok(())
    }

    /// Delete a notification row for an orphan job.
    pub fn delete_notification_for_job(&self, job_id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM notifications WHERE job_id = ?1",
            params![job_id],
        )?;
        Ok(())
    }

    /// Delete a notification row by id (used by DELETE /api/notifications/:id).
    pub fn delete_notification_for_id(&self, id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM notifications WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Delete an orphan notification row keyed by source_path.
    pub fn delete_notification_for_source_path(&self, source_path: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM notifications WHERE source_path = ?1",
            params![source_path],
        )?;
        Ok(())
    }

    /// Create a playlist. Returns the new playlist id.
    pub fn create_playlist(&self, name: &str, source: &str, youtube_url: Option<&str>) -> anyhow::Result<u64> {
        self.conn.execute(
            "INSERT INTO playlists (name, source, youtube_url, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![name, source, youtube_url, now()],
        )?;
        Ok(self.conn.last_insert_rowid() as u64)
    }

    /// List all playlists.
    pub fn get_playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        let mut stmt = self.conn
            .prepare("SELECT id, name, source, youtube_url, created_at FROM playlists ORDER BY id DESC")?;
        let rows = stmt.query_map([], |row| {
            Ok(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                source: row.get(2)?,
                youtube_url: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Get a single playlist.
    pub fn get_playlist(&self, id: u64) -> anyhow::Result<Option<Playlist>> {
        let mut stmt = self.conn
            .prepare("SELECT id, name, source, youtube_url, created_at FROM playlists WHERE id = ?1")?;
        match stmt.query_row(params![id], |row| {
            Ok(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                source: row.get(2)?,
                youtube_url: row.get(3)?,
                created_at: row.get(4)?,
            })
        }) {
            Ok(p) => Ok(Some(p)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("get_playlist: {e}")),
        }
    }

    /// Get the videos in a playlist, in position order.
    pub fn get_videos_by_playlist(&self, playlist_id: u64) -> anyhow::Result<Vec<Video>> {
        let mut stmt = self.conn.prepare(
            "SELECT v.* FROM playlist_items pi
             JOIN videos v ON v.id = pi.video_id
             WHERE pi.playlist_id = ?1
             ORDER BY pi.position ASC",
        )?;
        let rows = stmt.query_map(params![playlist_id], |row| {
            Ok(Video {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                path: row.get(2)?,
                title: row.get(3)?,
                description: row.get(4)?,
                tags: row.get(5)?,
                duration: row.get(6)?,
                resolution: row.get(7)?,
                codec: row.get(8)?,
                size: row.get(9)?,
                bitrate: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                hls_m3u8: row.get(13)?,
                thumbnail_path: row.get(14)?,
                playback_position: row.get(15)?,
                favorite: row.get(16)?,
                audio_path: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                folder_id: row.get(18)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Add a video to a playlist (no-op if already present).
    pub fn add_playlist_item(&self, playlist_id: u64, video_id: u64, position: i64) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO playlist_items (playlist_id, video_id, position) VALUES (?1, ?2, ?3)",
            params![playlist_id, video_id, position],
        )?;
        Ok(())
    }

    /// Remove a video from a playlist.
    pub fn remove_playlist_item(&self, playlist_id: u64, video_id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
            params![playlist_id, video_id],
        )?;
        Ok(())
    }

    /// Rename a playlist.
    pub fn rename_playlist(&self, id: u64, name: &str) -> anyhow::Result<()> {
        let mut stmt = self.conn.prepare("UPDATE playlists SET name = ?1 WHERE id = ?2")?;
        stmt.execute(params![name, id])?;
        Ok(())
    }

    /// Delete a playlist and its items.
    pub fn delete_playlist(&self, id: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1",
            params![id],
        )?;
        self.conn.execute("DELETE FROM playlists WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Number of videos in a playlist.
    pub fn playlist_count(&self, playlist_id: u64) -> anyhow::Result<u64> {
        let mut stmt = self.conn.prepare(
            "SELECT COUNT(*) FROM playlist_items WHERE playlist_id = ?1",
        )?;
        let n: u64 = stmt.query_row(params![playlist_id], |row| row.get(0))?;
        Ok(n)
    }

    /// Create a manual playlist.
    pub fn create_manual_playlist(&self, name: &str) -> anyhow::Result<u64> {
        let mut stmt = self.conn.prepare(
            "INSERT INTO playlists (name, source, created_at) VALUES (?1, 'manual', ?2)",
        )?;
        stmt.execute(params![name, now()])?;
        Ok(self.conn.last_insert_rowid() as u64)
    }

    // ---- Tags (taxonomy) ----

    /// (Name, video count) for all tags present in the taxonomy.
    pub fn list_tags(&self) -> anyhow::Result<Vec<Tag>> {
        let mut usage: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut stmt = self.conn.prepare("SELECT tags FROM videos")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for r in rows {
            for t in normalize_tags(&r?) {
                *usage.entry(t).or_insert(0) += 1;
            }
        }
        let mut out: Vec<Tag> = usage.into_iter().map(|(name, count)| Tag { name, count }).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Auto-create tag rows for everything present in videos.tags and remove
    /// rows that no video uses anymore. Idempotent.
    pub fn sync_tag_rows(&self) -> anyhow::Result<()> {
        let mut stmt = self.conn.prepare("SELECT tags FROM videos")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        for r in rows {
            for t in normalize_tags(&r?) {
                used.insert(t);
            }
        }
        for tag in used.iter() {
            self.conn.execute(
                "INSERT OR IGNORE INTO tags (name, created_at) VALUES (?1, ?2)",
                params![tag, now()],
            )?;
        }
        let mut stmt = self.conn.prepare("SELECT name FROM tags")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for n in names {
            let n = n?;
            if !used.contains(&n) {
                self.conn.execute("DELETE FROM tags WHERE name = ?1", params![n])?;
            }
        }
        Ok(())
    }

    /// Rename a tag (case-insensitively), cascading to every video tag list.
    pub fn rename_tag(&self, old: &str, new: &str) -> anyhow::Result<()> {
        self.cascade_tag(old, new)
    }

    /// Delete a tag (case-insensitively), cascading to every video tag list.
    pub fn delete_tag(&self, name: &str) -> anyhow::Result<()> {
        self.cascade_tag(name, "")
    }

    /// Merge two tags by renaming `old` → `new` and dropping the old tag row.
    pub fn merge_tags(&self, old: &str, new: &str) -> anyhow::Result<()> {
        self.cascade_tag(old, new)
    }

    /// Cascade `old` → `new` across every video's tags (or drop the tag when
    /// `new` is empty). Re-writes each touched video's `tags` column.
    fn cascade_tag(&self, old: &str, new: &str) -> anyhow::Result<()> {
        let old_norm = old.trim().to_lowercase();
        if old_norm.is_empty() {
            return Ok(());
        }
        let new_norm = new.trim().to_lowercase();
        let mut stmt = self.conn.prepare("SELECT id, tags FROM videos")?;
        let rows: Vec<(u64, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, Option<String>>(1).unwrap_or(None).unwrap_or_default()))
            })?
            .collect::<Result<Vec<(u64, String)>, _>>()?;
        for (id, current) in rows {
            let tags = normalize_tags(&current);
            let mut changed = false;
            let new_tags: Vec<String> = tags
                .into_iter()
                .filter_map(|t| {
                    if t == old_norm {
                        changed = true;
                        if new_norm.is_empty() {
                            None
                        } else {
                            Some(new_norm.clone())
                        }
                    } else {
                        Some(t)
                    }
                })
                .collect();
            if changed {
                let deduped: Vec<String> = {
                    let mut seen = std::collections::HashSet::new();
                    let mut out = Vec::new();
                    for t in new_tags {
                        if seen.insert(t.clone()) {
                            out.push(t);
                        }
                    }
                    out
                };
                self.rewrite_video_tags(id, deduped.join(", "))?;
            }
        }
        self.sync_tag_rows()?;
        Ok(())
    }

    /// Cascade `old` → `new` across every video's tags (or drop the tag when
    /// `new` is empty). Re-writes each touched video's `tags` column.
    /// Re-write a video's tags column (triggers FTS sync).
    fn rewrite_video_tags(&self, id: u64, tags: String) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET tags = ?1, updated_at = ?2 WHERE id = ?3",
            params![tags, now(), id],
        )?;
        Ok(())
    }

    // ---- Folders (nested library organization; a video is in at most one) ----

    /// Create a folder, optionally inside a parent folder (NULL = top level).
    /// The caller must verify `parent_id` exists. Returns the new row id.
    pub fn create_folder(&self, name: &str, parent_id: Option<u64>) -> anyhow::Result<u64> {
        let mut stmt = self.conn.prepare(
            "INSERT INTO folders (name, parent_id, created_at) VALUES (?1, ?2, ?3)",
        )?;
        stmt.execute(params![name, parent_id, now()])?;
        Ok(self.conn.last_insert_rowid() as u64)
    }

    /// List all folders (id, name, parent_id, created_at, video count),
    /// oldest first. The client assembles the tree from `parent_id`.
    pub fn list_folders(&self) -> anyhow::Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.name, f.parent_id, f.created_at, COUNT(v.id) FROM folders f LEFT JOIN videos v ON v.folder_id = f.id GROUP BY f.id ORDER BY f.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Folder {
                id: row.get(0)?,
                name: row.get(1)?,
                parent_id: row.get(2)?,
                created_at: row.get(3)?,
                count: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Get a single folder by id (with video count).
    pub fn get_folder(&self, id: u64) -> anyhow::Result<Option<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.name, f.parent_id, f.created_at, COUNT(v.id) FROM folders f LEFT JOIN videos v ON v.folder_id = f.id WHERE f.id = ?1 GROUP BY f.id",
        )?;
        match stmt.query_row(params![id], |row| {
            Ok(Folder {
                id: row.get(0)?,
                name: row.get(1)?,
                parent_id: row.get(2)?,
                created_at: row.get(3)?,
                count: row.get(4)?,
            })
        }) {
            Ok(f) => Ok(Some(f)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("get_folder: {e}")),
        }
    }

    /// Rename a folder.
    pub fn rename_folder(&self, id: u64, name: &str) -> anyhow::Result<()> {
        self.conn.execute("UPDATE folders SET name = ?1 WHERE id = ?2", params![name, id])?;
        Ok(())
    }

    /// Delete a folder and all of its subfolders. Videos anywhere in the
    /// subtree become unfiled (folder_id = NULL); the videos are kept.
    pub fn delete_folder(&self, id: u64) -> anyhow::Result<()> {
        // Collect the folder id plus every descendant, walking down the tree.
        let mut to_delete = vec![id];
        let mut frontier = vec![id];
        while let Some(parent) = frontier.pop() {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM folders WHERE parent_id = ?1")?;
            let kids: Vec<u64> = stmt
                .query_map(params![parent], |row| row.get(0))?
                .collect::<Result<Vec<u64>, _>>()?;
            for k in kids {
                to_delete.push(k);
                frontier.push(k);
            }
        }
        for fid in &to_delete {
            self.conn.execute(
                "UPDATE videos SET folder_id = NULL WHERE folder_id = ?1",
                params![fid],
            )?;
            self.conn.execute("DELETE FROM folders WHERE id = ?1", params![fid])?;
        }
        Ok(())
    }

    /// Move a video into a folder, or out of any folder when `folder_id` is
    /// None (unfiled).
    pub fn set_video_folder(&self, video_id: u64, folder_id: Option<u64>) -> anyhow::Result<()> {
        self.conn.execute(
            "UPDATE videos SET folder_id = ?1 WHERE id = ?2",
            params![folder_id, video_id],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Admin sessions (persisted so a restart/deploy doesn't log everyone out)
    // ------------------------------------------------------------------

    /// Store an admin session token with a lifetime of `ttl_seconds`. Expired
    /// rows are purged opportunistically so the table stays small.
    pub fn save_session(&self, token: &str, ttl_seconds: i64) -> anyhow::Result<()> {
        let now = now_unix();
        self.conn.execute(
            "DELETE FROM admin_sessions WHERE expires_at <= ?1",
            [now],
        )?;
        self.conn.execute(
            "INSERT INTO admin_sessions (token, expires_at) VALUES (?1, ?2) \
             ON CONFLICT(token) DO UPDATE SET expires_at = excluded.expires_at",
            rusqlite::params![token, now + ttl_seconds],
        )?;
        Ok(())
    }

    /// Tokens that are still within their lifetime, for restoring the
    /// in-memory session set at startup.
    pub fn list_sessions(&self) -> anyhow::Result<Vec<String>> {
        let now = now_unix();
        let mut stmt = self
            .conn
            .prepare("SELECT token FROM admin_sessions WHERE expires_at > ?1")?;
        let tokens = stmt
            .query_map([now], |row| row.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        Ok(tokens)
    }

    /// Drop a session (logout), so the cookie token stops working immediately.
    pub fn delete_session(&self, token: &str) -> anyhow::Result<()> {
        self.conn.execute("DELETE FROM admin_sessions WHERE token = ?1", [token])?;
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn sample_video(title: &str, fp: &str) -> Video {
        Video {
            id: 0,
            fingerprint: fp.to_string(),
            path: format!("/x/{}.mp4", title),
            title: title.to_string(),
            description: String::new(),
            tags: String::new(),
            duration: 1.0,
            resolution: "1x1".to_string(),
            codec: "h264".to_string(),
            size: 1,
            bitrate: 1,
            created_at: "0".to_string(),
            updated_at: "0".to_string(),
            hls_m3u8: String::new(),
            thumbnail_path: String::new(),
            playback_position: 0.0,
            favorite: false,
            audio_path: String::new(),
            folder_id: None,
        }
    }

    fn make_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Db::new(&path).unwrap();
        db.create_schema().unwrap();
        (db, dir)
    }

    #[test]
    fn admin_sessions_persist_and_expire() {
        let (db, dir) = make_db();
        db.save_session("tok-live", 3600).unwrap();
        db.save_session("tok-dead", -10).unwrap(); // already expired on save
        assert_eq!(db.list_sessions().unwrap(), vec!["tok-live".to_string()]);

        // A fresh connection to the same file sees the same session.
        let db2 = Db::new(&dir.path().join("test.db")).unwrap();
        assert_eq!(db2.list_sessions().unwrap(), vec!["tok-live".to_string()]);

        db2.delete_session("tok-live").unwrap();
        assert!(db2.list_sessions().unwrap().is_empty());
    }

    #[test]
    fn get_videos_sorted_handles_null_audio_path() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        // Simulate a row written by the pre-audio_column schema (NULL).
        db.conn
            .execute("UPDATE videos SET audio_path = NULL WHERE id = ?1", rusqlite::params![id])
            .unwrap();
        let v = db.get_videos_sorted("title", "desc").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].audio_path, "");
        // Also via get_video_by_id and search_videos.
        assert_eq!(db.get_video_by_id(id).unwrap().unwrap().audio_path, "");
        assert_eq!(db.search_videos("Alpha").unwrap()[0].audio_path, "");
    }

    #[test]
    fn insert_and_get_by_id() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let v = db.get_video_by_id(id).unwrap().expect("video row must exist");
        assert_eq!(v.title, "Alpha");
        assert_eq!(v.fingerprint, "fp-a");
    }

    #[test]
    fn get_by_id_returns_none_for_unknown_id() {
        let (db, _dir) = make_db();
        assert!(db.get_video_by_id(42).unwrap().is_none());
    }

    #[test]
    fn find_by_fingerprint_matches_and_misses() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        assert_eq!(db.find_by_fingerprint("fp-a").unwrap(), Some(id));
        assert!(db.find_by_fingerprint("fp-no").unwrap().is_none());
    }

    #[test]
    fn youtube_id_roundtrips_and_follows_video_deletion() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        // Not in the library yet.
        assert!(db.find_video_by_youtube_id("abc123").unwrap().is_none());
        db.set_youtube_id(id, "abc123").unwrap();
        assert_eq!(db.find_video_by_youtube_id("abc123").unwrap(), Some(id));
        // Deleting the video also removes its dedupe record.
        db.delete_video(id).unwrap();
        assert!(db.find_video_by_youtube_id("abc123").unwrap().is_none());
    }

    #[test]
    fn sorted_desc_by_default_and_by_title_asc() {
        let (db, _dir) = make_db();
        db.insert_video(&sample_video("Gamma", "fp-c")).unwrap();
        db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.insert_video(&sample_video("Beta", "fp-b")).unwrap();

        let titles_asc = db.get_videos_sorted("title", "asc").unwrap();
        let titles: Vec<&str> = titles_asc.iter().map(|v| v.title.as_str()).collect();
        assert_eq!(titles, vec!["Alpha", "Beta", "Gamma"]);

        let default = db.get_videos_sorted("title", "desc").unwrap();
        let default_titles: Vec<&str> = default.iter().map(|v| v.title.as_str()).collect();
        assert_eq!(default_titles, vec!["Gamma", "Beta", "Alpha"]);
    }

    #[test]
    fn sorted_unknown_sort_falls_back_to_date() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let v = db.get_videos_sorted("nonsense", "desc").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].id, id);
    }

    #[test]
    fn search_videos_finds_by_title_and_tags() {
        let (db, _dir) = make_db();
        db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.insert_video(&sample_video("Beta", "fp-b")).unwrap();
        assert_eq!(db.search_videos("Alpha").unwrap().len(), 1);
        assert_eq!(db.search_videos("Beta").unwrap().len(), 1);
        assert!(db.search_videos("zzz").unwrap().is_empty());
    }

    #[test]
    fn update_video_changes_title_description_and_tags() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.update_video(id, "Renamed", "some description", "some,tags").unwrap();
        let v = db.get_video_by_id(id).unwrap().unwrap();
        assert_eq!(v.title.as_str(), "Renamed");
        assert_eq!(v.description.as_str(), "some description");
        assert_eq!(v.tags.as_str(), "some,tags");
    }

    #[test]
    fn toggle_favorite_flips_flag_twice() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.toggle_favorite(id).unwrap();
        assert!(db.get_video_by_id(id).unwrap().unwrap().favorite);
        db.toggle_favorite(id).unwrap();
        assert!(!db.get_video_by_id(id).unwrap().unwrap().favorite);
    }

    #[test]
    fn update_position_sets_playback_position() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.update_position(id, 42.5).unwrap();
        assert_eq!(db.get_video_by_id(id).unwrap().unwrap().playback_position, 42.5);
    }

    #[test]
    fn queue_assigns_incremental_positions_and_remove_works() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let q1 = db.add_to_queue(id).unwrap();
        let _q2 = db.add_to_queue(id).unwrap(); // second entry, same video again
        let queue = db.get_queue().unwrap();
        assert_eq!(queue.len(), 2);

        db.remove_from_queue(q1).unwrap();
        let queue = db.get_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, id);
        assert_ne!(db.get_queue().unwrap()[0].fingerprint.as_str(), "deleted");
    }

    #[test]
    fn remove_queue_by_video_deletes_all_rows_for_that_video() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let other = db.insert_video(&sample_video("Beta", "fp-b")).unwrap();
        db.add_to_queue(id).unwrap();
        db.add_to_queue(id).unwrap(); // same video again
        db.add_to_queue(other).unwrap();

        let removed = db.remove_queue_by_video(id).unwrap();
        assert_eq!(removed, 2);
        let queue = db.get_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, other);

        // no-op when the video has no queue rows
        assert_eq!(db.remove_queue_by_video(id).unwrap(), 0);
    }

    #[test]
    fn delete_video_removes_queue_and_playlist_items_and_row() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.add_to_queue(id).unwrap();

        // playlists: create + add a row
        let playlist_id = db.create_manual_playlist("playlist one").unwrap();
        db.add_playlist_item(playlist_id, id, 1).unwrap();

        // remove the video: both the queue entry and the playlist item go away
        let removed = db.delete_video(id).unwrap();
        assert_eq!(removed, 1);
        assert!(db.get_videos_sorted("date", "desc").unwrap().is_empty());
        assert!(db.get_queue().unwrap().is_empty());
        assert!(db.get_videos_by_playlist(playlist_id).unwrap().is_empty());
        assert_eq!(db.playlist_count(playlist_id).unwrap(), 0);
    }

    #[test]
    fn delete_video_returns_zero_for_missing_id() {
        let (db, _dir) = make_db();
        assert_eq!(db.delete_video(999).unwrap(), 0);
    }

    #[test]
    fn update_paths_sets_audio_and_hls_paths() {
        let (db, _dir) = make_db();
        let id = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.update_paths(id, "hls/x.m3u8", "thumbnails/x.jpg", "audio/x.m4a").unwrap();
        let v = db.get_video_by_id(id).unwrap().unwrap();
        assert_eq!(v.hls_m3u8.as_str(), "hls/x.m3u8");
        assert_eq!(v.thumbnail_path.as_str(), "thumbnails/x.jpg");
        assert_eq!(v.audio_path.as_str(), "audio/x.m4a");
    }

    #[test]
    fn playlist_crud_and_cascade_delete_works() {
        let (db, _dir) = make_db();
        let playlist_id = db.create_playlist("First", "manual", None).unwrap();
        let v1 = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let v2 = db.insert_video(&sample_video("Beta", "fp-b")).unwrap();
        db.add_playlist_item(playlist_id, v1, 1).unwrap();
        db.add_playlist_item(playlist_id, v2, 2).unwrap();

        // get_videos_by_playlist orders by position
        let videos = db.get_videos_by_playlist(playlist_id).unwrap();
        assert_eq!(videos.len(), 2);
        assert_eq!(videos[0].id, v1);
        assert_eq!(videos[1].id, v2);

        // Rename
        db.rename_playlist(playlist_id, "Renamed").unwrap();
        assert_eq!(db.get_playlist(playlist_id).unwrap().unwrap().name, "Renamed");

        // Remove one item
        db.remove_playlist_item(playlist_id, v1).unwrap();
        assert_eq!(db.get_videos_by_playlist(playlist_id).unwrap().len(), 1);

        // Cascade delete removes items and the playlist
        db.delete_playlist(playlist_id).unwrap();
        assert!(db.get_playlist(playlist_id).unwrap().is_none());
        assert!(db.get_videos_by_playlist(playlist_id).unwrap().is_empty());
        assert!(!db.get_playlists().unwrap().iter().any(|p| p.id == playlist_id));
    }

    #[test]
    fn playlists_are_listed_newest_first() {
        let (db, _dir) = make_db();
        let p1 = db.create_playlist("First", "manual", None).unwrap();
        let p2 = db.create_playlist("Second", "manual", None).unwrap();
        let playlists = db.get_playlists().unwrap();
        assert_eq!(playlists[0].id, p2, "newest first");
        assert_eq!(playlists[1].id, p1);
    }

    #[test]
    fn insert_video_populates_tags_taxonomy_and_counts() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        let mut v2 = sample_video("Beta", "fp-b");
        v2.tags = "alpha,beta,alpha".to_string();
        // insert a video with tags; normalization + dedupe + zero-count cleanup occur
        let mut video = v2.clone();
        video.tags = "Alpha, BETA".to_string();
        db.insert_video(&video).unwrap();
        let tags = db.list_tags().unwrap();
        // Both normalized: "alpha" (from v1? no — v1 has no tags), so only for v2
        let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect::<Vec<&str>>();
        assert!(names.contains(&"alpha"), "tags should contain alpha");
        assert!(names.contains(&"beta"), "tags should contain beta");
        assert_eq!(tags.iter().find(|t| t.name == "alpha").unwrap().count, 1);
        // update one video so alpha count is 2
        let mut v3 = sample_video("Gamma", "fp-c");
        v3.tags = "alpha".to_string();
        db.insert_video(&v3).unwrap();
        let tags = db.list_tags().unwrap();
        assert_eq!(tags.iter().find(|t| t.name == "alpha").unwrap().count, 2);
        let _ = v1;
    }

    #[test]
    fn rename_tag_cascades_and_deletes_orphan() {
        let (db, _dir) = make_db();
        let mut v = sample_video("Alpha", "fp-a");
        v.tags = "old, keep".to_string();
        let id = db.insert_video(&v).unwrap();
        db.rename_tag("old", "new").unwrap();
        let v = db.get_video_by_id(id).unwrap().unwrap();
        let tags: Vec<&str> = v.tags.split(",").map(|x| x.trim()).filter(|x| !x.is_empty()).collect();
        assert!(!tags.contains(&"old"));
        let all_tags = db.list_tags().unwrap();
        let names: Vec<&str> = all_tags.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"new"));
        assert!(!names.contains(&"old"));
    }

    #[test]
    fn delete_tag_cascades_and_prunes_tag_row() {
        let (db, _dir) = make_db();
        let mut v = sample_video("Alpha", "fp-a");
        v.tags = "old".to_string();
        let id = db.insert_video(&v).unwrap();
        db.delete_tag("old").unwrap();
        let v = db.get_video_by_id(id).unwrap().unwrap();
        assert_eq!(v.tags, "");
        assert!(db.list_tags().unwrap().iter().all(|t| t.name != "old"));
    }

    #[test]
    fn merge_tags_deduplicates_video_tags() {
        let (db, _dir) = make_db();
        let mut v = sample_video("Alpha", "fp-a");
        v.tags = "old,dup".to_string();
        let id = db.insert_video(&v).unwrap();
        db.merge_tags("old", "dup").unwrap();
        let v = db.get_video_by_id(id).unwrap().unwrap();
        assert_eq!(v.tags, "dup");
    }

    #[test]
    fn folder_crud_and_video_count() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("One", "fp-a")).unwrap();
        let v2 = db.insert_video(&sample_video("Two", "fp-b")).unwrap();
        let fid = db.create_folder("Kids", None).unwrap();
        db.set_video_folder(v1, Some(fid)).unwrap();
        db.set_video_folder(v2, Some(fid)).unwrap();
        let folders = db.list_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Kids");
        assert_eq!(folders[0].count, 2);
        assert_eq!(folders[0].parent_id, None);
        // Renaming works.
        db.rename_folder(fid, "Kids & Family").unwrap();
        assert_eq!(db.get_folder(fid).unwrap().unwrap().name, "Kids & Family");
    }

    #[test]
    fn folder_nesting_and_recursive_delete() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("One", "fp-a")).unwrap();
        let v2 = db.insert_video(&sample_video("Two", "fp-b")).unwrap();
        // Parent with one video; child inside it with another.
        let parent = db.create_folder("Zoo", None).unwrap();
        let child = db.create_folder("Lemurs", Some(parent)).unwrap();
        db.set_video_folder(v1, Some(parent)).unwrap();
        db.set_video_folder(v2, Some(child)).unwrap();
        assert_eq!(db.get_folder(child).unwrap().unwrap().parent_id, Some(parent));
        assert_eq!(db.get_folder(parent).unwrap().unwrap().count, 1);
        assert_eq!(db.get_folder(child).unwrap().unwrap().count, 1);
        // Deleting the parent deletes the whole subtree and unfiles everything.
        db.delete_folder(parent).unwrap();
        assert!(db.get_folder(parent).unwrap().is_none());
        assert!(db.get_folder(child).unwrap().is_none());
        assert_eq!(db.list_folders().unwrap().len(), 0);
        assert_eq!(db.get_video_by_id(v1).unwrap().unwrap().folder_id, None);
        assert_eq!(db.get_video_by_id(v2).unwrap().unwrap().folder_id, None);
        // Videos survive.
        assert_eq!(db.get_video_by_id(v1).unwrap().unwrap().title, "One");
    }

    #[test]
    fn set_video_folder_moves_between_folders_and_unfiles() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("One", "fp-a")).unwrap();
        let f1 = db.create_folder("A", None).unwrap();
        let f2 = db.create_folder("B", None).unwrap();
        db.set_video_folder(v1, Some(f1)).unwrap();
        assert_eq!(db.get_video_by_id(v1).unwrap().unwrap().folder_id, Some(f1));
        // Move to another folder — a video is in at most one.
        db.set_video_folder(v1, Some(f2)).unwrap();
        assert_eq!(db.get_video_by_id(v1).unwrap().unwrap().folder_id, Some(f2));
        assert_eq!(db.get_folder(f1).unwrap().unwrap().count, 0);
        assert_eq!(db.get_folder(f2).unwrap().unwrap().count, 1);
        // Unfile.
        db.set_video_folder(v1, None).unwrap();
        assert_eq!(db.get_video_by_id(v1).unwrap().unwrap().folder_id, None);
        assert_eq!(db.get_folder(f2).unwrap().unwrap().count, 0);
    }

    #[test]
    fn delete_folder_unfiles_videos_and_keeps_them() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("One", "fp-a")).unwrap();
        let v2 = db.insert_video(&sample_video("Two", "fp-b")).unwrap();
        let fid = db.create_folder("Temp", None).unwrap();
        db.set_video_folder(v1, Some(fid)).unwrap();
        db.set_video_folder(v2, Some(fid)).unwrap();
        db.delete_folder(fid).unwrap();
        assert!(db.get_folder(fid).unwrap().is_none());
        // Videos survive, now unfiled.
        let v = db.get_video_by_id(v1).unwrap().unwrap();
        assert_eq!(v.title, "One");
        assert_eq!(v.folder_id, None);
        assert_eq!(db.list_folders().unwrap().len(), 0);
    }

    #[test]
    fn delete_video_of_filed_video_leaves_no_dangling_folder_ref() {
        let (db, _dir) = make_db();
        let v1 = db.insert_video(&sample_video("One", "fp-a")).unwrap();
        let fid = db.create_folder("A", None).unwrap();
        db.set_video_folder(v1, Some(fid)).unwrap();
        assert_eq!(db.get_folder(fid).unwrap().unwrap().count, 1);
        db.delete_video(v1).unwrap();
        assert_eq!(db.get_folder(fid).unwrap().unwrap().count, 0);
    }

    #[test]
    fn add_playlist_item_is_idempotent() {
        let (db, _dir) = make_db();
        let playlist_id = db.create_playlist("First", "manual", None).unwrap();
        let v = db.insert_video(&sample_video("Alpha", "fp-a")).unwrap();
        db.add_playlist_item(playlist_id, v, 1).unwrap();
        db.add_playlist_item(playlist_id, v, 1).unwrap(); // no-op
        assert_eq!(db.playlist_count(playlist_id).unwrap(), 1);
    }

    #[test]
    fn conversion_job_round_trip() {
        let (db, _dir) = make_db();
        let vid = db.insert_video(&sample_video("X", "fp-x")).unwrap();
        let job_id = db.create_conversion_job(vid).unwrap().expect("job created");
        let job = db.get_job_by_id(job_id).unwrap().unwrap();
        assert_eq!(job.video_id, vid);
        assert_eq!(job.status, "pending");
        // claim
        let claimed = db.claim_conversion_job("worker-1", 600).unwrap().unwrap();
        assert_eq!(claimed.id, job_id);
        assert_eq!(claimed.status, "leased");
        assert!(claimed.lease_token.is_some());
        // second claim -> no other job (only one)
        let claimed_again = db.claim_conversion_job("worker-1", 600).unwrap();
        assert!(claimed_again.is_none(), "already claimed, no other pending job");
        let lease_token = claimed.lease_token.unwrap();
        let hb = db.heartbeat_conversion_job(job_id, &lease_token, 600).unwrap().unwrap();
        assert!(hb > now_unix() as i64);
        let leased = db.leased_job_by_token(job_id, &lease_token).unwrap().unwrap();
        assert_eq!(leased.worker_id.as_deref(), Some("worker-1"));
        // fail
        let failed = db.fail_conversion_job(job_id, &lease_token, "probe failed").unwrap();
        assert!(failed);
        let job = db.get_job_by_id(job_id).unwrap().unwrap();
        assert_eq!(job.status, "failed");
        assert!(job.error.is_some());
        assert!(db.requeue_expired_jobs().unwrap() == 0, "failed job must not requeue");
    }

    #[test]
    fn conversion_job_create_is_idempotent() {
        let (db, _dir) = make_db();
        let vid = db.insert_video(&sample_video("X", "fp-x")).unwrap();
        let job_id = db.create_conversion_job(vid).unwrap().unwrap();
        let again = db.create_conversion_job(vid).unwrap();
        assert!(again.is_none(), "must not create a second live job");
        let job = db.get_job_by_id(job_id).unwrap().unwrap();
        assert_eq!(job.status, "pending");
    }

    #[test]
    fn conversion_job_lease_expiry_and_requeue() {
        let (db, _dir) = make_db();
        let vid = db.insert_video(&sample_video("X", "fp-x")).unwrap();
        let job_id = db.create_conversion_job(vid).unwrap().unwrap();
        let claimed = db.claim_conversion_job("worker-1", 1).unwrap().unwrap();
        let _token = claimed.lease_token.unwrap();
        // force the lease to expire
        db.conn.execute("UPDATE conversion_jobs SET lease_expires_at = ?1 WHERE id = ?2", rusqlite::params![(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 60), job_id]).unwrap();
        let n = db.requeue_expired_jobs().unwrap();
        assert_eq!(n, 1);
        let job = db.get_job_by_id(job_id).unwrap().unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(job.lease_token, None);
    }

    #[test]
    fn conversion_job_delete_by_video() {
        let (db, _dir) = make_db();
        let vid = db.insert_video(&sample_video("X", "fp-x")).unwrap();
        let job_id = db.create_conversion_job(vid).unwrap().unwrap();
        let n = db.delete_conversion_jobs_by_video(vid).unwrap();
        assert_eq!(n, 1);
        assert!(db.get_job_by_id(job_id).unwrap().is_none());
    }
}
