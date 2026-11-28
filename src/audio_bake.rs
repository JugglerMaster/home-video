// Audio pre-bake pipeline (AAC 192k `.m4a`) shared by the ingest flow and the
// `bake-audio` CLI verb.
//
// The source file is read-only; the output goes to `<out_dir>/<video_id>.m4a`.
// An `Err` is only returned when ffmpeg itself could not be launched; a
// failed bake is returned as `Ok(None)` so callers (ingest) can stay
// best-effort.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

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
    /// ffmpeg failed to produce a usable audio file.
    BakeFailed(String),
}

impl std::fmt::Display for BakeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BakeFailure::NotFound => write!(f, "video not found"),
            BakeFailure::MissingSource(p) => write!(f, "source file missing: {p:?}"),
            BakeFailure::BakeFailed(msg) => write!(f, "audio bake failed: {msg}"),
        }
    }
}

impl std::error::Error for BakeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

/// Outcome of a successful bake: the relative audio filename stored in the DB
/// (`audio_path`) and the video title (for user-facing output).
#[derive(Clone, Debug)]
pub struct BakeOutcome {
    pub video_id: u64,
    pub audio_path: String,
    pub title: String,
}

/// Bake audio for an existing video row: locate its source file, produce the
/// `.m4a` under `<data_dir>/audio/`, and update the DB row so `audio_path` is
/// current. Fails loudly (and leaves the row unchanged on bake failure) so the
/// caller can report the reason.
pub fn bake_audio_for_video(
    cfg: &crate::config::Config,
    db: &crate::db::Db,
    id: u64,
) -> Result<BakeOutcome, BakeFailure> {
    let video = db
        .get_video_by_id(id)
        .map_err(|e| BakeFailure::BakeFailed(e.to_string()))?
        .ok_or(BakeFailure::NotFound)?;
    let audio_dir = PathBuf::from(&cfg.data_dir).join("audio");
    std::fs::create_dir_all(&audio_dir)
        .map_err(|e| BakeFailure::BakeFailed(format!("could not create audio dir {audio_dir:?}: {e}")))?;

    let src = PathBuf::from(&video.path);
    if !src.is_file() {
        return Err(BakeFailure::MissingSource(src));
    }

    let audio_dir_id = audio_dir.clone();
    let audio_path = bake_audio_file(&src, &audio_dir_id, id)
        .map_err(|e| BakeFailure::BakeFailed(e.to_string()))?
        .ok_or_else(|| BakeFailure::BakeFailed("ffmpeg produced no usable audio file".to_string()))?;

    db.update_paths(id, &video.hls_m3u8, &video.thumbnail_path, &audio_path)
        .map_err(|e| BakeFailure::BakeFailed(e.to_string()))?;

    Ok(BakeOutcome {
        video_id: id,
        audio_path,
        title: video.title,
    })
}
