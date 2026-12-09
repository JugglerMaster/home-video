// Ingestion pipeline (S2).
//
// Scans watch dirs, dedupes by fingerprint (size + mtime + first-1MB sha256),
// extracts metadata with ffprobe, generates a thumbnail with ffmpeg,
// segments to HLS (copy-stream when possible, re-encode otherwise), and
// indexes into SQLite.
//
// Layout under data_dir:
//   home-video.db
//   hls/{video_id}/playlist.m3u8 + seg_*.ts
//   thumbnails/{video_id}.jpg

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::db::Video;
use crate::server::AppState;
use crate::audio_bake::bake_audio_file;
use crate::server::ConversionItem;
use crate::cancel;

/// Video file extensions we recognize (case-insensitive).
const VIDEO_EXTS: [&str; 11] = [
    "mp4", "mkv", "avi", "mov", "webm",
    "m4v", "flv", "wmv", "ts", "m2ts", "3gp",
];

/// Video codecs that can be copy-streamed into HLS without re-encoding and
/// that browsers can play in HLS (the playback-supported list). Everything
/// else is re-encoded to a universally playable codec so it plays in all
/// browsers.
const COPY_STREAM_CODECS: [&str; 2] = ["h264", "hevc"];

/// Playback-supported formats: the set browsers can decode in HLS. A source
/// codec in this set is copy-streamed; otherwise it must be converted.
pub const PLAYBACK_SUPPORTED_FORMATS: [&str; 2] = ["h264", "hevc"];

/// Formats we can convert a source to (the conversion target list).
pub const CONVERT_TARGET_FORMATS: [&str; 2] = ["h264", "hevc"];

/// Quality presets for re-encoding. (crf, preset). Lower CRF = better
/// quality = bigger file. Defaults: medium.
const QUALITY_PRESETS: &[(&str, &str, &str)] = &[
    ("low", "28", "veryfast"),
    ("medium", "23", "medium"),
    ("high", "18", "slow"),
];

/// Settings read from the config that drive the HLS conversion step.
#[derive(Clone, Debug)]
pub struct ConvertSettings {
    pub quality: String,
    pub target_format: String,
    pub convert_all: bool,
    /// Explicit thread count, or None for "auto" (all but one core).
    pub threads: Option<u32>,
}

impl ConvertSettings {
    /// Build from the app config.
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self {
            quality: cfg.convert_quality.clone(),
            target_format: cfg.default_convert_format.clone(),
            convert_all: cfg.convert_all,
            threads: cfg.convert_threads,
        }
    }

    /// Look up the (crf, preset) for the configured quality; fall back to
    /// medium when the string is unrecognized.
    pub fn crf_preset(&self) -> (String, String) {
        match QUALITY_PRESETS
            .iter()
            .find(|p| p.0 == self.quality.as_str())
            .map(|p| (p.1.to_string(), p.2.to_string()))
        {
            Some((crf, preset)) => (crf, preset),
            None => ("23".to_string(), "medium".to_string()),
        }
    }

    /// Whether a source codec needs conversion (i.e. is not playback-supported).
    pub fn needs_conversion(codec: &str) -> bool {
        !COPY_STREAM_CODECS.contains(&codec)
    }

    /// Whether we should actually re-encode a non-playback codec. If
    /// `convert_all` is off, non-playback codecs are left unconverted.
    pub fn should_convert(&self, codec: &str) -> bool {
        Self::needs_conversion(codec) && self.convert_all
    }

    /// Build the ffmpeg args for converting to `target_format` at the
    /// configured quality. Returns None if the target format is unsupported.
    pub fn convert_args(&self) -> Option<Vec<String>> {
        if !self.valid_target() {
            return None;
        }
        let (crf, preset) = self.crf_preset();
        // HEVC uses libx265; h264 uses libx264.
        let encoder = if self.target_format == "hevc" {
            "libx265"
        } else {
            "libx264"
        };
        let params_flag = if self.target_format == "hevc" {
            "-x265-params"
        } else {
            "-x264-params"
        };
        let threads = self.effective_threads();
        Some(
            [
                "-c:v", encoder, "-crf", &crf, "-preset", &preset,
                params_flag, &format!("threads={}", threads),
                "-c:a", "aac", "-b:a", "192k",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        )
    }

    /// Thread count to use: the explicit value, or auto (total cores minus
    /// one, leaving one core free to serve the server). Floor of 1.
    pub fn effective_threads(&self) -> u32 {
        self.threads.unwrap_or_else(|| {
            let total = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1);
            total.saturating_sub(1).max(1)
        })
    }

    /// Whether the target format is a valid conversion target.
    pub fn valid_target(&self) -> bool {
        CONVERT_TARGET_FORMATS.contains(&self.target_format.as_str())
    }
}

/// ffprobe metadata.
#[derive(Clone, Debug)]
pub struct Probe {
    pub duration: f64,
    pub size: i64,
    pub bitrate: i64,
    pub resolution: String,
    pub codec: String,
}

fn now() -> String {
    let t = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{}.{}", t.as_secs(), t.subsec_millis())
}

/// Recursive video file scan under `dirs`.
pub fn scan_video_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        scan_dir(dir, &mut out);
    }
    out
}

fn scan_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            if path.is_dir() {
                scan_dir(&path, out);
            } else if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if VIDEO_EXTS.iter().any(|v| v.eq_ignore_ascii_case(ext)) {
                        out.push(path);
                    }
                }
            }
        }
    }
}

