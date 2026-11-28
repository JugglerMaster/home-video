// Audio pre-bake pipeline (AAC 192k `.m4a`) shared by the ingest flow, the
// `bake-audio` CLI verb, and the self-healing HTTP path.
//
// The source file is read-only; the output goes to `<data_dir>/audio/<video_id>.m4a`.
// `estimate_audio_bytes` reports what each baked file will cost.
// `ensure_audio_sync` checks whether the file is present (fast path), re-bakes
// it if missing and persists the DB row — this is the server's self-healing
// behaviour.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Exact size of what each baked `.m4a` file will be, in bytes, for a given
/// duration. AAC 192k streams ≈ 192 kbit/s = 24 000 bytes per second.
pub fn estimate_audio_bytes(duration_s: f64) -> u64 {
    (duration_s * 24_000.0) as u64
}

/// Generate a direct audio file (AAC 192k, `.m4a`) under `out_dir/<video_id>.m4a`.
/// Returns the relative filename on success, `None` on failure (best-effort).
pub fn bake_audio_file(src: &Path, out_dir: &Path, video_id: u64) -> Result<Option<String>> {
    let out_path = out_dir.join(format!("{video_id}.m4a"));
    let args = [
        "-y".to_string(),
        "-i".to_string(),
        src.display().to_string(),
        "-vn".to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-b:a".to_string(),
        "192k".to_string(),
        out_path.display().to_string(),
    ];
    let output = std::process::Command::new("ffmpeg")
        .current_dir(out_dir)
        .args(&args)
        .output()
        .context("ffmpeg audio")?;
    if !output.status.success() {
        return Ok(None);
    }
    // ffmpeg exits 0 even when it produces no frame; verify the file is real.
    let ok = out_path.exists()
        && out_path
            .metadata()
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    if !ok {
        eprintln!(
            "audio bake produced no file for {video_id}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(if ok { Some(format!("{video_id}.m4a")) } else { None })
}

/// Why baking audio for an existing video failed.
#[derive(Debug)]
pub enum BakeFailure {
    /// The video id does not exist.
    NotFound,
    /// The video row exists but the source file is missing/unopenable.
    MissingSource(PathBuf),
    /// Another request is already baking this video (dedup concurrent bakes).
    AlreadyInFlight(u64),
    /// ffmpeg failed to produce a usable audio file.
    BakeFailed(String),
}

impl std::fmt::Display for BakeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BakeFailure::NotFound => write!(f, "video not found"),
            BakeFailure::MissingSource(p) => write!(f, "source file missing: {p:?}"),
            BakeFailure::AlreadyInFlight(id) => write!(f, "audio is being repaired for video {id}"),
            BakeFailure::BakeFailed(msg) => write!(f, "audio bake failed: {msg}"),
        }
    }
}

impl std::error::Error for BakeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

/// Outcome of a successful ensure/bake — the relative audio filename (stored
/// in the DB as `audio_path`), the absolute path, the actual file size and
/// the video title.
#[derive(Clone, Debug)]
pub struct EnsuredAudio {
    pub video_id: u64,
    pub relative_path: String,
    pub title: String,
    /// Actual size of the `.m4a` file in bytes (what the bake produced).
    pub bytes: u64,
}

/// In-flight bake dedup: concurrent requests for the same video are refused
/// with `BakeFailure::AlreadyInFlight` instead of spawning a duplicate ffmpeg.
fn in_flight_set() -> &'static std::sync::Mutex<HashSet<u64>> {
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<HashSet<u64>>> =
        std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// RAII guard — removes the video id from the in-flight set when dropped.
struct InflightGuard {
    id: u64,
}
impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut set = in_flight_set().lock().unwrap();
        set.remove(&self.id);
    }
}

