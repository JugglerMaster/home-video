// Integration tests for S9: ingest fingerprint, HLS copy-stream, auth, and
// the full ingest pipeline.
//
// Uses real ffmpeg/ffprobe (present in the runtime image and dev env) and a
// real temp DB, so these catch regressions in the external-binary paths.

use home_video::{config::Config, db::Db, import, ingest, server::AppState, upnp};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// Keep temp dirs alive for the whole test run (a TempDir drops its contents
// when it goes out of scope, which would delete the DB/files mid-test).
static TEMP_DIRS: std::sync::Mutex<Vec<tempfile::TempDir>> =
    std::sync::Mutex::new(Vec::new());

fn keep_dir(dir: tempfile::TempDir) {
    TEMP_DIRS.lock().unwrap().push(dir);
}

/// Create a temp dir and return its path. The dir itself is kept alive in the
/// static so the path stays valid for the test's duration.
fn temp_dir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    keep_dir(dir);
    path
}

fn new_db() -> (Db, PathBuf) {
    let dir = temp_dir();
    let path = dir.join("test.db");
    let db = Db::new(&path).unwrap();
    db.create_schema().unwrap();
    (db, path)
}

/// Generate a short test video (2s, 320x240, 10fps) with ffmpeg into `dir`.
fn make_video(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=320x240:rate=10",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn make_state(data_dir: PathBuf, db: Db) -> AppState {
    AppState {
        config_path: data_dir.join("config.json"),
        port: 8080,
        config: {
            let cfg = Config {
                port: 8080,
                watch_dirs: vec![],
                youtube_download_dir: String::new(),
                data_dir: data_dir.to_string_lossy().to_string(),
                scan_interval_s: 5,
                anonymous_view: true,
                admin_password_hash: String::new(),
                version_check_url: String::new(),
                convert_quality: "medium".to_string(),
                default_convert_format: "h264".to_string(),
                convert_all: true,
        convert_threads: None,
                upnp: home_video::config::UpnpSettings {
                    enabled: false,
                    discovery_interval_s: 30,
                    server_ip: String::new(),
                },
                remote_compute: home_video::config::RemoteComputeSettings::default(),
            };
            Arc::new(Mutex::new(Some(cfg)))
        },
        sessions: Arc::new(Mutex::new(HashSet::new())),
        db: Arc::new(Mutex::new(Some(db))),
        conversions: Arc::new(Mutex::new(Vec::new())),
        queue: Arc::new(Mutex::new(home_video::queue::Store::new())),
        speakers: Arc::new(upnp::SpeakerStore::new()),
        conversion_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
    }
}

/// Default conversion settings (medium / h264 / convert-all on).
fn default_convert() -> ingest::ConvertSettings {
    ingest::ConvertSettings {
        quality: "medium".to_string(),
        target_format: "h264".to_string(),
        convert_all: true,
        threads: None,
    }
}

// ---------------------------------------------------------------------------
// Fingerprint
// ---------------------------------------------------------------------------

#[test]
fn fingerprint_is_deterministic() {
    let dir = temp_dir();
    let path = make_video(&dir, "a.mp4");
    let a = ingest::fingerprint(&path).unwrap();
    let b = ingest::fingerprint(&path).unwrap();
    assert_eq!(a, b);
}

#[test]
fn fingerprint_differs_by_content() {
    let dir = temp_dir();
    let path_a = dir.join("a.mp4");
    let path_b = dir.join("b.mp4");
    std::fs::write(&path_a, b"AAAA".repeat(100)).unwrap();
    std::fs::write(&path_b, b"BBBB".repeat(100)).unwrap();
    assert_ne!(
        ingest::fingerprint(&path_a).unwrap(),
        ingest::fingerprint(&path_b).unwrap()
    );
}

#[test]
fn fingerprint_differs_by_size() {
    let dir = temp_dir();
    let path_a = dir.join("a.mp4");
    let path_b = dir.join("b.mp4");
    std::fs::write(&path_a, b"x".repeat(1000)).unwrap();
    std::fs::write(&path_b, b"x".repeat(2000)).unwrap();
    assert_ne!(
        ingest::fingerprint(&path_a).unwrap(),
        ingest::fingerprint(&path_b).unwrap()
    );
}

