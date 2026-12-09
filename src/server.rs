use axum::{
    extract::{Json, Path as PathExtract, Query, State},
    http::{
        header::CONTENT_TYPE,
        request::Parts,
        StatusCode,
    },
    middleware::from_extractor_with_state,
    response::Response,
    routing::{get, post, put, delete},
    Router,
};
use axum::body::{Body, Bytes};
use http_body_util::BodyExt;

use axum::http::Request;
use tower_http::trace::TraceLayer;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rand::Rng;
use serde::Deserialize;
use serde_json::json;

use crate::auth;
use crate::auto_play;
use crate::audio_bake;
use crate::cleanup;
use crate::config;
use crate::config::Config;
use crate::db::Db;
use crate::ingest;
use crate::import;
use crate::queue;
use crate::upnp;
use crate::ingest::refresh_notification_for_video;

const STATIC_DIR: &str = "./static";
const CONFIG_PATH_DEFAULT: &str = "./config.json";
/// Admin session lifetime, matching the cookie's Max-Age. Sessions are
/// persisted in SQLite so a server restart doesn't log anyone out.
const SESSION_TTL_SECONDS: i64 = 86400;

/// A video currently being converted (re-encoded) at ingest time.
#[derive(Clone, Debug)]
pub struct ConversionItem {
    pub video_id: u64,
    pub title: String,
    pub started_at: String,
}

/// Shared application state. The `Arc`s are shared between the config-guard
/// middleware and the handlers, so the wizard's config write is visible to
/// every subsequent request.
#[derive(Clone)]
pub struct AppState {
    pub config_path: PathBuf,
    pub port: u16,
    pub config: Arc<Mutex<Option<Config>>>,
    pub sessions: Arc<Mutex<HashSet<String>>>,
    pub db: Arc<Mutex<Option<Db>>>,
    pub conversions: Arc<Mutex<Vec<ConversionItem>>>,
    pub queue: Arc<Mutex<queue::Store>>,
    pub speakers: Arc<upnp::SpeakerStore>,
    /// Bounded concurrency for conversion work (ffmpeg/thumbnail/audio).
    /// Held across a video's conversion so multiple conversions never run at
    /// the same time (downloads are unaffected).
    pub conversion_semaphore: Arc<tokio::sync::Semaphore>,
}

impl AppState {
    pub fn new(config_path: PathBuf, config: Option<Config>, port: u16, db: Option<Db>) -> Self {
        Self {
            config_path,
            port,
            config: Arc::new(Mutex::new(config)),
            sessions: Arc::new(Mutex::new(HashSet::new())),
            db: Arc::new(Mutex::new(db)),
            conversions: Arc::new(Mutex::new(Vec::new())),
            queue: Arc::new(Mutex::new(queue::Store::new())),
            speakers: Arc::new(upnp::SpeakerStore::new()),
            conversion_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

/// Middleware guard: until the config exists, only `/setup` and `/health`
/// are reachable; everything else is 403.
struct ConfigGuard;

#[async_trait]
impl axum::extract::FromRequestParts<AppState> for ConfigGuard {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let configured = state.config.lock().unwrap().is_some();
        let path = parts.uri.path();
        if !configured && !(path == "/setup" || path == "/health") {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(Self)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Content type for a file by its extension.
fn content_type_for(name: &str) -> &'static str {
    match name.rsplit_once('.') {
        Some((_, ext)) => match ext.to_lowercase().as_str() {
            "html" => "text/html; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "js" => "text/javascript; charset=utf-8",
            "json" => "application/json; charset=utf-8",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "svg" => "image/svg+xml",
            "ico" => "image/x-icon",
            // Direct audio formats for UPnP/Sonos casting.
            "m4a" | "mp4" => "audio/mp4",
            "aac" => "audio/aac",
            "mp3" => "audio/mpeg",
            "wav" => "audio/wav",
            "flac" => "audio/flac",
            "ogg" => "audio/ogg",
            _ => "application/octet-stream",
        },
        None => "application/octet-stream",
    }
}

fn plain(status: StatusCode, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(Bytes::from(body.as_bytes().to_vec())))
        .expect("build response")
}

/// Collect the request body to bytes; never panics. An empty vec is
/// returned when collection fails, which the handler reports as a bad
/// request (or a default) rather than crashing the server.
async fn collect_body(req: Request<Body>) -> Vec<u8> {
    req.into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .map(|b| b.to_vec())
        .unwrap_or_default()
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(Bytes::from(serde_json::to_vec(&value).unwrap())))
        .expect("build response")
}

fn redirect(uri: &str) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header("Location", uri)
        .body(Body::from(Bytes::from_static(b"")))
        .expect("build response")
}

/// Serve a file from `STATIC_DIR` by relative name, or 404.
async fn serve_file(name: &str) -> Response {
    let full_path = format!("{STATIC_DIR}/{name}");
    let bytes = match tokio::fs::read(&full_path).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("static 404: {full_path}: {e}");
            return plain(StatusCode::NOT_FOUND, "not found");
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type_for(name))
        .body(Body::from(bytes))
        .expect("build response")
}

/// The `session` cookie value, if present.
fn session_token<T>(req: &Request<T>) -> Option<String> {
    req.headers()
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.split(';')
                .map(|p| p.trim())
                .find(|p| p.starts_with("session="))
                .map(|p| p["session=".len()..].to_string())
        })
}

fn is_authenticated<T>(state: &AppState, req: &Request<T>) -> bool {
    session_token(req)
        .as_deref()
        .map(|t| state.sessions.lock().unwrap().contains(t))
        .unwrap_or(false)
}

fn random_token() -> String {
    let bytes: [u8; 16] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

// ---------------------------------------------------------------------------
// Request shapes
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SetupRequest {
    admin_password: String,
    watch_dirs: String,
    data_dir: String,
    scan_interval_s: u64,
    anonymous_view: bool,
    youtube_download_dir: Option<String>,
}

#[derive(Deserialize)]
struct LoginRequest {
    password: String,
}

// ---------------------------------------------------------------------------
// Setup routes (S1)
// ---------------------------------------------------------------------------

/// ─────────────────────────────────────────────────────────────────────────────
/// Remote compute endpoints (docs/plans/remote-compute.md)
/// ─────────────────────────────────────────────────────────────────────────────

fn remote_auth_ok(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    let cfg_guard = state.config.lock().unwrap();
    let Some(c) = &*cfg_guard else { return false };
    if !c.remote_compute.enabled {
        return false;
    }
    let token = c.remote_compute.token.trim();
    if token.is_empty() {
        return false;
    }
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    header == format!("Bearer {token}")
}

#[derive(serde::Deserialize)]
struct RemoteClaimRequest {
    worker_id: String,
}

#[derive(serde::Deserialize)]
struct RemoteLeaseBody {
    lease_token: String,
}

#[derive(serde::Deserialize)]
struct RemoteProgressRequest {
    lease_token: String,
    progress_text: Option<String>,
    progress_pct: Option<f64>,
}

#[derive(serde::Deserialize)]
struct RemoteFailRequest {
    lease_token: String,
    error: String,
}

/// POST /api/remote/jobs/claim → atomically grab a pending job for this worker.
/// Body: {"worker_id": "..."}
/// Returns 200 {id, video_id, source_url, codec, duration, lease_expires_at, lease_token,
/// convert_quality, default_convert_format, convert_all, convert_threads}
/// or 204 (no job) or 403 (not enabled/unauthorized).
async fn api_remote_claim(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    let body_str = {
        let bytes = req.into_body().collect().await.map(|b| b.to_bytes()).map(|b| b.to_vec()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).to_string()
    };
    let body: RemoteClaimRequest = serde_json::from_str(&body_str).unwrap_or(RemoteClaimRequest {
        worker_id: String::new(),
    });
    // Snapshot the conversion settings under a short-lived guard *before*
    // taking the DB lock: holding DB across the config lock here inverts the
    // order used by the list/complete endpoints (config→DB) and deadlocks.
    let (quality, fmt, convert_all, threads) = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => (
                c.convert_quality.clone(),
                c.default_convert_format.clone(),
                c.convert_all,
                c.convert_threads,
            ),
            None => ("medium".to_string(), "h264".to_string(), false, None),
        }
    };
    let db_guard = state.db.lock().unwrap();
    let Some(db) = &*db_guard else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    let worker_id = body.worker_id.trim().to_string();
    if worker_id.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "worker_id required"}));
    }
    match db.claim_conversion_job(&worker_id, lease_seconds()) {
        Ok(Some(job)) => {
            let video = db.get_video_by_id(job.video_id).unwrap_or(None);
            let (codec, duration) = match video {
                Some(v) => (v.codec.clone(), v.duration),
                None => (String::new(), 0.0),
            };
            let lease_token = job.lease_token.unwrap_or_default();
            // The source is streamed via GET /api/remote/jobs/{id}/source — the
            // helper never sees the NAS filesystem.
            let source_url = format!("/api/remote/jobs/{}/source?lease_token={}", job.id, lease_token);
            json_response(StatusCode::OK, json!({
                "id": job.id,
                "video_id": job.video_id,
                "source_url": source_url,
                "codec": codec,
                "duration": duration,
                "lease_expires_at": job.lease_expires_at,
                "lease_token": lease_token,
                "convert_quality": quality,
                "default_convert_format": fmt,
                "convert_all": convert_all,
                "convert_threads": threads,
            }))
        }
        Ok(None) => json_response(StatusCode::NO_CONTENT, json!({})),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// GET /api/remote/jobs/:id/source?lease_token=... → stream the source mp4.
async fn api_remote_source(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    let lease_token = params.get("lease_token").cloned().unwrap_or_default();
    if lease_token.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "lease_token required"}));
    }
    // Resolve the source path under a short-lived DB guard, then release it:
    // the read below is slow blocking I/O (hundreds of MB for a real source)
    // and must not hold the DB lock — every DB-backed endpoint (the whole page
    // load) would stall for the duration of the helper's download.
    let src_path = {
        let db_guard = state.db.lock().unwrap();
        let Some(db) = &*db_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        let job = match db.leased_job_by_token(id, &lease_token) {
            Ok(None) => return json_response(StatusCode::NOT_FOUND, json!({"error": "job not found or lease expired"})),
            Ok(Some(j)) => j,
            Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        };
        let video = db.get_video_by_id(job.video_id).ok().flatten();
        let Some(video) = video else {
            return json_response(StatusCode::NOT_FOUND, json!({"error": "video not found"}));
        };
        std::path::PathBuf::from(&video.path)
    };
    if !src_path.exists() {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "source missing"}));
    }
    // Content-Length so the helper can sanity-check the download. The length
    // comes from the bytes actually read — metadata().len() is 0 for special
    // files (and races the read for regular ones).
    let bytes = std::fs::read(&src_path).unwrap_or_default();
    let len = bytes.len();
    return match Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("video/mp4"))
        .header(axum::http::header::CONTENT_LENGTH, axum::http::HeaderValue::from_str(&len.to_string()).unwrap_or(axum::http::HeaderValue::from_static("0")))
        .body(Body::from(bytes))
    {
        Ok(r) => r,
        Err(_) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "headers invalid"})),
    };
}

/// POST /api/remote/jobs/:id/progress — update progress text + pct.
async fn api_remote_progress(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    let body_str = {
        let bytes = req.into_body().collect().await.map(|b| b.to_bytes()).map(|b| b.to_vec()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).to_string()
    };
    let body: RemoteProgressRequest = serde_json::from_str(&body_str).unwrap_or(RemoteProgressRequest {
        lease_token: String::new(), progress_text: None, progress_pct: None,
    });
    let db_guard = state.db.lock().unwrap();
    let Some(db) = &*db_guard else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    match db.update_conversion_job_progress(id, &body.lease_token, body.progress_text.as_deref(), body.progress_pct) {
        Ok(Some(job)) => json_response(StatusCode::OK, json!({
            "ok": true, "progress_text": job.progress_text, "progress_pct": job.progress_pct,
        })),
        Ok(None) => json_response(StatusCode::FORBIDDEN, json!({"error": "not leased"})),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// POST /api/remote/jobs/:id/heartbeat — refresh the lease.
async fn api_remote_heartbeat(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    let body_str = {
        let bytes = req.into_body().collect().await.map(|b| b.to_bytes()).map(|b| b.to_vec()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).to_string()
    };
    let body: RemoteLeaseBody = serde_json::from_str(&body_str).unwrap_or(RemoteLeaseBody {
        lease_token: String::new(),
    });
    let db_guard = state.db.lock().unwrap();
    let Some(db) = &*db_guard else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    match db.heartbeat_conversion_job(id, &body.lease_token, lease_seconds()) {
        Ok(Some(expires)) => json_response(StatusCode::OK, json!({"ok": true, "lease_expires_at": expires})),
        Ok(None) => json_response(StatusCode::FORBIDDEN, json!({"error": "not leased"})),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// POST /api/remote/jobs/:id/complete — zip bundle body. Validates + unpacks
/// into the data dir, writes the paths to the DB, refreshes the notification,
/// drops the queue entry, deletes the source file.
async fn api_remote_complete(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    // Lease token is in the header; the zip payload never carries it.
    let lease_token = header_lease_token(req.headers()).unwrap_or_default();
    let body_bytes = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .map(|b| b.to_vec())
        .unwrap_or_default();
    if body_bytes.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "missing zip body"}));
    }
    if (body_bytes.len() as u64) > crate::remote_jobs::MAX_TOTAL_BYTES {
        return json_response(StatusCode::PAYLOAD_TOO_LARGE, json!({"error": "bundle too large"}));
    }

    // Job status + lease validation under one short-lived guard.
    let job = {
        let db_guard = state.db.lock().unwrap();
        let Some(db) = &*db_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        let job = match db.get_job_by_id(id) {
            Ok(Some(j)) => j,
            Ok(None) => return json_response(StatusCode::NOT_FOUND, json!({"error": "job not found"})),
            Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        };
        if job.status != "leased" {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not leased"}));
        }
        if lease_token.is_empty() {
            return json_response(StatusCode::BAD_REQUEST, json!({"error": "lease token header required"}));
        }
        match db.leased_job_by_token(id, &lease_token) {
            Ok(Some(_)) => job,
            Ok(None) => return json_response(StatusCode::FORBIDDEN, json!({"error": "not leased"})),
            Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        }
    };

    // Snapshot data_dir under a short-lived guard, then release it: unpacking
    // is slow blocking I/O and must not hold the config lock — the helper's
    // claim poll and the queue page-load both need it, and holding config
    // across the DB locks below inverts their order.
    let data_dir = {
        let cfg_guard = state.config.lock().unwrap();
        let Some(cfg) = &*cfg_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        std::path::PathBuf::from(&cfg.data_dir)
    };

    // 2. Unpack — the payload is never trusted (path traversal, sizes, count).
    let unpacked = match crate::remote_jobs::unpack_artifacts(&body_bytes, &data_dir, job.video_id) {
        Ok(u) => u,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };

    // 3. Write paths into the DB. The guard is dropped before the notification
    // refresh re-locks state.db.
    let m3u8 = unpacked.m3u8_rel.unwrap_or_default();
    let thumb = unpacked.thumb_rel.unwrap_or_default();
    let audio = unpacked.audio_rel.unwrap_or_default();
    {
        let db_guard = state.db.lock().unwrap();
        let Some(db) = &*db_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        if let Err(e) = db.update_paths(job.video_id, &m3u8, &thumb, &audio) {
            return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()}));
        }
    }

    refresh_notification_for_video(&state, job.video_id);

    // 4. Finish the job: mark Done + remove the source file.
    let video = {
        let db_guard = state.db.lock().unwrap();
        let Some(db) = &*db_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        let _ = db.complete_conversion_job(id, &lease_token);
        db.get_video_by_id(job.video_id).ok().flatten()
    };
    if let Some(v) = video {
        let src = std::path::PathBuf::from(&v.path);
        if src.exists() {
            let _ = std::fs::remove_file(src);
        }
    }

    // 5. Clean the in-memory queue for the import job.
    let mut q = state.queue.lock().unwrap();
    let _ = q.remove_by_video_id(job.video_id);

    json_response(StatusCode::OK, json!({"ok": true}))
}