/// Shared sync path: fast path (file present) or bake + DB persist.
pub fn ensure_audio_sync(cfg: &crate::config::Config, db: &crate::db::Db, id: u64) -> Result<EnsuredAudio, BakeFailure> {
    let video = db
        .get_video_by_id(id)
        .map_err(|e| BakeFailure::BakeFailed(e.to_string()))?
        .ok_or(BakeFailure::NotFound)?;

    let audio_dir = PathBuf::from(&cfg.data_dir).join("audio");
    let abs = audio_dir.join(&video.audio_path);
    if !video.audio_path.is_empty() {
        if let Ok(meta) = std::fs::metadata(&abs) {
            if meta.len() > 0 {
                return Ok(EnsuredAudio {
                    video_id: id,
                    relative_path: video.audio_path.clone(),
                    title: video.title.clone(),
                    bytes: meta.len(),
                });
            }
        }
    }

    std::fs::create_dir_all(&audio_dir)
        .map_err(|e| BakeFailure::BakeFailed(format!("could not create audio dir {audio_dir:?}: {e}")))?;

    let src = PathBuf::from(&video.path);
    if !src.is_file() {
        return Err(BakeFailure::MissingSource(src));
    }

    let rel = match bake_audio_file(&src, &audio_dir, id) {
        Ok(Some(rel)) => rel,
        Ok(None) => return Err(BakeFailure::BakeFailed("ffmpeg produced no usable audio file".to_string())),
        Err(e) => return Err(BakeFailure::BakeFailed(e.to_string())),
    };

    // Persist the new audio_path (best-effort; the next fast path needs it).
    let _ = db.update_paths(id, &video.hls_m3u8, &video.thumbnail_path, &rel);

    let abs = audio_dir.join(&rel);
    let bytes = std::fs::metadata(&abs).map(|m| m.len()).unwrap_or(0);
    let secs = bytes as f64 / 24_000.0;
    eprintln!(
        "audio bake for video {id}: {rel} ({bytes} bytes ≈ {} s of AAC 192k ≈ {} MB)",
        secs,
        secs * 0.024
    );
    Ok(EnsuredAudio {
        video_id: id,
        relative_path: rel,
        title: video.title,
        bytes,
    })
}

/// Async twin for the HTTP handlers — runs the sync bake in a blocking
/// thread so the tokio runtime is never blocked on ffmpeg.
///
/// Takes only `PathBuf`/`u64` parts + the row's audio_path (no `&Db` — the
/// caller persists the DB row itself). Returns `(relative_path, absolute_path, bytes)`.
///
/// Fast path: the row's audio file already exists and is non-empty — returned
/// immediately without running ffmpeg. Otherwise the file is re-baked and the
/// tuple reports the fresh file.
pub async fn ensure_audio_for_video(
    src: &Path,
    audio_dir: &Path,
    id: u64,
    audio_path: &str,
) -> Result<(String, PathBuf, u64), BakeFailure> {
    let src = src.to_path_buf();
    let audio_dir = audio_dir.to_path_buf();

    // Fast path — file already on disk.
    if !audio_path.is_empty() {
        let abs = audio_dir.join(audio_path);
        if let Ok(meta) = std::fs::metadata(&abs) {
            if meta.len() > 0 {
                return Ok((audio_path.to_string(), abs, meta.len()));
            }
        }
    }

    if !src.is_file() {
        return Err(BakeFailure::MissingSource(src));
    }

    let baked = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&audio_dir).ok();
        let _guard = {
            let mut set = in_flight_set().lock().unwrap();
            if !set.insert(id) {
                return Err(BakeFailure::AlreadyInFlight(id));
            }
            InflightGuard { id }
        };
        let rel = match bake_audio_file(&src, &audio_dir, id) {
            Ok(Some(rel)) => rel,
            Ok(None) => return Err(BakeFailure::BakeFailed("ffmpeg produced no usable audio file".to_string())),
            Err(e) => return Err(BakeFailure::BakeFailed(e.to_string())),
        };
        let abs = audio_dir.join(&rel);
        let bytes = std::fs::metadata(&abs).map(|m| m.len()).unwrap_or(0);
        Ok((rel, abs, bytes))
    })
    .await
    .unwrap_or_else(|e| Err(BakeFailure::BakeFailed(format!("inline bake failed: {e}"))));

    baked
}

/// `bake-audio` CLI verb wrapper — sync, loud failure — returns the outcome
/// for user-facing output (title, relative path, bytes).
pub fn bake_audio_for_video(cfg: &crate::config::Config, db: &crate::db::Db, id: u64) -> Result<EnsuredAudio, BakeFailure> {
    ensure_audio_sync(cfg, db, id)
}
