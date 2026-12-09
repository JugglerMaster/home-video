// YouTube import (S3).
//
// Runs yt-dlp to download a single video or playlist to a subdirectory of
// `youtube_download_dir`, then hands each file to the ingest pipeline. The
// import runs as a background job: yt-dlp is streamed (percent downloaded is
// reported) and ffmpeg is streamed (percent converted is reported), so the
// Conversion Queue page can show live progress per video. The source file is
// deleted once the video has been fully converted.
//
// The user pastes a link (mobile or desktop); yt-dlp parses both natively,
// so the URL is passed through unchanged.

use crate::db::Db;
use crate::ingest::ingest;
use crate::queue::{Job, JobStatus, Store};
use crate::cancel;
use crate::server::AppState;
use anyhow::{Context, Result};
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tokio::task::spawn_blocking;
use std::sync::atomic::{AtomicBool, Ordering};

/// The result of a yt-dlp import (sent back to the caller immediately — the
/// actual download and conversion happen in a background task).
#[derive(Debug, Clone)]
pub struct ImportResult {
    /// Job ids created for this import.
    pub jobs: Vec<u64>,
    /// Expected number of videos to ingest.
    pub expected: usize,
    /// The playlist title, if this was a playlist import.
    pub playlist_title: Option<String>,
    /// Entries skipped before download because they were already in the
    /// library (only when the caller asked to skip duplicates).
    pub skipped: usize,
}

/// Video file extensions we accept as downloaded media.
const VIDEO_EXTS: [&str; 6] = ["mp4", "mkv", "webm", "mov", "flv", "avi"];

/// Run `yt-dlp --dump-json` and return the parsed metadata.
///
/// Extract a query parameter value from a URL (e.g. `index=1` → "1").
/// Exposed for unit tests.
pub fn url_query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix(&format!("{key}=")) {
            return Some(value.to_string());
        }
    }
    None
}

/// Does this import need the confirmation preview before anything is queued?
/// Every playlist URL does — including a share link that points at one video
/// inside a playlist (`?v=X&list=Y&index=N`), where the user may have meant
/// the whole playlist. Only a bare (non-playlist) video URL skips the gate.
fn needs_playlist_confirmation(url: &str, mode: Option<&str>) -> bool {
    url.contains("list=") && mode.is_none()
}

/// Which playlist entries a dump should cover, given the confirmed mode.
/// - `Some("first")` → keep the URL's index filter, so an indexed share link
///   imports just the video it points at.
/// - anything else → no index filter: "whole" must not be silently narrowed
///   to one video by an `index=` in the URL.
fn dump_playlist_items(url: &str, mode: Option<&str>) -> Option<String> {
    if mode == Some("first") {
        url_query_param(url, "index")
    } else {
        None
    }
}

/// Title of the specific video a `?v=X&list=Y` share link points at, found by
/// matching the `v=` id against the dumped entries. Used to offer a
/// "just this video" option in the confirmation modal.
fn pointed_video_title(url: &str, entries: &[VideoEntry]) -> Option<String> {
    let vid = url_query_param(url, "v")?;
    let target = format!("https://www.youtube.com/watch?v={vid}");
    entries
        .iter()
        .find(|e| e.url == target)
        .map(|e| e.title.clone())
}