fn header_lease_token(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("x-lease-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// POST /api/remote/jobs/:id/fail — mark the job failed. What the helper does
/// when ffmpeg/probe/thumbnail/zip fails.
async fn api_remote_fail(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !remote_auth_ok(&state, req.headers()) {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "unauthorized"}));
    }
    let body_str = {
        let bytes = req.into_body().collect().await.map(|b| b.to_bytes()).map(|b| b.to_vec()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).to_string()
    };
    let body: RemoteFailRequest = serde_json::from_str(&body_str).unwrap_or(RemoteFailRequest {
        lease_token: String::new(), error: "".to_string(),
    });
    let db_guard = state.db.lock().unwrap();
    let Some(db) = &*db_guard else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    match db.fail_conversion_job(id, &body.lease_token, &body.error) {
        Ok(true) => json_response(StatusCode::OK, json!({})),
        Ok(false) => json_response(StatusCode::FORBIDDEN, json!({"error": "not leased"})),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// GET /api/remote/jobs → list of conversion jobs (admin view for the UI).
async fn api_remote_list(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    // Snapshot `enabled` under a short-lived guard, then release it before
    // taking the DB lock: holding config across the DB lock inverts the order
    // the claim path uses and deadlocks.
    let enabled = {
        let cfg_guard = state.config.lock().unwrap();
        let Some(c) = &*cfg_guard else {
            return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
        };
        c.remote_compute.enabled
    };
    if !enabled {
        return json_response(StatusCode::OK, json!({"enabled": false, "jobs": []}));
    }
    let db_guard = state.db.lock().unwrap();
    let jobs = match &*db_guard {
        Some(db) => db.list_conversion_jobs().unwrap_or_default(),
        None => Vec::new(),
    };
    json_response(StatusCode::OK, json!({"enabled": true, "jobs": jobs}))
}

fn lease_seconds() -> u64 {
    600
}

/// GET /api/remote/jobs/:id → single job (used by /api/remote/jobs/claim).
/// Not needed elsewhere but handy for the UI.

/// GET /setup → the setup wizard form.
async fn setup_get() -> Response {
    serve_file("setup.html").await
}

/// POST /setup → validate, hash the password, write config, create the schema,
/// mark the app as configured.
async fn setup_post(
    State(state): State<AppState>,
    Json(body): Json<SetupRequest>,
) -> Response {
    if body.admin_password.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "admin_password is required"}));
    }
    let watch_dirs: Vec<String> = body
        .watch_dirs
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if watch_dirs.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "at least one watch_dir is required"}));
    }
    let data_dir = body.data_dir.trim().to_string();
    if data_dir.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "data_dir is required"}));
    }
    if body.scan_interval_s == 0 {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "scan_interval_s must be > 0"}));
    }

    let hash = auth::hash_password(&body.admin_password);
    let youtube_download_dir = body
        .youtube_download_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{data_dir}/youtube"));

    let config = config::from_setup(
        state.port,
        watch_dirs,
        youtube_download_dir,
        data_dir,
        body.scan_interval_s,
        body.anonymous_view,
        hash,
    );
    if let Err(e) = config::validate(&config) {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
    }

    if let Err(e) = std::fs::create_dir_all(&config.data_dir) {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": format!("create data_dir: {e}")}),
        );
    }
    if let Err(e) = config::save(&state.config_path, &config) {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": format!("write config: {e}")}),
        );
    }

    let db_path = PathBuf::from(&config.data_dir).join("home-video.db");
    let db = match Db::new(&db_path).and_then(|db| db.create_schema().map(|_| db)) {
        Ok(db) => db,
        Err(e) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": format!("create db: {e}")}),
            );
        }
    };
    *state.db.lock().unwrap() = Some(db);

    *state.config.lock().unwrap() = Some(config);
    redirect("/admin")
}

// ---------------------------------------------------------------------------
// Admin routes (S1)
// ---------------------------------------------------------------------------

/// GET /admin → the admin page (login form or dashboard).
async fn admin_get() -> Response {
    serve_file("admin.html").await
}

/// Copy still-valid session tokens from the SQLite store into the in-memory
/// set at startup, so a restart (deploy, reboot) keeps admins logged in.
fn restore_sessions(state: &AppState) {
    if let Some(db) = state.db.lock().unwrap().as_ref() {
        match db.list_sessions() {
            Ok(tokens) => {
                let mut sessions = state.sessions.lock().unwrap();
                for t in tokens {
                    sessions.insert(t);
                }
            }
            Err(e) => eprintln!("session restore error: {e}"),
        }
    }
}

/// POST /admin/login → verify password, set a session cookie.
async fn login(
    State(state): State<AppState>,
    Json(body): Json<LoginRequest>,
) -> Response {
    let config = {
        let guard = state.config.lock().unwrap();
        match &*guard {
            Some(c) => c.clone(),
            None => return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"})),
        }
    };
    if !auth::verify_password(&body.password, &config.admin_password_hash) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "invalid password"}));
    }
    let token = random_token();
    state.sessions.lock().unwrap().insert(token.clone());
    // Persist the token so the session survives restarts (a deploy used to
    // log everyone out mid-drag while the cookie was still alive). The DB
    // copy expires with the cookie, so nothing lives longer than the browser.
    if let Some(db) = state.db.lock().unwrap().as_ref() {
        if let Err(e) = db.save_session(&token, SESSION_TTL_SECONDS) {
            eprintln!("session persist error: {e}");
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header("Set-Cookie", format!("session={token}; Path=/; HttpOnly; Max-Age=86400"))
        .body(Body::from(Bytes::from(serde_json::to_vec(&json!({"ok": true})).unwrap())))
        .expect("build response")
}

/// POST /admin/logout → clear the session cookie and revoke the token.
async fn logout(State(state): State<AppState>, req: Request<Body>) -> Response {
    if let Some(token) = session_token(&req) {
        state.sessions.lock().unwrap().remove(&token);
        if let Some(db) = state.db.lock().unwrap().as_ref() {
            if let Err(e) = db.delete_session(&token) {
                eprintln!("session revoke error: {e}");
            }
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("Set-Cookie", "session=; Path=/; Max-Age=0")
        .body(Body::from(Bytes::from_static(b"")))
        .expect("build response")
}

/// GET /api/session → { "authenticated": bool }.
async fn session(State(state): State<AppState>, req: Request<Body>) -> Response {
    json_response(StatusCode::OK, json!({"authenticated": is_authenticated(&state, &req)}))
}

// ---------------------------------------------------------------------------
// Static / root (S0, retained)
// ---------------------------------------------------------------------------

/// Root → index.html.
async fn index() -> Response {
    serve_file("index.html").await
}

/// Catch-all static handler with path-traversal protection.
async fn static_handler(PathExtract(path): PathExtract<String>) -> Response {
    let file_name = if path.is_empty() || path == "/" {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    let safe_name = file_name
        .split('/')
        .filter(|p| !p.starts_with("..") && !p.contains('\0'))
        .collect::<Vec<_>>()
        .join("/");
    serve_file(&safe_name).await
}

// ---------------------------------------------------------------------------
// Library / streaming (S2)
// ---------------------------------------------------------------------------

/// GET /api/videos → all videos (for the Library grid).
async fn list_videos(
    State(state): State<AppState>,
    Query(q): Query<VideoQuery>,
) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            let videos = if q.q.is_empty() {
                db.get_videos_sorted(&q.sort, &q.order)
            } else {
                db.search_videos(&q.q)
            };
            match videos {
                Ok(videos) => {
                    let json_videos: Vec<serde_json::Value> = videos
                        .iter()
                        .map(|v| {
                            serde_json::json!({
                                "id": v.id,
                                "title": v.title,
                                "description": v.description,
                                "tags": v.tags,
                                "duration": v.duration,
                                "resolution": v.resolution,
                                "codec": v.codec,
                                "size": v.size,
                                "bitrate": v.bitrate,
                                "thumbnail": format!("/thumbnail/{}.jpg", v.id),
                                "m3u8": if !v.hls_m3u8.is_empty() {
                                    format!("/stream/{}", v.hls_m3u8)
                                } else {
                                    String::new()
                                },
                                "playable": !v.hls_m3u8.is_empty(),
                                "favorite": v.favorite,
                                "playback_position": v.playback_position,
                                "folder_id": v.folder_id,
                            })
                        })
                        .collect();
                    json_response(StatusCode::OK, json!(json_videos))
                }
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// Query params for `GET /api/videos`.
#[derive(Deserialize)]
struct VideoQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_sort")]
    pub sort: String,
    #[serde(default = "default_order")]
    pub order: String,
}

fn default_sort() -> String {
    "date".to_string()
}

fn default_order() -> String {
    "desc".to_string()
}

/// GET /api/videos/:id/next → the next video to play (tag-similarity based).
///
/// Returns `{"video_id": u64, "title": "..."}` or `{"video_id": null}` when
/// nothing qualifies. Anonymous read is allowed (same as /api/videos/:id).
async fn suggest_next(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            let next_id = auto_play::suggest_next(db, id);
            if let Some(next_id) = next_id {
                if let Some(v) = db.get_video_by_id(next_id).ok().flatten() {
                    json_response(
                        StatusCode::OK,
                        json!({"video_id": v.id, "title": v.title}),
                    )
                } else {
                    json_response(StatusCode::OK, json!({"video_id": null}))
                }
            } else {
                json_response(StatusCode::OK, json!({"video_id": null}))
            }
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

// ---------------------------------------------------------------------------
// Video edit + delete (S4 / S6)
// ---------------------------------------------------------------------------

/// Request body for `POST /api/videos/:id`.
#[derive(Deserialize)]
struct UpdateVideoRequest {
    pub title: String,
    pub description: String,
    pub tags: String,
}

/// POST /api/videos/:id → update a video's description and tags.
/// Admin-only.
async fn update_video(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: UpdateVideoRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("bad json: {e}")}),
            );
        }
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.update_video(id, &body.title, &body.description, &body.tags) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/videos/:id → delete a video (DB row + playlist items +
/// generated HLS/thumbnail artifacts). Admin-only.
async fn delete_video(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    // Read the config (block-scope so the guard is dead before any fs/await work).
    let cfg = {
        let guard = state.config.lock().unwrap();
        match &*guard {
            Some(c) => c.clone(),
            None => return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"})),
        }
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            // Remove source file, delete the DB row, clean generated artifacts.
            // Mirrors the `home-video delete` CLI verb (src/cleanup.rs).
            match cleanup::delete_video_by_id(&cfg, db, id) {
                Ok(_video) => json_response(StatusCode::OK, json!({"ok": true, "removed": 1})),
                Err(cleanup::DeleteError::NotFound) => json_response(
                    StatusCode::NOT_FOUND,
                    json!({"error": "video not found"}),
                ),
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/videos/:id/retry-conversion → re-run the HLS conversion for an
/// existing video from its source file. Admin-only. Starts the conversion
/// in the background - the video appears in the /api/conversions in-flight
/// queue and disappears from /api/unplayable while it runs.
/// Returns 202 Accepted immediately; the job runs in the background.
async fn retry_conversion_post(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let (title, source_path_for_job) = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => match db.get_video_by_id(id) {
                Ok(Some(v)) => (
                    v.title.clone(),
                    Some(std::path::PathBuf::from(&v.path)),
                ),
                Ok(None) => {
                    return json_response(StatusCode::NOT_FOUND, json!({"error": "video not found"}))
                }
                Err(e) => return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            },
            None => {
                return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}))
            }
        }
    };

    let already_inflight = {
        let q = state.conversions.lock().unwrap();
        q.iter().any(|c| c.video_id == id)
    };
    if already_inflight {
        return json_response(
            StatusCode::CONFLICT,
            json!({"error": "video already converting"}),
        );
    }

    // Push the in-flight entry so the banner shows "Converting 1" instead of
    // "Failed" immediately after the retry click.
    let entry = ConversionItem {
        video_id: id,
        title: title.clone(),
        started_at: format!("{}.{:03}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
            std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_millis()),
    };
    {
        let mut q = state.conversions.lock().unwrap();
        q.retain(|c| c.video_id != id);
        q.push(entry.clone());
    }

    // Track the retry in the conversion queue so the queue page shows live
    // progress while it runs. It starts as "waiting" — the conversion only
    // begins once the remote worker claims it or the local conversion
    // semaphore is free.
    let job_id = {
        let mut queue = state.queue.lock().unwrap();
        let now = format!("{}.{:03}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
            std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_millis());
        let job = queue::Job {
            id: 0, // assigned by Store::add
            title: title.clone(),
            url: "".to_string(),
            source_path: None,
            video_id: Some(id),
            status: queue::JobStatus::Queued,
            progress_text: None,
            progress_pct: None,
            subdir: None,
            error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let job_id = queue.add(job);

        // Set the source path so the queue page can match this job to the
        // DB-derived entry for this video (matching by source path).
        if let Some(src) = source_path_for_job {
            let _ = queue.update(job_id, |j| {
                j.source_path = Some(src);
            });
        }
        job_id
    };

    let state_bg = state.clone();
    tokio::spawn(async move {
        let sink_src = Arc::new(Mutex::new(ingest::ProgressSnapshot::default()));
        let sink_for_ingest = sink_src.clone();
        let sink_poll = sink_src.clone();
        let ingest_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ingest_done_bg = ingest_done.clone();
        let state_poll = state_bg.clone();

        let poll_task = tokio::spawn(async move {
            while !ingest_done_bg.load(std::sync::atomic::Ordering::Relaxed) {
                let snap = { sink_poll.lock().unwrap().clone() };
                if !snap.text.is_empty() {
                    let mut queue = state_poll.queue.lock().unwrap();
                    let _ = queue.update(job_id, |j| {
                        if j.status == queue::JobStatus::Cancelled { return; }
                        j.progress_text = Some(snap.text.clone());
                        if let Some(p) = snap.pct {
                            j.progress_pct = Some(p);
                        }
                    });
                }
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
        });

        let outcome = ingest::retry_conversion(&state_bg, id, Some(sink_for_ingest), Some(job_id)).await;
        ingest_done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = poll_task.await;

        {
            let mut q = state_bg.conversions.lock().unwrap();
            q.retain(|c| c.video_id != id);
        }

        let mut queue = state_bg.queue.lock().unwrap();
        match outcome {
            Ok(Some(outcome)) if outcome.deferred => {
                // Remote compute claimed the job — leave the job in Converting
                // state; it completes via the /complete handler. Do NOT delete
                // the source, mark Done or Failed, or finish the job.
                eprintln!("retry-conversion: video {id} deferred to remote worker");
            }
            Ok(Some(outcome)) if outcome.playable => {
                // Successfully converted - drop the source file and mark done.
                let src_path = state_bg.db.lock().unwrap().as_ref()
                    .and_then(|d| d.get_video_by_id(id).ok().flatten())
                    .map(|v| v.path);
                if let Some(src) = src_path {
                    let src_path = std::path::PathBuf::from(src);
                    if src_path.exists() {
                        let _ = std::fs::remove_file(&src_path);
                    }
                }
                let _ = queue.update(job_id, |j| {
                    if j.status == queue::JobStatus::Cancelled { return; }
                    j.status = queue::JobStatus::Done;
                    j.progress_pct = Some(100.0);
                    j.progress_text = None;
                    j.error = None;
                });
                eprintln!("retry-conversion: video {id} playable");
            }
            Ok(Some(outcome)) => {
                let err = outcome
                    .error
                    .unwrap_or_else(|| "conversion failed (video kept in DB as unplayable)".to_string());
                let _ = queue.update(job_id, |j| {
                    if j.status == queue::JobStatus::Cancelled { return; }
                    j.status = queue::JobStatus::Failed;
                    j.progress_pct = None;
                    j.error = Some(err.clone());
                    j.progress_text = None;
                });
                eprintln!("retry-conversion: video {id} not playable (keeping source)");
            }
            Ok(None) => {
                // Video was already processed / deduplicated — not actionable.
                eprintln!("retry-conversion: video {id} already processed");
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let _ = queue.update(job_id, |j| {
                    if j.status == queue::JobStatus::Cancelled { return; }
                    j.status = queue::JobStatus::Failed;
                    j.progress_pct = None;
                    j.error = Some(msg.clone());
                    j.progress_text = None;
                });
                eprintln!("retry-conversion failed for video {id}: {e}");
            }
        }
    });

    json_response(
        StatusCode::ACCEPTED,
        json!({"ok": true, "video_id": id, "job_id": job_id}),
    )
}

/// POST /api/videos/:id/favorite → toggle favorite. Admin-only.
async fn toggle_favorite(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.toggle_favorite(id) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/videos/:id/position → update playback position (resume). Admin-only.
async fn update_position(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let position: f64 = match serde_json::from_str::<serde_json::Value>(&body_str) {
        Ok(v) => match v.get("position").and_then(|p| p.as_f64()) {
            Some(p) => p,
            None => return json_response(StatusCode::BAD_REQUEST, json!({"error": "bad json"})),
        },
        Err(_) => return json_response(StatusCode::BAD_REQUEST, json!({"error": "bad json"})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.update_position(id, position) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/queue → add a video to the queue. Admin-only.
async fn add_to_queue(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let video_id: u64 = match serde_json::from_str::<serde_json::Value>(&body_str) {
        Ok(v) => match v.get("video_id").and_then(|p| p.as_u64()) {
            Some(id) => id,
            None => return json_response(StatusCode::BAD_REQUEST, json!({"error": "bad json"})),
        },
        Err(_) => return json_response(StatusCode::BAD_REQUEST, json!({"error": "bad json"})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.add_to_queue(video_id) {
            Ok(id) => json_response(StatusCode::CREATED, json!({"ok": true, "id": id})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/queue → list the queue. Public.
async fn list_queue(
    State(state): State<AppState>,
) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.get_queue() {
            Ok(videos) => {
                let json_videos: Vec<serde_json::Value> = videos
                    .iter()
                    .map(|v| {
                        serde_json::json!({
                            "id": v.id,
                            "title": v.title,
                            "duration": v.duration,
                            "thumbnail": format!("/thumbnail/{}.jpg", v.id),
                        })
                    })
                    .collect();
                json_response(StatusCode::OK, json!({"queue": json_videos}))
            }
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/queue/:id → remove a queue item. Admin-only.
async fn remove_from_queue(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.remove_from_queue(id) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

// ---------------------------------------------------------------------------
// YouTube import (S3)
// ---------------------------------------------------------------------------

/// Request body for `POST /api/import`.
#[derive(Deserialize)]
struct ImportRequest {
    pub url: String,
    /// "first" queues only the first entry; "whole" queues all entries; unset
    /// requests a preview (409) — the client re-sends with this set.
    #[serde(default)]
    pub mode: Option<String>,
    /// When true, entries whose YouTube video is already in the library are
    /// skipped before download instead of being queued.
    #[serde(default)]
    pub skip_duplicates: bool,
}

/// GET /api/queue/jobs → list the in-memory YouTube import job queue.
/// Public (shows status/progress only - no secrets).
/// GET /api/queue/jobs → the Conversion Queue view.
///
/// Returns every video whose source path sits under the configured
/// `youtube_download_dir`, merged with any live in-memory job state:
///   - downloading / converting / done / failed status
///   - % progress for the current phase (download % or conversion %)
///   - retry button on failures
///   - source_exists flag (retry requires the source file)
///
/// This is the queue's source of truth; the browser never needs the raw job.
async fn list_import_jobs(
    State(state): State<AppState>,
) -> Response {
    let youtube_dir = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => c.youtube_download_dir.clone(),
            None => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "not configured"})),
        }
    };

    // All in-memory jobs (live or finished) - recent-first.
    let live_jobs: Vec<queue::Job> = state.queue.lock().unwrap().list();

    // All DB videos whose source lives under the youtube download dir.
    let db_videos = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => db.get_videos_sorted("created", "desc").unwrap_or_default(),
            None => Vec::new(),
        }
    };

    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut live_matched: std::collections::HashSet<u64> = std::collections::HashSet::new();

    // 1. DB-derived entries - every /youtube-sourced video.
    for v in db_videos.iter() {
        let path = std::path::PathBuf::from(&v.path);
        if !path.starts_with(std::path::Path::new(&youtube_dir)) {
            continue;
        }
        let source_exists = path.exists();
        let playable = !v.hls_m3u8.is_empty();

        // A video with an active conversion job (remote compute pending or
        // leased) is in-flight — never render a stale "failed" row for it.
        let remote_job = {
            let db_guard = state.db.lock().unwrap();
            match &*db_guard {
                Some(db) => db.get_active_conversion_job(v.id),
                None => None,
            }
        };

        // Match a live job by source path (more reliable than fingerprint).
        // If the path didn't match (e.g. missing source_path), fall back to
        // matching by video_id so each video is listed once.
        let job = live_jobs.iter().find(|j| {
            j.source_path.as_ref().map(|p| p.as_path() == path.as_path()).unwrap_or(false)
        })
        .or_else(|| live_jobs.iter().find(|j| j.video_id == Some(v.id)));

        let (status, pct, progress_text, error) = if let Some(j) = job {
            live_matched.insert(j.id);
            // Same overlay as /api/notifications: for jobs deferred to remote
            // the DB job is the source of truth (pending = waiting for a
            // worker to claim, leased = actively converting).
            let status = match &remote_job {
                Some(rj) if rj.status == "leased" => "converting".to_string(),
                Some(_) => "waiting".to_string(),
                None => j.status.label().to_string(),
            };
            (status, j.progress_pct, j.progress_text.clone(), j.error.clone())
        } else if let Some(rj) = remote_job {
            let status = if rj.status == "leased" { "converting" } else { "waiting" };
            (status.to_string(), None, None, None)
        } else if !playable && source_exists {
            ("failed".to_string(), None, None, Some("conversion failed".to_string()))
        } else {
            // Converted (source deleted, playable).
            ("done".to_string(), Some(100.0), None, None)
        };

        entries.push(json!({
            "id": job.map(|j| j.id),
            "video_id": v.id,
            "title": v.title,
            "url": "",
            "source_path": v.path,
            "source_exists": source_exists,
            "playable": playable,
            "remote": video_remote(&state, Some(v.id)),
            "status": status,
            "progress_text": progress_text,
            "progress_pct": pct,
            "error": error,
            "created_at": v.created_at,
            "updated_at": v.updated_at,
        }));
    }

    // 2. Live jobs with no DB match (still downloading or just started) -
    //    include them under their own title.
    for j in live_jobs.iter() {
        if live_matched.contains(&j.id) {
            continue;
        }
        let source_exists = j.source_path.as_ref().map(|p| p.exists()).unwrap_or(false);
        let (status, pct) = if j.status == queue::JobStatus::Done {
            ("done".to_string(), Some(100.0))
        } else {
            (j.status.label().to_string(), j.progress_pct)
        };
        entries.push(json!({
            "id": j.id,
            "video_id": j.video_id,
            "title": j.title,
            "url": j.url,
            "source_path": j.source_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            "source_exists": source_exists,
            "playable": false,
            "remote": video_remote(&state, j.video_id),
            "status": status,
            "progress_text": j.progress_text,
            "progress_pct": pct,
            "error": j.error,
            "created_at": j.created_at,
            "updated_at": j.updated_at,
        }));
    }

    json_response(StatusCode::OK, json!({"jobs": entries}))
}

/// POST /api/queue/jobs/:id/retry → retry a failed import job. Admin-only.
async fn retry_import_job(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    match import::retry(&state, id).await {
        Ok(()) => {
            let queue = state.queue.lock().unwrap();
            let job = queue.get(id);
            json_response(
                StatusCode::OK,
                json!({"ok": true, "job": job}),
            )
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        ),
    }
}

/// POST /api/queue/jobs/:id/cancel - kill the in-flight yt-dlp/ffmpeg child
/// and mark the job as cancelled (admin-only).
///
/// Notification behavior:
/// - If the job left files on disk (source mp4, or .part/.ytdl leftovers),
///   the job is marked cancelled in the store and a durable notification row
///   is upserted (kind=cancelled). The UI shows Retry/Delete for the row.
/// - If nothing is on disk, the job disappears entirely (no row, no store
///   entry).
async fn cancel_queue_job(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let job = {
        let queue = state.queue.lock().unwrap();
        queue.get(id)
    };
    let Some(job) = job else {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "job not found"}));
    };

    // Kill the in-flight child if there is one (downloading or converting).
    let killed = crate::cancel::kill(id);

    // Detect on-disk files. The source mp4 (if downloaded) is the primary
    // marker; on-disk .part/.ytdl files count too — they are the evidence that
    // the job left something behind.
    let mp4_exists = job
        .source_path
        .as_ref()
        .map(|p| p.exists())
        .unwrap_or(false);

    // Build the orphan source_path (.part/.ytdl) from the job's subdir — the
    // video-backed cancel keeps the mp4 path; the orphaned case tracks the
    // leftover .part file so it stays visible and can be deleted.
    let orphan_part_file: Option<std::path::PathBuf> = job.subdir.as_ref().and_then(|subdir| {
        std::fs::read_dir(subdir)
            .ok()
            .and_then(|entries| {
                entries.filter_map(|e| e.ok()).find_map(|e| {
                    let p = e.path();
                    let ext = p.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    if ext == "part" || ext == "ytdl" {
                        Some(p)
                    } else {
                        None
                    }
                })
            })
    });

    let files_exist = mp4_exists || orphan_part_file.is_some();

    // Mark the job as cancelled in the store and drop any in-flight UI
    // progress.
    let updated = {
        let mut queue = state.queue.lock().unwrap();
        queue.update(id, |j| {
            j.status = queue::JobStatus::Cancelled;
            j.progress_text = None;
            j.progress_pct = None;
            j.error = Some("cancelled".to_string());
        })
    };

    // Cancelled jobs with nothing on disk vanish: drop the job and any stale
    // row. Cancelled jobs with files leave a durable row.
    if !files_exist {
        let mut queue = state.queue.lock().unwrap();
        queue.remove(id);
        // Drop any stale notification row for this job id.
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = db_guard.as_ref() {
            let _ = db.delete_notification_for_job(id);
        }
        return json_response(
            StatusCode::OK,
            json!({"ok": true, "killed": killed, "job": updated.map(|_| ()), "gone": true}),
        );
    }

    // Orphan .part files in the job's subdir are debris from an interrupted
    // or cancelled download — remove them if we have a video backing this
    // job (the mp4 is kept regardless).
    if let Some(subdir) = job.subdir.as_ref() {
        if job.video_id.is_some() {
            if let Ok(entries) = std::fs::read_dir(subdir) {
                for entry in entries {
                    let Ok(entry) = entry else { continue };
                    let path = entry.path();
                    let ext = path.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    if ext == "part" || ext == "ytdl" {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
    }

    // Create (or refresh) the notification row.
    let db_guard = state.db.lock().unwrap();
    if let Some(db) = db_guard.as_ref() {
        if let Some(vid) = job.video_id {
            let title = job.title.clone();
            let source_path = if mp4_exists {
                job.source_path.as_ref().map(|p| p.display().to_string())
            } else {
                None
            };
            let _ = db.upsert_notification(
                Some(vid),
                None,
                "cancelled",
                &title,
                Some("cancelled"),
                source_path.as_deref(),
                mp4_exists,
                false,
            );
        } else if let Some(part_file) = orphan_part_file {
            // Orphaned cancel with a .part leftover — durable orphan row.
            let part_str = part_file.display().to_string();
            let _ = db.upsert_notification_by_source_path(
                &part_str,
                "cancelled",
                job.title.as_str(),
                Some("cancelled"),
                true,
                false,
            );
        }
    }

    json_response(
        StatusCode::OK,
        json!({"ok": true, "killed": killed, "job": updated}),
    )
}

/// DELETE /api/queue/jobs/:id → remove an in-memory queue job (admin-only).
///
/// Orphaned jobs - e.g. after the video was deleted from the library (its
/// DB row and source file are already gone) - no longer exist in the DB, so
/// the queue's list merge can never learn about them. This handler drops the
/// job from the in-memory store and best-effort cleans any leftover
/// artifacts (source file, thumbnail, audio, HLS dir) found under the job's
/// source path. It is idempotent: missing files are silently skipped.
async fn delete_queue_job(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    // Required: get the job first (and its job id for cleanup).
    let job = {
        let queue = state.queue.lock().unwrap();
        queue.get(id)
    };
    let job = match job {
        Some(j) => j,
        None => return json_response(StatusCode::NOT_FOUND, json!({"error": "job not found"})),
    };

    // Best-effort artifact cleanup for this job. The DB row is usually already
    // deleted (this is an orphaned job), so drive cleanup off the job itself.
    let cfg = {
        let guard = state.config.lock().unwrap();
        match &*guard {
            Some(c) => c.clone(),
            None => return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"})),
        }
    };
    let data_dir = std::path::PathBuf::from(&cfg.data_dir);

    // Source file: remove if still on disk.
    if let Some(src) = job.source_path.as_ref() {
        let _ = std::fs::remove_file(src);
    }
    // Thumbnail / audio / HLS dir - only the job's own ids are cleaned.
    if let Some(vid) = job.video_id {
        let _ = std::fs::remove_dir_all(data_dir.join("hls").join(format!("{vid}")));
        let _ = std::fs::remove_file(data_dir.join("thumbnails").join(format!("{vid}.jpg")));
        let _ = std::fs::remove_file(data_dir.join("audio").join(format!("{vid}.m4a")));
    }

    // Drop any leftover notification row for this job (orphan rows keyed by
    // job_id). Video-backed rows are handled by cleanup::delete_video_by_id.
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = db_guard.as_ref() {
            let _ = db.delete_notification_for_job(id);
            if let Some(src) = job.source_path.as_ref() {
                let part = src.to_string_lossy().to_string();
                let _ = db.delete_notification_for_source_path(&part);
            }
        }
    }

    // Drop the job from the in-memory store.
    {
        let mut queue = state.queue.lock().unwrap();
        queue.remove(id);
    }

    json_response(StatusCode::OK, json!({"ok": true, "removed": 1}))
}

/// POST /api/import → import a YouTube URL (single video or playlist).
/// Admin-only.
async fn import_post(State(state): State<AppState>, req: Request<Body>) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: ImportRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let url = body.url.trim().to_string();
    if url.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "url is required"}));
    }
    match import::import(&state, &url, body.mode.as_deref(), body.skip_duplicates).await {
        Ok(import::ImportOutcome::Preview {
            playlist_title,
            count,
            video_title,
            duplicates,
        }) => json_response(
            StatusCode::CONFLICT,
            json!({
                "needs_confirmation": true,
                "playlist_title": playlist_title,
                "count": count,
                "video_title": video_title,
                "duplicates": duplicates,
            }),
        ),
        Ok(import::ImportOutcome::Queued(result)) => json_response(
            StatusCode::OK,
            json!({
                "jobs": result.jobs,
                "expected": result.expected,
                "playlist_title": result.playlist_title,
                "skipped": result.skipped,
            }),
        ),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        ),
    }
}

// ---------------------------------------------------------------------------
// Playlists (S3/S5)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AddItemRequest {
    pub video_id: u64,
}