/// Fingerprint = sha256("{size} {mtime} {first_1mb_hash}").
pub fn fingerprint(path: &Path) -> Result<String> {
    let meta = fs::metadata(path)?;
    let size = meta.len() as i64;
    let mtime = meta.modified()?;
    // First 1 MB hash.
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut reader = fs::File::open(path)?;
    let mut total = 0usize;
    while total < 1024 * 1024 {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n;
    }
    let first_1mb = hex::encode(hasher.finalize());
    let mtime_s = mtime.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let fp = sha256_string(&format!("{size} {mtime_s} {first_1mb}"));
    Ok(fp)
}

fn sha256_string(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Extract metadata with ffprobe.
pub fn probe(path: &Path) -> Result<Probe> {
    let output = std::process::Command::new("ffprobe")
        .args([
            "-v", "error",
            "-show_entries", "format=duration,size,bit_rate",
            "-show_entries", "stream=codec_name,width,height",
            "-of", "json",
            path.to_str().unwrap_or_default(),
        ])
        .output()
        .context("ffprobe")?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let val: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout))?;
    // ffprobe emits numeric fields as strings; parse accordingly.
    let format = &val["format"];
    let empty: Vec<serde_json::Value> = Vec::new();
    let streams = val["streams"].as_array().unwrap_or(&empty);
    let duration: f64 = format["duration"]
        .as_f64()
        .or_else(|| format["duration"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0);
    let size: i64 = format["size"]
        .as_i64()
        .or_else(|| format["size"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let bitrate: i64 = format["bit_rate"]
        .as_i64()
        .or_else(|| format["bit_rate"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0);
    let (resolution, codec) = streams
        .iter()
        .find(|s| s.get("width").is_some() && s.get("height").is_some())
        .map(|s| {
            let w = s["width"].as_i64().unwrap_or(0);
            let h = s["height"].as_i64().unwrap_or(0);
            let c = s["codec_name"].as_str().unwrap_or("unknown");
            (format!("{w}x{h}"), c.to_string())
        })
        .unwrap_or_else(|| ("0x0".to_string(), "unknown".to_string()));
    Ok(Probe {
        duration,
        size,
        bitrate,
        resolution,
        codec,
    })
}

/// Generate a thumbnail (ffmpeg, 10s in, 480p wide).
///
/// Tries a frame at 10s first; falls back to 0s if the video is shorter than
/// 10s. ffmpeg exits 0 even when it produces no frame (e.g. seeking past the
/// end), so each attempt is verified by checking the output file actually
/// exists and is non-empty rather than trusting the exit code.
fn thumbnail_attempt(src: &Path, ss: &str, out: &Path) -> Result<bool> {
    if out.exists() && fs::remove_file(out).is_err() {
        return Ok(false);
    }
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-y", "-ss", ss,
            "-i", src.to_str().unwrap_or_default(),
            "-frames:v", "1",
            "-vf", "scale=480:-2",
            "-q:v", "5",
            out.to_str().unwrap_or_default(),
        ])
        .output()
        .context("ffmpeg thumbnail")?
        ;
    if !output.status.success() {
        return Ok(false);
    }
    let ok = out.exists()
        && out
            .metadata()
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    if !ok {
        eprintln!(
            "thumbnail attempt (ss={ss}) produced no file: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(ok)
}

pub fn thumbnail(src: &Path, out: &Path) -> Result<()> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    // Try 10s in first; fall back to 0s for short videos. A spawn failure
    // (e.g. missing ffmpeg) propagates as an error rather than panicking.
    if thumbnail_attempt(src, "00:00:10", out)? {
        return Ok(());
    }
    if thumbnail_attempt(src, "0", out)? {
        return Ok(());
    }
    Err(anyhow::anyhow!("thumbnail failed for {}", src.display()))
}

/// Segment to HLS. Copy-stream (no re-encode) when the source video codec is
/// H.264/HEVC; otherwise re-encode to the configured target format at the
/// configured quality (if `convert_all` is on). If `convert_all` is off and
/// the source codec is not playback-supported, return an error so the video
/// is flagged unplayable. Writes playlist.m3u8 + seg_*.ts into out_dir.
/// Snapshot of the live conversion progress — the raw ffmpeg line and the
/// computed percent (`Some` when the line carries a parseable `time=`
/// duration and the source duration is known).
#[derive(Clone, Debug, Default)]
pub struct ProgressSnapshot {
    pub text: String,
    pub pct: Option<f64>,
}

/// Parse an ffmpeg `time=` token out of a progress line and compute a percent
/// against `duration`. Returns `None` when the line or the token is unparseable.
fn parse_hls_pct(line: &str, duration: f64) -> Option<f64> {
    if duration <= 0.0 {
        return None;
    }
    let idx = line.find("time=")?;
    let rest = &line[idx + 5..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ':' || *c == '.')
        .collect();
    if token.is_empty() {
        return None;
    }
    let parts: Vec<&str> = token.split(':').collect();
    let seconds = match parts.len() {
        1 => token.parse::<f64>().ok()?,
        2 => {
            let m = parts[0].parse::<f64>().ok()?;
            let s = parts[1].parse::<f64>().ok()?;
            m * 60.0 + s
        }
        3 => {
            let h = parts[0].parse::<f64>().ok()?;
            let m = parts[1].parse::<f64>().ok()?;
            let s = parts[2].parse::<f64>().ok()?;
            h * 3600.0 + m * 60.0 + s
        }
        _ => return None,
    };
    Some((seconds / duration * 100.0).min(99.0))
}

pub fn hls(
    src: &Path,
    out_dir: &Path,
    codec: &str,
    settings: &ConvertSettings,
    duration: f64,
    on_progress: Option<std::sync::Arc<std::sync::Mutex<ProgressSnapshot>>>,
    job_id: Option<u64>,
) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    let src_str = src.display().to_string();
    let mut args: Vec<String> = vec!["-y".into(), "-i".into(), src_str];
    if COPY_STREAM_CODECS.contains(&codec) {
        args.extend(["-c".into(), "copy".into()]);
    } else if settings.should_convert(codec) {
        match settings.convert_args() {
            Some(extra) => args.extend(extra),
            None => {
                let target = settings.target_format.clone();
                return Err(anyhow::anyhow!(
                    "unsupported target format for codec {codec}: {target}"
                ));
            }
        }
    } else {
        // convert_all is off and the source is not playback-supported: we
        // cannot produce a playable HLS stream. Flag the video unplayable.
        return Err(anyhow::anyhow!(
            "codec {codec} is not playback-supported and conversion is disabled"
        ));
    }
    args.extend(
        [
            "-f", "hls",
            "-hls_time", "6",
            "-hls_list_size", "0",
            "-hls_segment_filename", "seg_%03d.ts",
            "playlist.m3u8",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    // Stream stderr so we can report real progress. ffmpeg writes progress
    // lines (e.g. "frame=... time=00:01:23.45 bitrate=...") to stderr; the
    // playlist is written to the current directory regardless.
    let mut child = std::process::Command::new("ffmpeg")
        .current_dir(out_dir)
        .args(&args)
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .context("ffmpeg hls")?;
    let stderr = child.stderr.take().unwrap();

    // For a cancel-able job: move the child into the shared registry handle
    // so the /api/queue/jobs/:id/cancel endpoint can kill it mid-flight.
    // In the unregistered path the child stays local and waits the same way.
    enum ChildHolder {
        Local(std::process::Child),
        Registered(Arc<Mutex<Option<std::process::Child>>>),
    }
    let mut child_holder = if let Some(j) = job_id {
        ChildHolder::Registered(cancel::register(j, child))
    } else {
        ChildHolder::Local(child)
    };
    let progress_sink = on_progress.clone();
    // Keep the last lines of stderr so the failure can report the real cause
    // (e.g. a codec the box can't encode) instead of a generic "hls failed".
    let tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tail_reader = tail.clone();
    let stop_poll = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_poll = stop_poll.clone();
    // Copy-stream (-c copy, the common h264/hevc path) emits almost no stderr
    // lines, so progress is mostly implicit. Poll the segment dir for .ts
    // files to give an honest percent that reflects actual output.
    let out_dir_for_poll = out_dir.to_path_buf();
    let duration_for_poll = duration;
    let poll_sink = on_progress.clone();
    let poll_reader = std::thread::spawn(move || {
        while !stop_for_poll.load(std::sync::atomic::Ordering::Relaxed) {
            let files = std::fs::read_dir(&out_dir_for_poll)
                .map(|rd| rd.filter_map(|r| r.ok()).filter(|e| {
                    e.file_name().to_string_lossy().ends_with(".ts")
                }).count())
                .unwrap_or(0);
            if duration_for_poll > 0.0 && files > 0 {
                let pct = (files as f64 * 6.0 / duration_for_poll * 100.0).min(99.0);
                if let Some(sink) = poll_sink.as_ref() {
                    let mut guard = sink.lock().unwrap();
                    guard.pct = Some(pct);
                    guard.text = format!("{files} segments written");
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
    });
    let reader = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            let line = line.unwrap_or_default();
            if line.trim().is_empty() {
                continue;
            }
            if let Some(sink) = progress_sink.as_ref() {
                let pct = parse_hls_pct(&line, duration);
                let text = line.trim().to_string();
                let mut guard = sink.lock().unwrap();
                guard.text = text;
                // Only overwrite pct if this line parsed a real percentage;
                // otherwise keep the segment-poll's estimate (copy-stream
                // emits no progress lines, but the poll thread tracks segments).
                if pct.is_some() {
                    guard.pct = pct;
                }
            }
            let mut tail = tail_reader.lock().unwrap();
            tail.push(line.trim().to_string());
            if tail.len() > 6 {
                tail.remove(0);
            }
        }
    });
    let reader_status = match &mut child_holder {
        ChildHolder::Local(c) => c.wait().context("ffmpeg hls")?,
        ChildHolder::Registered(h) => cancel::wait_registered(h).context("ffmpeg hls")?,
    };
    if let Some(j) = job_id {
        cancel::drop(j);
    }
    stop_poll.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = poll_reader.join();
    let _ = reader.join();
    if !reader_status.success() {
        let tail_vec = tail.lock().unwrap().clone();
        let detail = if tail_vec.is_empty() {
            "hls failed".to_string()
        } else {
            format!("hls failed: {}", tail_vec.join(" | "))
        };
        return Err(anyhow::anyhow!(detail));
    }
    Ok(())
}


/// Outcome of a successful ingest — the video's id and whether the HLS step
/// actually produced a playable playlist (`true`) or failed (`false`).
///
/// `deferred` is true when remote compute is enabled and a worker claimed the
/// job during the fallback window: the video is indexed but HLS/thumbnails/
/// audio have NOT been produced yet — the helper will. Callers must NOT mark
/// it failed, must NOT delete the source file, and must NOT remove it from the
/// queue; the remote complete handler takes over.
#[derive(Clone, Debug)]
pub struct IngestOutcome {
    pub video_id: u64,
    pub playable: bool,
    /// The ffmpeg/HLS failure detail when playable is false; None otherwise.
    pub error: Option<String>,
    pub deferred: bool,
}

/// Ingest a single video file into the app.
/// Flip a queue job between "converting" and "waiting" while it crosses the
/// conversion semaphore. `waiting = true` marks the job as queued (it is
/// about to block on the semaphore); `waiting = false` marks it as actively
/// converting again (the permit was acquired). Jobs without a queue entry
/// (folder scans) are unaffected.
fn set_job_conversion_state(state: &AppState, job_id: Option<u64>, waiting: bool) {
    let Some(job_id) = job_id else { return };
    let _ = state.queue.lock().unwrap().update(job_id, |j| {
        if waiting {
            if j.status == crate::queue::JobStatus::Converting {
                j.status = crate::queue::JobStatus::Queued;
            }
        } else if j.status == crate::queue::JobStatus::Queued {
            j.status = crate::queue::JobStatus::Converting;
        }
    });
}

/// True when the queue job for `job_id` was cancelled — e.g. while it waited
/// for the conversion semaphore. Callers abort instead of doing work the
/// user asked to drop. Jobs without a queue entry (folder scans) are never
/// cancelled this way.
fn job_cancelled(state: &AppState, job_id: Option<u64>) -> bool {
    let Some(job_id) = job_id else { return false };
    state
        .queue
        .lock()
        .unwrap()
        .get(job_id)
        .map(|j| j.status == crate::queue::JobStatus::Cancelled)
        .unwrap_or(false)
}

pub async fn ingest(
    state: &AppState,
    path: &Path,
    title: Option<&str>,
    on_progress: Option<std::sync::Arc<std::sync::Mutex<ProgressSnapshot>>>,
    job_id: Option<u64>,
) -> Result<Option<IngestOutcome>> {
    let fp = fingerprint(path)?;

    // Prefer an explicit title (e.g. from yt-dlp metadata); fall back to the
    // file stem (used by the scan pipeline and local files).
    let title = title
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_default()
        });

    // Dedupe.
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = db_guard.as_ref() {
            if db.find_by_fingerprint(&fp)?.is_some() {
                return Ok(None);
            }
        }
    }

    let probe = probe(path)?;

    let (data_dir, convert) = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => (c.data_dir.clone(), ConvertSettings::from_config(c)),
            None => return Err(anyhow::anyhow!("not configured")),
        }
    };
    let hls_dir = PathBuf::from(&data_dir).join("hls");
    let thumb_dir = PathBuf::from(&data_dir).join("thumbnails");
    let audio_dir = PathBuf::from(&data_dir).join("audio");
    fs::create_dir_all(&hls_dir)?;
    fs::create_dir_all(&thumb_dir)?;
    fs::create_dir_all(&audio_dir)?;

    // Insert (placeholder paths) to get an ID.
    let now = now();
    let video_id = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => {
                let v = Video {
                    id: 0,
                    fingerprint: fp.clone(),
                    path: path.display().to_string(),
                    title: title.clone(),
                    description: String::new(),
                    tags: String::new(),
                    duration: probe.duration,
                    resolution: probe.resolution.clone(),
                    codec: probe.codec.clone(),
                    size: probe.size,
                    bitrate: probe.bitrate,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    hls_m3u8: String::new(),
                    thumbnail_path: String::new(),
                    playback_position: 0.0,
                    favorite: false,
                    audio_path: String::new(),
                    folder_id: None,
                };
                db.insert_video(&v)?
            }
            None => return Err(anyhow::anyhow!("no db in state")),
        }
    };

    // Whether the NAS may convert locally at all (Remote-compute setting).
    let local_conversion_allowed = {
        let cfg_guard = state.config.lock().unwrap();
        match &*cfg_guard {
            Some(c) => c.remote_compute.local_conversion_allowed,
            None => true,
        }
    };

    // Remote-compute branch (docs/plans/remote-compute.md).
    // When enabled, create a durable job row and wait for a worker to claim
    // it. If the worker claims the job during `local_fallback_seconds` the
    // NAS does nothing — the helper runs the whole pipeline and its
    // `/complete` handler writes the paths to the DB. If no worker claims
    // within the fallback window, the job is either deleted and we fall back
    // to the local pipeline below, or (when `local_conversion_allowed` is
    // false) kept pending for a worker to claim later.
    let (remote_cfg, remote_enabled) = {
        let cfg_guard = state.config.lock().unwrap();
        match &*cfg_guard {
            Some(c) => (c.remote_compute.clone(), c.remote_compute.enabled && !c.remote_compute.token.trim().is_empty()),
            None => (Default::default(), false),
        }
    };

    if remote_enabled {
        // Ensure a conversion job exists for this video (idempotent — an
        // active job is reused, never recreated).
        let conversion_job_id = {
            let db_guard = state.db.lock().unwrap();
            match &*db_guard {
                Some(db) => db
                    .get_active_conversion_job(video_id)
                    .map(|j| j.id)
                    .or_else(|| db.create_conversion_job(video_id).ok().flatten()),
                None => None,
            }
        };
        if conversion_job_id.is_some() {
            let fallback = std::time::Duration::from_secs(remote_cfg.local_fallback_seconds);
            let start = std::time::Instant::now();
            let mut claimed = false;
            while start.elapsed() < fallback {
                // Guard is only needed for the instantaneous read — drop it
                // before every await so the future stays Send.
                claimed = {
                    let db_guard = state.db.lock().unwrap();
                    match &*db_guard {
                        Some(db) => db
                            .get_active_conversion_job(video_id)
                            .map(|j| j.status == "leased")
                            .unwrap_or(false),
                        None => false,
                    }
                };
                if claimed {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if claimed {
                // Worker has the job: nothing else to do here. The /complete
                // handler writes the paths to the DB.
                return Ok(Some(IngestOutcome {
                    video_id,
                    playable: false,
                    error: None,
                    deferred: true,
                }));
            }
            if local_conversion_allowed {
                // No worker claimed within the fallback window — fall back to
                // local conversion.
                let db_guard = state.db.lock().unwrap();
                if let Some(db) = &*db_guard {
                    let _ = db.delete_conversion_jobs_by_video(video_id);
                }
            } else {
                // Remote compute is on, but the NAS never converts locally —
                // keep the pending job for a worker to claim later.
                return Ok(Some(IngestOutcome {
                    video_id,
                    playable: false,
                    error: None,
                    deferred: true,
                }));
            }
        }
    }

    if !local_conversion_allowed {
        // NAS never converts locally (remote compute only) — the video is
        // indexed and tracked, but no HLS/thumbnail/audio is produced here.
        // If remote compute is enabled, the job is kept pending for a worker
        // to claim it; the video is not failed or deleted by the caller.
        return Ok(Some(IngestOutcome {
            video_id,
            playable: false,
            error: None,
            deferred: true,
        }));
    }

    // Serialize conversion (ffmpeg + thumbnail + audio pre-bake) so 2+ at a
    // time doesn't overwhelm the box; downloads still run concurrently. While
    // this job waits for the (single) permit it shows as "waiting to convert".
    set_job_conversion_state(state, job_id, true);
    let _conversion_permit = match state.conversion_semaphore.acquire().await {
        Ok(p) => Some(p),
        Err(_) => return Ok(None), // semaphore closed: video is not processable
    };
    set_job_conversion_state(state, job_id, false);

    // The job may have been cancelled while it waited for the permit — stop
    // instead of converting a video the user asked to drop.
    if job_cancelled(state, job_id) {
        return Err(anyhow::anyhow!("job cancelled while queued for conversion"));
    }

    // Process (best-effort: a single bad file must not abort the scan; a
    // video that fails to become playable is still indexed and flagged).
    let hls_dir_id = hls_dir.join(video_id.to_string());
    fs::create_dir_all(&hls_dir_id)?;
    let thumb_path = thumb_dir.join(format!("{}.jpg", video_id));
    let thumb_ok = thumbnail(path, &thumb_path).is_ok();
    if !thumb_ok {
        eprintln!(
            "video {video_id}: thumbnail failed (continuing; video may lack a thumbnail)"
        );
    }
    let codec = probe.codec.clone();
    let codec_owned = codec.clone();
    let src_owned = path.to_path_buf();
    let hls_dir_id_owned = hls_dir_id.clone();
    let convert_owned = convert.clone();
    // Audio pre-bake (UPnP/Sonos casting): bake in parallel with HLS.
    let audio_src_owned = path.to_path_buf();
    let audio_dir_id_owned = audio_dir.clone();
    let audio_video_id = video_id;

    // Track in-progress conversions so /api/conversions can report them.
    let queue_entry: Option<ConversionItem> = if convert.should_convert(codec.as_str()) {
        let entry = ConversionItem {
            video_id,
            title: title.clone(),
            started_at: now.clone(),
        };
        { let mut q = state.conversions.lock().unwrap(); q.push(entry.clone()); }
        Some(entry)
    } else {
        None
    };

    let hls_future = tokio::task::spawn_blocking(move || {
        hls(
            &src_owned,
            &hls_dir_id_owned,
            &codec_owned,
            &convert_owned,
            probe.duration,
            on_progress,
            job_id,
        )
    });
    let audio_future = tokio::task::spawn_blocking(move || {
        bake_audio_file(&audio_src_owned, &audio_dir_id_owned, audio_video_id)
    });

    let hls_result = match hls_future.await {
        Ok(inner) => inner,
        Err(e) => Err(anyhow::anyhow!("hls join error: {e}")),
    };
    let hls_ok = hls_result.is_ok();
    let hls_error = if hls_ok { None } else { Some(format!("{:#}", hls_result.unwrap_err())) };
    if !hls_ok {
        eprintln!(
            "video {video_id}: could not produce playable HLS (codec={codec}); marking unplayable"
        );
    }

    let audio_path = match audio_future.await {
        Ok(inner) => match inner {
            Ok(p) => p,
            Err(e) => {
                eprintln!("video {video_id}: audio pre-bake failed: {e}");
                None
            }
        },
        Err(e) => {
            eprintln!("video {video_id}: audio join error: {e}");
            None
        }
    };

    // Drop from the conversion queue once the step is done (success or fail).
    if let Some(entry) = &queue_entry {
        let mut q = state.conversions.lock().unwrap();
        q.retain(|c| c.video_id != entry.video_id);
    }

    // Update DB.
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = &*db_guard {
            let m3u8 = if hls_ok { format!("{video_id}/playlist.m3u8") } else { String::new() };
            let thumb = if thumb_ok { format!("{video_id}.jpg") } else { String::new() };
            let audio = audio_path.unwrap_or_default();
            db.update_paths(video_id, &m3u8, &thumb, &audio)?;
        }
    }

    refresh_notification_for_video(state, video_id);

    // Drop the video from the DB queue once the pipeline has run — whether
    // it succeeded or failed, the video is no longer "waiting in line".
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = &*db_guard {
            let _ = db.remove_queue_by_video(video_id);
        }
    }

    println!("ingested {} (id={})", path.display(), video_id);
    Ok(Some(IngestOutcome {
        video_id,
        playable: hls_ok,
        error: hls_error,
        deferred: false,
    }))
}