#[test]
fn fingerprint_differs_by_mtime() {
    let dir = temp_dir();
    let path_a = dir.join("a.mp4");
    let path_b = dir.join("b.mp4");
    std::fs::write(&path_a, b"x".repeat(1000)).unwrap();
    // Wait so path_b's mtime lands in a different second than path_a's.
    std::thread::sleep(std::time::Duration::from_secs(2));
    std::fs::write(&path_b, b"x".repeat(1000)).unwrap();
    assert_ne!(
        ingest::fingerprint(&path_a).unwrap(),
        ingest::fingerprint(&path_b).unwrap()
    );
}

// ---------------------------------------------------------------------------
// HLS copy-stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hls_generates_playlist_and_segments() {
    let dir = temp_dir();
    let src = make_video(&dir, "src.mp4");
    let out_dir = dir.join("hls_out");
    ingest::hls(&src, &out_dir, "h264", &default_convert(), 100.0, None, None).expect("hls");
    let playlist = out_dir.join("playlist.m3u8");
    assert!(playlist.exists(), "playlist.m3u8 missing");
    let m3u8 = std::fs::read_to_string(&playlist).unwrap();
    assert!(m3u8.starts_with("#EXTM3U"), "not an m3u8 playlist: {m3u8:?}");
    // At least one .ts segment referenced.
    let segments: Vec<_> = m3u8.lines().filter(|l| l.ends_with(".ts")).collect();
    assert!(!segments.is_empty(), "no .ts segments in playlist");
    for seg in &segments {
        assert!(out_dir.join(seg).exists(), "segment {seg} missing");
    }
}

// ---------------------------------------------------------------------------
// HLS re-encode (non copy-stream codec)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hls_reencodes_non_copy_codec() {
    let dir = temp_dir();
    let src = make_video(&dir, "src.mp4");
    let out_dir = dir.join("hls_reenc_out");
    // Force the re-encode branch by passing a non copy-stream codec.
    ingest::hls(&src, &out_dir, "av1", &default_convert(), 100.0, None, None).expect("hls reencode");
    let playlist = out_dir.join("playlist.m3u8");
    assert!(playlist.exists(), "playlist.m3u8 missing");
    let m3u8 = std::fs::read_to_string(&playlist).unwrap();
    assert!(m3u8.starts_with("#EXTM3U"), "not an m3u8 playlist: {m3u8:?}");
    let segments: Vec<_> = m3u8.lines().filter(|l| l.ends_with(".ts")).collect();
    assert!(!segments.is_empty(), "no .ts segments in playlist");
    for seg in &segments {
        assert!(out_dir.join(seg).exists(), "segment {seg} missing");
    }
}

// ---------------------------------------------------------------------------
// HLS: conversion disabled leaves non-playback codecs unconverted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hls_refuses_non_playback_when_conversion_off() {
    let dir = temp_dir();
    let src = make_video(&dir, "src.mp4");
    let out_dir = dir.join("hls_conv_off");
    let off = ingest::ConvertSettings {
        quality: "medium".to_string(),
        target_format: "h264".to_string(),
        convert_all: false,
        threads: None,
    };
    // av1 is not playback-supported and conversion is off → must fail.
    let result = ingest::hls(&src, &out_dir, "av1", &off, 100.0, None, None);
    assert!(result.is_err(), "expected hls to fail when conversion is off");
    assert!(
        !out_dir.join("playlist.m3u8").exists(),
        "no playlist should be written when conversion is off"
    );
}

// ---------------------------------------------------------------------------
// HLS: copy-stream codecs are unaffected by conversion settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hls_copy_stream_ignores_convert_all_off() {
    let dir = temp_dir();
    let src = make_video(&dir, "src.mp4");
    let out_dir = dir.join("hls_copy_conv_off");
    let off = ingest::ConvertSettings {
        quality: "medium".to_string(),
        target_format: "h264".to_string(),
        convert_all: false,
        threads: None,
    };
    // h264 is playback-supported → copy-stream even when conversion is off.
    ingest::hls(&src, &out_dir, "h264", &off, 100.0, None, None).expect("hls copy-stream with convert_all off");
    let playlist = out_dir.join("playlist.m3u8");
    assert!(playlist.exists(), "playlist.m3u8 missing");
}