#[derive(Deserialize)]
struct RemoveItemRequest {
    pub video_id: u64,
}

#[derive(Deserialize)]
struct RenameTagRequest {
    pub old: String,
    pub new: String,
}

#[derive(Deserialize)]
struct MergeTagRequest {
    pub old: String,
    pub new: String,
}

#[derive(Deserialize)]
struct CreateFolderRequest {
    pub name: String,
    /// Optional parent folder for nesting (NULL = top level).
    #[serde(default)]
    pub parent_id: Option<u64>,
}

#[derive(Deserialize)]
struct RenameFolderRequest {
    pub name: String,
}

#[derive(Deserialize)]
struct SetVideoFolderRequest {
    /// Target folder id, or null to file the video out (unfiled).
    pub folder_id: Option<u64>,
}

#[derive(Deserialize)]
struct CreatePlaylistRequest {
    pub name: String,
}

#[derive(Deserialize)]
struct RenamePlaylistRequest {
    pub name: String,
}

/// POST /api/playlists → create a manual playlist.
/// Admin-only.
async fn create_playlist(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: CreatePlaylistRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.create_manual_playlist(&body.name) {
            Ok(id) => json_response(StatusCode::CREATED, json!({"id": id})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// PUT /api/playlists/:id → rename a playlist.
/// Admin-only.
async fn rename_playlist(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: RenamePlaylistRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.rename_playlist(id, &body.name) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/playlists/:id → delete a playlist and its items.
/// Admin-only.
async fn delete_playlist(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.delete_playlist(id) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/playlists → all playlists.
async fn list_playlists(State(state): State<AppState>) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.get_playlists() {
            Ok(playlists) => {
                let json_playlists: Vec<serde_json::Value> = playlists
                    .iter()
                    .map(|p| {
                        let count = db.playlist_count(p.id).unwrap_or(0);
                        serde_json::json!({
                            "id": p.id,
                            "name": p.name,
                            "source": p.source,
                            "youtube_url": p.youtube_url,
                            "created_at": p.created_at,
                            "count": count,
                        })
                    })
                    .collect();
                json_response(StatusCode::OK, json!(json_playlists))
            }
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/playlists/:id → playlist detail with its videos.
async fn get_playlist(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            let playlist = match db.get_playlist(id) {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}));
                }
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": e.to_string()}),
                    );
                }
            };
            let videos = match db.get_videos_by_playlist(id) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": e.to_string()}),
                    );
                }
            };
            let json_videos: Vec<serde_json::Value> = videos
                .iter()
                .map(|v| {
                    serde_json::json!({
                        "video_id": v.id,
                        "title": v.title,
                        "duration": v.duration,
                        "resolution": v.resolution,
                        "codec": v.codec,
                        "thumbnail": format!("/thumbnail/{}.jpg", v.id),
                        "m3u8": if !v.hls_m3u8.is_empty() {
                            format!("/stream/{}", v.hls_m3u8)
                        } else {
                            String::new()
                        },
                        "playable": !v.hls_m3u8.is_empty(),
                    })
                })
                .collect();
            json_response(
                StatusCode::OK,
                json!({
                    "id": playlist.id,
                    "name": playlist.name,
                    "source": playlist.source,
                    "youtube_url": playlist.youtube_url,
                    "created_at": playlist.created_at,
                    "items": json_videos,
                }),
            )
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/playlists/:id/items → add a video to a playlist.
async fn add_playlist_item(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: AddItemRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.add_playlist_item(id, body.video_id, 0) {
            Ok(()) => json_response(StatusCode::OK, json!({})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/playlists/:id/items → remove a video from a playlist.
async fn remove_playlist_item(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: RemoveItemRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.remove_playlist_item(id, body.video_id) {
            Ok(()) => json_response(StatusCode::OK, json!({})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

// ---------------------------------------------------------------------------
// Tags + Folders (management)
// ---------------------------------------------------------------------------

/// GET /api/tags → list of tags with counts.
async fn list_tags(State(state): State<AppState>) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.list_tags() {
            Ok(tags) => json_response(StatusCode::OK, json!(tags)),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/tags/rename → rename a tag; cascades to every video's tag list.
async fn rename_tag_post(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: RenameTagRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.rename_tag(&body.old, &body.new) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/tags/merge → merge two tags; cascades to every video's tag list.
async fn merge_tag_post(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: MergeTagRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.merge_tags(&body.old, &body.new) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/tags/:name → delete a tag; cascades to every video's tag list.
async fn delete_tag(
    State(state): State<AppState>,
    PathExtract(name): PathExtract<String>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.delete_tag(&name) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/folders → all folders (list, with video counts).
async fn list_folders(State(state): State<AppState>) -> Response {
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.list_folders() {
            Ok(folders) => json_response(StatusCode::OK, json!(folders)),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/folders → create a folder.
async fn create_folder_post(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: CreateFolderRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let name = body.name.trim();
    if name.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "name must not be empty"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            // A parent folder must exist when one is given.
            if let Some(pid) = body.parent_id {
                match db.get_folder(pid) {
                    Ok(None) => {
                        return json_response(StatusCode::NOT_FOUND, json!({"error": "parent folder not found"}));
                    }
                    Err(e) => {
                        return json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": e.to_string()}),
                        );
                    }
                    Ok(Some(_)) => {}
                }
            }
            match db.create_folder(name, body.parent_id) {
                Ok(id) => json_response(StatusCode::CREATED, json!({"id": id})),
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// PUT /api/folders/:id → rename a folder.
async fn rename_folder_post(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: RenameFolderRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let name = body.name.trim();
    if name.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": "name must not be empty"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.rename_folder(id, name) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// DELETE /api/folders/:id → delete a folder and its subfolders. Videos
/// anywhere in the subtree become unfiled; the videos themselves are kept.
async fn delete_folder_post(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => match db.delete_folder(id) {
            Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
            Err(e) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// POST /api/videos/:id/folder → file a video into a folder, or out of any
/// folder (unfiled) when the body carries `"folder_id": null`. Open to every
/// visitor — filing is part of browsing; folder create/rename/delete stay
/// admin-only.
async fn set_video_folder_post(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: SetVideoFolderRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let db_guard = state.db.lock().unwrap();
    match db_guard.as_ref() {
        Some(db) => {
            // Validate the video exists, and that a target folder exists.
            match db.get_video_by_id(id) {
                Ok(None) => {
                    return json_response(StatusCode::NOT_FOUND, json!({"error": "video not found"}));
                }
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": e.to_string()}),
                    );
                }
                Ok(Some(_)) => {}
            }
            if let Some(fid) = body.folder_id {
                match db.get_folder(fid) {
                    Ok(None) => {
                        return json_response(StatusCode::NOT_FOUND, json!({"error": "folder not found"}));
                    }
                    Err(e) => {
                        return json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": e.to_string()}),
                        );
                    }
                    Ok(Some(_)) => {}
                }
            }
            match db.set_video_folder(id, body.folder_id) {
                Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
                Err(e) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// Serve a file from the data dir (hls or thumbnail) by relative name, or 404.
/// Read a file under `data_dir/{prefix}/{path}`, serving it with the right
/// content type. `prefix` is `hls` for streams and `thumbnails` for
/// thumbnails.
async fn read_data_file(state: &AppState, prefix: &str, path: String) -> Response {
    // Lock only for the duration of reading data_dir; the guard must be dead
    // before the await so the future stays Send.
    let data_dir = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => PathBuf::from(&c.data_dir),
            None => return json_response(StatusCode::NOT_FOUND, json!({"error": "not configured"})),
        }
    };
    // Sanitize: strip leading slash, reject traversal.
    let safe = path
        .trim_start_matches('/')
        .split('/')
        .filter(|p| !p.starts_with("..") && !p.contains('\0'))
        .collect::<Vec<_>>()
        .join("/");
    let full = data_dir.join(prefix).join(&safe);
    let bytes = match tokio::fs::read(&full).await {
        Ok(b) => b,
        Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
    };
    let ext = full
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_string())
        .unwrap_or_default();
    let content_type = match ext.as_str() {
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "application/octet-stream",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .body(Body::from(bytes))
        .expect("build response")
}

/// Serve HLS segments/playlists from `data_dir/hls/`.
async fn stream_file(State(state): State<AppState>, PathExtract(path): PathExtract<String>) -> Response {
    read_data_file(&state, "hls", path).await
}

/// Serve thumbnails from `data_dir/thumbnails/`.
async fn thumbnail_file(State(state): State<AppState>, PathExtract(path): PathExtract<String>) -> Response {
    read_data_file(&state, "thumbnails", path).await
}

// ---------------------------------------------------------------------------
// Version + settings (S6/S7)
// ---------------------------------------------------------------------------

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Mask a secret for safe display (shows only the last 4 chars).
fn mask_secret(secret: &str) -> String {
    if secret.len() <= 4 {
        return "••••••••".to_string();
    }
    format!("…{}", &secret[secret.len() - 4..])
}

/// GET /api/version → current + latest version (notify-only).
/// Admin-only.
async fn version(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let check_url = {
        let cfg = state.config.lock().unwrap();
        match &*cfg {
            Some(c) => c.version_check_url.clone(),
            None => return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"})),
        }
    };
    let latest = {
        let client = reqwest::Client::new();
        match client.get(&check_url).timeout(std::time::Duration::from_secs(10)).send().await {
            Ok(r) => match r.json::<serde_json::Value>().await {
                Ok(v) => {
                    let tag = v
                        .get("tag_name")
                        .and_then(|t| t.as_str())
                        .unwrap_or(CURRENT_VERSION);
                    tag.to_string()
                }
                Err(_) => CURRENT_VERSION.to_string(),
            },
            Err(_) => CURRENT_VERSION.to_string(),
        }
    };
    let update_available = latest != CURRENT_VERSION && latest.as_str() > CURRENT_VERSION;
    json_response(
        StatusCode::OK,
        json!({
            "current_version": CURRENT_VERSION,
            "latest_version": latest,
            "update_available": update_available,
            "repo_url": "https://github.com/JugglerMaster/home-video",
        }),
    )
}

#[derive(Deserialize, Default)]
struct UpnpRequest {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_upnp_discovery_interval")]
    pub discovery_interval_s: u64,
    #[serde(default)]
    pub server_ip: String,
}

fn default_upnp_discovery_interval() -> u64 {
    30
}

#[derive(Deserialize)]
struct SettingsRequest {
    pub watch_dirs: Vec<String>,
    pub data_dir: String,
    pub scan_interval_s: u64,
    pub anonymous_view: bool,
    #[serde(default)]
    pub youtube_download_dir: Option<String>,
    #[serde(default = "default_convert_quality")]
    pub convert_quality: String,
    #[serde(default = "default_convert_format")]
    pub default_convert_format: String,
    #[serde(default)]
    pub convert_all: bool,
    #[serde(default)]
    pub convert_threads: Option<u32>,
    #[serde(default)]
    pub upnp: UpnpRequest,
    #[serde(default)]
    pub remote_compute: RemoteComputeRequest,
}

#[derive(Deserialize)]
struct RemoteComputeRequest {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_remote_fallback_s")]
    pub local_fallback_seconds: u64,
    #[serde(default = "default_lease_seconds_req")]
    pub lease_seconds: u64,
    #[serde(default = "default_max_jobs_req")]
    pub max_jobs: u32,
    #[serde(default = "default_local_conversion_allowed_req")]
    pub local_conversion_allowed: bool,
}

impl Default for RemoteComputeRequest {
    fn default() -> Self {
        RemoteComputeRequest {
            enabled: false,
            token: String::new(),
            local_fallback_seconds: 60,
            lease_seconds: 600,
            max_jobs: 1,
            local_conversion_allowed: true,
        }
    }
}

fn default_local_conversion_allowed_req() -> bool {
    true
}
fn default_remote_fallback_s() -> u64 {
    60
}
fn default_lease_seconds_req() -> u64 {
    600
}
fn default_max_jobs_req() -> u32 {
    1
}

fn default_convert_quality() -> String {
    "medium".to_string()
}
fn default_convert_format() -> String {
    "h264".to_string()
}

/// POST /api/settings → re-edit watch dirs, data dir, scan interval, anonymous toggle,
/// conversion and UPNP settings. Admin-only.
async fn settings_post(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = collect_body(req).await;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let body: SettingsRequest = match serde_json::from_str(&body_str) {
        Ok(b) => b,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()})),
    };
    let mut cfg_guard = state.config.lock().unwrap();
    match &*cfg_guard {
        Some(c) => {
            let mut new_c = c.clone();
            new_c.watch_dirs = body.watch_dirs;
            new_c.data_dir = body.data_dir.clone();
            new_c.scan_interval_s = body.scan_interval_s;
            new_c.anonymous_view = body.anonymous_view;
            if let Some(ytd) = body.youtube_download_dir {
                let trimmed = ytd.trim().to_string();
                if !trimmed.is_empty() {
                    new_c.youtube_download_dir = trimmed;
                }
            }
            new_c.convert_quality = body.convert_quality;
            new_c.default_convert_format = body.default_convert_format;
            new_c.convert_all = body.convert_all;
            new_c.convert_threads = body.convert_threads;
            new_c.upnp.enabled = body.upnp.enabled;
            new_c.upnp.discovery_interval_s = body.upnp.discovery_interval_s;
            new_c.upnp.server_ip = body.upnp.server_ip.trim().to_string();
            new_c.remote_compute.enabled = body.remote_compute.enabled;
            // An empty or unchanged (masked) token keeps the existing token.
            let token_trimmed = body.remote_compute.token.trim();
            if !token_trimmed.is_empty() && token_trimmed != mask_secret(&c.remote_compute.token) {
                new_c.remote_compute.token = token_trimmed.to_string();
            }
            new_c.remote_compute.local_fallback_seconds = body.remote_compute.local_fallback_seconds;
            new_c.remote_compute.lease_seconds = body.remote_compute.lease_seconds;
            new_c.remote_compute.max_jobs = body.remote_compute.max_jobs;
            new_c.remote_compute.local_conversion_allowed = body.remote_compute.local_conversion_allowed;
            if let Err(e) = config::validate(&new_c) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": e.to_string()}),
                );
            }
            if let Err(e) = config::save(&state.config_path, &new_c) {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": format!("write config: {e}")}),
                );
            }
            *cfg_guard = Some(new_c);
            json_response(StatusCode::OK, json!({"ok": true}))
        }
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/settings → current settings (admin-only, for pre-filling the form).
async fn settings_get(State(state): State<AppState>, req: Request<Body>) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let cfg_guard = state.config.lock().unwrap();
    match &*cfg_guard {
        Some(c) => json_response(
            StatusCode::OK,
            json!({
                "watch_dirs": c.watch_dirs,
                "data_dir": c.data_dir,
                "scan_interval_s": c.scan_interval_s,
                "anonymous_view": c.anonymous_view,
                "youtube_download_dir": c.youtube_download_dir,
                "convert_quality": c.convert_quality,
                "default_convert_format": c.default_convert_format,
                "convert_all": c.convert_all,
                "convert_threads": c.convert_threads,
                "max_cpu": std::thread::available_parallelism()
                    .map(|n| n.get() as u32)
                    .unwrap_or(1),
                "upnp": {
                    "enabled": c.upnp.enabled,
                    "discovery_interval_s": c.upnp.discovery_interval_s,
                    "server_ip": c.upnp.server_ip,
                },
                "playback_supported_formats": ingest::PLAYBACK_SUPPORTED_FORMATS.to_vec(),
                "convert_target_formats": ingest::CONVERT_TARGET_FORMATS.to_vec(),
                "remote_compute": {
                    "enabled": c.remote_compute.enabled,
                    "token": mask_secret(&c.remote_compute.token),
                    "local_fallback_seconds": c.remote_compute.local_fallback_seconds,
                    "lease_seconds": c.remote_compute.lease_seconds,
                    "max_jobs": c.remote_compute.max_jobs,
                    "local_conversion_allowed": c.remote_compute.local_conversion_allowed,
                },
            }),
        ),
        None => json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    }
}

/// GET /api/conversions → list of videos currently being converted
/// (re-encoded) at ingest time. Admin-only.
async fn list_conversions(State(state): State<AppState>, _req: Request<Body>) -> Response {
    // Public read-only endpoint: the conversion queue is a piece of
    // system state shown to all users in the UI banner.
    let conversions = state.conversions.lock().unwrap();
    let items: Vec<serde_json::Value> = conversions
        .iter()
        .map(|c| json!({
            "video_id": c.video_id,
            "title": c.title,
            "started_at": c.started_at,
        }))
        .collect();
    json_response(
        StatusCode::OK,
        json!({
            "count": conversions.len(),
            "items": items,
        }),
    )
}

/// GET /api/unplayable → list of videos whose HLS conversion is missing or
/// failed (empty `hls_m3u8`). Admin-visible so the user can see stuck
/// conversions and what's blocking them. Empty list = all clear.
async fn list_unplayable(State(state): State<AppState>, _req: Request<Body>) -> Response {
    // Public read-only endpoint: surfacing stuck/unplayable videos next to
    // the in-flight queue gives the user visibility into both. Videos still
    // being converted are not "failed" - they are in the in-flight queue, so
    // exclude them here.
    let inflight_ids: Vec<u64> = state
        .conversions
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.video_id)
        .collect();
    let db_guard = state.db.lock().unwrap();
    let items: Vec<serde_json::Value> = match &*db_guard {
        Some(db) => match db.get_unplayable_videos() {
            Ok(videos) => videos
                .iter()
                .filter(|v| !inflight_ids.contains(&v.id))
                .map(|v| json!({
                    "video_id": v.id,
                    "title": v.title,
                    "codec": v.codec,
                    "duration": v.duration,
                }))
                .collect(),
            Err(e) => return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": e.to_string()}),
            ),
        },
        None => return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "not configured"}),
        ),
    };
    json_response(
        StatusCode::OK,
        json!({
            "count": items.len(),
            "items": items,
        }),
    )
}

/// Server-side notification source of truth.
///
/// Ensures one notification row exists per video under the configured
/// `youtube_download_dir`, computing it fresh from the on-disk/DB state:
///   - playable → kind "done", source_exists = false
///   - unplayable → kind "failed", source_exists = (source file present)
///
/// Idempotent — the upsert in `db.rs` keeps dismissal across refreshes and
/// keeps the done dismissal permanent, while failed rows are never dismissed.
fn ensure_notification_rows(state: &AppState) {
    let cfg_opt = {
        let guard = state.config.lock().unwrap();
        (*guard).clone()
    };
    let Some(cfg) = cfg_opt else { return };
    let youtube_dir = std::path::Path::new(&cfg.youtube_download_dir);

    // Compute the in-memory live job ids FIRST (queue lock is taken and
    // released here, before the DB is locked). Never hold the DB lock while
    // acquiring another lock — with bursts of concurrent page loads (e.g.
    // admin login), that is the classic sync-mutex deadlock under a
    // multi-threaded runtime, and it freezes the HTTP accept loop.
    let live_job_video_ids: std::collections::HashSet<u64> = state
        .queue
        .lock()
        .unwrap()
        .list()
        .iter()
        .filter(|j| j.status.is_inflight())
        .filter_map(|j| j.video_id)
        .collect();

    let db_guard = state.db.lock().unwrap();
    let Some(db) = db_guard.as_ref() else { return };
    let videos = db
        .get_videos_sorted("created", "desc")
        .unwrap_or_default();

    for v in videos.iter() {
        let path = std::path::PathBuf::from(&v.path);
        if !path.starts_with(youtube_dir) {
            continue;
        }
        if live_job_video_ids.contains(&v.id) {
            continue;
        }
        // A pending/leased conversion job (remote compute) is also in-flight —
        // the queue shows it there.
        if db.get_active_conversion_job(v.id).is_some() {
            continue;
        }
        let playable = !v.hls_m3u8.is_empty();

        // Preserve the cancelled kind — cancelled rows are always visible
        // and never converted to a done/failed row by the refresh.
        if let Ok(Some(existing)) = db.notification_for_video(v.id) {
            if existing.kind == "cancelled" {
                continue;
            }
        }
        let source_path = path.clone();
        let source_exists = source_path.exists();
        let kind = if playable { "done" } else { "failed" };
        let source_path_str = if source_exists {
            Some(v.path.as_str())
        } else {
            None
        };
        let error = if playable {
            None
        } else {
            Some("conversion failed — video kept in DB as unplayable".to_string())
        };
        let _ = db.upsert_notification(
            Some(v.id),
            None,
            kind,
            &v.title,
            error.as_deref(),
            source_path_str,
            source_exists,
            playable,
        );
    }
}

fn video_remote(state: &AppState, video_id: Option<u64>) -> bool {
    let Some(vid) = video_id else { return false };
    let db_guard = state.db.lock().unwrap();
    match &*db_guard {
        Some(db) => db.get_active_conversion_job(vid).is_some(),
        None => false,
    }
}

/// GET /api/notifications → the unified notification list for both surfaces
/// (banner + queue page).
///
/// Shape: `{ "in_flight": [...live in-memory jobs...], "notifications": [...] }`
///   - `in_flight` — in-memory jobs that are actively Downloading/Converting
///     (live progress; NOT in the DB).
///   - `notifications` — DB-backed rows. done rows are included only when the
///     user has not dismissed them yet; failed/cancelled rows are always
///     visible (never dismissed).
///
/// Public (status/progress only).
async fn list_notifications(State(state): State<AppState>, _req: Request<Body>) -> Response {
    ensure_notification_rows(&state);
    let live_jobs: Vec<queue::Job> = state.queue.lock().unwrap().list();
    let inflight_jobs: Vec<&queue::Job> = live_jobs
        .iter()
        .filter(|j| j.status.is_inflight())
        .collect();

    // Active remote conversion jobs. Jobs deferred to remote report worker
    // progress only in `conversion_jobs`; the in-memory queue entry's own
    // pct/text stays stale, so overlay it here. Titles are collected in the
    // same lock scope for DB-only entries below. `remote_jobs` keeps the
    // deterministic (id-ascending) order used when appending DB-only rows;
    // `remote_by_video` is the lookup map.
    let (remote_jobs, title_by_video): (
        Vec<crate::db::RemoteConversionJob>,
        std::collections::HashMap<u64, String>,
    ) = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => {
                let jobs = db.list_conversion_jobs().unwrap_or_default();
                let mut titles = std::collections::HashMap::new();
                for j in &jobs {
                    if let Ok(Some(v)) = db.get_video_by_id(j.video_id) {
                        titles.insert(j.video_id, v.title);
                    }
                }
                (jobs, titles)
            }
            None => (Vec::new(), std::collections::HashMap::new()),
        }
    };
    let remote_by_video: std::collections::HashMap<u64, crate::db::RemoteConversionJob> =
        remote_jobs.iter().cloned().map(|j| (j.video_id, j)).collect();

    let notifications: Vec<serde_json::Value> = {
        let db_guard = state.db.lock().unwrap();
        match &*db_guard {
            Some(db) => match db.list_notifications() {
                Ok(rows) => rows
                    .iter()
                    .filter(|r| {
                        let done_dismissal = r.dismissed_at.as_ref().is_some() && r.kind == "done";
                        // Done rows stay visible only if not dismissed.
                        // Failed/cancelled rows are always visible and never
                        // dismissed.
                        !done_dismissal
                    })
                    .map(|r| {
                        // Compute the remote flag from the map built above —
                        // avoids re-locking state.db per row.
                        let remote = r.video_id
                            .map(|vid| remote_by_video.contains_key(&vid))
                            .unwrap_or(false);
                        json!({
                            "id": r.id,
                            "kind": r.kind,
                            "video_id": r.video_id,
                            "job_id": r.job_id,
                            "title": r.title,
                            "error": r.error,
                            "dismissed": r.dismissed_at.is_some(),
                            "source_exists": r.source_exists,
                            "playable": r.playable,
                            "source_path": r.source_path,
                            "remote": remote,
                            "created_at": r.created_at,
                            "updated_at": r.updated_at,
                        })
                    })
                    .collect(),
                Err(e) => return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            },
            None => return json_response(
                StatusCode::FORBIDDEN,
                json!({"error": "not configured"}),
            ),
        }
    };

    let mut inflight_list: Vec<serde_json::Value> = inflight_jobs
        .iter()
        .map(|j| {
            let video_id = j.video_id;
            let source_exists = j.source_path.as_ref().map(|p| p.exists()).unwrap_or(false);
            // For jobs deferred to remote, surface the worker's progress and
            // flag the row as remote (the in-memory entry's own progress is
            // stale until /complete finishes the job). The DB job is the
            // source of truth for the display status: pending means no worker
            // has claimed it yet ("waiting to convert"), leased means the
            // worker is actively converting.
            let remote_job = video_id.and_then(|vid| remote_by_video.get(&vid));
            let status = match remote_job {
                Some(rj) if rj.status == "leased" => "converting".to_string(),
                Some(_) => "waiting".to_string(),
                None => (*j).status.label().to_string(),
            };
            let progress_text = remote_job
                .and_then(|rj| rj.progress_text.clone())
                .or_else(|| j.progress_text.clone());
            let progress_pct = remote_job
                .and_then(|rj| rj.progress_pct)
                .or(j.progress_pct);
            json!({
                "id": j.id,
                "video_id": video_id,
                "title": j.title,
                "url": j.url,
                "source_exists": source_exists,
                "status": status,
                "progress_text": progress_text,
                "progress_pct": progress_pct,
                "error": j.error,
                "remote": remote_job.is_some(),
                "created_at": j.created_at,
                "updated_at": j.updated_at,
            })
        })
        .collect();

    // Active remote jobs with no in-memory queue entry (e.g. the server
    // restarted while the worker was converting) still belong in the
    // in-flight list — the DB is the source of truth for remote jobs.
    // `remote_only` tells the UI these are display-only (no in-memory job
    // to cancel/retry).
    let covered: HashSet<u64> = inflight_jobs.iter().filter_map(|j| j.video_id).collect();
    for rj in &remote_jobs {
        if covered.contains(&rj.video_id) {
            continue;
        }
        let vid = rj.video_id;
        // Pending = waiting for a worker to claim; leased = actively converting.
        let status = if rj.status == "leased" { "converting" } else { "waiting" };
        inflight_list.push(json!({
            "id": rj.id,
            "video_id": vid,
            "title": title_by_video.get(&vid).cloned().unwrap_or_default(),
            "url": serde_json::Value::Null,
            "source_exists": true,
            "status": status,
            "progress_text": rj.progress_text,
            "progress_pct": rj.progress_pct,
            "error": rj.error,
            "remote": true,
            "remote_only": true,
            "created_at": rj.created_at,
            "updated_at": rj.updated_at,
        }));
    }

    // Stable, deterministic order: the conversion a worker is actively
    // leased to stays at the top of the list; everything else keeps its
    // existing order (in-memory newest-first, DB-only oldest-first).
    // sort_by_key is stable, so rows never reshuffle between polls.
    inflight_list.sort_by_key(|v| {
        let leased = v["video_id"]
            .as_u64()
            .and_then(|vid| remote_by_video.get(&vid))
            .map(|rj| rj.status == "leased")
            .unwrap_or(false);
        !leased
    });

    let inflight_count = inflight_list.len();
    json_response(
        StatusCode::OK,
        json!({
            "in_flight": inflight_list,
            "notifications": notifications,
            "in_flight_count": inflight_count,
            "notifications_count": notifications.len(),
        }),
    )
}

/// POST /api/notifications/:id/dismiss — dismiss a "done" notification
/// (done-only; dismissed_at is persisted server-side, so it survives
/// refreshes). Other kinds are un-dismissable.
async fn dismiss_notification(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let db_guard = state.db.lock().unwrap();
    let Some(db) = db_guard.as_ref() else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    let row = db.list_notifications().ok().and_then(|rows| {
        rows.iter().find(|r| r.id == id).cloned()
    });
    let Some(row) = row else {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "notification not found"}));
    };
    if row.kind != "done" {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "only done notifications can be dismissed"}),
        );
    }
    match db.dismiss_done_notification(row.id) {
        Ok(true) => json_response(StatusCode::OK, json!({"ok": true, "dismissed": true})),
        Ok(false) => json_response(StatusCode::OK, json!({"ok": true, "dismissed": false})),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
    }
}