/// Re-run the conversion (HLS + audio + thumbnail) for an existing video
/// from its source path. Mirrors the ingest pipeline — it reuses the same
/// thumbnail, hls and audio-bake helpers. Returns `Ok(true)` when the HLS
/// step produced a playable playlist; `Ok(false)` when HLS failed (the DB
/// row is left as unplayable and the source file is kept). Errors if the
/// video is missing or the source file is unreadable.
/// Ensure the notification row exists for `video_id` and is current:
/// "done" when the video is playable (hls_m3u8 is set), "failed" when it is
/// still unplayable.
///
/// Idempotent — the upsert in `db.rs` preserves the done dismissal if the
/// row is already a done row. Callers should call this after ingest or a
/// retry-conversion so the notification table never drifts from the state
/// actually on disk and in the DB.
pub fn refresh_notification_for_video(state: &AppState, video_id: u64) {
    let db_guard = state.db.lock().unwrap();
    let Some(db) = db_guard.as_ref() else { return };
    let video = db.get_video_by_id(video_id).ok().flatten();
    let Some(video) = video else { return };
    let playable = !video.hls_m3u8.is_empty();
    let source_path = PathBuf::from(&video.path);
    let source_exists = source_path.exists();
    let error = if playable {
        None
    } else {
        Some("conversion failed — video kept in DB as unplayable".to_string())
    };
    let kind = if playable { "done" } else { "failed" };
    let source_path_str: Option<&str> = if source_exists { Some(video.path.as_str()) } else { None };
    let _ = db.upsert_notification(
        Some(video_id),
        None,
        kind,
        video.title.as_str(),
        error.as_deref(),
        source_path_str,
        source_exists,
        playable,
    );
}

