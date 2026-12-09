// Queue module — per-import job tracking for the Conversion Queue page.
//
// The queue lists every YouTube video that is in-flight or failed with a
// status badge ("downloading" or "converting") and the latest raw progress
// line from yt-dlp or ffmpeg. The store is in-memory: jobs are lost when the
// container restarts, which is acceptable — the library (the DB) is the
// source of truth once a video is ingested and the source file cleaned up.

use serde::Serialize;
use std::path::PathBuf;

/// Life-cycle of a YouTube import job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum JobStatus {
    /// yt-dlp is downloading this video.
    Downloading,
    /// The file has been downloaded and the ingest pipeline is converting it.
    Converting,
    /// Queued for conversion but not converting yet — waiting for a free
    /// local conversion slot (the semaphore serializes ffmpeg work) or for a
    /// remote worker to claim the job.
    Queued,
    /// Download or conversion failed; surfaced with a retry button.
    Failed,
    /// Fully converted and the source file was deleted.
    Done,
    /// Cancelled by the user (the child process was killed).
    Cancelled,
}

impl JobStatus {
    /// The human label shown next to the video title in the queue.
    pub fn label(&self) -> &'static str {
        match self {
            JobStatus::Downloading => "downloading",
            JobStatus::Converting => "converting",
            JobStatus::Queued => "waiting",
            JobStatus::Failed => "failed",
            JobStatus::Done => "done",
            JobStatus::Cancelled => "cancelled",
        }
    }

    /// Whether this status means the job is still in flight (downloading,
    /// converting, or waiting for a conversion slot).
    pub fn is_inflight(&self) -> bool {
        matches!(
            self,
            JobStatus::Downloading | JobStatus::Converting | JobStatus::Queued
        )
    }
}

/// One YouTube import job (single video or a playlist entry).
#[derive(Clone, Serialize)]
pub struct Job {
    pub id: u64,
    pub title: String,
    pub url: String,
    /// Path of the source mp4 under `youtube_download_dir`. Set after the
    /// download finishes.
    pub source_path: Option<PathBuf>,
    /// The DB video id, once the video has been ingested.
    pub video_id: Option<u64>,
    pub status: JobStatus,
    /// Latest raw progress line (e.g. from yt-dlp or ffmpeg).
    pub progress_text: Option<String>,
    /// Percent of the current phase (download % during downloading, conversion %
    /// during converting), when the source duration is known.
    pub progress_pct: Option<f64>,
    /// The subdir under the download dir where yt-dlp writes this job's
    /// files (import_{ts}). Set at job creation. Used when the user cancels
    /// the job to detect .part/.ytdl leftovers without re-scanning the
    /// download root.
    pub subdir: Option<PathBuf>,
    /// Error detail, when status is Failed.
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// In-memory job store.
#[derive(Clone, Default)]
pub struct Store {
    jobs: std::sync::Arc<std::sync::Mutex<Vec<Job>>>,
}

impl Store {
    pub fn new() -> Self {
        Self {
            jobs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Append a job and return its id.
    pub fn add(&mut self, mut job: Job) -> u64 {
        let mut jobs = self.jobs.lock().unwrap();
        let id = jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        job.id = id;
        jobs.push(job.clone());
        id
    }

    /// Update a job in place. Returns the updated job, or None if the id is
    /// unknown.
    pub fn update(&mut self, id: u64, f: impl FnOnce(&mut Job)) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs.iter_mut().find(|j| j.id == id)?;
        f(job);
        job.updated_at = now_utc();
        Some(job.clone())
    }

    /// All jobs, most-recent-first.
    pub fn list(&self) -> Vec<Job> {
        let mut jobs = self.jobs.lock().unwrap().clone();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.id));
        jobs
    }

    /// Look up a job by id.
    pub fn get(&self, id: u64) -> Option<Job> {
        self.jobs.lock().unwrap().iter().find(|j| j.id == id).cloned()
    }

    /// Remove a job and return it, or None if the id is unknown. The job is
    /// dropped from the store entirely (no in-memory tracking left).
    pub fn remove(&mut self, id: u64) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap();
        let pos = jobs.iter().position(|j| j.id == id)?;
        let job = jobs.remove(pos);
        Some(job)
    }

    /// Remove every job that points at the given `video_id`. Returns the
    /// number of entries dropped.
    pub fn remove_by_video_id(&mut self, video_id: u64) -> usize {
        let mut jobs = self.jobs.lock().unwrap();
        let before = jobs.len();
        jobs.retain(|j| j.video_id != Some(video_id));
        before - jobs.len()
    }
}


/// Simple UTC timestamp, mirroring the server's own `now` style.
fn now_utc() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{}.{}", t.as_secs(), t.subsec_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_status_has_waiting_label() {
        assert_eq!(JobStatus::Queued.label(), "waiting");
    }

    #[test]
    fn inflight_statuses_include_queued() {
        assert!(JobStatus::Downloading.is_inflight());
        assert!(JobStatus::Converting.is_inflight());
        assert!(JobStatus::Queued.is_inflight());
        assert!(!JobStatus::Done.is_inflight());
        assert!(!JobStatus::Failed.is_inflight());
        assert!(!JobStatus::Cancelled.is_inflight());
    }
}