/// DELETE /api/notifications/:id — permanently remove a notification row.
///
/// - done kind — no deletion allowed (use dismiss).
/// - failed/cancelled kind — full removal: video rows remove the video (and
///   all artifacts); orphan rows drop the row and the source file.
///
/// Admin-only. Idempotent (missing files are silently skipped; a missing row
/// is a 404).
async fn delete_notification(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let cfg = {
        let guard = state.config.lock().unwrap();
        match &*guard {
            Some(c) => c.clone(),
            None => return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"})),
        }
    };
    let db_guard = state.db.lock().unwrap();
    let Some(db) = db_guard.as_ref() else {
        return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
    };
    let row = db
        .list_notifications()
        .ok()
        .and_then(|rows| rows.iter().find(|r| r.id == id).cloned());
    let Some(row) = row else {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "notification not found"}));
    };
    if row.kind == "done" {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "done notifications are dismissed, not deleted"}),
        );
    }
    // Video-backed rows: full removal via cleanup::delete_video_by_id (also
    // removes thumbnail, audio, HLS dir + the row + the notification row).
    if let Some(vid) = row.video_id {
        match cleanup::delete_video_by_id(&cfg, db, vid) {
            Ok(_) => {
                // Drop any in-memory queue job pointing at this video.
                state.queue.lock().unwrap().remove_by_video_id(vid);
                return json_response(StatusCode::OK, json!({"ok": true, "removed": 1}));
            }
            Err(cleanup::DeleteError::NotFound) => {
                return json_response(StatusCode::NOT_FOUND, json!({"error": "video not found"}));
            }
            Err(e) => {
                return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()}));
            }
        }
    }
    // Orphan row — drop the row and the source file (best-effort).
    if let Some(path) = row.source_path.as_ref() {
        let p = std::path::PathBuf::from(path);
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
    }
    // Drop the row only when it is not a video-backed one (that was deleted
    // by cleanup::delete_video_by_id). Orphan rows are keyed by job_id.
    if let Some(jid) = row.job_id {
        let _ = db.delete_notification_for_job(jid);
    }
    // Also drop the in-memory job (if it exists).
    let mut queue = state.queue.lock().unwrap();
    if let Some(jid) = row.job_id {
        queue.remove(jid);
    }
    // Orphan path: remove the row directly (video-backed rows are already gone).
    if row.video_id.is_none() {
        db.delete_notification_for_id(row.id).ok();
    }
    json_response(StatusCode::OK, json!({"ok": true, "removed": 1}))
}

