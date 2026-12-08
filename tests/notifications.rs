// Integration tests for the notification lifecycle — the server-side source
// of truth for done/failed/cancelled notifications (dismissed rows persist
// server-side, failed/cancelled rows are always visible, done dismissal
// survives re-upserts).

use home_video::config::{Config, UpnpSettings};
use home_video::db::{Db, Video};
use home_video::server::AppState;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

static TEMP_DIRS: std::sync::Mutex<Vec<tempfile::TempDir>> =
    std::sync::Mutex::new(Vec::new());

fn temp_dir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    TEMP_DIRS.lock().unwrap().push(dir);
    path
}

fn new_db() -> (Db, PathBuf) {
    let dir = temp_dir();
    let path = dir.join("test.db");
    let db = Db::new(&path).unwrap();
    db.create_schema().unwrap();
    (db, path)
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
                upnp: UpnpSettings {
                    enabled: false,
                    discovery_interval_s: 30,
                    server_ip: String::new(),
                },
                remote_compute: home_video::config::RemoteComputeSettings::default(),
            };
            Arc::new(Mutex::new(Some(cfg)))
        },
        sessions: Arc::new(Mutex::new(std::collections::HashSet::new())),
        db: Arc::new(Mutex::new(Some(db))),
        conversions: Arc::new(Mutex::new(Vec::new())),
        queue: Arc::new(Mutex::new(home_video::queue::Store::new())),
        speakers: Arc::new(home_video::upnp::SpeakerStore::new()),
        conversion_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
    }
}

fn sample_video(dir: &Path, title: &str, hls_m3u8: &str) -> Video {
    Video {
        id: 0,
        fingerprint: "fp-notif".to_string(),
        path: dir.join("src.mp4").to_string_lossy().to_string(),
        title: title.to_string(),
        description: String::new(),
        tags: String::new(),
        duration: 1.0,
        resolution: "1x1".to_string(),
        codec: "h264".to_string(),
        size: 1,
        bitrate: 1,
        created_at: "now".to_string(),
        updated_at: "now".to_string(),
        hls_m3u8: hls_m3u8.to_string(),
        thumbnail_path: String::new(),
        playback_position: 0.0,
        favorite: false,
        audio_path: String::new(),
        folder_id: None,
    }
}

#[tokio::test]
async fn done_notification_is_created_after_ingest() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(data_dir.join("hls")).unwrap();
    std::fs::create_dir_all(data_dir.join("thumbnails")).unwrap();
    std::fs::create_dir_all(data_dir.join("audio")).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = dir.join("src.mp4");
    std::fs::write(&src, b"fake-video").unwrap();

    // Directly upsert via the helper (mirrors ingest).
    let id = state.db.lock().unwrap().as_ref().unwrap().insert_video(
        &sample_video(&dir, "done-test", "hls/done.m3u8")
    ).unwrap();
    home_video::ingest::refresh_notification_for_video(&state, id);

    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    let row = rows.iter().find(|r| r.video_id == Some(id)).expect("row exists");
    assert_eq!(row.kind, "done");
    assert!(row.playable);
}

#[tokio::test]
async fn failed_notification_is_created_for_unplayable_video() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(data_dir.join("hls")).unwrap();
    std::fs::create_dir_all(data_dir.join("thumbnails")).unwrap();
    std::fs::create_dir_all(data_dir.join("audio")).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = dir.join("src.mp4");
    std::fs::write(&src, b"fake-video").unwrap(); // source file present

    let id = state.db.lock().unwrap().as_ref().unwrap().insert_video(
        &sample_video(&dir, "fail-test", "")
    ).unwrap();
    home_video::ingest::refresh_notification_for_video(&state, id);

    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    let row = rows.iter().find(|r| r.video_id == Some(id)).expect("row exists");
    assert_eq!(row.kind, "failed");
    assert!(!row.playable);
    assert!(row.source_exists, "source file present on disk");
}

