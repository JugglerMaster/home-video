// End-to-end test for the shared deletion pipeline (`home-video delete` /
// DELETE /api/videos/:id): removing the source file, the DB row, and the
// generated artifacts (HLS dir, thumbnail, audio).

use home_video::cleanup::DeleteError;
use home_video::cleanup;
use home_video::config::{Config, UpnpSettings};
use home_video::db::Db;
use std::path::{Path, PathBuf};

static TEMP_DIRS: std::sync::Mutex<Vec<tempfile::TempDir>> = std::sync::Mutex::new(Vec::new());

fn temp_dir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    TEMP_DIRS.lock().unwrap().push(dir);
    path
}

fn make_fs(dir: &Path) -> Config {
    let data = dir.join("data");
    std::fs::create_dir_all(data.join("hls")).unwrap();
    std::fs::create_dir_all(data.join("thumbnails")).unwrap();
    std::fs::create_dir_all(data.join("audio")).unwrap();
    let source = dir.join("src.mp4");
    std::fs::write(&source, b"fake-video").unwrap();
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

fn sample_video(dir: &Path, title: &str) -> home_video::db::Video {
    home_video::db::Video {
        id: 0,
        fingerprint: "fp-cleanup".to_string(),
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
        hls_m3u8: String::new(),
        thumbnail_path: String::new(),
        playback_position: 0.0,
        favorite: false,
        audio_path: String::new(),
        folder_id: None,
    }
}

#[tokio::test]
async fn delete_video_by_id_removes_source_row_and_artifacts() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "cleanup-a");
    let id = db.insert_video(&video).unwrap();

    // Artifacts + source exist before the delete.
    let hls_dir = dir.join("data").join("hls").join(id.to_string());
    std::fs::create_dir_all(&hls_dir).unwrap();
    std::fs::write(hls_dir.join("playlist.m3u8"), b"#EXT-X-ENDLIST").unwrap();
    std::fs::write(dir.join("data").join("thumbnails").join(format!("{id}.jpg")), b"fake-jpg").unwrap();
    std::fs::write(dir.join("data").join("audio").join(format!("{id}.m4a")), b"fake-audio").unwrap();
    assert!(dir.join("src.mp4").exists());
    assert!(hls_dir.exists());

    let deleted = cleanup::delete_video_by_id(&cfg, &db, id).expect("delete should succeed");
    assert_eq!(deleted.title, "cleanup-a");

    // Source and artifacts are gone, row is gone.
    assert!(!dir.join("src.mp4").exists());
    assert!(!dir.join("data").join("hls").join(id.to_string()).exists());
    assert!(!dir.join("data").join("thumbnails").join(format!("{id}.jpg")).exists());
    assert!(!dir.join("data").join("audio").join(format!("{id}.m4a")).exists());
    assert!(db.get_video_by_id(id).unwrap().is_none());
}

#[tokio::test]
async fn delete_video_by_id_reports_not_found() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    let (db, _) = make_db(&dir);
    let video = sample_video(&dir, "cleanup-b");
    let id = db.insert_video(&video).unwrap();
    // Clean the artifact dirs the helper touches.
    assert!(db.get_video_by_id(id).unwrap().is_some());
    db.delete_video(id).unwrap();

    let err = cleanup::delete_video_by_id(&cfg, &db, id).unwrap_err();
    assert!(matches!(err, DeleteError::NotFound));
}

#[tokio::test]
async fn delete_video_by_id_fails_loudly_when_source_is_missing_but_not_removable() {
    let dir = temp_dir();
    let cfg = make_fs(&dir);
    // Make the directory read-only so the source file can't be removed.
    // The directory is shared/mounted ro on some systems; instead use a chmod.
    use std::os::unix::fs::PermissionsExt;
    let restricted = dir.join("restricted");
    std::fs::create_dir_all(&restricted).unwrap();
    let src = restricted.join("file.mp4");
    std::fs::write(&src, b"fake").unwrap();
    std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o555)).unwrap();

    let (db, _) = make_db(&dir);
    let mut video = sample_video(&dir, "cleanup-c");
    video.path = src.to_string_lossy().to_string();
    let id = db.insert_video(&video).unwrap();

    let err = cleanup::delete_video_by_id(&cfg, &db, id).unwrap_err();
    // Not the "missing file" case: removal must fail loudly and keep the row.
    assert!(matches!(err, DeleteError::Failed(_)));
    assert!(db.get_video_by_id(id).unwrap().is_some());
}