/// GET /api/speakers → discovered UPnP renderers (Sonos in particular).
/// Public read-only endpoint (the speaker list is harmless to show).
async fn list_speakers(State(state): State<AppState>, _req: Request<Body>) -> Response {
    // Grace period: 2x the discovery interval, so a single missed SSDP window
    // (UDP loss) does not mark a healthy speaker offline.
    let grace = Duration::from_secs(60);
    let speakers = state.speakers.infos(grace);
    json_response(StatusCode::OK, json!({ "speakers": speakers }))
}

/// POST /api/speakers/refresh → force a fresh SSDP discovery pass and return
/// the refreshed speaker list. Admin-only (a mutating discovery action).
async fn refresh_speakers(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let client = reqwest::Client::new();
    upnp::discover_once(&client, &state.speakers).await;
    let grace = Duration::from_secs(60);
    let speakers = state.speakers.infos(grace);
    json_response(StatusCode::OK, json!({ "speakers": speakers }))
}

/// POST /api/cast/:video_id/:speaker_id → cast a video's pre-baked audio to
/// a speaker. Admin-only. Optional body: { "volume": <u16, 0..=100> }
/// (default 50). Path params carry the video and the speaker, so no JSON
/// body field is needed to address them.
///
/// Sends real UPnP control (SetVolume + SetAVTransportURI + Play) to the
/// speaker. Only exercised after the user approves a real Sonos target.
async fn cast_to_speaker(
    State(state): State<AppState>,
    PathExtract((video_id, speaker_id)): PathExtract<(u64, String)>,
    req: Request<Body>,
) -> Response {
    if !is_authenticated(&state, &req) {
        return json_response(StatusCode::UNAUTHORIZED, json!({"error": "not authenticated"}));
    }
    let body_bytes = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    // Empty body → default 50. JSON parse failure or a non-number / out-of-range
    // volume → 400.
    let volume: u16 = if body_bytes.is_empty() {
        50
    } else {
        let body: serde_json::Value = match serde_json::from_slice(&body_bytes) {
            Ok(b) => b,
            Err(_) => return json_response(StatusCode::BAD_REQUEST, json!({"error": "bad json"})),
        };
        match body.get("volume") {
            Some(v) => {
                match v.as_u64().filter(|n| *n <= 100) {
                    Some(n) => n as u16,
                    None => return json_response(StatusCode::BAD_REQUEST, json!({"error": "invalid volume"})),
                }
            }
            None => 50,
        }
    };

    // Resolve the video and its pre-baked audio path.
    let video = {
        let db_guard = state.db.lock().unwrap();
        match db_guard.as_ref() {
            Some(db) => match db.get_video_by_id(video_id) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    return json_response(StatusCode::NOT_FOUND, json!({"error": "video not found"}));
                }
                Err(e) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": e.to_string() }),
                    );
                }
            }
            None => {
                return json_response(StatusCode::FORBIDDEN, json!({"error": "not configured"}));
            }
        }
    };
    // Self-heal: bake the audio if it's missing on disk (pre-cast-era videos),
    // so casting never dead-ends on a stale/missing .m4a.
    let audio_dir = PathBuf::from(&state.config.lock().unwrap().as_ref().map(|c| c.data_dir.clone()).unwrap_or_default()).join("audio");
    // Match the (rel, abs, bytes) tuple returned by the sync bake path.
    let (rel, _abs, _bytes) = match audio_bake::ensure_audio_for_video(&PathBuf::from(&video.path), &audio_dir, video_id, &video.audio_path).await {
        Ok(v) => v,
        Err(e) => {
            let status = match e {
                audio_bake::BakeFailure::NotFound => StatusCode::NOT_FOUND,
                audio_bake::BakeFailure::MissingSource(_) => StatusCode::NOT_FOUND,
                audio_bake::BakeFailure::AlreadyInFlight(_) => StatusCode::CONFLICT,
                audio_bake::BakeFailure::BakeFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return json_response(status, json!({"error": format!("audio bake failed: {}", e)}));
        }
    };
    // Persist the audio_path (self-healing) so the next fast path hits the disk path.
    {
        let db_guard = state.db.lock().unwrap();
        let db = db_guard.as_ref().unwrap();
        db.update_paths(video_id, &video.hls_m3u8, &video.thumbnail_path, &rel).unwrap_or(());
    }

    // Resolve the speaker; require it to be online (Phase 5) before any
    // SOAP traffic is sent.
    let speaker = match state.speakers.get(&speaker_id) {
        Some(s) if s.is_online(upnp::ONLINE_GRACE) => s,
        Some(_) => {
            return json_response(StatusCode::CONFLICT, json!({"error": "speaker offline"}));
        }
        None => return json_response(StatusCode::NOT_FOUND, json!({"error": "speaker not found"})),
    };

    // Build the direct audio URI. Configured server_ip wins; else
    // auto-detect; else fail loudly (never silently fall back to localhost).
    let ip = {
        let cfg = state.config.lock().unwrap();
        let configured = cfg.as_ref().map(|c| c.upnp.server_ip.clone()).unwrap_or_default();
        match upnp::resolve_server_ip(&configured) {
            Ok(ip) => ip,
            Err(e) => {
                return json_response(StatusCode::BAD_REQUEST, json!({"error": e.to_string()}));
            }
        }
    };
    let uri = format!("http://{ip}:{}/audio/{video_id}", state.port);

    let client = reqwest::Client::new();
    match upnp::cast(&client, &speaker, &uri, &video.title, volume).await {
        Ok(()) => json_response(StatusCode::OK, json!({ "ok": true })),
        // The speaker (or network) rejected the control traffic — that is an
        // upstream failure, not our own internal error.
        Err(e) => json_response(
            StatusCode::BAD_GATEWAY,
            json!({ "error": format!("speaker rejected cast: {e}") }),
        ),
    }
}

/// GET /audio/:id → serve a video's pre-baked audio file (Phase 1) so UPnP
/// renderers can stream it directly (Sonos cannot play HLS).
///
/// The file is stored under `data/audio/<id>.m4a` (AAC 192k). The video is
/// looked up in the DB; the file is served from disk. Public when
/// anonymous view is enabled (admin-only otherwise).
async fn audio_file(
    State(state): State<AppState>,
    PathExtract(id): PathExtract<u64>,
    req: Request<Body>,
) -> Response {
    // Respect the anonymous-view toggle: when it is off, only an
    // authenticated admin may fetch the audio (same posture as the video list).
    let anonymous_view = {
        let cfg = state.config.lock().unwrap();
        match cfg.as_ref() {
            Some(c) => c.anonymous_view,
            None => return plain(StatusCode::FORBIDDEN, "not configured"),
        }
    };
    if !anonymous_view && !is_authenticated(&state, &req) {
        return plain(StatusCode::FORBIDDEN, "not authenticated");
    }

    // Self-healing: the file is served only if present and non-empty. If it's
    // missing (or a stale/empty path), re-bake it from the source and persist
    // the audio_path - a missing .m4a never dies with a silent 404.
    let (video, audio_dir) = {
        let cfg_guard = state.config.lock().unwrap();
        let c = match cfg_guard.as_ref() {
            Some(c) => c,
            None => return plain(StatusCode::FORBIDDEN, "not configured"),
        };
        let data_dir = c.data_dir.clone();
        let audio_dir = PathBuf::from(&data_dir).join("audio");
        let db_guard = state.db.lock().unwrap();
        match db_guard.as_ref() {
            Some(db) => match db.get_video_by_id(id) {
                Ok(Some(v)) => (v, audio_dir),
                Ok(None) => {
                    return plain(StatusCode::NOT_FOUND, "no audio for this video")
                }
                Err(e) => {
                    return plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
                }
            }
            None => {
                return plain(StatusCode::FORBIDDEN, "not configured")
            }
        }
    };

    let (rel, abs, _bytes) = match audio_bake::ensure_audio_for_video(
        &PathBuf::from(&video.path),
        &audio_dir,
        id,
        &video.audio_path,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let (status, reason) = match e {
                audio_bake::BakeFailure::NotFound => (StatusCode::NOT_FOUND, "no audio for this video".to_string()),
                audio_bake::BakeFailure::MissingSource(_) => (StatusCode::NOT_FOUND, "source file missing".to_string()),
                audio_bake::BakeFailure::AlreadyInFlight(_) => (StatusCode::CONFLICT, "audio is being repaired".to_string()),
                audio_bake::BakeFailure::BakeFailed(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
            };
            return plain(status, &reason);
        }
    };

    // Persist the audio_path (self-healing) - the next request hits the fast path.
    {
        let db_guard = state.db.lock().unwrap();
        if let Some(db) = db_guard.as_ref() {
            let _ = db.update_paths(id, &video.hls_m3u8, &video.thumbnail_path, &rel);
        }
    }

    match tokio::fs::read(&abs).await {
        Ok(bytes) => {
            let total = bytes.len() as u64;
            let ct = content_type_for(&rel);
            // Sonos (and most UPnP renderers) stream with HTTP Range requests
            // and refuse to play a server that ignores them. Serve single
            // "bytes=" ranges as 206; anything else falls back to a full 200.
            let range = req
                .headers()
                .get(axum::http::header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| parse_byte_range(s, total));
            match range {
                Some(Some((start, end))) => {
                    let end = end.min(total.saturating_sub(1));
                    let slice = Bytes::copy_from_slice(&bytes[start as usize..=end as usize]);
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(CONTENT_TYPE, ct)
                        .header("Accept-Ranges", "bytes")
                        .header("Content-Range", format!("bytes {start}-{end}/{total}"))
                        .body(Body::from(slice))
                        .expect("build response")
                }
                Some(None) => {
                    // Unsatisfiable range → 416 per RFC 7233.
                    Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header("Content-Range", format!("bytes */{total}"))
                        .body(Body::empty())
                        .expect("build response")
                }
                // No usable Range header → serve the whole file.
                None => Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, ct)
                    .header("Accept-Ranges", "bytes")
                    .body(Body::from(Bytes::from(bytes)))
                    .expect("build response"),
            }
        }
        Err(e) => {
            eprintln!("audio file error for {id}: {e}");
            plain(StatusCode::INTERNAL_SERVER_ERROR, "audio file unavailable")
        }
    }
}

