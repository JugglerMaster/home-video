// Reproduction probes for the page-load deadlock/stall reported against the
// remote-compute port (docs/plans/remote-compute.md).
//
// Two distinct lock bugs are covered, each with a deterministic probe:
//
// 1. `complete_unpack_stalls_claim_and_page_load` — /complete holds the
//    config mutex across the whole artifact unpack (a multi-second, blocking
//    operation), so every other endpoint that touches the config mutex — the
//    helper's claim/progress/heartbeat polls (via remote_auth_ok) and the
//    queue-view page-load endpoint GET /api/remote/jobs (config → DB) — is
//    locked out for the entire unpack. /claim additionally inverts lock order
//    with the list/complete endpoints (DB → config vs config → DB), a classic
//    ABBA deadlock; the fix removes all nested lock holding, which eliminates
//    both the stall and the inversion.
//    Probe: /complete's unpack destination is a FIFO — writing to a FIFO
//    blocks until a reader opens it — so the config-lock hold is deterministic
//    and bounded only by the test's drain. While /complete is parked, a claim
//    poll and the page-load list must still complete.
//    RED before the fix (both hang); GREEN after (both finish while /complete
//    is still unpacking; /complete finishes once the FIFO is drained).
//
// 2. `source_download_holds_db_lock_stalling_page_load` — the DB mutex is
//    held across the blocking `std::fs::read` of the whole source file in
//    `api_remote_source`. While the helper downloads a large source, every
//    DB-backed endpoint (all of page load) stalls for the duration of the
//    read.
//    Probe: the video's source path is a FIFO fed slowly by a writer thread.
//    A page-load GET /api/videos is issued while the source read is in flight;
//    its latency is measured.
//    RED before the fix (latency ≈ the full read, seconds); GREEN after the
//    fix (latency < 500ms) with the source bytes still delivered correctly.
//
// The server runs on a detached thread with its own runtime that is never
// dropped: a worker blocked on a mutex/FIFO cannot be shut down cleanly, and
// leaking the runtime lets the test process exit without hanging. The FIFO in
// probe 1 is always drained before the test ends, so the blocked worker is
// released even when an assertion fails.

use home_video::{
    config::{Config, RemoteComputeSettings, UpnpSettings},
    db::{Db, Video},
    server::{build_router, AppState},
};
use std::io::Write as _;
use std::time::{Duration, Instant};

const REMOTE_TOKEN: &str = "deadlock-test-token";

fn make_config(data_dir: &std::path::Path) -> Config {
    Config {
        port: 0,
        watch_dirs: vec![],
        youtube_download_dir: String::new(),
        data_dir: data_dir.to_string_lossy().to_string(),
        scan_interval_s: 3600,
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
        remote_compute: RemoteComputeSettings {
            enabled: true,
            token: REMOTE_TOKEN.to_string(),
            local_fallback_seconds: 60,
            lease_seconds: 600,
            max_jobs: 1,
            local_conversion_allowed: false,
        },
    }
}

fn make_video(path: &str, title: &str) -> Video {
    Video {
        id: 0,
        fingerprint: format!("fp-{title}"),
        path: path.to_string(),
        title: title.to_string(),
        description: String::new(),
        tags: String::new(),
        duration: 10.0,
        resolution: "320x240".to_string(),
        codec: "av1".to_string(),
        size: 1024,
        bitrate: 100,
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

/// Spawn the real router on an ephemeral port, on a detached thread with its
/// own (intentionally leaked) runtime. Returns the base URL.
///
/// The listener is bound with tokio inside the server thread — recent tokio
/// rejects `TcpListener::from_std` on blocking sockets ("Registering a
/// blocking socket with the tokio runtime is unsupported"), which used to kill
/// the thread silently. The port is handed back over a channel so a startup
/// panic surfaces here instead of as a mystery connection-refused later.
fn spawn_server(state: AppState) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tx.send(port).unwrap();
            // Never returns: axum::serve runs until the process exits. A
            // worker blocked on a mutex or FIFO must not block shutdown.
            axum::serve(listener, build_router(state)).await.unwrap();
        });
    });
    let port = rx.recv().expect("server thread died before binding");
    format!("http://127.0.0.1:{port}")
}

fn make_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