pub async fn retry_conversion(
    state: &AppState,
    video_id: u64,
    on_progress: Option<std::sync::Arc<std::sync::Mutex<ProgressSnapshot>>>,
    job_id: Option<u64>,
) -> Result<Option<IngestOutcome>> {
    let (source_path, codec) = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => {
                let v = db
                    .get_video_by_id(video_id)?
                    .ok_or_else(|| anyhow::anyhow!("video {video_id} not found"))?;
                (v.path.clone(), v.codec.clone())
            }
            None => return Err(anyhow::anyhow!("no db in state")),
        }
    };
    let source = PathBuf::from(&source_path);
    if !source.exists() {
        return Err(anyhow::anyhow!("source file missing: {source_path}"));
    }
    let probe = probe(&source)?;
    let (data_dir, convert) = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => (c.data_dir.clone(), ConvertSettings::from_config(c)),
            None => return Err(anyhow::anyhow!("not configured")),
        }
    };

    // Whether the NAS may convert locally at all (remote compute setting).
    let local_conversion_allowed = {
        let cfg_guard = state.config.lock().unwrap();
        match &*cfg_guard {
            Some(c) => c.remote_compute.local_conversion_allowed,
            None => true,
        }
    };

    // Remote-compute branch (same semantics as the ingest path).
    let (remote_cfg, remote_enabled) = {
        let cfg_guard = state.config.lock().unwrap();
        match &*cfg_guard {
            Some(c) => (c.remote_compute.clone(), c.remote_compute.enabled && !c.remote_compute.token.trim().is_empty()),
            None => (Default::default(), false),
        }
    };
    if remote_enabled {
        // Ensure a conversion job exists for this video (idempotent — an
        // active job is reused, never recreated).
        let conversion_job_id = {
            let db_guard = state.db.lock().unwrap();
            match &*db_guard {
                Some(db) => db
                    .get_active_conversion_job(video_id)
                    .map(|j| j.id)
                    .or_else(|| db.create_conversion_job(video_id).ok().flatten()),
                None => None,
            }
        };
        if conversion_job_id.is_some() {
            let fallback = std::time::Duration::from_secs(remote_cfg.local_fallback_seconds);
            let start = std::time::Instant::now();
            let mut claimed = false;
            while start.elapsed() < fallback {
                claimed = {
                    let db_guard = state.db.lock().unwrap();
                    match &*db_guard {
                        Some(db) => db.get_active_conversion_job(video_id)
                            .map(|j| j.status == "leased").unwrap_or(false),
                        None => false,
                    }
                };
                if claimed { break; }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if claimed {
                // Worker has the job: nothing else to do here.
                return Ok(Some(IngestOutcome {
                    video_id,
                    playable: false,
                    error: None,
                    deferred: true,
                }));
            }
            if local_conversion_allowed {
                let db_guard = state.db.lock().unwrap();
                if let Some(db) = &*db_guard {
                    let _ = db.delete_conversion_jobs_by_video(video_id);
                }
            } else {
                // Remote compute is on, but the NAS never converts locally —
                // keep the pending job for a worker to claim later.
                return Ok(Some(IngestOutcome {
                    video_id,
                    playable: false,
                    error: None,
                    deferred: true,
                }));
            }
        }
    }

    if !local_conversion_allowed {
        // NAS never converts locally (remote compute only) — the video is
        // indexed and tracked, but no HLS/thumbnail/audio is produced here.
        return Ok(Some(IngestOutcome {
            video_id,
            playable: false,
            error: None,
            deferred: true,
        }));
    }

    // Same as the ingest path: show "waiting to convert" while blocked on
    // the (single) conversion permit.
    set_job_conversion_state(state, job_id, true);
    let _conversion_permit = match state.conversion_semaphore.acquire().await {
        Ok(p) => Some(p),
        Err(_) => return Err(anyhow::anyhow!("conversion semaphore closed")),
    };
    set_job_conversion_state(state, job_id, false);

    // Bail out if the user cancelled the retry while it was queued.
    if job_cancelled(state, job_id) {
        return Err(anyhow::anyhow!("job cancelled while queued for conversion"));
    }

    let data_dir = PathBuf::from(&data_dir);
    let hls_dir = data_dir.join("hls").join(video_id.to_string());
    let thumb_dir = data_dir.join("thumbnails");
    let audio_dir = data_dir.join("audio");
    fs::create_dir_all(&hls_dir)?;
    fs::create_dir_all(&thumb_dir)?;
    fs::create_dir_all(&audio_dir)?;

    let thumb_path = thumb_dir.join(format!("{}.jpg", video_id));
    let thumb_ok = thumbnail(&source, &thumb_path).is_ok();
    if !thumb_ok {
        eprintln!("retry_conversion video {video_id}: thumbnail failed");
    }

    let audio_src_owned = source.clone();
    let audio_dir_owned = audio_dir.clone();
    let audio_video_id = video_id;
    let audio_future = tokio::task::spawn_blocking(move || {
        bake_audio_file(&audio_src_owned, &audio_dir_owned, audio_video_id)
    });

    // Overwrite stale HLS artifacts before conversion (best-effort).
    if let Ok(entries) = fs::read_dir(&hls_dir) {
        for entry in entries.flatten() {
            // Only remove marker/segment files — never leave a partial playlist.
            let _ = fs::remove_file(entry.path());
        }
    }

    let convert_for_hls = convert.clone();
    let codec_for_hls = codec.clone();
    let hls_future = tokio::task::spawn_blocking(move || {
        hls(
            &source,
            &hls_dir,
            &codec_for_hls,
            &convert_for_hls,
            probe.duration,
            on_progress,
            job_id,
        )
    });

    let audio_path = match audio_future.await {
        Ok(inner) => inner.unwrap_or(None),
        Err(e) => {
            eprintln!("retry_conversion video {video_id}: audio join error: {e}");
            None
        }
    };
    let hls_result = match hls_future.await {
        Ok(inner) => inner,
        Err(e) => Err(anyhow::anyhow!("hls join error: {e}")),
    };
    let hls_ok = hls_result.is_ok();
    let hls_error = if hls_ok { None } else { Some(format!("{:#}", hls_result.unwrap_err())) };

    if !hls_ok {
        eprintln!(
            "retry_conversion video {video_id}: HLS failed (codec={codec})"
        );
    }

    let audio_rel = audio_path.unwrap_or_default();
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = &*db_guard {
            let m3u8 = if hls_ok { format!("{video_id}/playlist.m3u8") } else { String::new() };
            let thumb = if thumb_ok { format!("{video_id}.jpg") } else { String::new() };
            db.update_paths(video_id, &m3u8, &thumb, &audio_rel)?;
        }
    }

    refresh_notification_for_video(state, video_id);

    // Same drop of the video from the DB queue as the ingest pipeline.
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = &*db_guard {
            let _ = db.remove_queue_by_video(video_id);
        }
    }

    Ok(Some(IngestOutcome {
        video_id,
        playable: hls_ok,
        error: hls_error,
        deferred: false,
    }))
}