/// Returns one JSON object per video (yt-dlp --dump-json emits one JSON object
/// per line). `playlist_items` restricts the output to a single playlist
/// index — so a URL like `?v=X&list=Y&index=1` yields one entry.
async fn yt_dump_json(url: &str, playlist_items: Option<&str>) -> Result<Vec<serde_json::Value>> {
    let url = url.to_string();
    let playlist_items_owned = playlist_items.map(|s| s.to_string());
    // --flat-playlist skips per-video format extraction — it keeps the
    // playlist entries fast to fetch (and avoids the full-metadata dump
    // for huge/radio playlist URLs, which can take a very long time).
    let out = spawn_blocking(move || -> anyhow::Result<std::process::Output> {
        let mut cmd = std::process::Command::new("yt-dlp");
        cmd.arg("--flat-playlist");
        cmd.arg("--dump-json");
        if let Some(items) = playlist_items_owned {
            cmd.arg("--playlist-items").arg(items);
        }
        cmd.arg(&url);
        cmd.output()
            .context("run yt-dlp --dump-json")
    })
    .await
    .map_err(|e| anyhow::anyhow!("yt-dlp spawn: {e}"))?;
    let out = out?;
    if !out.status.success() {
        return Err(anyhow::anyhow!(
            "yt-dlp --dump-json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let json = String::from_utf8_lossy(&out.stdout);
    let mut entries: Vec<serde_json::Value> = Vec::new();
    for line in json.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value = serde_json::from_str::<serde_json::Value>(line)
            .with_context(|| format!("parse yt-dlp JSON line: {line}"))?;
        entries.push(value);
    }
    Ok(entries)
}

/// Parse the download percent from an yt-dlp line like
/// "[download] 45.2% of ~123.0MiB at ~1.23MiB/s". Returns None if the line
/// doesn't carry a percent.
fn parse_download_pct(line: &str) -> Option<f64> {
    let idx = line.find("% of")?;
    let before = &line[..idx];
    let tok = before.trim().rsplit(' ').next()?;
    tok.parse::<f64>().ok()
}

/// Download a single video to `dir`, using the video id as the filename base
/// (`{dir}/{id}.{ext}`). Streams the yt-dlp progress lines — each line is fed
/// into the shared queue store (progress_text on the job with `job_id`).
/// Returns the downloaded file path.
async fn yt_download_file(
    url: &str,
    dir: &Path,
    job_id: u64,
    queue_store: Arc<Mutex<Store>>,
) -> Result<PathBuf> {
    let url = url.to_string();
    let dir_clone = dir.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let tx_clone = tx;

    // Run a concurrent drain so the queue shows live progress while the
    // download is in flight (the old pattern drained the channel only
    // after the download finished — the job showed no progress during it).
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_bg = done.clone();
    let drain_task = tokio::spawn(async move {
        let rx = rx;
        let queue_store = queue_store;
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(line) => {
                    // Skip the informational YouTube JS-runtime warning from the
                    // progress stream — it's noise in the banner and is already
                    // captured for the failure message.
                    if line.contains("No supported JavaScript runtime") {
                        continue;
                    }
                    let pct = parse_download_pct(&line);
                    let mut queue = queue_store.lock().unwrap();
                    let _ = queue.update(job_id, |j| {
                        if j.status == JobStatus::Cancelled { return; }
                        j.progress_text = Some(line.clone());
                        if let Some(p) = pct {
                            j.progress_pct = Some(p);
                        }
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if done_bg.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let out = spawn_blocking(move || -> anyhow::Result<(std::process::ExitStatus, String)> {
        let mut child = std::process::Command::new("yt-dlp")
            // Prefer a single mp4 file (best video + best audio merged);
            // fall back to best single-file mp4, then best single-file format.
            .arg("-f")
            .arg("bestvideo[ext=mp4]+bestaudio[ext=m4a]/best[ext=mp4]/best")
            .arg("--merge-output-format")
            .arg("mp4")
            .arg("-o")
            .arg(format!("{}/%(id)s.%(ext)s", dir_clone.display()))
            .arg(&url)
            .stderr(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .context("run yt-dlp download")?;
        let stderr = child.stderr.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let handle = cancel::register(job_id, child);
        let tx_clone2 = tx_clone;
        let reader = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut last_meaningful = String::new();
            let s = BufReader::new(stderr);
            for line in s.lines() {
                let line = line.unwrap_or_default();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                last_meaningful = trimmed.to_string();
                let _ = tx_clone2.send(line);
            }
            let o = BufReader::new(stdout);
            for line in o.lines() {
                let line = line.unwrap_or_default();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                last_meaningful = trimmed.to_string();
                let _ = tx_clone2.send(line);
            }
            last_meaningful
        });
        let status = cancel::wait_registered(&handle).context("yt-dlp download")?;
        let last_meaningful = reader.join().unwrap_or_default();
        cancel::drop(job_id);
        Ok((status, last_meaningful))
    })
    .await
    .map_err(|e| anyhow::anyhow!("yt-dlp spawn: {e}"))?;
    let (status, last_meaningful) = out?;
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = drain_task.await;

    if !status.success() {
        // A friendly message for the most common failure — the browser can't
        // run YouTube's JS-challenge runtime (no deno/node in the container).
        if last_meaningful.contains("No supported JavaScript runtime") {
            return Err(anyhow::anyhow!(
                "yt-dlp download failed: YouTube needs a JavaScript runtime (deno/node) — install one in the container or pass --js-runtimes"
            ));
        }
        let detail = last_meaningful.trim().to_string();
        let detail = if detail.is_empty() {
            "unknown".to_string()
        } else {
            detail.chars().take(400).collect()
        };
        return Err(anyhow::anyhow!(format!("yt-dlp download failed: {detail}")));
    }

    // Find the downloaded file.
    let files = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.is_file() {
                let ext = p.extension()?.to_str()?.to_lowercase();
                if VIDEO_EXTS.iter().any(|x| *x == ext) {
                    return Some(p);
                }
            }
            None
        })
        .collect::<Vec<PathBuf>>();
    if files.is_empty() {
        return Err(anyhow::anyhow!("yt-dlp downloaded no video files"));
    }
    Ok(files.into_iter().next().unwrap())
}

/// Per-video metadata for the import.
#[derive(Clone)]
struct VideoEntry {
    url: String,
    title: String,
    /// The YouTube video id from the dump, when present — the stable
    /// identity used to dedupe against the library before downloading.
    youtube_id: Option<String>,
}

/// Is this entry's YouTube video already in the library? Entries without a
/// YouTube id (yt-dlp returned none) are never treated as duplicates.
fn entry_in_library(db: &Db, entry: &VideoEntry) -> bool {
    match entry.youtube_id.as_deref() {
        Some(yt_id) => db
            .find_video_by_youtube_id(yt_id)
            .map(|found| found.is_some())
            .unwrap_or(false),
        None => false,
    }
}

/// How many of the dumped entries are already in the library (by YouTube id).
fn count_entries_in_library(db: &Db, entries: &[VideoEntry]) -> usize {
    entries.iter().filter(|e| entry_in_library(db, e)).count()
}

/// Record the YouTube id on a freshly ingested video row so future imports
/// can skip it. Best-effort — a failure here must not fail the import.
fn record_youtube_id(state: &AppState, video_id: u64, youtube_id: Option<&str>) {
    let Some(yt_id) = youtube_id else { return };
    let db_guard = state.db.lock().unwrap();
    if let Some(db) = db_guard.as_ref() {
        let _ = db.set_youtube_id(video_id, yt_id);
    }
}

/// Outcome of an import request — either a preview (playlist not yet confirmed)
/// or the spawned background job.
pub enum ImportOutcome {
    /// Playlist URL detected but the user has not confirmed — return count + title.
    Preview {
        playlist_title: Option<String>,
        count: usize,
        /// Title of the specific video the URL points at (for `?v=X&list=Y`
        /// share links) — lets the confirmation modal offer "just this video".
        video_title: Option<String>,
        /// How many of the entries are already in the library (by YouTube
        /// id) — lets the confirmation modal offer to skip them.
        duplicates: usize,
    },
    /// Jobs were created and are running in the background.
    Queued(ImportResult),
}

/// Import a YouTube URL (single video or playlist). Spawns a background task
/// and returns the job ids immediately.
/// `mode` controls how a playlist URL is imported:
/// - `None` → preview first (409); nothing is queued yet
/// - `Some("first")` → queue only the video the URL points at (the indexed
///   video for `?v=X&list=Y&index=N`, else the playlist's first entry)
/// - `Some("whole")` → queue every entry of the playlist (no confirmation)
/// - anything else → same as "whole"
/// `skip_duplicates` drops entries whose YouTube id is already in the
/// library before any download starts.
pub async fn import(
    state: &AppState,
    url: &str,
    mode: Option<&str>,
    skip_duplicates: bool,
) -> Result<ImportOutcome> {
    // Ensure the download dir exists.
    let youtube_download_dir = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => c.youtube_download_dir.clone(),
            None => return Err(anyhow::anyhow!("not configured")),
        }
    };
    let download_root = PathBuf::from(&youtube_download_dir);
    std::fs::create_dir_all(&download_root).context("create youtube_download_dir")?;

    // Metadata: determines playlist-ness, per-video title, per-video URL.
    // The dump scope depends on the confirmed mode: "first" keeps the URL's
    // index filter (so an indexed share link resolves to the video it points
    // at), while preview and "whole" dump every entry unfiltered — an
    // `index=` in the URL must never silently narrow a whole-playlist import.
    let is_playlist = url.contains("list=");
    let playlist_items = dump_playlist_items(url, mode);
    let metadata = yt_dump_json(url, playlist_items.as_deref()).await?;

    let playlist_title = if is_playlist {
        metadata
            .first()
            .and_then(|v| v.get("playlist_title").and_then(|t| t.as_str()))
            .map(|s| s.to_string())
    } else {
        None
    };

    let mut entries: Vec<VideoEntry> = Vec::new();
    for v in &metadata {
        let id = v
            .get("id")
            .and_then(|t| t.as_str())
            .unwrap_or_default()
            .to_string();
        let title = v
            .get("title")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Untitled".to_string());
        // Always download via a clean watch URL — a playlist URL would make
        // yt-dlp download the whole playlist again.
        let video_url = if id.is_empty() {
            url.to_string()
        } else {
            format!("https://www.youtube.com/watch?v={id}")
        };
        entries.push(VideoEntry {
            url: video_url,
            title,
            youtube_id: if id.is_empty() { None } else { Some(id) },
        });
    }

    // Bail out with a proper error if nothing came back from yt-dlp.
    if entries.is_empty() {
        return Err(anyhow::anyhow!("yt-dlp returned no videos"));
    }

    // How many dumped entries are already in the library (by YouTube id)?
    // Feeds the preview (so the confirmation modal can offer to skip them)
    // and the pre-download skip filter below. The content fingerprint used
    // at ingest includes the file mtime, so it cannot recognise a
    // re-downloaded copy — the YouTube id can.
    let in_library_count = {
        let db_guard = state.db.lock().unwrap();
        match db_guard.as_ref() {
            Some(db) => count_entries_in_library(db, &entries),
            None => 0,
        }
    };

    // Preview gate: every playlist URL requires explicit confirmation — the
    // user shouldn't be queued into dozens of downloads without seeing the
    // count. This includes share links that point at one video inside a
    // playlist (`?v=X&list=Y&index=N`): the user may have meant the whole
    // playlist, so we ask instead of silently importing a single video.
    if needs_playlist_confirmation(url, mode) {
        return Ok(ImportOutcome::Preview {
            playlist_title: playlist_title.clone(),
            count: entries.len(),
            video_title: pointed_video_title(url, &entries),
            duplicates: in_library_count,
        });
    }

    // First-video-only: queue just the entry the URL points at — the indexed
    // video for a share link (the dump above was already index-filtered), else
    // the playlist's first entry (e.g. a radio link).
    if mode == Some("first") {
        let first = entries.first().cloned().unwrap();
        entries = vec![first];
    }

    // Skip-duplicates: drop entries already in the library before any
    // download starts — no job, no network traffic for them.
    let skipped = if skip_duplicates {
        let kept: Vec<VideoEntry> = {
            let db_guard = state.db.lock().unwrap();
            match db_guard.as_ref() {
                Some(db) => entries
                    .iter()
                    .filter(|e| !entry_in_library(db, e))
                    .cloned()
                    .collect(),
                None => entries.clone(),
            }
        };
        let n = entries.len() - kept.len();
        entries = kept;
        n
    } else {
        0
    };
    if entries.is_empty() {
        // Everything was already in the library — nothing to queue.
        return Ok(ImportOutcome::Queued(ImportResult {
            jobs: Vec::new(),
            expected: 0,
            playlist_title,
            skipped,
        }));
    }

    // A per-import subdirectory so downloaded files don't collide across imports.
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let subdir = download_root.join(format!("import_{ts}"));
    std::fs::create_dir_all(&subdir).context("create import subdir")?;

    // Create jobs.
    let now = format!(
        "{}.0",
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    );
    let mut job_ids: Vec<u64> = Vec::new();
    {
        let mut queue = state.queue.lock().unwrap();
        for entry in entries.iter() {
            let job = Job {
                id: 0, // assigned by Store::add
                title: entry.title.clone(),
                url: entry.url.clone(),
                source_path: None,
                video_id: None,
                status: JobStatus::Downloading,
                progress_text: None,
                progress_pct: None,
                subdir: Some(subdir.clone()),
                error: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            let id = queue.add(job);
            job_ids.push(id);
        }
    }

    // Spawn the background task — download each video, then ingest it, then
    // delete the source file.
    let state_bg = state.clone();
    let download_dir_bg = subdir.clone();
    let entries_bg = entries.clone();
    let job_ids_bg = job_ids.clone();
    // Only auto-create a playlist when the whole playlist was imported — a
    // "just this video" choice must not spawn a one-video playlist (the old
    // indexed-URL bug did exactly that, leaving duplicate "whispers of grace"
    // playlists with count 1 on the NAS).
    let playlist_bg = is_playlist && mode != Some("first");
    let playlist_title_bg = playlist_title.clone();
    let url_bg = url.to_string();

    tokio::spawn(async move {
        // Track ingested video ids so the playlist can be created afterwards.
        let mut ingested_ids: Vec<u64> = Vec::new();

        for (i, entry) in entries_bg.iter().enumerate() {
            let job_id = job_ids_bg[i];
            let entry_title = entry.title.clone();

            // 1. Download — stream the whole yt-dlp line into progress_text.
            eprintln!("import job {job_id}: downloading — {entry_title}");
            let download_result: anyhow::Result<PathBuf> = async {
                yt_download_file(
                    &entry.url,
                    &download_dir_bg,
                    job_id,
                    state_bg.queue.clone(),
                )
                .await
            }
            .await;

            let source_path: PathBuf = match download_result {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("{e:#}");
                    eprintln!("import job {job_id}: download failed: {msg}");
                    let mut queue = state_bg.queue.lock().unwrap();
                    let _ = queue.update(job_id, |j| {
                        if j.status == JobStatus::Cancelled { return; }
                        j.status = JobStatus::Failed;
                        j.progress_pct = None;
                        j.error = Some(msg);
                        j.progress_text = None;
                    });
                    continue;
                }
            };

            // 2. Mark Converting — the file is downloaded; begin the conversion.
            {
                let mut queue = state_bg.queue.lock().unwrap();
                let _ = queue.update(job_id, |j| {
                    if j.status == JobStatus::Cancelled { return; }
                    j.source_path = Some(source_path.clone());
                    j.status = JobStatus::Converting;
                    j.progress_pct = None;
                    j.progress_text = None;
                });
            }

            // 3. Ingest — pass our progress sink into the pipeline and poll
            //    the sink while ingest runs so the queue shows live progress.
            eprintln!("import job {job_id}: converting — {entry_title}");
            let state_for_ingest = state_bg.clone();
            let source_path_for_ingest = source_path.clone();
            let title_for_ingest = entry.title.clone();
            let sink_src = Arc::new(Mutex::new(crate::ingest::ProgressSnapshot::default()));
            let sink_for_ingest = sink_src.clone();
            let ingest_done = Arc::new(AtomicBool::new(false));
            let ingest_done_bg = ingest_done.clone();
            let sink_poll = sink_src.clone();
            let state_poll = state_bg.clone();
            let poll_task = tokio::spawn(async move {
                let t0 = std::time::Instant::now();
                let mut last_log = std::time::Instant::now();
                while !ingest_done_bg.load(Ordering::Relaxed) {
                    let snap = { sink_poll.lock().unwrap().clone() };
                    if !snap.text.is_empty() {
                        let mut queue = state_poll.queue.lock().unwrap();
                        let _ = queue.update(job_id, |j| {
                            if j.status == JobStatus::Cancelled { return; }
                            j.progress_text = Some(snap.text.clone());
                            if let Some(p) = snap.pct {
                                j.progress_pct = Some(p);
                            }
                        });
                        if last_log.elapsed().as_secs() >= 5 && snap.pct.is_some() {
                            let p = snap.pct.unwrap_or(0.0);
                            eprintln!("import job {job_id}: converting — {p:.0}% ({:.0}s elapsed)", t0.elapsed().as_secs());
                            last_log = std::time::Instant::now();
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                }
            });
            let ingest_result = ingest(
                &state_for_ingest,
                &source_path_for_ingest,
                Some(title_for_ingest.as_str()),
                Some(sink_for_ingest),
                Some(job_id),
            )
            .await;
            ingest_done.store(true, Ordering::Relaxed);
            let _ = poll_task.await;

            // Update the job with the latest snapshot from the conversion.
            let snap = {
                let sink = sink_src.lock().unwrap();
                sink.clone()
            };
            match ingest_result {
                Ok(Some(outcome)) if outcome.deferred => {
                    // Remote compute claimed the job — the worker is running
                    // the conversion. Leave the job in "Converting" state;
                    // does NOT delete the source, mark done/failed, or finish
                    // the job. The /api/remote/jobs/:id/complete handler takes
                    // over (it sets video_id, status Done, and removes the
                    // source file).
                    eprintln!("import job {job_id}: deferred to remote worker — video id {}", outcome.video_id);
                    // Record the YouTube id for dedupe + join the job to the
                    // remote conversion job (badge + progress overlay).
                    record_youtube_id(
                        &state_bg,
                        outcome.video_id,
                        entry.youtube_id.as_deref(),
                    );
                    let vid = outcome.video_id;
                    let _ = state_bg.queue.lock().unwrap().update(job_id, |j| {
                        if j.status == JobStatus::Cancelled { return; }
                        j.video_id = Some(vid);
                    });
                }
                Ok(Some(outcome)) => {
                    if outcome.playable {
                        // Success — delete the source file and finish the job.
                        eprintln!("import job {job_id}: conversion done — video id {}", outcome.video_id);
                        // Record the YouTube id so future imports skip this
                        // video (dedupe before download).
                        record_youtube_id(
                            &state_bg,
                            outcome.video_id,
                            entry.youtube_id.as_deref(),
                        );
                        ingested_ids.push(outcome.video_id);
                        let _ = std::fs::remove_file(source_path.as_path());
                        let mut queue = state_bg.queue.lock().unwrap();
                        let _ = queue.update(job_id, |j| {
                            if j.status == JobStatus::Cancelled { return; }
                            j.video_id = Some(outcome.video_id);
                            j.status = JobStatus::Done;
                            j.progress_pct = Some(100.0);
                            j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
                        });
                    } else {
                        // HLS failed — keep the source for retry, mark Failed.
                        eprintln!("import job {job_id}: conversion failed for id {}", outcome.video_id);
                        let mut queue = state_bg.queue.lock().unwrap();
                        let _ = queue.update(job_id, |j| {
                            if j.status == JobStatus::Cancelled { return; }
                            j.status = JobStatus::Failed;
                            j.progress_pct = None;
                            j.error = Some("conversion failed (video kept in DB as unplayable)".to_string());
                            j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
                        });
                    }
                }
                Ok(None) => {
                    // Dedupe hit — video is already in the library.
                    let _ = std::fs::remove_file(source_path.as_path());
                    let mut queue = state_bg.queue.lock().unwrap();
                    let _ = queue.update(job_id, |j| {
                        if j.status == JobStatus::Cancelled { return; }
                        j.status = JobStatus::Done;
                        j.progress_pct = Some(100.0);
                        j.progress_text = None;
                    });
                }
                Err(e) => {
                    eprintln!("import job {job_id}: ingest failed: {e}");
                    let msg = format!("{e:#}");
                    let mut queue = state_bg.queue.lock().unwrap();
                    let _ = queue.update(job_id, |j| {
                        if j.status == JobStatus::Cancelled { return; }
                        j.status = JobStatus::Failed;
                        j.error = Some(msg);
                        j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
                    });
                }
            }
        }

        // 4. Playlist auto-create — after every video has been processed.
        //    Create the playlist AND add each ingested video to it in position order.
        if playlist_bg && !ingested_ids.is_empty() {
            let title = playlist_title_bg
                .clone()
                .unwrap_or_else(|| "YouTube Playlist".to_string());
            let db_guard = state_bg.db.lock().unwrap();
            if let Some(db) = db_guard.as_ref() {
                if let Ok(playlist_id) = db.create_playlist(&title, "youtube", Some(url_bg.as_str())) {
                    for (position, video_id) in ingested_ids.iter().enumerate() {
                        let _ = db.add_playlist_item(playlist_id, *video_id, position as i64);
                    }
                }
            }
        }
    });

    Ok(ImportOutcome::Queued(ImportResult {
        jobs: job_ids,
        expected: entries.len(),
        playlist_title,
        skipped,
    }))
}

/// On startup — scan the YouTube download dir for stale partial download dirs
/// (.part / .ytdl files left behind by a server restart mid-download) and push
/// a Failed job into the queue so the user can see what was interrupted.
/// Stale files are left on disk (the user can clean them up manually).
pub fn recover_stale_downloads(state: &AppState) {
    let download_dir = {
        let cfg = state.config.lock().unwrap();
        (*cfg).as_ref().map(|c| PathBuf::from(&c.youtube_download_dir))
    };
    let Some(dir) = download_dir else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let now = format!(
        "{}.0",
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs()
    );
    let mut queue = state.queue.lock().unwrap();
    for entry in entries.flatten() {
        if !entry.path().is_dir() { continue }
        let partials: Vec<PathBuf> = match entry.path().read_dir() {
            Ok(rd) => rd
                .filter_map(|e| {
                    let p = e.ok()?.path();
                    if !p.is_file() { return None }
                    let ext = p.extension()?.to_string_lossy().to_lowercase();
                    if ext == "part" || ext == "ytdl" { Some(p) } else { None }
                })
                .collect(),
            Err(_) => continue,
        };
        if partials.is_empty() { continue }
        let basename_path = entry.path();
        let basename = basename_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "import".to_string());
        // Skip if a stale-job for this exact directory is already present.
        if queue.list().iter().any(|j| j.url == basename && j.status == JobStatus::Failed) {
            continue;
        }
        // Surface this stale download as a durable orphan notification row
        // keyed by the .part file path — survives restarts, shows in the
        // notifications list with Retry/Delete.
        {
            let db_guard = state.db.lock().unwrap();
            if let Some(db) = db_guard.as_ref() {
                let first_part = partials.first().map(|p| p.display().to_string());
                if let Some(part_path) = first_part {
                    let _ = db.upsert_notification_by_source_path(
                        &part_path,
                        "failed",
                        &format!("Stale download — {basename}"),
                        Some("interrupted by server restart — stale .part files left behind"),
                        true,
                        false,
                    );
                }
            }
        }
        eprintln!("recover: stale download in {basename} — {} part file(s) — surfacing as failed", partials.len());
        let job = Job {
            id: 0,
            title: format!("Stale download — {basename}"),
            url: basename,
            source_path: None,
            video_id: None,
            status: JobStatus::Failed,
            progress_text: None,
            progress_pct: None,
            subdir: None,
            error: Some("interrupted by server restart — stale .part files left behind".to_string()),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let _ = queue.add(job);
    }
}

/// Re-run a failed job: retry the download (if the source file is missing) or
/// the ingest (if the source file is still present).
pub async fn retry(state: &AppState, job_id: u64) -> Result<()> {
    let job = {
        let queue = state.queue.lock().unwrap();
        queue.get(job_id)
    };
    let Some(job) = job else {
        return Err(anyhow::anyhow!("job {job_id} not found"));
    };
    if job.status != JobStatus::Failed && job.status != JobStatus::Cancelled {
        return Err(anyhow::anyhow!("job {job_id} is not failed or cancelled"));
    }

    let download_dir_root = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => PathBuf::from(&c.youtube_download_dir),
            None => return Err(anyhow::anyhow!("not configured")),
        }
    };
    let subdir = download_dir_root.join(format!("import_retry_{job_id}"));
    std::fs::create_dir_all(&subdir).context("create retry subdir")?;

    let video_url = if job.url.is_empty() {
        return Err(anyhow::anyhow!("job {job_id} has no URL"));
    } else {
        job.url.clone()
    };

    // Use the existing source file if it is still present (a failed ingest
    // leaves the source on disk). Otherwise download again.
    let download_result: anyhow::Result<PathBuf> = async {
        if let Some(existing) = job.source_path.as_ref() {
            if existing.exists() {
                Ok(existing.clone())
            } else {
                yt_download_file(&video_url, &subdir, job_id, state.queue.clone())
                    .await
            }
        } else {
            yt_download_file(&video_url, &subdir, job_id, state.queue.clone()).await
        }
    }
    .await;
    let source_path = match download_result {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{e:#}");
            eprintln!("retry job {job_id}: download failed: {msg}");
            let mut queue = state.queue.lock().unwrap();
            let _ = queue.update(job_id, |j| {
                j.progress_text = None;
                j.error = Some(msg.clone());
            });
            return Err(anyhow::anyhow!("{}", msg));
        }
    };

    // Mark Converting and start the ingest.
    {
        let mut queue = state.queue.lock().unwrap();
        let _ = queue.update(job_id, |j| {
            if j.status == JobStatus::Cancelled { return; }
            j.source_path = Some(source_path.clone());
            j.status = JobStatus::Converting;
            j.progress_pct = None;
            j.progress_text = None;
            j.error = None;
        });
    }
    let sink_src = Arc::new(Mutex::new(crate::ingest::ProgressSnapshot::default()));
    let title = job.title.clone();
    let state_for_ingest = state.clone();
    let source_path_for_ingest = source_path.clone();
    let sink_for_ingest = sink_src.clone();
    let ingest_done = Arc::new(AtomicBool::new(false));
    let ingest_done_bg = ingest_done.clone();
    let sink_poll = sink_src.clone();
    let state_poll = state.clone();
    eprintln!("retry job {job_id}: converting — {title}");
    let poll_task = tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let mut last_log = std::time::Instant::now();
        while !ingest_done_bg.load(Ordering::Relaxed) {
            let snap = { sink_poll.lock().unwrap().clone() };
            if !snap.text.is_empty() {
                let mut queue = state_poll.queue.lock().unwrap();
                let _ = queue.update(job_id, |j| {
                    if j.status == JobStatus::Cancelled { return; }
                    j.progress_text = Some(snap.text.clone());
                    if let Some(p) = snap.pct {
                        j.progress_pct = Some(p);
                    }
                });
                if last_log.elapsed().as_secs() >= 5 && snap.pct.is_some() {
                    let p = snap.pct.unwrap_or(0.0);
                    eprintln!("retry job {job_id}: converting — {p:.0}% ({:.0}s elapsed)", t0.elapsed().as_secs());
                    last_log = std::time::Instant::now();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        }
    });

    let ingest_result = ingest(
        &state_for_ingest,
        &source_path_for_ingest,
        Some(title.as_str()),
        Some(sink_for_ingest),
        Some(job_id),
    )
    .await;
    ingest_done.store(true, Ordering::Relaxed);
    let _ = poll_task.await;
    eprintln!("retry job {job_id}: ingest finished — {:?}", ingest_result.is_ok());

    let snap = {
        let sink = sink_src.lock().unwrap();
        sink.clone()
    };
    match ingest_result {
        Ok(Some(outcome)) if outcome.deferred => {
            // Remote compute claimed it — leave the job in Converting state.
            eprintln!("retry job {job_id}: deferred to remote worker — video id {}", outcome.video_id);
            // Record the YouTube id for dedupe + join the job to the remote
            // conversion job (badge + progress overlay).
            record_youtube_id(
                &state,
                outcome.video_id,
                url_query_param(&video_url, "v").as_deref(),
            );
            // Record the video id on the queue job so the UI can join it to
            // the remote conversion job (badge + progress overlay).
            let vid = outcome.video_id;
            let _ = state.queue.lock().unwrap().update(job_id, |j| {
                if j.status == JobStatus::Cancelled { return; }
                j.video_id = Some(vid);
            });
        }
        Ok(Some(outcome)) => {
            if outcome.playable {
                eprintln!("retry job {job_id}: conversion done — video id {}", outcome.video_id);
                // Record the YouTube id so future imports skip this video
                // (dedupe before download).
                record_youtube_id(
                    &state,
                    outcome.video_id,
                    url_query_param(&video_url, "v").as_deref(),
                );
                let _ = std::fs::remove_file(source_path.as_path());
                let mut queue = state.queue.lock().unwrap();
                let _ = queue.update(job_id, |j| {
                    if j.status == JobStatus::Cancelled { return; }
                    j.video_id = Some(outcome.video_id);
                    j.status = JobStatus::Done;
                    j.progress_pct = Some(100.0);
                    j.error = None;
                    j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
                });
            } else {
                // HLS failed — keep the source, mark Failed.
                let mut queue = state.queue.lock().unwrap();
                let _ = queue.update(job_id, |j| {
                    if j.status == JobStatus::Cancelled { return; }
                    j.status = JobStatus::Failed;
                    j.progress_pct = None;
                    j.error = Some("conversion failed (video kept in DB as unplayable)".to_string());
                    j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
                });
            }
        }
        Ok(None) => {
            let _ = std::fs::remove_file(source_path.as_path());
            let mut queue = state.queue.lock().unwrap();
            let _ = queue.update(job_id, |j| {
                if j.status == JobStatus::Cancelled { return; }
                j.status = JobStatus::Done;
                j.progress_pct = Some(100.0);
                j.error = None;
                j.progress_text = None;
            });
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let mut queue = state.queue.lock().unwrap();
            let _ = queue.update(job_id, |j| {
                if j.status == JobStatus::Cancelled { return; }
                j.status = JobStatus::Failed;
                j.error = Some(msg.clone());
                j.progress_text = if snap.text.is_empty() { None } else { Some(snap.text.clone()) };
            });
            return Err(anyhow::anyhow!("{}", msg));
        }
    }

    Ok(())
}

#[cfg(test)]
mod parse_download_tests {
    use super::parse_download_pct;

    #[test]
    fn parses_standard_yt_dlp_line() {
        assert_eq!(parse_download_pct("[download] 45.2% of ~123.0MiB at ~1.23MiB/s"), Some(45.2));
    }

    #[test]
    fn ignores_lines_without_percent() {
        assert_eq!(parse_download_pct("[download] hi"), None);
        assert_eq!(parse_download_pct(""), None);
    }

    #[test]
    fn returns_none_on_garbage() {
        assert_eq!(parse_download_pct("anything without percent"), None);
    }
}

#[cfg(test)]
mod playlist_gate_tests {
    use super::*;

    const INDEXED_SHARE_URL: &str =
        "https://www.youtube.com/watch?v=WIF0y_71o-o&list=PLKq2KzZdPpL9QRv0td9lQxbL2gt4XxuPU&index=43";

    #[test]
    fn url_query_param_extracts_values() {
        assert_eq!(url_query_param(INDEXED_SHARE_URL, "v").as_deref(), Some("WIF0y_71o-o"));
        assert_eq!(url_query_param(INDEXED_SHARE_URL, "index").as_deref(), Some("43"));
        assert_eq!(url_query_param(INDEXED_SHARE_URL, "missing"), None);
        assert_eq!(url_query_param("https://youtu.be/x", "list"), None);
    }

    #[test]
    fn indexed_playlist_url_needs_confirmation() {
        // The bug: `?v=X&list=Y&index=N` used to skip the confirmation gate
        // and silently import one video.
        assert!(needs_playlist_confirmation(INDEXED_SHARE_URL, None));
        // Once a mode is chosen, no further confirmation.
        assert!(!needs_playlist_confirmation(INDEXED_SHARE_URL, Some("whole")));
        assert!(!needs_playlist_confirmation(INDEXED_SHARE_URL, Some("first")));
        // Plain playlist URL still needs the gate.
        assert!(needs_playlist_confirmation("https://www.youtube.com/playlist?list=PL", None));
        // Plain video URL never needs the gate.
        assert!(!needs_playlist_confirmation("https://www.youtube.com/watch?v=X", None));
    }

    #[test]
    fn dump_scope_depends_on_mode() {
        // Preview and "whole": unfiltered — an index= in the URL must not
        // silently narrow a whole-playlist import to one video.
        assert_eq!(dump_playlist_items(INDEXED_SHARE_URL, None), None);
        assert_eq!(dump_playlist_items(INDEXED_SHARE_URL, Some("whole")), None);
        // "first": keep the index filter so the URL resolves to its video.
        assert_eq!(
            dump_playlist_items(INDEXED_SHARE_URL, Some("first")).as_deref(),
            Some("43")
        );
        // "first" without an index: unfiltered (the caller takes entry 0).
        assert_eq!(
            dump_playlist_items("https://www.youtube.com/playlist?list=PL", Some("first")),
            None
        );
    }

    #[test]
    fn pointed_video_title_matches_v_param() {
        let entries = vec![
            VideoEntry {
                url: "https://www.youtube.com/watch?v=aaa".to_string(),
                title: "First".to_string(),
                youtube_id: Some("aaa".to_string()),
            },
            VideoEntry {
                url: "https://www.youtube.com/watch?v=WIF0y_71o-o".to_string(),
                title: "Target".to_string(),
                youtube_id: Some("WIF0y_71o-o".to_string()),
            },
        ];
        assert_eq!(
            pointed_video_title(INDEXED_SHARE_URL, &entries).as_deref(),
            Some("Target")
        );
        // No v= param (pure playlist URL) → no pointed video.
        assert_eq!(
            pointed_video_title("https://www.youtube.com/playlist?list=PL", &entries),
            None
        );
        // v= that isn't among the dumped entries → None.
        assert_eq!(
            pointed_video_title("https://www.youtube.com/watch?v=zzz&list=PL", &entries),
            None
        );
    }
}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    fn entry(youtube_id: Option<&str>) -> VideoEntry {
        VideoEntry {
            url: match youtube_id {
                Some(id) => format!("https://www.youtube.com/watch?v={id}"),
                None => "https://www.youtube.com/playlist?list=PL".to_string(),
            },
            title: "t".to_string(),
            youtube_id: youtube_id.map(|s| s.to_string()),
        }
    }

    fn make_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Db::new(&path).unwrap();
        db.create_schema().unwrap();
        (db, dir)
    }

    fn insert_video(db: &Db, fingerprint: &str) -> u64 {
        db.insert_video(&crate::db::Video {
            id: 0,
            fingerprint: fingerprint.to_string(),
            path: format!("/x/{fingerprint}.mp4"),
            title: fingerprint.to_string(),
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
        })
        .unwrap()
    }

    #[test]
    fn entries_without_youtube_id_are_never_duplicates() {
        let (db, _dir) = make_db();
        // A video row exists, but the entry has no id — no match possible.
        let vid = insert_video(&db, "fp-a");
        db.set_youtube_id(vid, "known").unwrap();
        assert!(!entry_in_library(&db, &entry(None)));
        assert_eq!(count_entries_in_library(&db, &[entry(None)]), 0);
    }

    #[test]
    fn counts_only_entries_whose_youtube_id_is_in_the_library() {
        let (db, _dir) = make_db();
        let vid = insert_video(&db, "fp-a");
        db.set_youtube_id(vid, "dup").unwrap();

        let entries = vec![
            entry(Some("dup")),  // in the library
            entry(Some("new")),  // not yet
            entry(None),         // no id
            entry(Some("dup2")), // imported since? no — not recorded
        ];
        assert_eq!(count_entries_in_library(&db, &entries), 1);
        assert!(entry_in_library(&db, &entry(Some("dup"))));
        assert!(!entry_in_library(&db, &entry(Some("new"))));
    }

    #[test]
    fn deleted_videos_stop_counting_as_duplicates() {
        let (db, _dir) = make_db();
        let vid = insert_video(&db, "fp-a");
        db.set_youtube_id(vid, "dup").unwrap();
        assert!(entry_in_library(&db, &entry(Some("dup"))));
        db.delete_video(vid).unwrap();
        assert!(!entry_in_library(&db, &entry(Some("dup"))));
    }
}