fn mkfifo(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

// ---------------------------------------------------------------------------
// Probe 1: config lock held across slow unpack → helper claim + page load stall
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_unpack_stalls_claim_and_page_load() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Db::new(&dir.path().join("test.db")).unwrap();
    db.create_schema().unwrap();

    // Video B: leased job — the target of /complete. Its unpack destination
    // is a FIFO so the unpack blocks deterministically while /complete holds
    // the config lock.
    let src_b = dir.path().join("src-b.mp4");
    std::fs::write(&src_b, b"source-b").unwrap();
    let b_id = db
        .insert_video(&make_video(&src_b.to_string_lossy(), "b"))
        .unwrap();
    let job_b = db.create_conversion_job(b_id).unwrap().unwrap();
    let leased = db.claim_conversion_job("worker-b", 600).unwrap().unwrap();
    assert_eq!(leased.id, job_b);
    let lease_b = leased.lease_token.clone().unwrap();

    // Video A: pending job — the target of /claim.
    let src_a = dir.path().join("src-a.mp4");
    std::fs::write(&src_a, b"source-a").unwrap();
    let a_id = db
        .insert_video(&make_video(&src_a.to_string_lossy(), "a"))
        .unwrap();
    let _job_a = db.create_conversion_job(a_id).unwrap().unwrap();

    // FIFO at the unpack destination: writing to a FIFO blocks until a reader
    // opens it.
    let fifo = data_dir.join("hls").join(b_id.to_string()).join("blob.ts");
    std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
    mkfifo(&fifo);

    // Well-formed bundle: playlist + a 16-byte .ts entry (the entry data is
    // irrelevant — the write blocks before any of it is copied).
    let mut zip: Vec<u8> = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut zip));
        let opts = zip::write::SimpleFileOptions::default();
        w.start_file(format!("hls/{b_id}/playlist.m3u8"), opts)
            .unwrap();
        w.write_all(b"#EXTM3U\n").unwrap();
        w.start_file(format!("hls/{b_id}/blob.ts"), opts).unwrap();
        w.write_all(b"0123456789abcdef").unwrap();
        w.finish().unwrap();
    }

    let state = AppState::new(
        dir.path().join("config.json"),
        Some(make_config(&data_dir)),
        0,
        Some(db),
    );
    // Seed a session so the authenticated page-load endpoint accepts requests.
    state.sessions.lock().unwrap().insert("page-load".to_string());
    let base = spawn_server(state);
    let client = make_client();

    // 1. /complete — takes the config lock, then blocks in unpack on the FIFO.
    let url = format!("{base}/api/remote/jobs/{job_b}/complete");
    let zip_body = zip.clone();
    let lease_header = lease_b.clone();
    let mut complete_fut = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .post(&url)
                .header("authorization", format!("Bearer {REMOTE_TOKEN}"))
                .header("x-lease-token", lease_header)
                .body(zip_body)
                .send()
                .await
                .map(|r| r.status())
        }
    });

    // Let /complete reach the blocking FIFO open (well under the sleep).
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 2. The helper's claim poll — remote_auth_ok needs the config lock.
    let claim_url = format!("{base}/api/remote/jobs/claim");
    let claim_client = client.clone();
    let mut claim_fut = tokio::spawn(async move {
        claim_client
            .post(&claim_url)
            .header("authorization", format!("Bearer {REMOTE_TOKEN}"))
            .json(&serde_json::json!({"worker_id": "worker-a"}))
            .send()
            .await
            .map(|r| r.status())
    });

    // 3. Page load: GET /api/remote/jobs (the queue view) — config → DB.
    let jobs_url = format!("{base}/api/remote/jobs");
    let jobs_client = client.clone();
    let mut jobs_fut = tokio::spawn(async move {
        jobs_client
            .get(&jobs_url)
            .header("cookie", "session=page-load")
            .send()
            .await
            .map(|r| r.status())
    });

    // Give both pollers a moment to reach their first lock.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Capture results without asserting yet: the FIFO must be drained before
    // this test ends, otherwise the worker parked in the blocking FIFO write
    // prevents the runtime from shutting down and the test process hangs.
    let c = tokio::time::timeout(Duration::from_secs(2), &mut complete_fut).await;
    let cl = tokio::time::timeout(Duration::from_secs(2), &mut claim_fut).await;
    let j = tokio::time::timeout(Duration::from_secs(2), &mut jobs_fut).await;

    // Probe sanity: /complete must still be parked on the FIFO at this point,
    // before anything is drained.
    assert!(
        c.is_err(),
        "/complete finished before the FIFO was drained — probe is broken"
    );

    // Drain the FIFO so unpack can proceed — this unblocks the parked worker
    // in both the buggy and the fixed world, so the test can tear down cleanly.
    let drain_fifo = fifo.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(&drain_fifo).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), 16, "drained wrong amount: {}", buf.len());
    });

    // Let everything unwind. Pre-fix, /complete only releases the config lock
    // when it returns, so claim and the page load finish right after it.
    let complete_status = tokio::time::timeout(Duration::from_secs(10), &mut complete_fut)
        .await
        .expect("/complete never finished after FIFO drain")
        .expect("/complete task panicked")
        .expect("/complete request failed");
    assert_eq!(complete_status, reqwest::StatusCode::OK);
    // Let the pollers unwind if they were still in flight at the capture.
    // A JoinHandle that already completed must not be polled again — tokio
    // panics on re-polling a finished handle.
    if cl.is_err() {
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut claim_fut).await;
    }
    if j.is_err() {
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut jobs_fut).await;
    }

    // RED before the fix: the helper's claim and the page load both hung
    // behind the config lock /complete held across the whole unpack. GREEN
    // after the fix: both finish while /complete is still unpacking.
    assert!(
        cl.is_ok(),
        "STALL: helper /claim hung behind the config lock held by /complete"
    );
    assert!(
        j.is_ok(),
        "STALL: page-load /api/remote/jobs hung behind the config lock held by /complete"
    );
}

