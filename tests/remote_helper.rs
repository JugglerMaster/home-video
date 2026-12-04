// Integration test for the remote-compute helper (docs/plans/remote-compute.md).
//
// Runs the actual `home-video-helper` binary against a minimal, in-process
// mock server that mimics the remote-compute HTTP contract. Nothing here
// touches the production NAS — a temp dir per run, an axum listener on
// 127.0.0.1:0, and a 30-second ffmpeg-generated source.
//
// What this test asserts (end-to-end round trip):
//   1. the helper claims a job (POST /api/remote/jobs/claim)
//   2. it downloads the source file (GET /api/remote/jobs/:id/source)
//   3. it converts the source with ffmpeg (HLS) and reports progress — at
//      least one POST /api/remote/jobs/:id/progress with a non-null
//      progress_pct
//   4. it posts the zip bundle to /api/remote/jobs/:id/complete, and the zip
//      contains playlist.m3u8 + at least one segment + a thumbnail
//
// What this test intentionally does NOT do:
//   - It does not validate the production NAS's /api/remote/* responses
//     (tests/integration.rs covers the app itself).
//   - It does not assert exact percent values (flaky — threshold-free).
//
// Requires ffmpeg/ffprobe on PATH (same as tests/integration.rs) and the
// `home-video-helper` binary built (cargo builds it for tests).
//
// Run it with:
//   cargo test remote_helper -- --nocapture
// Each run takes ~30-60s on a fast machine.
//
// TODO (scaffold): add a "helper fails and posts /fail" mode (mock 500 on
// source, or serve a corrupt mp4) for the failure path, and a
// lease-rejection mode (server 404s the lease) for the crash/restart case.

use axum::response::IntoResponse;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct MockState {
    claims: u32,
    progress_pcts: Vec<Option<f64>>,
    complete_zip: Option<Vec<u8>>,
    fail_calls: u32,
    source_bytes: Vec<u8>,
}

/// Generate a 30-second 640x480 h264 mp4. The helper runs hls() (libx264)
/// on it — on a fast machine this finishes well within the test.
fn make_helper_source() -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("src.mp4");
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f", "lavfi",
            "-i", "testsrc=duration=30:size=640x480:rate=15",
            "-c:v", "libx264",
            "-pix_fmt", "yuv420p",
            "-an",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(&path).unwrap()
}

async fn claim_handler(
    axum::extract::State(state): axum::extract::State<Arc<Mutex<MockState>>>,
) -> axum::response::Response {
    let mut s = state.lock().unwrap();
    s.claims += 1;
    if s.claims > 1 {
        return axum::http::StatusCode::NO_CONTENT.into_response();
    }
    let response = json!({
        "id": 1,
        "video_id": 42,
        "source_url": "/api/remote/jobs/1/source?lease_token=t1",
        "codec": "h264",
        "duration": 30.0,
        "lease_token": "t1",
        "convert_quality": "medium",
        "default_convert_format": "h264",
        "convert_all": true,
    });
    axum::Json(response).into_response()
}

async fn source_handler(
    axum::extract::Path(id): axum::extract::Path<u64>,
    axum::extract::State(state): axum::extract::State<Arc<Mutex<MockState>>>,
) -> axum::response::Response {
    assert_eq!(id, 1, "mock only serves job 1");
    let bytes = state.lock().unwrap().source_bytes.clone();
    (axum::http::StatusCode::OK, axum::body::Body::from(bytes)).into_response()
}

async fn heartbeat_handler() -> axum::response::Response {
    axum::http::StatusCode::OK.into_response()
}