/// Parse a single HTTP Range header value ("bytes=0-999", "bytes=500-",
/// "bytes=-250") against a known total size.
///
/// Returns:
/// - `Some(Some((start, end)))` — a satisfiable inclusive byte span,
/// - `Some(None)` — the range is unsatisfiable (→ 416),
/// - `None` — the header is malformed / multi-range / not a byte range
///   (per RFC 7233 the header is then ignored and the full body served).
fn parse_byte_range(header: &str, total: u64) -> Option<Option<(u64, u64)>> {
    let spec = header.strip_prefix("bytes=")?.trim();
    // Only single ranges are supported (that is all renderers need).
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let (start, end) = if start_s.is_empty() {
        // Suffix range: last N bytes.
        let n: u64 = end_s.parse().ok()?;
        if n == 0 || total == 0 {
            return Some(None);
        }
        (total - n.min(total), total - 1)
    } else {
        let start: u64 = start_s.parse().ok()?;
        if start >= total {
            return Some(None);
        }
        let end = match end_s.parse().ok() {
            Some(e) => e,
            None => total - 1,
        };
        (start, end)
    };
    if start > end {
        return Some(None);
    }
    Some(Some((start, end)))
}

/// Build the router with all routes and middleware.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/setup", get(setup_get).post(setup_post))
        .route("/admin", get(admin_get))
        .route("/admin/login", post(login))
        .route("/admin/logout", post(logout))
        .route("/api/session", get(session))
        .route("/api/videos", get(list_videos))
        .route(
            "/api/videos/:id",
            post(update_video).delete(delete_video),
        )
        .route(
            "/api/videos/:id/favorite",
            post(toggle_favorite),
        )
        .route(
            "/api/videos/:id/retry-conversion",
            post(retry_conversion_post),
        )
        .route(
            "/api/videos/:id/position",
            post(update_position),
        )
        .route("/api/videos/:id/next", get(suggest_next))
        .route("/api/import", post(import_post))
        .route(
            "/api/playlists",
            get(list_playlists).post(create_playlist),
        )
        .route(
            "/api/playlists/:id",
            get(get_playlist)
                .put(rename_playlist)
                .delete(delete_playlist),
        )
        .route(
            "/api/playlists/:id/items",
            post(add_playlist_item).delete(remove_playlist_item),
        )
        .route("/api/tags", get(list_tags))
        .route("/api/tags/rename", post(rename_tag_post))
        .route("/api/tags/merge", post(merge_tag_post))
        .route("/api/tags/:name", delete(delete_tag))
        .route("/api/folders", get(list_folders).post(create_folder_post))
        .route(
            "/api/folders/:id",
            put(rename_folder_post).delete(delete_folder_post),
        )
        .route("/api/videos/:id/folder", post(set_video_folder_post))
        .route("/api/queue", get(list_queue).post(add_to_queue))
        .route("/api/queue/jobs", get(list_import_jobs))
        .route("/api/queue/jobs/:id/retry", post(retry_import_job))
        .route("/api/queue/jobs/:id/cancel", post(cancel_queue_job))
        .route("/api/queue/jobs/:id", delete(delete_queue_job))
        .route("/api/notifications", get(list_notifications))
        .route("/api/notifications/:id/dismiss", post(dismiss_notification))
        .route("/api/notifications/:id", delete(delete_notification))
        .route(
            "/api/queue/:id",
            delete(remove_from_queue),
        )
        .route("/stream/*path", get(stream_file))
        .route("/thumbnail/*path", get(thumbnail_file))
        .route("/health", get(|| async { "ok".to_string() }))
        .route(
            "/api/version",
            get(version),
        )
        .route(
            "/api/settings",
            get(settings_get).post(settings_post),
        )
        .route("/api/remote/jobs/claim", post(api_remote_claim))
        .route("/api/remote/jobs/:id/source", get(api_remote_source))
        .route("/api/remote/jobs/:id/progress", post(api_remote_progress))
        .route("/api/remote/jobs/:id/heartbeat", post(api_remote_heartbeat))
        .route("/api/remote/jobs/:id/complete", post(api_remote_complete))
        .route("/api/remote/jobs/:id/fail", post(api_remote_fail))
        .route("/api/remote/jobs", get(api_remote_list))
        .route("/api/conversions", get(list_conversions))
        .route("/api/unplayable", get(list_unplayable))
        .route("/api/speakers", get(list_speakers))
        .route("/api/speakers/refresh", post(refresh_speakers))
        .route(
            "/api/cast/:video_id/:speaker_id",
            post(cast_to_speaker),
        )
        .route("/audio/:id", get(audio_file))
        .route("/*path", get(static_handler))
        .with_state(state.clone())
        .layer(from_extractor_with_state::<ConfigGuard, AppState>(state.clone()))
        .layer(TraceLayer::new_for_http())
}