// ---------------------------------------------------------------------------
// Probe 2: DB mutex held across the blocking source-file read
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_download_holds_db_lock_stalling_page_load() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Db::new(&dir.path().join("test.db")).unwrap();
    db.create_schema().unwrap();

    // The video's source is a FIFO fed slowly by a writer thread, so the
    // server-side read lasts a measurable, bounded amount of time.
    let fifo = data_dir.join("src-stream.mp4");
    mkfifo(&fifo);
    let vid = db
        .insert_video(&make_video(&fifo.to_string_lossy(), "stream"))
        .unwrap();
    let job = db.create_conversion_job(vid).unwrap().unwrap();
    let leased = db.claim_conversion_job("worker-s", 600).unwrap().unwrap();
    assert_eq!(leased.id, job);
    let token = leased.lease_token.clone().unwrap();

    let state = AppState::new(
        dir.path().join("config.json"),
        Some(make_config(&data_dir)),
        0,
        Some(db),
    );
    let base = spawn_server(state);
    let client = make_client();

    // Writer: opening a FIFO for write blocks until the server opens it for
    // read (i.e. until the handler is inside std::fs::read). Then trickle
    // 1.25 MB over ~2s.
    let (tx, rx) = std::sync::mpsc::channel();
    let fifo_w = fifo.clone();
    std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo_w)
            .expect("open fifo for write");
        tx.send(()).unwrap();
        let chunk = vec![0xABu8; 64 * 1024];
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            f.write_all(&chunk).expect("write chunk");
        }
    });

    // The helper's source download starts.
    let source_url = format!("{base}/api/remote/jobs/{job}/source?lease_token={token}");
    let src_client = client.clone();
    let mut src_fut = tokio::spawn(async move {
        let resp = src_client
            .get(&source_url)
            .header("authorization", format!("Bearer {REMOTE_TOKEN}"))
            .send()
            .await
            .expect("source request failed");
        let status = resp.status();
        let len = resp.bytes().await.expect("read body").len();
        (status, len)
    });

    // Wait until the writer's open succeeded — the handler is now inside the
    // file read, holding whatever lock the bug makes it hold.
    //
    // recv_timeout bounds the blocking task itself: if the writer never opens
    // (e.g. a dead server), a plain rx.recv() would leave a blocking task
    // parked forever, and dropping the test runtime then hangs waiting for
    // it — hanging the whole test thread past every outer timeout.
    let opened = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)).is_ok())
        .await
        .expect("writer wait task panicked");
    assert!(opened, "server never opened the source FIFO");

    // Page load while the source is "downloading".
    let videos_url = format!("{base}/api/videos");
    let started = Instant::now();
    let videos = tokio::time::timeout(Duration::from_secs(10), client.get(&videos_url).send()).await;
    let elapsed = started.elapsed();
    assert!(videos.is_ok(), "page load timed out entirely");

    // RED before the fix: the page load waits for the whole (≈2s) source read
    // because the DB mutex is held across it. GREEN after the fix: it returns
    // immediately.
    assert!(
        elapsed < Duration::from_millis(500),
        "page load stalled for {elapsed:?} while the source was being read \
         — the DB mutex is held across blocking file I/O"
    );

    // Correctness: the source download still delivers exactly what was fed.
    let (status, len) = tokio::time::timeout(Duration::from_secs(10), &mut src_fut)
        .await
        .expect("source download never finished")
        .unwrap();
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(len, 20 * 64 * 1024);
}
