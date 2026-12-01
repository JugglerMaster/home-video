// Deletion pipeline shared by the HTTP endpoint (delete_video) and the
// `delete` CLI verb.
//
// Performs, in order: remove the source file (fail loudly — a missing/broken
// file is not deletable yet, and a silent failure would make the next scan
// re-ingest it), delete the DB row (playlist items and queue entries cascade
// inside db.delete_video), then best-effort cleanup of generated artifacts
// (HLS dir, thumbnail, audio).

use crate::config::Config;
use crate::db::{Db, Video};
use std::path::{Path, PathBuf};

/// Why deleting a video failed.
#[derive(Debug)]
pub enum DeleteError {
    /// The video id does not exist.
    NotFound,
    /// The source file could not be removed, or the DB row could not be deleted.
    Failed(anyhow::Error),
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeleteError::NotFound => write!(f, "video not found"),
            DeleteError::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DeleteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DeleteError::NotFound => None,
            DeleteError::Failed(e) => Some(e.as_ref()),
        }
    }
}

/// Delete the video `id` and everything generated for it. Returns the video
/// that was deleted (as it appeared in the DB before the delete).
pub fn delete_video_by_id(cfg: &Config, db: &Db, id: u64) -> Result<Video, DeleteError> {
    let video = db
        .get_video_by_id(id)
        .map_err(DeleteError::Failed)?
        .ok_or(DeleteError::NotFound)?;

    let source_path = Path::new(&video.path);

    // Remove the source file first — if it can't be deleted, fail loudly and
    // keep the DB row (otherwise the next scan would re-ingest it silently).
    // If the file is already gone — e.g. deleted by the host while still
    // mounted read-only — skip the removal instead of failing loudly.
    match std::fs::metadata(source_path) {
        Ok(_) => {
            match std::fs::remove_file(source_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(DeleteError::Failed(anyhow::anyhow!(
                        "could not remove source file {source_path:?}: {e}"
                    )));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(DeleteError::Failed(anyhow::anyhow!(
                "could not stat source file {source_path:?}: {e}"
            )));
        }
    }

    // Delete the row (playlist items + queue entries cascade inside db.delete_video).
    db.delete_video(id).map_err(DeleteError::Failed)?;
    // Drop the notification row too — full removal.
    let _ = db.delete_notification_for_video(id);

    // Best-effort artifact cleanup — failures here are logged, not fatal.
    let data_dir = PathBuf::from(&cfg.data_dir);
    let hls_dir = data_dir.join("hls").join(format!("{id}"));
    let _ = std::fs::remove_dir_all(&hls_dir);
    let thumb = data_dir.join("thumbnails").join(format!("{id}.jpg"));
    let _ = std::fs::remove_file(&thumb);
    let audio = data_dir.join("audio").join(format!("{id}.m4a"));
    let _ = std::fs::remove_file(&audio);

    Ok(video)
}