// ---------------------------------------------------------------------------
// Thumbnail
// ---------------------------------------------------------------------------

#[tokio::test]
async fn thumbnail_creates_jpeg() {
    let dir = temp_dir();
    let src = make_video(&dir, "src.mp4");
    let out = dir.join("thumb.jpg");
    ingest::thumbnail(&src, &out).expect("thumbnail");
    assert!(out.exists(), "thumbnail jpg missing");
    assert!(out.metadata().unwrap().len() > 0, "thumbnail jpg empty");
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

#[test]
fn auth_hash_and_verify_roundtrip() {
    let hash = home_video::auth::hash_password("correct-horse");
    assert!(home_video::auth::verify_password("correct-horse", &hash));
    assert!(!home_video::auth::verify_password("wrong", &hash));
}

#[test]
fn auth_verify_rejects_malformed_hash() {
    assert!(!home_video::auth::verify_password("anything", "not-a-valid-hash"));
}

// ---------------------------------------------------------------------------
// Full ingest pipeline
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_ingest_pipeline_creates_video_and_artifacts() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = make_video(&dir, "src.mp4");

    let outcome = ingest::ingest(&state, &src, None, None, None)
        .await
        .expect("ingest")
        .expect("should ingest (new fingerprint)");
    let id = outcome.video_id;
    assert!(id > 0);

    // DB row with metadata.
    let videos = state
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .get_videos_sorted("date", "desc")
        .unwrap();
    assert!(videos.iter().any(|v| v.id == id), "video not in DB");
    let v = &videos[0];
    assert!(v.duration > 0.0, "duration zero");
    assert!(!v.resolution.is_empty(), "resolution empty");
    assert!(!v.codec.is_empty(), "codec empty");
    let m3u8 = v.hls_m3u8.clone();
    assert!(m3u8.ends_with("playlist.m3u8"), "hls_m3u8 path wrong: {m3u8}");
    let thumb = v.thumbnail_path.clone();
    assert!(thumb.ends_with(".jpg"), "thumbnail_path wrong: {thumb}");

    // HLS artifacts on disk.
    let hls_dir = data_dir.join("hls").join(id.to_string());
    assert!(hls_dir.join("playlist.m3u8").exists(), "hls playlist missing");
    assert!(
        data_dir.join("thumbnails").join(format!("{id}.jpg")).exists(),
        "thumbnail missing"
    );
}

#[tokio::test]
async fn full_ingest_dedupe_skips_existing_fingerprint() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = make_video(&dir, "src.mp4");

    let id1 = ingest::ingest(&state, &src, None, None, None)
        .await
        .expect("first ingest")
        .expect("should ingest").video_id;
    assert!(id1 > 0);

    // Same file again → same fingerprint → dedupe (None).
    let id2 = ingest::ingest(&state, &src, None, None, None).await.expect("second ingest");
    assert!(id2.is_none(), "second ingest should be deduped (None)");

    // Only one video in DB.
    let count = state
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .get_videos_sorted("date", "desc")
        .unwrap()
        .len();
    assert_eq!(count, 1, "expected 1 video, got {count}");
}


// ---------------------------------------------------------------------------
// Import queue: URL param parsing (pure logic, no network)
// ---------------------------------------------------------------------------

#[test]
fn url_query_param_extracts_index_from_playlist_url() {
    // A watched-video URL from a playlist carries index=N — importing it must
    // be treated as a single video, not a playlist dump.
    let url = "https://m.youtube.com/watch?v=53o3vkWsd-A&list=RD53o3vkWsd-A&index=1&pp=8AUBoAcB0gcJCTcIAYcqIYzv";
    assert_eq!(import::url_query_param(url, "index"), Some("1".to_string()));
    assert_eq!(import::url_query_param(url, "list"), Some("RD53o3vkWsd-A".to_string()));
    assert_eq!(import::url_query_param(url, "v"), Some("53o3vkWsd-A".to_string()));
    assert_eq!(import::url_query_param(url, "missing"), None);
    // A plain watch URL has no index.
    assert_eq!(import::url_query_param("https://www.youtube.com/watch?v=abc", "index"), None);
    // Empty query string / bare URL.
    assert_eq!(import::url_query_param("https://www.youtube.com/watch", "index"), None);
}