#[tokio::test]
async fn done_notification_is_hidden_after_dismiss_and_survives_refresh() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(data_dir.join("thumbnails")).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);
    let src = dir.join("src.mp4");
    std::fs::write(&src, b"fake-video").unwrap();

    let id = state.db.lock().unwrap().as_ref().unwrap().insert_video(
        &sample_video(&dir, "dismiss-test", "hls/done.m3u8")
    ).unwrap();
    home_video::ingest::refresh_notification_for_video(&state, id);

    // Dismiss it.
    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    let row = rows.iter().find(|r| r.video_id == Some(id)).unwrap();
    state.db.lock().unwrap().as_ref().unwrap().dismiss_done_notification(row.id).unwrap();

    // Re-upsert after dismissal — the dismissal must survive.
    home_video::ingest::refresh_notification_for_video(&state, id);
    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    let row = rows.iter().find(|r| r.video_id == Some(id)).unwrap();
    assert!(
        row.dismissed_at.is_some(),
        "dismissal should survive the upsert"
    );
    // The queue page filter — done rows hidden when dismissed.
    let visible = rows.iter().filter(|r| {
        !(r.dismissed_at.as_ref().is_some() && r.kind == "done")
    }).count();
    assert_eq!(visible, 0);
}

#[tokio::test]
async fn failed_notification_is_always_visible_and_never_dismissed() {
    let dir = temp_dir();
    let data_dir = dir.join("data");
    std::fs::create_dir_all(data_dir.join("thumbnails")).unwrap();
    let (db, _db_path) = new_db();
    let state = make_state(data_dir.clone(), db);

    let id = state.db.lock().unwrap().as_ref().unwrap().insert_video(
        &sample_video(&dir, "never-dismiss", "")
    ).unwrap();
    home_video::ingest::refresh_notification_for_video(&state, id);

    // Failed rows must stay visible even if a stale dismissal is attempted.
    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    let row = rows.iter().find(|r| r.video_id == Some(id)).unwrap();
    let dismissed = state.db.lock().unwrap().as_ref().unwrap().dismiss_done_notification(row.id).unwrap();
    assert!(!dismissed, "failed notifications cannot be dismissed");
    let rows = state.db.lock().unwrap().as_ref().unwrap().list_notifications().unwrap();
    assert!(rows.iter().any(|r| r.video_id == Some(id)), "failed row still visible");
}

#[tokio::test]
async fn upsert_notification_by_source_path_is_stable_across_refetches() {
    let dir = temp_dir();
    let (db, _db_path) = new_db();
    let path = dir.join("stale.part");
    std::fs::write(&path, b"fake-part").unwrap();
    let str = path.to_string_lossy().to_string();

    let id1 = db.upsert_notification_by_source_path(
        &str, "failed", "Stale download", Some("interrupted"), true, false,
    ).unwrap();
    let id2 = db.upsert_notification_by_source_path(
        &str, "failed", "Stale download", Some("interrupted"), true, false,
    ).unwrap();
    assert_eq!(id1, id2, "same path must produce one row");
    let rows = db.list_notifications().unwrap();
    let matches = rows.iter().filter(|r| r.source_path.as_ref().map(|p| p.as_str()) == Some(str.as_str())).count();
    assert_eq!(matches, 1);
}

#[tokio::test]
async fn delete_notification_for_job_drops_the_row() {
    let (db, _db_path) = new_db();
    let id = db.upsert_notification(None, Some(42), "failed", "orphan", None, None, false, false).unwrap();
    assert!(db.notification_for_job(42).unwrap().is_some());
    db.delete_notification_for_job(42).unwrap();
    assert!(db.notification_for_job(42).unwrap().is_none());
    let _ = id; // silence unused
}

#[tokio::test]
async fn delete_notification_for_video_drops_the_row() {
    let (db, _db_path) = new_db();
    let id = db.upsert_notification(Some(7), None, "done", "v", None, None, false, true).unwrap();
    assert!(db.notification_for_video(7).unwrap().is_some());
    db.delete_notification_for_video(7).unwrap();
    assert!(db.notification_for_video(7).unwrap().is_none());
    let _ = id;
}