/// Run a full scan of all watch dirs.
pub async fn scan(state: &AppState) -> Result<usize> {
    // Lock only to read the watch dirs; the guard must be dead before the
    // await so the future stays Send.
    let dirs: Vec<PathBuf> = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => c.watch_dirs.iter().map(PathBuf::from).collect(),
            None => return Err(anyhow::anyhow!("not configured")),
        }
    };
    let files = scan_video_files(&dirs);
    let mut ingested = 0;
    for f in files {
        match ingest(state, &f, None, None, None).await {
            Ok(Some(_)) => ingested += 1,
            Ok(None) => {}
            Err(e) => eprintln!("scan ingest error for {:?}: {e}", f),
        }
    }
    Ok(ingested)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn settings(quality: &str, target: &str, convert_all: bool) -> ConvertSettings {
        ConvertSettings {
            quality: quality.to_string(),
            target_format: target.to_string(),
            convert_all,
            threads: None,
        }
    }

    #[test]
    fn needs_conversion_for_non_playback_codec() {
        assert!(!ConvertSettings::needs_conversion("h264"));
        assert!(!ConvertSettings::needs_conversion("hevc"));
        assert!(ConvertSettings::needs_conversion("mpeg4"));
        assert!(ConvertSettings::needs_conversion(""));
    }

    #[test]
    fn should_convert_respects_convert_all_flag() {
        // convert_all = off must NOT re-encode non-playback codecs.
        assert!(!settings("medium", "h264", false).should_convert("mpeg4"));
        // convert_all = on must re-encode.
        assert!(settings("medium", "h264", true).should_convert("mpeg4"));
        // Playback-supported codecs are always left alone.
        assert!(!settings("medium", "h264", true).should_convert("h264"));
    }

    #[test]
    fn crf_preset_matches_quality_and_falls_back_to_medium() {
        assert_eq!(settings("low", "h264", true).crf_preset(), ("28".to_string(), "veryfast".to_string()));
        assert_eq!(settings("medium", "h264", true).crf_preset(), ("23".to_string(), "medium".to_string()));
        assert_eq!(settings("high", "h264", true).crf_preset(), ("18".to_string(), "slow".to_string()));
        // Unknown quality string falls back to medium.
        assert_eq!(settings("ultra", "h264", true).crf_preset(), ("23".to_string(), "medium".to_string()));
    }

    #[test]
    fn valid_target_rejects_unknown_formats() {
        assert!(settings("medium", "h264", true).valid_target());
        assert!(settings("medium", "hevc", true).valid_target());
        assert!(!settings("medium", "mpeg4", true).valid_target());
        assert!(!settings("medium", "", true).valid_target());
    }

    #[test]
    fn convert_args_include_thread_params_with_explicit_count() {
        let h264 = settings("medium", "h264", true);
        let h264 = ConvertSettings { threads: Some(2), ..h264.clone() } ;
        let args = h264.convert_args().unwrap();
        let i = args.iter().position(|a| a == "-x264-params").unwrap();
        assert_eq!(args.get(i+1).unwrap(), "threads=2");

        let hevc = settings("medium", "hevc", true);
        let hevc = ConvertSettings { threads: Some(4), ..hevc.clone() };
        let args = hevc.convert_args().unwrap();
        let i = args.iter().position(|a| a == "-x265-params").unwrap();
        assert_eq!(args.get(i+1).unwrap(), "threads=4");
    }

    #[test]
    fn convert_args_default_threads_to_auto() {
        // None = auto: total-cores-minus-one (>=1).
        let args = settings("low", "h264", true).convert_args().unwrap();
        let i = args.iter().position(|a| a == "-x264-params").unwrap();
        let v = args.get(i+1).unwrap();
        let n = v.strip_prefix("threads=").unwrap().parse::<u32>().unwrap();
        let total = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
        assert!(n >= 1 && n <= total);
        assert!(n <= total.saturating_sub(1).max(1) || n == 1 || total == 1);
    }

    #[test]
    fn effective_threads_respects_explicit_value() {
        let s = settings("low", "h264", true);
        assert_eq!(ConvertSettings { threads: Some(3), ..s.clone() }.effective_threads(), 3);
        assert_eq!(ConvertSettings { threads: None, ..s.clone() }.effective_threads(),
                   std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1).saturating_sub(1).max(1));
    }

    #[test]
    fn convert_args_follow_target_format() {
        let h264 = settings("high", "h264", true).convert_args().unwrap();
        assert!(h264.iter().any(|a| a == "libx264"));
        assert!(!h264.iter().any(|a| a == "libx265"));
        assert!(h264.iter().any(|a| a == "18"));
        assert!(h264.iter().any(|a| a == "slow"));

        let hevc = settings("low", "hevc", true).convert_args().unwrap();
        assert!(hevc.iter().any(|a| a == "libx265"));
        assert!(!hevc.iter().any(|a| a == "libx264"));
        assert!(hevc.iter().any(|a| a == "28"));

        // Invalid target -> no args.
        assert!(settings("medium", "mpeg4", true).convert_args().is_none());
    }

    #[test]
    fn from_config_builds_settings() {
        let cfg = crate::config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: String::new(),
            data_dir: "/tmp/data".to_string(),
            scan_interval_s: 5,
            anonymous_view: false,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "high".to_string(),
            default_convert_format: "hevc".to_string(),
            convert_all: false,
        convert_threads: None,
            upnp: crate::config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: crate::config::RemoteComputeSettings::default(),
        };
        let settings = ConvertSettings::from_config(&cfg);
        assert_eq!(settings.quality, "high");
        assert_eq!(settings.target_format, "hevc");
        assert!(!settings.convert_all);
        assert_eq!(settings.threads, None);
    }

    #[test]
    fn from_config_threads_round_trip() {
        let cfg = crate::config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: String::new(),
            data_dir: "/tmp/data".to_string(),
            scan_interval_s: 5,
            anonymous_view: false,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "high".to_string(),
            default_convert_format: "hevc".to_string(),
            convert_all: false,
            convert_threads: Some(4),
            upnp: crate::config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: crate::config::RemoteComputeSettings::default(),
        };
        let settings = ConvertSettings::from_config(&cfg);
        assert_eq!(settings.threads, Some(4));
    }
}
#[cfg(test)]
mod parse_tests {
    use super::parse_hls_pct;

    #[test]
    fn parses_time_with_hms_format() {
        // 42.31s / 84.0s = 50.4%
        let got = parse_hls_pct("frame=42 time=00:42.31 bitrate=100kbit/s", 84.0).unwrap();
        assert!((got - 50.4).abs() < 0.1);
    }

    #[test]
    fn parses_time_with_plain_seconds() {
        let got = parse_hls_pct("frame=42 time=42.31 bitrate=100kbit/s", 84.0).unwrap();
        assert!((got - 50.4).abs() < 0.1);
    }

    #[test]
    fn returns_none_without_time_token() {
        assert_eq!(parse_hls_pct("something else", 84.0), None);
    }

    #[test]
    fn caps_percent_at_99() {
        // At or beyond the end, we report the last percent honestly (100%
        // is shown by the caller when conversion completes).
        assert_eq!(parse_hls_pct("time=02:32.31", 84.0), Some(99.0));
    }

    #[test]
    fn returns_none_for_zero_duration() {
        assert_eq!(parse_hls_pct("time=42.31", 0.0), None);
    }
}

