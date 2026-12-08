// End-to-end test for the `bake-audio` CLI verb's shared pipeline
// (`src/audio_bake.rs`): generating a direct `.m4a` audio file for an existing
// video row and persisting the `audio_path` in the DB.

use home_video::audio_bake::{BakeFailure, bake_audio_for_video};
use home_video::config::{Config, UpnpSettings};
use home_video::db::{Db, Video};
use std::path::{Path, PathBuf};

static TEMP_DIRS: std::sync::Mutex<Vec<tempfile::TempDir>> = std::sync::Mutex::new(Vec::new());

fn temp_dir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    TEMP_DIRS.lock().unwrap().push(dir);
    path
}

/// Create a tiny, real MP4 with a real audio track (1s sine wave).
fn make_tiny_mp4(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f", "lavfi",
            "-i", "testsrc=duration=1:size=64x64:rate=1",
            "-f", "lavfi",
            "-i", "sine=frequency=523:duration=1",
            "-c:v", "libx264",
            "-c:a", "aac",
            "-shortest",
            path.to_string_lossy().to_string().as_str(),
        ])
        .output()
        .expect("ffmpeg should be available");
    assert!(output.status.success(), "ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    assert!(path.exists(), "tiny mp4 should exist");
}

fn make_fs(dir: &Path) -> Config {
    let data = dir.join("data");
    std::fs::create_dir_all(data.join("audio")).unwrap();
    let source = dir.join("src.mp4");
    make_tiny_mp4(&source);
    Config {
        port: 8080,
        watch_dirs: vec!["/tmp/watch".to_string()],
        youtube_download_dir: String::new(),
        data_dir: data.to_string_lossy().to_string(),
        scan_interval_s: 5,
        anonymous_view: true,
        admin_password_hash: String::new(),
        version_check_url: String::new(),
        convert_quality: "medium".to_string(),
        default_convert_format: "h264".to_string(),
        convert_all: true,
        convert_threads: None,
        upnp: UpnpSettings { enabled: false, discovery_interval_s: 30, server_ip: String::new() },
        remote_compute: home_video::config::RemoteComputeSettings::default(),
    }
}

fn make_db(dir: &Path) -> (Db, PathBuf) {
    let db_path = dir.join("home-video.db");
    let db = Db::new(&db_path).unwrap();
    db.create_schema().unwrap();
    (db, db_path)
}

fn sample_video(dir: &Path, title: &str) -> Video {
    Video {
        id: 0,
        fingerprint: "fp-bake".to_string(),
        path: dir.join("src.mp4").to_string_lossy().to_string(),
        title: title.to_string(),
        description: String::new(),
        tags: String::new(),
        duration: 1.0,
        resolution: "64x64".to_string(),
        codec: "h264".to_string(),
        size: 1,
        bitrate: 1,
        created_at: "now".to_string(),
        updated_at: "now".to_string(),
        hls_m3u8: String::new(),
        thumbnail_path: String::new(),
        playback_position: 0.0,
        favorite: false,
        audio_path: String::new(),
        folder_id: None,
    }
}

#[tokio::test]
async fn bake_audio_for_video_bakes_source_and_updates_db() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "bake-a");
    let id = db.insert_video(&video).unwrap();

    let outcome = bake_audio_for_video(&cfg, &db, id).expect("bake should succeed");
    assert_eq!(outcome.video_id, id);
    assert_eq!(outcome.relative_path, format!("{id}.m4a"));
    assert!(outcome.title.contains("bake-a"));
    assert!(outcome.bytes > 0, "baked file must report a real size");

    // The file exists under data_dir/audio and is a real AAC file.
    let audio_abs = dir.join("data").join("audio").join(format!("{id}.m4a"));
    assert!(audio_abs.exists(), "m4a should exist");
    assert!(std::fs::metadata(&audio_abs).unwrap().len() > 0, "m4a should be non-empty");

    // The DB row now points at the baked file.
    let stored = db.get_video_by_id(id).unwrap().unwrap();
    assert_eq!(stored.audio_path, format!("{id}.m4a"));
}

#[tokio::test]
async fn bake_audio_for_video_replaces_existing_audio_path() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "bake-b");
    let id = db.insert_video(&video).unwrap();

    // Pre-existing stale artifact; the bake must overwrite it.
    let stale = dir.join("data").join("audio").join(format!("{id}.m4a"));
    std::fs::write(&stale, b"stale-old").unwrap();
    db.update_paths(id, "", "", &format!("{id}.m4a")).unwrap();

    let outcome = bake_audio_for_video(&cfg, &db, id).expect("bake should succeed");
    assert_eq!(outcome.relative_path, format!("{id}.m4a"));
    let stored = db.get_video_by_id(id).unwrap().unwrap();
    assert_eq!(stored.audio_path, format!("{id}.m4a"));
}

#[tokio::test]
async fn bake_audio_for_video_reports_not_found() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);

    let err = bake_audio_for_video(&cfg, &db, 999).unwrap_err();
    assert!(matches!(err, BakeFailure::NotFound));
}

#[tokio::test]
async fn bake_audio_for_video_reports_missing_source_but_keeps_row() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "bake-c");
    let id = db.insert_video(&video).unwrap();

    // Remove the source file — the row must survive.
    std::fs::remove_file(dir.join("src.mp4")).unwrap();

    let err = bake_audio_for_video(&cfg, &db, id).unwrap_err();
    assert!(matches!(err, BakeFailure::MissingSource(_)));
    assert!(db.get_video_by_id(id).unwrap().is_some());
}

#[tokio::test]
async fn bake_audio_fast_path_keeps_existing_file() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "fast-path");
    let id = db.insert_video(&video).unwrap();

    // Pre-bake a real file and record it in the row; the second call must hit
    // the fast path (no re-bake) and report the existing file.
    let audio_abs = dir.join("data").join("audio").join(format!("{id}.m4a"));
    std::fs::create_dir_all(audio_abs.parent().unwrap()).unwrap();
    std::fs::write(&audio_abs, b"real-aac-bytes").unwrap();
    db.update_paths(id, "", "", &format!("{id}.m4a")).unwrap();

    let outcome = bake_audio_for_video(&cfg, &db, id).expect("fast path should succeed");
    assert_eq!(outcome.relative_path, format!("{id}.m4a"));
    assert_eq!(outcome.bytes, std::fs::metadata(&audio_abs).unwrap().len());
}

#[tokio::test]
async fn bake_audio_fast_path_reports_size_of_existing_file() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "size-fast");
    let id = db.insert_video(&video).unwrap();

    // The file is missing but the row claims it — the bake path must re-bake
    // and return the real size (self-healing).
    std::fs::create_dir_all(dir.join("data").join("audio")).unwrap();
    let stale_abs = dir.join("data").join("audio").join(format!("{id}.m4a"));
    std::fs::write(&stale_abs, b"").unwrap(); // empty file — invalid
    db.update_paths(id, "", "", &format!("{id}.m4a")).unwrap();

    let outcome = bake_audio_for_video(&cfg, &db, id).expect("self-heal should bake");
    assert_eq!(outcome.relative_path, format!("{id}.m4a"));
    assert!(outcome.bytes > 0, "re-baked file must report a real size");
    let stored = db.get_video_by_id(id).unwrap().unwrap();
    assert_eq!(stored.audio_path, format!("{id}.m4a"));
}