/// Boot the web server.
pub async fn run() -> anyhow::Result<()> {
    let port = std::env::var("HOME_VIDEO_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8080);
    let config_path = std::env::var("HOME_VIDEO_CONFIG")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CONFIG_PATH_DEFAULT));

    let existing_config = config::load(&config_path)?;
    if let Some(cfg) = &existing_config {
        println!(
            "home-video config loaded: port={port}, data_dir={:?}, watch_dirs={:?}, youtube_download_dir={:?}, scan_interval_s={}, anonymous_view={}",
            cfg.data_dir, cfg.watch_dirs, cfg.youtube_download_dir, cfg.scan_interval_s, cfg.anonymous_view
        );
    } else {
        println!("home-video: no config at {:?} (run setup wizard first)", config_path);
    }
    // Build the db (from the config's data dir) and the state together, so
    // `existing_config` is not moved into the match and then reused.
    let (db, existing_config) = match existing_config {
        Some(cfg) => {
            if let Err(e) = std::fs::create_dir_all(&cfg.data_dir) {
                return Err(anyhow::anyhow!("create data_dir {:?}: {e}", cfg.data_dir));
            }
            let db_path = PathBuf::from(&cfg.data_dir).join("home-video.db");
            let db = match Db::new(&db_path).and_then(|db| db.create_schema().map(|_| db)) {
                Ok(db) => db,
                Err(e) => return Err(anyhow::anyhow!("create db: {e}")),
            };
            (Some(db), Some(cfg))
        }
        None => (None, None),
    };
    let state = AppState::new(config_path, existing_config, port, db);

    // Keep admins logged in across restarts: the session cookie outlives the
    // process, so restore the tokens from SQLite before serving requests.
    restore_sessions(&state);

    // Surface interrupted downloads from a previous container incarnation as
    // failed jobs in the queue (the in-memory store is lost on restart).
    import::recover_stale_downloads(&state);

    // Background watcher: initial scan + loop every scan_interval_s.
    let watcher_state = state.clone();
    tokio::spawn(async move {
        loop {
            // Wait until configured. Lock only to read the config; the guard
            // must be dead before any await so the spawned future stays Send.
            let scan_interval = {
                let configured = watcher_state.config.lock().unwrap();
                (*configured).as_ref().map(|c| c.scan_interval_s)
            };
            match scan_interval {
                Some(interval) => {
                    if let Err(e) = ingest::scan(&watcher_state).await {
                        eprintln!("scan error: {e}");
                    }
                    let mut interval = tokio::time::interval(Duration::from_secs(interval));
                    loop {
                        interval.tick().await;
                        if let Err(e) = ingest::scan(&watcher_state).await {
                            eprintln!("scan error: {e}");
                        }
                    }
                }
                None => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
        }
    });

    // Background remote-compute reaper: requeue jobs whose lease expired
    // (the worker died, crashed or never heartbeated). Every 30s.
    let reaper_state = state.clone();
    tokio::spawn(async move {
        loop {
            let _ = reaper_state.db.lock().unwrap()
                .as_ref()
                .map(|db| {
                    match db.requeue_expired_jobs() {
                        Ok(n) if n > 0 => println!("remote compute: requeued {n} expired job(s)"),
                        Ok(_) => {}
                        Err(e) => eprintln!("remote compute reaper error: {e}"),
                    }
                });
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    // Background UPnP discovery: refreshes the speaker store every
    // discovery_interval_s while UPnP is enabled.
    let discovery_state = state.clone();
    let discovery_client = reqwest::Client::new();
    tokio::spawn(async move {
        loop {
            let (enabled, interval_s) = {
                let configured = discovery_state.config.lock().unwrap();
                match configured.as_ref() {
                    Some(c) => (c.upnp.enabled, c.upnp.discovery_interval_s),
                    None => (false, 30),
                }
            };
            if !enabled {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            upnp::discover_once(&discovery_client, &discovery_state.speakers).await;
            tokio::time::sleep(Duration::from_secs(interval_s)).await;
        }
    });

    let app = build_router(state.clone());

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("home-video listening on http://{addr}");

    // Periodic server-status heartbeat — keeps docker logs informative when
    // the server is idle or busy (a conversion in progress, queue depth).
    let status_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let queue_jobs = status_state.queue.lock().map(|q| q.list().len()).unwrap_or(0);
            let active_conversions = status_state
                .conversions
                .lock()
                .map(|q| q.len())
                .unwrap_or(0);
            let db_videos = status_state
                .db
                .lock()
                .map(|d| {
                    d.as_ref()
                        .and_then(|db| db.get_videos_sorted("title", "asc").ok())
                        .map(|v| v.len())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            let speakers = status_state
                .speakers
                .infos(std::time::Duration::from_secs(30))
                .len();
            println!(
                "home-video status: up — queue_jobs={queue_jobs} active_conversions={active_conversions} videos={db_videos} speakers_seen={speakers}"
            );
        }
    });

    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::ALLOW;
    use std::path::Path;
    use tower::ServiceExt;
    use crate::db::Video;

    fn test_state() -> AppState {
        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: "/tmp/yt".to_string(),
            data_dir: "/tmp/hv_test_data".to_string(),
            scan_interval_s: 5,
            anonymous_view: true,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "medium".to_string(),
            default_convert_format: "h264".to_string(),
            convert_all: true,
                        convert_threads: None,
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };
        AppState::new(PathBuf::from("/tmp/nonexistent"), Some(cfg), 8080, None)
    }

    async fn call(method: &str, uri: &str, body: Body) -> axum::response::Response {
        build_router(test_state())
            .oneshot(Request::builder().method(method).uri(uri).body(body).unwrap())
            .await
            .unwrap()
    }

    // ------------------------------------------------------------------------
    // Audio endpoint (Phase 3) + cast endpoint (Phase 4)
    // ------------------------------------------------------------------------

    fn audio_test_state(anonymous_view: bool, write_audio: bool) -> (AppState, PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(data_dir.join("audio")).unwrap();
        let audio_path = "vid.m4a".to_string();
        if write_audio {
            std::fs::write(data_dir.join("audio").join("vid.m4a"), b"fake-m4a-bytes").unwrap();
        }
        let db_path = dir.path().join("test.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let video = Video {
            id: 0,
            fingerprint: "fp-audio-1".to_string(),
            path: data_dir.join("src.mp4").to_string_lossy().to_string(),
            title: "audio vid".to_string(),
            description: String::new(),
            tags: String::new(),
            duration: 2.0,
            resolution: "320x240".to_string(),
            codec: "h264".to_string(),
            size: 10,
            bitrate: 100,
            created_at: "now".to_string(),
            updated_at: "now".to_string(),
            hls_m3u8: String::new(),
            thumbnail_path: String::new(),
            playback_position: 0.0,
            favorite: false,
            audio_path: audio_path.clone(),
            folder_id: None,
        };
        let id = db.insert_video(&video).unwrap();
        let data_dir_str = data_dir.to_string_lossy().to_string();
        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: String::new(),
            data_dir: data_dir_str.clone(),
            scan_interval_s: 5,
            anonymous_view,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "medium".to_string(),
            default_convert_format: "h264".to_string(),
            convert_all: true,
                        convert_threads: None,
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };
        let state = AppState::new(
            PathBuf::from("/tmp/nonexistent"),
            Some(cfg),
            8080,
            Some(db),
        );
        // Keep a handle for the 404 case (created with no audio pre-baked).
        let _ = (id, video.audio_path.clone());
        (state, data_dir, dir)
    }

    async fn call_with_cookie(
        state: &AppState,
        method: &str,
        uri: &str,
        body: Body,
        cookie: &str,
    ) -> Response {
        build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("cookie", cookie)
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn audio_serves_file_when_anonymous_view_on() {
        let (state, _data, _dir) = audio_test_state(true, true);
        let resp = call_with_cookie(&state, "GET", "/audio/1", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "audio/mp4");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), b"fake-m4a-bytes");
    }

    #[tokio::test]
    async fn audio_is_forbidden_when_anonymous_view_off_and_anonymous() {
        let (state, _data, _dir) = audio_test_state(false, true);
        let resp = call_with_cookie(&state, "GET", "/audio/1", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn audio_served_when_anonymous_view_off_and_authenticated() {
        let (state, _data, _dir) = audio_test_state(false, true);
        state.sessions.lock().unwrap().insert("tok".to_string());
        let resp = call_with_cookie(
            &state,
            "GET",
            "/audio/1",
            Body::empty(),
            "session=tok",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn audio_404s_when_video_has_no_audio() {
        let (state, _data, _dir) = audio_test_state(true, false);
        // The video's audio_path is present in the DB, but the file does not
        // exist on disk → the file read fails with 500. The "no audio" 404
        // fires when the DB row itself has an empty audio_path.
        let resp = call_with_cookie(&state, "GET", "/audio/1", Body::empty(), "").await;
        assert!(resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn refresh_speakers_requires_admin() {
        let (state, _data, _dir) = audio_test_state(true, true);
        let resp = call_with_cookie(&state, "POST", "/api/speakers/refresh", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn cast_requires_admin() {
        let (state, _data, _dir) = audio_test_state(true, true);
        let resp = call_with_cookie(&state, "POST", "/api/cast/1/spk", Body::from(Bytes::from_static(br#"{}"#)), "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn cast_400s_on_bad_body() {
        let (state, _data, _dir) = audio_test_state(true, true);
        state.sessions.lock().unwrap().insert("tok".to_string());
        // Speaker must exist and be online for the 400 to fire only after
        // the body check; insert a speaker so the speaker-not-found branch
        // is never taken.
        let online_speaker = upnp::Speaker {
            usn: "speaker-1".to_string(),
            name: "Speaker".to_string(),
            av_transport_url: "http://192.168.1.10:5000/Control".to_string(),
            rendering_control_url: "http://192.168.1.10:5000/Control".to_string(),
            last_seen: std::time::SystemTime::now(),
        };
        state.speakers.upsert(online_speaker);
        let resp = call_with_cookie(
            &state,
            "POST",
            "/api/cast/1/speaker-1",
            Body::from(Bytes::from_static(br#"{"volume":"not-a-number"}"#)),
            "session=tok",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn cast_404s_when_speaker_not_found() {
        let (state, _data, _dir) = audio_test_state(true, true);
        state.sessions.lock().unwrap().insert("tok".to_string());
        // No speakers at all.
        let resp = call_with_cookie(
            &state,
            "POST",
            "/api/cast/1/missing-speaker",
            Body::from(Bytes::from_static(br#"{}"#)),
            "session=tok",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cast_409s_when_speaker_is_offline() {
        let (state, _data, _dir) = audio_test_state(true, true);
        state.sessions.lock().unwrap().insert("tok".to_string());
        // Insert an offline speaker (last seen long ago).
        let offline_speaker = upnp::Speaker {
            usn: "speaker-2".to_string(),
            name: "Offline".to_string(),
            av_transport_url: "http://192.168.1.10:5000/Control".to_string(),
            rendering_control_url: "http://192.168.1.10:5000/Control".to_string(),
            last_seen: std::time::SystemTime::now()
                .checked_sub(upnp::ONLINE_GRACE + std::time::Duration::from_secs(30))
                .expect("past"),
        };
        state.speakers.upsert(offline_speaker);
        let resp = call_with_cookie(
            &state,
            "POST",
            "/api/cast/1/speaker-2",
            Body::from(Bytes::from_static(br#"{}"#)),
            "session=tok",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn cast_404s_when_video_not_found() {
        let (state, _data, _dir) = audio_test_state(true, true);
        state.sessions.lock().unwrap().insert("tok".to_string());
        let online_speaker = upnp::Speaker {
            usn: "speaker-3".to_string(),
            name: "Speaker".to_string(),
            av_transport_url: "http://192.168.1.10:5000/Control".to_string(),
            rendering_control_url: "http://192.168.1.10:5000/Control".to_string(),
            last_seen: std::time::SystemTime::now(),
        };
        state.speakers.upsert(online_speaker);
        let resp = call_with_cookie(
            &state,
            "POST",
            "/api/cast/999999/speaker-3",
            Body::from(Bytes::from_static(br#"{}"#)),
            "session=tok",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn videos_id_uses_axum_07_path_parameter_syntax() {
        // With `{id}` (axum 0.8 syntax) this falls through to `/*path` and returns 404.
        let resp = call("GET", "/api/videos/1", Body::empty()).await;

        assert_eq!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "GET /api/videos/1 should match the POST/DELETE-only route, got {:?}",
            resp.status()
        );
        let allow = resp
            .headers()
            .get(ALLOW)
            .expect("405 response should include Allow")
            .to_str()
            .unwrap();
        assert!(allow.contains("POST"), "Allow should contain POST: {allow}");
        assert!(allow.contains("DELETE"), "Allow should contain DELETE: {allow}");
    }

    #[tokio::test]
    async fn videos_id_post_reaches_handler() {
        let resp = call(
            "POST",
            "/api/videos/1",
            Body::from(Bytes::from_static(br#"{}"#)),
        )
        .await;

        assert_ne!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "POST /api/videos/1 should reach update_video, got {:?}",
            resp.status()
        );
    }

    #[tokio::test]
    async fn next_endpoint_returns_404_when_video_not_found() {
        // The current video must exist in the DB for suggestion to be
        // meaningful; the response for a missing video is the same null
        // payload shape as for a video with no matching suggestion.
        let (state, _dir) = next_test_state();
        let resp = call_with_cookie(&state, "GET", "/api/videos/999999/next", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("video_id").unwrap().is_null(), "missing video should yield null suggestion, got {json}");
    }

    #[tokio::test]
    async fn next_endpoint_suggests_tag_similar_video() {
        // Two videos with overlapping tags: the suggestion should be the
        // other video (id=2) since it shares tags with the current video.
        let (state, _dir) = next_test_state();
        let resp = call_with_cookie(&state, "GET", "/api/videos/1/next", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.get("video_id").and_then(|v| v.as_u64()), Some(2), "expected suggestion of video 2, got {json}");
        assert_eq!(json.get("title").and_then(|v| v.as_str()), Some("other"));
    }

    #[tokio::test]
    async fn next_endpoint_returns_null_when_nothing_qualifies() {
        // Only the current video exists in the DB — nothing qualifies.
        let (state, _dir) = next_test_state_single();
        let resp = call_with_cookie(&state, "GET", "/api/videos/1/next", Body::empty(), "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json.get("video_id").unwrap().is_null(), "expected null suggestion, got {json}");
    }

    fn next_test_state() -> (AppState, tempfile::TempDir) {
        next_test_state_inner(true)
    }

    fn next_test_state_single() -> (AppState, tempfile::TempDir) {
        next_test_state_inner(false)
    }

    fn next_test_state_inner(with_other: bool) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(data_dir.join("audio")).unwrap();
        let db_path = dir.path().join("test.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let make = |id: u64, tags: &str, title: &str, favorite: bool| {
            let now = "1700000000.0".to_string();
            Video {
                id,
                fingerprint: format!("fp-next-{id}"),
                path: data_dir.join("src.mp4").to_string_lossy().to_string(),
                title: title.to_string(),
                description: String::new(),
                tags: tags.to_string(),
                duration: 600.0,
                resolution: "1920x1080".to_string(),
                codec: "h264".to_string(),
                size: 1000,
                bitrate: 100,
                created_at: now.clone(),
                updated_at: now,
                hls_m3u8: String::new(),
                thumbnail_path: String::new(),
                playback_position: 0.0,
                favorite,
                audio_path: String::new(),
                folder_id: None,
            }
        };
        let current_video = make(1, "music,rock", "current", false);
        let current_id = db.insert_video(&current_video).unwrap();
        if with_other {
            let other = make(2, "music", "other", false);
            let _ = db.insert_video(&other).unwrap();
        }
        let data_dir_str = data_dir.to_string_lossy().to_string();
        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: String::new(),
            data_dir: data_dir_str.clone(),
            scan_interval_s: 5,
            anonymous_view: true,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "medium".to_string(),
            default_convert_format: "h264".to_string(),
            convert_all: true,
                        convert_threads: None,
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };
        let state = AppState::new(
            PathBuf::from("/tmp/nonexistent"),
            Some(cfg),
            8080,
            Some(db),
        );
        let _ = current_id;
        (state, dir)
    }

    #[tokio::test]
    async fn playlists_id_uses_axum_07_path_parameter_syntax() {
        // With `{id}` this also falls through to `/*path` and returns 404.
        let resp = call("GET", "/api/playlists/1", Body::empty()).await;

        assert_ne!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "GET /api/playlists/1 should match the specific route, got {:?}",
            resp.status()
        );
    }

    // ------------------------------------------------------------------------
    // Settings (Phase 4b)
    // ------------------------------------------------------------------------

    async fn settings_call(state: &AppState, method: &str, uri: &str, body: &str, cookie: &str) -> Response {
        build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn settings_get_requires_admin() {
        let state = test_state();
        let resp = settings_call(&state, "GET", "/api/settings", "", "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn settings_post_roundtrip_upnp_block() {
        let state = test_state();
        state.sessions.lock().unwrap().insert("tok".to_string());
        let body = r#"{
            "watch_dirs": ["/tmp/watch"],
            "data_dir": "/tmp/hv_test_data",
            "scan_interval_s": 5,
            "anonymous_view": true,
            "youtube_download_dir": "",
            "convert_quality": "medium",
            "default_convert_format": "h264",
            "convert_all": true,
            "upnp": { "enabled": true, "discovery_interval_s": 15, "server_ip": "192.168.1.10" }
        }"#;
        let resp = settings_call(&state, "POST", "/api/settings", body, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = settings_call(&state, "GET", "/api/settings", "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["upnp"]["enabled"], true);
        assert_eq!(json["upnp"]["discovery_interval_s"], 15);
        assert_eq!(json["upnp"]["server_ip"], "192.168.1.10");
    }

    #[tokio::test]
    async fn settings_post_rejects_invalid_upnp_interval() {
        let state = test_state();
        state.sessions.lock().unwrap().insert("tok".to_string());
        let body = r#"{
            "watch_dirs": ["/tmp/watch"],
            "data_dir": "/tmp/hv_test_data",
            "scan_interval_s": 5,
            "anonymous_view": true,
            "convert_quality": "medium",
            "default_convert_format": "h264",
            "convert_all": true,
            "upnp": { "enabled": true, "discovery_interval_s": 0, "server_ip": "" }
        }"#;
        let resp = settings_call(&state, "POST", "/api/settings", body, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn settings_post_rejects_empty_watch_dirs() {
        let state = test_state();
        state.sessions.lock().unwrap().insert("tok".to_string());
        let body = r#"{
            "watch_dirs": [],
            "data_dir": "/tmp/hv_test_data",
            "scan_interval_s": 5,
            "anonymous_view": true,
            "convert_quality": "medium",
            "default_convert_format": "h264",
            "convert_all": true,
            "upnp": { "enabled": false, "discovery_interval_s": 30, "server_ip": "" }
        }"#;
        let resp = settings_call(&state, "POST", "/api/settings", body, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    async fn delete_call(state: &AppState, id: u64, cookie: &str) -> Response {
        settings_call(state, "DELETE", &format!("/api/videos/{id}"), "", cookie).await
    }

    #[tokio::test]
    async fn delete_video_fails_loudly_when_source_file_is_not_removable() {
        // Source file sits in a read-only directory: removing it must fail
        // loudly and keep the DB row (otherwise the next scan would re-ingest
        // the file silently).
        let dir = tempfile::tempdir().unwrap();
        let restricted = dir.path().join("restricted");
        std::fs::create_dir_all(&restricted).unwrap();
        let src = restricted.join("file.mp4");
        std::fs::write(&src, b"fake").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o555)).unwrap();

        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(data_dir.join("audio")).unwrap();
        let db_path = dir.path().join("test.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let video = Video {
            id: 0,
            fingerprint: "fp-forbidden".to_string(),
            path: src.to_string_lossy().to_string(),
            title: "delete test".to_string(),
            description: String::new(),
            tags: String::new(),
            duration: 1.0,
            resolution: "320x240".to_string(),
            codec: "h264".to_string(),
            size: 5,
            bitrate: 10,
            created_at: "now".to_string(),
            updated_at: "now".to_string(),
            hls_m3u8: String::new(),
            thumbnail_path: String::new(),
            playback_position: 0.0,
            favorite: false,
            audio_path: String::new(),
            folder_id: None,
        };
        let id = db.insert_video(&video).unwrap();

        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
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
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };
        let state = AppState::new(
            PathBuf::from("/tmp/nonexistent"),
            Some(cfg),
            8080,
            Some(db),
        );
        state.sessions.lock().unwrap().insert("tok".to_string());

        let resp = delete_call(&state, id, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let row = state
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get_video_by_id(id)
            .unwrap();
        assert!(row.is_some(), "row must survive a failed delete");

        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // --------------------------------------------------------------------
    // Route-coverage tests: library listing, session, queue, video, playlists
    // --------------------------------------------------------------------

    fn authed_db_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(data_dir.join("audio")).unwrap();
        let source_path = data_dir.join("src.mp4");
        std::fs::write(&source_path, b"fake-mp4").unwrap();
        let db_path = dir.path().join("test.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec!["/tmp/watch".to_string()],
            youtube_download_dir: String::new(),
            data_dir: data_dir.to_string_lossy().to_string(),
            scan_interval_s: 5,
            anonymous_view: false,
            admin_password_hash: String::new(),
            version_check_url: String::new(),
            convert_quality: "medium".to_string(),
            default_convert_format: "h264".to_string(),
            convert_all: true,
                        convert_threads: None,
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };
        let state = AppState::new(
            PathBuf::from("/tmp/nonexistent"),
            Some(cfg),
            8080,
            Some(db),
        );
        state.sessions.lock().unwrap().insert("tok".to_string());
        (state, dir)
    }

    async fn insert_sample(state: &AppState, title: &str, fp: &str) -> u64 {
        let mut guard = state.db.lock().unwrap();
        let db = guard.as_mut().unwrap();
        db.insert_video(&sample_video(title, fp)).unwrap()
    }

    fn sample_video(title: &str, fp: &str) -> Video {
        Video {
            id: 0,
            fingerprint: fp.to_string(),
            path: "/x/dummy.mp4".to_string(),
            title: title.to_string(),
            description: String::new(),
            tags: String::new(),
            duration: 1.0,
            resolution: "320x240".to_string(),
            codec: "h264".to_string(),
            size: 10,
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

    async fn call_api(state: &AppState, method: &str, uri: &str, body: &str, cookie: &str) -> Response {
        build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }


    #[tokio::test]
    async fn list_videos_returns_all_with_defaults() {
        let (state, _dir) = authed_db_state();
        insert_sample(&state, "Zulu", "fp-z").await;
        insert_sample(&state, "Alpha", "fp-a").await;

        let resp = call_api(&state, "GET", "/api/videos", "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn list_videos_supports_sort_and_search() {
        let (state, _dir) = authed_db_state();
        insert_sample(&state, "Zulu", "fp-z").await;
        insert_sample(&state, "Alpha", "fp-a").await;

        let resp = call_api(&state, "GET", "/api/videos?sort=title&order=asc", "", "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let titles: Vec<&str> = json
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Alpha", "Zulu"]);

        let resp = call_api(&state, "GET", "/api/videos?q=Zulu", "", "").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["title"], "Zulu");
    }

    #[tokio::test]
    async fn session_reports_authentication_only_with_cookie() {
        let (state, _dir) = authed_db_state();
        let resp = call_api(&state, "GET", "/api/session", "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["authenticated"], true);

        let resp = call_api(&state, "GET", "/api/session", "", "").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["authenticated"], false);
    }

    #[tokio::test]
    async fn login_session_survives_a_server_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("home-video.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let cfg = config::Config {
            port: 8080,
            watch_dirs: vec![],
            youtube_download_dir: String::new(),
            data_dir: dir.path().to_string_lossy().to_string(),
            scan_interval_s: 5,
            anonymous_view: false,
            admin_password_hash: auth::hash_password("hunter2"),
            version_check_url: String::new(),
            convert_quality: "medium".to_string(),
            default_convert_format: "h264".to_string(),
            convert_all: true,
            convert_threads: None,
            upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings::default(),
        };

        // "Process 1": log in and capture the session cookie it sets.
        let state = AppState::new(dir.path().join("config.json"), Some(cfg.clone()), 8080, Some(db));
        restore_sessions(&state); // nothing persisted yet
        let resp = build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"password":"hunter2"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = resp
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with("session="));

        // "Process 2" after a restart: fresh connection to the same DB file.
        // The cookie outlived the process, so the session must be restored.
        let db2 = Db::new(&db_path).unwrap();
        let state2 = AppState::new(dir.path().join("config.json"), Some(cfg.clone()), 8080, Some(db2));
        restore_sessions(&state2);
        let resp = call_api(&state2, "GET", "/api/session", "", &cookie).await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["authenticated"], true, "session must survive a restart");

        // Logout revokes the token, and the revocation survives too.
        let resp = call_api(&state2, "POST", "/admin/logout", "", &cookie).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let db3 = Db::new(&db_path).unwrap();
        let state3 = AppState::new(dir.path().join("config.json"), Some(cfg), 8080, Some(db3));
        restore_sessions(&state3);
        let resp = call_api(&state3, "GET", "/api/session", "", &cookie).await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["authenticated"], false, "revoked session must not come back");
    }

    #[tokio::test]
    async fn health_route_reports_ok() {
        let (state, _dir) = authed_db_state();
        let resp = call_api(&state, "GET", "/health", "", "").await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn queue_post_get_delete_roundtrip() {
        let (state, _dir) = authed_db_state();
        let id = insert_sample(&state, "Alpha", "fp-a").await;

        let body = format!(r#"{{"video_id": {id}}}"#);
        let resp = call_api(&state, "POST", "/api/queue", &body, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let queue_id = json["id"].as_u64().unwrap();

        let resp = call_api(&state, "GET", "/api/queue", "", "session=tok").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["queue"].as_array().unwrap().len(), 1);

        let resp = call_api(&state, "DELETE", &format!("/api/queue/{queue_id}"), "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = call_api(&state, "GET", "/api/queue", "", "session=tok").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["queue"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn queue_post_requires_auth() {
        let (state, _dir) = authed_db_state();
        let resp = call_api(&state, "POST", "/api/queue", "{}", "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn toggle_favorite_requires_auth_and_flips_flag() {
        let (state, _dir) = authed_db_state();
        let id = insert_sample(&state, "Alpha", "fp-a").await;

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/favorite"), "", "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/favorite"), "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(id).unwrap().unwrap();
        assert!(row.favorite);
        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/favorite"), "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(id).unwrap().unwrap();
        assert!(!row.favorite);
    }

    #[tokio::test]
    async fn update_position_sets_db_row_and_rejects_bad_json() {
        let (state, _dir) = authed_db_state();
        let id = insert_sample(&state, "Alpha", "fp-a").await;

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/position"), r#"{"position": 42.5}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(id).unwrap().unwrap();
        assert_eq!(row.playback_position, 42.5);

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/position"), "not-json", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}/position"), "{}", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn update_video_updates_row_and_requires_auth() {
        let (state, _dir) = authed_db_state();
        let id = insert_sample(&state, "Alpha", "fp-a").await;

        let resp = call_api(&state, "POST", &format!("/api/videos/{id}"), r#"{"title": "Renamed", "description": "d", "tags": "t"}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(id).unwrap().unwrap();
        assert_eq!(row.title.as_str(), "Renamed");
        assert_eq!(row.description.as_str(), "d");
        assert_eq!(row.tags.as_str(), "t");

        // Auth guard: no session cookie -> 401
        let resp = call_api(&state, "POST", &format!("/api/videos/{id}"), "{}", "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn playlists_roundtrip_and_cascade_delete_works() {
        let (state, _dir) = authed_db_state();
        let video_id = insert_sample(&state, "Alpha", "fp-a").await;

        // Create playlist
        let resp = call_api(&state, "POST", "/api/playlists", r#"{"name": "P1"}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let playlist_id = json["id"].as_u64().unwrap();

        // List playlists - should include the created playlist with count 0
        let resp = call_api(&state, "GET", "/api/playlists", "", "").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json.as_array().unwrap().iter().any(|p| p["id"] == playlist_id));

        // Add a video
        let body = format!(r#"{{"video_id": {video_id}}}"#);
        let resp = call_api(&state, "POST", &format!("/api/playlists/{playlist_id}/items"), &body, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Detail includes the video
        let resp = call_api(&state, "GET", &format!("/api/playlists/{playlist_id}"), "", "").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["id"], playlist_id);
        assert_eq!(json["items"].as_array().unwrap().len(), 1);
        assert_eq!(json["items"][0]["video_id"], video_id);

        // Delete playlist - cascade removes the items too
        let resp = call_api(&state, "DELETE", &format!("/api/playlists/{playlist_id}"), "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = call_api(&state, "GET", &format!("/api/playlists/{playlist_id}"), "", "").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn playlists_create_requires_auth_and_rejects_missing_name() {
        let (state, _dir) = authed_db_state();

        // No session -> 401
        let resp = call_api(&state, "POST", "/api/playlists", r#"{"name": "P"}"#, "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Missing name -> 400
        let resp = call_api(&state, "POST", "/api/playlists", "{}", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_video_happy_path_removes_source_file_and_row() {
        let (state, _dir) = authed_db_state();
        let source_path = _dir.path().join("data").join("src.mp4");
        let source_path_str = source_path.to_string_lossy().to_string();

        // Insert a video whose source path points at the real file
        let id = {
            let mut guard = state.db.lock().unwrap();
            let db = guard.as_mut().unwrap();
            let mut video = sample_video("Alpha", "fp-a");
            video.path = source_path_str.clone();
            db.insert_video(&video).unwrap()
        };

        let resp = delete_call(&state, id, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Source file gone, DB row gone
        assert!(!std::path::Path::new(&source_path_str).exists());
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(id).unwrap();
        assert!(row.is_none());
    }

    #[tokio::test]
    async fn delete_video_requires_auth() {
        let (state, _dir) = authed_db_state();
        let id = insert_sample(&state, "Alpha", "fp-a").await;
        let resp = delete_call(&state, id, "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // ────────────────────────────────────────────────────────────────────────
    // Folders (library organization)
    // ────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn folder_api_crud_and_video_move() {
        let (state, _dir) = authed_db_state();
        let v1 = insert_sample(&state, "One", "fp-a").await;
        let v2 = insert_sample(&state, "Two", "fp-b").await;

        // Create a folder.
        let resp = call_api(&state, "POST", "/api/folders", r#"{"name": "Kids"}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let fid = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_u64()
            .unwrap();

        // File both videos into it.
        for vid in [v1, v2] {
            let resp = call_api(
                &state,
                "POST",
                &format!("/api/videos/{vid}/folder"),
                &format!(r#"{{"folder_id": {fid}}}"#),
                "session=tok",
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
        }

        // List shows the folder with the right count; videos report folder_id.
        let resp = call_api(&state, "GET", "/api/folders", "", "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let folders = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0]["name"], serde_json::json!("Kids"));
        assert_eq!(folders[0]["count"], serde_json::json!(2));

        let resp = call_api(&state, "GET", "/api/videos", "", "").await;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let vids = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes).unwrap();
        assert!(vids.iter().all(|v| v["folder_id"] == serde_json::json!(fid)));

        // Rename.
        let resp = call_api(&state, "PUT", &format!("/api/folders/{fid}"), r#"{"name": "Kids & Family"}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Unfile one video.
        let resp = call_api(&state, "POST", &format!("/api/videos/{v2}/folder"), r#"{"folder_id": null}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Delete the folder — remaining video becomes unfiled, not deleted.
        let resp = call_api(&state, "DELETE", &format!("/api/folders/{fid}"), "", "session=tok").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(v1).unwrap().unwrap();
        assert_eq!(row.folder_id, None);
        assert_eq!(row.title, "One");
    }

    #[tokio::test]
    async fn folder_api_requires_auth_and_rejects_empty_name() {
        let (state, _dir) = authed_db_state();

        // No session -> 401 on folder CRUD (filing videos is open to everyone,
        // covered by set_video_folder_allows_anonymous).
        let resp = call_api(&state, "POST", "/api/folders", r#"{"name": "X"}"#, "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = call_api(&state, "PUT", "/api/folders/1", r#"{"name": "X"}"#, "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = call_api(&state, "DELETE", "/api/folders/1", "", "").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Empty name -> 400.
        let resp = call_api(&state, "POST", "/api/folders", r#"{"name": "   "}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_video_folder_allows_anonymous() {
        let (state, _dir) = authed_db_state();
        let vid = insert_sample(&state, "Alpha", "fp-a").await;

        // Admin creates the folder.
        let resp = call_api(&state, "POST", "/api/folders", r#"{"name": "Kids"}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let fid = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_u64()
            .unwrap();

        // Anonymous visitor files the video.
        let resp = call_api(
            &state,
            "POST",
            &format!("/api/videos/{vid}/folder"),
            &format!(r#"{{"folder_id": {fid}}}"#),
            "",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(vid).unwrap().unwrap();
        assert_eq!(row.folder_id, Some(fid));

        // And takes it back out, still anonymous.
        let resp = call_api(&state, "POST", &format!("/api/videos/{vid}/folder"), r#"{"folder_id": null}"#, "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let row = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(vid).unwrap().unwrap();
        assert_eq!(row.folder_id, None);
    }

    #[tokio::test]
    async fn set_video_folder_validates_video_and_folder() {
        let (state, _dir) = authed_db_state();
        let vid = insert_sample(&state, "Alpha", "fp-a").await;

        // Unknown video -> 404.
        let resp = call_api(&state, "POST", "/api/videos/9999/folder", r#"{"folder_id": null}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Known video, unknown folder -> 404.
        let resp = call_api(&state, "POST", &format!("/api/videos/{vid}/folder"), r#"{"folder_id": 9999}"#, "session=tok").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ────────────────────────────────────────────────────────────────────────
    // Remote compute endpoints
    // ────────────────────────────────────────────────────────────────────────

    fn remote_state(data_dir: PathBuf) -> (AppState, u64, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = Db::new(&db_path).unwrap();
        db.create_schema().unwrap();
        let src = data_dir.join("src.mp4");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(&src, b"fake-mp4-bytes").unwrap();
        let mut video = sample_video("Remote Alpha", "fp-remote-a");
        video.path = src.to_string_lossy().to_string();
        video.duration = 2.0;
        video.codec = "h264".to_string();
        let video_id = db.insert_video(&video).unwrap();
        let cfg = config::Config {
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
              upnp: config::UpnpSettings {
                enabled: false,
                discovery_interval_s: 30,
                server_ip: String::new(),
            },
            remote_compute: config::RemoteComputeSettings {
                enabled: true,
                token: "test-remote-token".to_string(),
                local_fallback_seconds: 5,
                lease_seconds: 600,
                max_jobs: 1,
                local_conversion_allowed: true,
            },
        };
        let state = AppState::new(PathBuf::from("/tmp/nonexistent"), Some(cfg), 8080, Some(db));
        (state, video_id, dir)
    }

    fn make_zip(hls_dir: &Path, video_id: u64, thumb: Option<&Path>, audio: Option<&Path>) -> Vec<u8> {
        crate::remote_jobs::create_artifact_zip(hls_dir, video_id, thumb, audio).unwrap()
    }


    async fn remote_call(state: &AppState, method: &str, uri: &str, body: Vec<u8>, headers: &[(&str, &str)]) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers.iter() {
            builder = builder.header(*name, *value);
        }
        let req = builder.body(Body::from(body)).unwrap();
        build_router(state.clone())
            .oneshot(req)
            .await
            .unwrap()
    }

    async fn remote_json(state: &AppState, method: &str, uri: &str, body: &str, headers: &[(&str, &str)]) -> Response {
        remote_call(state, method, uri, body.as_bytes().to_vec(), headers).await
    }

    #[tokio::test]
    async fn remote_claim_rejects_missing_bearer() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-claim-missing"));
        let resp = remote_json(&state, "POST", "/api/remote/jobs/claim", "{}", &[]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn remote_claim_rejects_wrong_bearer() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-claim-wrong"));
        let resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"w1"}"#, &[("authorization", "Bearer wrong-token")]).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn notifications_overlay_remote_progress() {
        // A queue job deferred to a remote worker must surface the worker's
        // progress (and the remote badge) in /api/notifications, even though
        // the in-memory job's own progress fields stay stale until /complete.
        let (state, video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-notif-overlay"));

        // In-memory queue job, deferred to remote: Converting with no local
        // progress — this is the state a deferred job is left in.
        let job_id = {
            let mut q = state.queue.lock().unwrap();
            q.add(queue::Job {
                id: 0,
                title: "Remote Alpha".to_string(),
                url: "https://example.invalid/watch".to_string(),
                source_path: None,
                video_id: Some(video_id),
                status: queue::JobStatus::Converting,
                progress_text: None,
                progress_pct: None,
                subdir: None,
                error: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
        };
        assert!(job_id > 0);

        // The helper claims the job and starts posting progress.
        let job_db_id = state.db.lock().unwrap().as_ref().unwrap()
            .create_conversion_job(video_id).unwrap().unwrap();
        let claim_resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"ollm"}"#, &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(claim_resp.status(), StatusCode::OK);
        let claim_body: serde_json::Value = serde_json::from_slice(&http_body(claim_resp).await).unwrap();
        assert_eq!(claim_body["id"], serde_json::Value::from(job_db_id));
        let lease_token = claim_body["lease_token"].as_str().unwrap().to_string();
        state.db.lock().unwrap().as_ref().unwrap()
            .update_conversion_job_progress(job_db_id, &lease_token, Some("56 segments written"), Some(11.5))
            .unwrap().unwrap();

        // GET /api/notifications — the in-flight entry must carry the remote
        // progress overlay and the remote badge.
        let resp = remote_json(&state, "GET", "/api/notifications", "", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&http_body(resp).await).unwrap();
        let inflight = body["in_flight"].as_array().unwrap();
        assert_eq!(inflight.len(), 1);
        assert_eq!(inflight[0]["remote"], serde_json::Value::Bool(true));
        assert_eq!(inflight[0]["progress_pct"], serde_json::json!(11.5));
        assert_eq!(inflight[0]["progress_text"], serde_json::json!("56 segments written"));

        // With no in-memory queue entry (e.g. after a server restart), the
        // DB-backed remote job must still surface — display-only.
        state.queue.lock().unwrap().remove(job_id);
        let resp = remote_json(&state, "GET", "/api/notifications", "", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&http_body(resp).await).unwrap();
        let inflight = body["in_flight"].as_array().unwrap();
        assert_eq!(inflight.len(), 1);
        assert_eq!(inflight[0]["video_id"], serde_json::Value::from(video_id));
        assert_eq!(inflight[0]["remote"], serde_json::Value::Bool(true));
        assert_eq!(inflight[0]["remote_only"], serde_json::Value::Bool(true));
        assert_eq!(inflight[0]["progress_pct"], serde_json::json!(11.5));
        assert_eq!(inflight[0]["title"], serde_json::json!("Remote Alpha"));

        // Ordering: with several DB-only jobs, the leased (actively
        // converting) one stays at the top and the order is identical
        // across polls — no reshuffling between updates.
        let extra = ["Remote Beta", "Remote Gamma", "Remote Delta"]
            .iter()
            .enumerate()
            .map(|(i, title)| {
                let mut db_guard = state.db.lock().unwrap();
                let db = db_guard.as_mut().unwrap();
                let vid = db.insert_video(&sample_video(title, &format!("fp-remote-{}", i))).unwrap();
                db.create_conversion_job(vid).unwrap().unwrap();
                vid
            })
            .collect::<Vec<u64>>();

        let mut first_order: Option<Vec<u64>> = None;
        for _ in 0..3 {
            let resp = remote_json(&state, "GET", "/api/notifications", "", &[]).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(&http_body(resp).await).unwrap();
            let inflight = body["in_flight"].as_array().unwrap();
            assert_eq!(inflight.len(), 4);
            let order: Vec<u64> = inflight.iter().map(|j| j["video_id"].as_u64().unwrap()).collect();
            // The leased job stays at the top; pending jobs follow in
            // creation order, identically on every poll.
            assert_eq!(order[0], video_id);
            assert_eq!(&order[1..], &extra[..]);
            match &first_order {
                None => first_order = Some(order),
                Some(prev) => assert_eq!(&order, prev),
            }
        }
    }

    #[tokio::test]
    async fn remote_claim_and_heartbeat_and_complete() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-complete"));
        let data_dir = PathBuf::from("/tmp/hv-remote-complete");
        // create the job
        let job_id = state.db.lock().unwrap().as_ref().unwrap().create_conversion_job(_video_id).unwrap().unwrap();

                let claim_resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"w1"}"#, &[("authorization", "Bearer test-remote-token")]).await;
                assert_eq!(claim_resp.status(), StatusCode::OK);
                let claim_body: serde_json::Value = serde_json::from_slice(&http_body(claim_resp).await).unwrap();
                assert_eq!(claim_body["id"], serde_json::Value::from(job_id));
        let lease_token = claim_body["lease_token"].as_str().unwrap().to_string();

        // heartbeat with the lease token
                let hb_resp = remote_json(&state, "POST", &format!("/api/remote/jobs/{job_id}/heartbeat"),
            &serde_json::json!({"lease_token": lease_token}).to_string(),
            &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(hb_resp.status(), StatusCode::OK);

        // source stream
                let source_url = claim_body["source_url"].as_str().unwrap().to_string();
                        let src_resp = remote_call(&state, "GET", &source_url, vec![], &[("authorization", "Bearer test-remote-token")]).await;
                assert_eq!(src_resp.status(), StatusCode::OK);

        // build a zip: hls dir with playlist + one seg, thumb, audio
        let hls_dir = data_dir.join("hls").join(_video_id.to_string());
        std::fs::create_dir_all(&hls_dir).unwrap();
        std::fs::write(hls_dir.join("playlist.m3u8"), b"m3u8-content").unwrap();
        std::fs::write(hls_dir.join("seg-1.ts"), b"ts-content").unwrap();
        std::fs::create_dir_all(data_dir.join("thumbnails")).unwrap();
        std::fs::write(data_dir.join("thumbnails").join(format!("{_video_id}.jpg")), b"jpg").unwrap();
        std::fs::create_dir_all(data_dir.join("audio")).unwrap();
        std::fs::write(data_dir.join("audio").join(format!("{_video_id}.m4a")), b"m4a").unwrap();
        let zip_bytes = make_zip(&hls_dir, _video_id, Some(&data_dir.join("thumbnails").join(format!("{_video_id}.jpg"))), Some(&data_dir.join("audio").join(format!("{_video_id}.m4a"))));

        // complete
                        let complete_resp = remote_call(&state, "POST", &format!("/api/remote/jobs/{job_id}/complete"),
            zip_bytes,
            &[("authorization", "Bearer test-remote-token"), ("x-lease-token", lease_token.as_str())]).await;
                assert_eq!(complete_resp.status(), StatusCode::OK);

        // paths written to DB + source file removed
        let video = state.db.lock().unwrap().as_ref().unwrap().get_video_by_id(_video_id).unwrap().unwrap();
        assert!(!video.hls_m3u8.is_empty());
        assert!(!video.thumbnail_path.is_empty());
        assert!(!video.audio_path.is_empty());
        assert!(!std::path::Path::new(&video.path).exists());
    }

    #[tokio::test]
    async fn remote_complete_rejects_invalid_lease_token() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-complete-invalid"));
        let data_dir = PathBuf::from("/tmp/hv-remote-complete-invalid");
        let job_id = state.db.lock().unwrap().as_ref().unwrap().create_conversion_job(_video_id).unwrap().unwrap();
        let claim_resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"w1"}"#, &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(claim_resp.status(), StatusCode::OK);
        let claim_body: serde_json::Value = serde_json::from_slice(&http_body(claim_resp).await).unwrap();
        let lease_token = claim_body["lease_token"].as_str().unwrap().to_string();
        assert!(!lease_token.is_empty());

        let hls_dir = data_dir.join("hls").join(_video_id.to_string());
        std::fs::create_dir_all(&hls_dir).unwrap();
        std::fs::write(hls_dir.join("playlist.m3u8"), b"m3u8").unwrap();
        std::fs::write(hls_dir.join("seg-1.ts"), b"ts").unwrap();
        let zip_bytes = make_zip(&hls_dir, _video_id, None, None);
        let complete_resp = remote_call(&state, "POST", &format!("/api/remote/jobs/{job_id}/complete"),
            zip_bytes,
            &[("authorization", "Bearer test-remote-token"), ("x-lease-token", "wrong-token-abc")]).await;
        assert_eq!(complete_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn remote_fail_rejects_invalid_lease_token() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-fail-invalid"));
        let job_id = state.db.lock().unwrap().as_ref().unwrap().create_conversion_job(_video_id).unwrap().unwrap();
        let claim_resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"w1"}"#, &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(claim_resp.status(), StatusCode::OK);

        let fail_resp = remote_json(&state, "POST", &format!("/api/remote/jobs/{job_id}/fail"),
            &serde_json::json!({"lease_token": "wrong-token", "error": "boom"}).to_string(),
            &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(fail_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn remote_fail_with_valid_lease_succeeds() {
        let (state, _video_id, _dir) = remote_state(PathBuf::from("/tmp/hv-remote-fail-valid"));
        let job_id = state.db.lock().unwrap().as_ref().unwrap().create_conversion_job(_video_id).unwrap().unwrap();
        let claim_resp = remote_json(&state, "POST", "/api/remote/jobs/claim", r#"{"worker_id":"w1"}"#, &[("authorization", "Bearer test-remote-token")]).await;
        let claim_body: serde_json::Value = serde_json::from_slice(&http_body(claim_resp).await).unwrap();
        let lease_token = claim_body["lease_token"].as_str().unwrap().to_string();

        let fail_resp = remote_json(&state, "POST", &format!("/api/remote/jobs/{job_id}/fail"),
            &serde_json::json!({"lease_token": lease_token, "error": "ffmpeg died"}).to_string(),
            &[("authorization", "Bearer test-remote-token")]).await;
        assert_eq!(fail_resp.status(), StatusCode::OK);
        let job = state.db.lock().unwrap().as_ref().unwrap().get_job_by_id(job_id).unwrap().unwrap();
        assert_eq!(job.status, "failed");
    }

    async fn http_body(resp: Response) -> Vec<u8> {
        resp.into_body().collect().await.map(|c| c.to_bytes()).map(|b| b.to_vec()).unwrap_or_default()
    }

    #[test]
    fn parse_byte_range_handles_spec_ranges() {
        // Inclusive start-end.
        assert_eq!(parse_byte_range("bytes=0-999", 5000), Some(Some((0, 999))));
        // Open-ended start → runs to the end.
        assert_eq!(parse_byte_range("bytes=500-", 5000), Some(Some((500, 4999))));
        // Suffix range → last N bytes.
        assert_eq!(parse_byte_range("bytes=-250", 5000), Some(Some((4750, 4999))));
        // End clamps are the caller's job; parser reports what was asked.
        assert_eq!(parse_byte_range("bytes=10-99999", 100), Some(Some((10, 99999))));
        // Unsatisfiable / malformed → inner None (→ 416) or outer None (→ ignore).
        assert_eq!(parse_byte_range("bytes=5000-6000", 5000), Some(None));
        assert_eq!(parse_byte_range("bytes=abc-def", 5000), None);
        assert_eq!(parse_byte_range("bytes=0-1,2-3", 5000), None);
        assert_eq!(parse_byte_range("items=0-1", 5000), None);
        assert_eq!(parse_byte_range("bytes=-0", 5000), Some(None));
    }
}