#[test]
fn url_query_param_does_not_match_prefix_keys() {
    // "index" should not match "index_count" / "index_value" — the key must
    // be matched exactly, otherwise prefix collisions would silently import
    // wrong videos.
    let url = "https://www.youtube.com/watch?v=x&index_count=5&x=y";
    assert_eq!(import::url_query_param(url, "index"), None);
}

// ---------------------------------------------------------------------------
// Conversion queue: "waiting to convert" status
// ---------------------------------------------------------------------------

/// Add a queue job in the "converting" state and return its id.
fn add_converting_job(state: &AppState, title: &str) -> u64 {
    let mut queue = state.queue.lock().unwrap();
    let now = "0.0".to_string();
    queue.add(home_video::queue::Job {
        id: 0,
        title: title.to_string(),
        url: String::new(),
        source_path: None,
        video_id: None,
        status: home_video::queue::JobStatus::Converting,
        progress_text: None,
        progress_pct: None,
        subdir: None,
        error: None,
        created_at: now.clone(),
        updated_at: now,
    })
}

fn job_status(state: &AppState, job_id: u64) -> home_video::queue::JobStatus {
    state
        .queue
        .lock()
        .unwrap()
        .get(job_id)
        .expect("job exists")
        .status
}

/// Wait until `pred` holds for the job, or fail after ~5s.
async fn wait_for_job_status(
    state: &AppState,
    job_id: u64,
    pred: impl Fn(&home_video::queue::JobStatus) -> bool,
) -> bool {
    for _ in 0..100 {
        if pred(&job_status(state, job_id)) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_marks_job_queued_while_semaphore_held() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = make_video(&dir, "src.mp4");
    let job_id = add_converting_job(&state, "queued test");

    // Hold the (single) conversion permit so ingest blocks before converting.
    let sem = state.conversion_semaphore.clone();
    let permit = sem.acquire().await.unwrap();

    let state2 = state.clone();
    let handle = tokio::spawn(async move {
        ingest::ingest(&state2, &src, None, None, Some(job_id)).await
    });

    // While blocked, the job shows as "waiting" (Queued), not "converting".
    assert!(
        wait_for_job_status(&state, job_id, |s| *s == home_video::queue::JobStatus::Queued).await,
        "job never entered Queued while the semaphore was held"
    );

    // Free the permit — ingest proceeds and flips the job back to Converting.
    drop(permit);
    handle.await.expect("task").expect("ingest");
    assert_eq!(
        job_status(&state, job_id),
        home_video::queue::JobStatus::Converting,
        "job should be Converting again after the permit was acquired"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ingest_aborts_when_job_cancelled_while_queued() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = make_video(&dir, "src.mp4");
    let job_id = add_converting_job(&state, "cancelled test");

    let sem = state.conversion_semaphore.clone();
    let permit = sem.acquire().await.unwrap();

    let state2 = state.clone();
    let handle = tokio::spawn(async move {
        ingest::ingest(&state2, &src, None, None, Some(job_id)).await
    });

    // Wait until the job is queued behind the semaphore…
    assert!(
        wait_for_job_status(&state, job_id, |s| *s == home_video::queue::JobStatus::Queued).await,
        "job never entered Queued while the semaphore was held"
    );

    // …cancel it, then free the permit: ingest must abort instead of
    // converting a video the user asked to drop.
    {
        let mut queue = state.queue.lock().unwrap();
        queue.update(job_id, |j| {
            j.status = home_video::queue::JobStatus::Cancelled;
        });
    }
    drop(permit);

    let result = handle.await.expect("task");
    assert!(
        result.is_err(),
        "ingest should abort for a cancelled job (got {result:?})"
    );
    assert_eq!(
        job_status(&state, job_id),
        home_video::queue::JobStatus::Cancelled,
        "cancellation must survive the abort"
    );
}