async fn progress_handler(
    axum::extract::State(state): axum::extract::State<Arc<Mutex<MockState>>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::response::Response {
    let mut s = state.lock().unwrap();
    s.progress_pcts.push(body["progress_pct"].as_f64());
    axum::http::StatusCode::OK.into_response()
}

async fn complete_handler(
    axum::extract::Path(id): axum::extract::Path<u64>,
    axum::extract::State(state): axum::extract::State<Arc<Mutex<MockState>>>,
    req: axum::extract::Request,
) -> axum::response::Response {
    assert_eq!(id, 1, "mock only serves job 1");
    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .expect("read zip body");
    let mut s = state.lock().unwrap();
    s.complete_zip = Some(bytes.to_vec());
    axum::http::StatusCode::OK.into_response()
}

async fn fail_handler(
    axum::extract::State(state): axum::extract::State<Arc<Mutex<MockState>>>,
    axum::Json(_body): axum::Json<Value>,
) -> axum::response::Response {
    state.lock().unwrap().fail_calls += 1;
    axum::http::StatusCode::OK.into_response()
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_completes_conversion_against_test_server() {
    let workdir = tempfile::tempdir().unwrap();
    let source_bytes = make_helper_source();

    let state = Arc::new(Mutex::new(MockState {
        source_bytes,
        ..Default::default()
    }));

    let app = axum::Router::new()
        .route("/api/remote/jobs/claim", axum::routing::post(claim_handler))
        .route("/api/remote/jobs/:id/source", axum::routing::get(source_handler))
        .route(
            "/api/remote/jobs/:id/progress",
            axum::routing::post(progress_handler),
        )
        .route(
            "/api/remote/jobs/:id/complete",
            axum::routing::post(complete_handler),
        )
        .route(
            "/api/remote/jobs/:id/heartbeat",
            axum::routing::post(heartbeat_handler),
        )
        .route(
            "/api/remote/jobs/:id/fail",
            axum::routing::post(fail_handler),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // ── Spawn the helper against the mock ──
    let helper = std::env::var("CARGO_BIN_EXE_home-video-helper")
        .expect("helper binary not available — run `cargo build --bin home-video-helper`");
    let output = std::process::Command::new(helper)
        .arg("--nas-url")
        .arg(format!("http://127.0.0.1:{port}"))
        .arg("--token")
        .arg("test-token")
        .arg("--worker-id")
        .arg("test-worker")
        .arg("--poll-interval")
        .arg("1")
        .arg("--once")
        .arg("--work-dir")
        .arg(workdir.path().to_path_buf())
        .output()
        .expect("spawn helper");

    // ── Assertions ──
    assert!(
        output.status.success(),
        "helper exited nonzero ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let state = state.lock().unwrap().clone();

    assert_eq!(state.claims, 1, "helper never claimed a job");
    assert!(
        !state.progress_pcts.is_empty(),
        "helper never reported progress (fail_calls={}):\nstdout: {}\nstderr: {}",
        state.fail_calls,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        state.progress_pcts.iter().any(|p| p.is_some()),
        "helper never reported a non-null progress_pct (snapshots: {:?})",
        state.progress_pcts
    );
    assert!(
        state.complete_zip.is_some(),
        "helper never completed (fail_calls={}):\nstdout: {}\nstderr: {}",
        state.fail_calls,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify the zip contents: playlist.m3u8 + at least one .ts segment + a
    // thumbnail. Audio may or may not be present (it's optional).
    let zip_bytes = state.complete_zip.as_ref().unwrap();
    let archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let mut has_playlist = false;
    let mut has_segment = false;
    let mut has_thumb = false;
    for name in archive.file_names() {
        let lower = name.unwrap_or_default().to_lowercase();
        if lower.ends_with("playlist.m3u8") {
            has_playlist = true;
        } else if lower.ends_with(".ts") {
            has_segment = true;
        } else if lower.contains("thumb") && lower.ends_with(".jpg") {
            has_thumb = true;
        }
    }
    assert!(has_playlist, "zip is missing playlist.m3u8");
    assert!(has_segment, "zip is missing .ts segment(s)");
    assert!(has_thumb, "zip is missing a thumbnail (thumb.jpg)");
}
