// ─────────────────────────────────────────────────────────────────────────
// home-video-helper — remote compute worker (docs/plans/remote-compute.md).
//
// Runs the same pipeline the NAS runs (ffmpeg HLS, thumbnail, audio pre-bake)
// under a remote workload scheduler, so the NAS can keep serving the library
// while heavy conversions happen elsewhere. The helper never touches the
// NAS filesystem; it claims a job over HTTP, downloads the source over HTTP,
// and posts a small zip bundle back to the NAS for unpacking + DB update.
//
// Usage:
//   home-video-helper --nas-url http://nas:8080 --token <bearer-token>
//                     --worker-id <label> [--work-dir /tmp/home-video-helper]
//                     [--poll-interval 5] [--max-jobs 1] [--once]
//
// `--once` claims one job and exits (useful for a scheduled cron worker).
// ─────────────────────────────────────────────────────────────────────────

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use home_video::audio_bake::bake_audio_file;
use home_video::ingest::{hls, probe, thumbnail, ConvertSettings, ProgressSnapshot};
use home_video::remote_jobs::create_artifact_zip;

/// ConvertSettings with no HLS self-cancellation (job_id = None). Cross this
/// helper is a standalone worker — no in-app queue to abort.
fn helper_settings(quality: &str, fmt: &str, convert_all: bool, threads: Option<u32>) -> ConvertSettings {
    ConvertSettings { quality: quality.to_string(), target_format: fmt.to_string(), convert_all, threads }
}
fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

struct Cli {
    nas_url: String,
    token: String,
    worker_id: String,
    work_dir: PathBuf,
    poll_interval: u64,
    max_jobs: u32,
    once: bool,
}

fn parse_cli(args: &[String]) -> anyhow::Result<Cli> {
    let mut nas_url = None;
    let mut token = None;
    let mut worker_id = None;
    let mut work_dir = Some(PathBuf::from("/tmp/home-video-helper"));
    let mut poll_interval = 5u64;
    let mut max_jobs = 1u32;
    let mut once = false;
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        match a.as_str() {
            "--nas-url" => {
                i += 1;
                nas_url = Some(rest.get(i).cloned().ok_or_else(|| anyhow::anyhow!("--nas-url needs a value"))?);
            }
            "--token" => {
                i += 1;
                token = Some(rest.get(i).cloned().ok_or_else(|| anyhow::anyhow!("--token needs a value"))?);
            }
            "--worker-id" => {
                i += 1;
                worker_id = Some(rest.get(i).cloned().ok_or_else(|| anyhow::anyhow!("--worker-id needs a value"))?);
            }
            "--work-dir" => {
                i += 1;
                work_dir = Some(PathBuf::from(rest.get(i).cloned().ok_or_else(|| anyhow::anyhow!("--work-dir needs a value"))?));
            }
            "--poll-interval" => {
                i += 1;
                poll_interval = rest.get(i).ok_or_else(|| anyhow::anyhow!("--poll-interval needs a value"))?.parse().ok()
                    .ok_or_else(|| anyhow::anyhow!("--poll-interval must be a number (got {a:?})"))?;
            }
            "--max-jobs" => {
                i += 1;
                max_jobs = rest.get(i).ok_or_else(|| anyhow::anyhow!("--max-jobs needs a value"))?.parse().ok()
                    .ok_or_else(|| anyhow::anyhow!("--max-jobs must be a number (got {a:?})"))?;
            }
            "--once" => {
                once = true;
            }
            "--help" => {
                println!("home-video-helper — remote compute worker");
                println!("usage: home-video-helper --nas-url URL [--token T | HOME_VIDEO_HELPER_TOKEN] --worker-id ID [--work-dir DIR] [--poll-interval S] [--max-jobs N] [--once]");
                println!("missing --token: HOME_VIDEO_HELPER_TOKEN, then a terminal prompt");
                std::process::exit(0);
            }
            other => {
                return Err(anyhow::anyhow!("unknown argument: {other}"));
            }
        }
        i += 1;
    }
    let nas_url = nas_url.ok_or_else(|| anyhow::anyhow!("--nas-url is required"))?;
    let token = token
        .or_else(|| std::env::var("HOME_VIDEO_HELPER_TOKEN").ok().filter(|t| !t.trim().is_empty()))
        .unwrap_or_else(|| {
            if stdin_is_terminal() {
                print!("Enter the remote compute bearer token: ");
                use std::io::Write;
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                line.trim().to_string()
            } else {
                String::new()
            }
        });
    if token.trim().is_empty() {
        anyhow::bail!(
            "missing token: pass --token T, set HOME_VIDEO_HELPER_TOKEN, or run interactively in a terminal"
        );
    }
    let worker_id = worker_id.ok_or_else(|| anyhow::anyhow!("--worker-id is required"))?;
    Ok(Cli {
        nas_url,
        token,
        worker_id,
        work_dir: work_dir.unwrap(),
        poll_interval,
        max_jobs,
        once,
    })
}

#[derive(serde::Deserialize)]
struct ClaimResponse {
    id: u64,
    video_id: u64,
    source_url: String,
    codec: String,
    duration: f64,
    lease_token: String,
    convert_quality: String,
    default_convert_format: String,
    convert_all: bool,
    convert_threads: Option<u32>,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cli = match parse_cli(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let client = reqwest::Client::new();
    let mut claimed_jobs: u32 = 0;

    loop {
        if cli.once && claimed_jobs >= cli.max_jobs {
            return;
        }
        if !cli.once && claimed_jobs >= cli.max_jobs * 100 {
            if !cli.once {
                // For the infinite loop, a high cap is not expected; keep going.
            }
        }
        match claim_job(&client, &cli).await {
            Ok(Some(job)) => {
                println!("claimed job {id} (video={video_id}, {codec}, {duration:.1}s)", id = job.id, video_id = job.video_id, codec = job.codec, duration = job.duration);
                match run_conversion(&client, &cli, &job).await {
                    Ok(()) => {
                        println!("job {id} done", id = job.id);
                        claimed_jobs += 1;
                    }
                    Err(e) => {
                        eprintln!("job {id} failed: {e}", id = job.id);
                        let _ = fail_job(&client, &cli, &job, &e.to_string()).await;
                        claimed_jobs += 1;
                    }
                }
            }
            Ok(None) => {
                if cli.once {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(cli.poll_interval)).await;
            }
            Err(e) => {
                eprintln!("claim error: {e}");
                tokio::time::sleep(Duration::from_secs(cli.poll_interval.max(2))).await;
            }
        }
    }
}

async fn claim_job(client: &reqwest::Client, cli: &Cli) -> anyhow::Result<Option<ClaimResponse>> {
    let path = format!("{}/api/remote/jobs/claim", cli.nas_url.trim_end_matches('/'));
    let resp = client
        .post(&path)
        .bearer_auth(&cli.token)
        .json(&serde_json::json!({"worker_id": cli.worker_id}))
        .send()
        .await?;
    if resp.status().as_u16() == 204 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("claim failed: {}", body));
    }
    let job: ClaimResponse = resp.json().await?;
    Ok(Some(job))
}

/// Fetch the source mp4 for the claimed job over HTTP.
async fn download_source(client: &reqwest::Client, cli: &Cli, job: &ClaimResponse) -> anyhow::Result<PathBuf> {
    let url = format!("{}{}", cli.nas_url.trim_end_matches('/'), job.source_url);
    let resp = client
        .get(&url)
        .bearer_auth(&cli.token)
        .send()
        .await?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("source download failed: {body}"));
    }
    std::fs::create_dir_all(&cli.work_dir)?;
    let dst = cli.work_dir.join(format!("job-{id}-source.tmp", id = job.id));
    let bytes = resp.bytes().await?;
    std::fs::write(&dst, &bytes)?;
    let size = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        return Err(anyhow::anyhow!("source file is empty"));
    }
    Ok(dst)
}

#[allow(clippy::too_many_arguments)]
async fn run_conversion(client: &reqwest::Client, cli: &Cli, job: &ClaimResponse) -> anyhow::Result<()> {
    let source = download_source(client, cli, job).await?;
    let tmp_video_dir = cli.work_dir.join(format!("job-{id}", id = job.id));
    std::fs::create_dir_all(&tmp_video_dir)?;

    let hls_dir = tmp_video_dir.join("hls");
    let thumb = tmp_video_dir.join("thumb.jpg");
    let audio_dir = tmp_video_dir.join("audio");
    std::fs::create_dir_all(&audio_dir)?;
    let audio = audio_dir.join(format!("{video_id}.m4a", video_id = job.video_id));

    // Run the exact same pipeline as the NAS.
    let probe_out = probe(&source)?;
    let codec = if probe_out.codec.is_empty() { job.codec.clone() } else { probe_out.codec.clone() };
    let duration = if probe_out.duration > 0.0 { probe_out.duration } else { job.duration };

    let settings = helper_settings(&job.convert_quality, &job.default_convert_format, job.convert_all, job.convert_threads);

    // Progress sink (poll + send to NAS).
    let progress = Arc::new(Mutex::new(ProgressSnapshot::default()));
    let progress_sink_for_task = Arc::clone(&progress);
    let progress_sink_for_hls = Arc::clone(&progress);

    // Heartbeat + progress loop (background tokio task).
    let server_url = cli.nas_url.trim_end_matches('/').to_string();
    let token = cli.token.clone();
    let job_id = job.id;
    let lease_token = job.lease_token.clone();
    let server_url_final = server_url.clone();
    let token_final = token.clone();
    let lease_token_final = lease_token.clone();
    let progress_task = tokio::spawn(async move {
        let client = reqwest::Client::new();
        loop {
            // ...
            // Heartbeat every 30s — keeps lease alive while ffmpeg runs.
            let hb = client
                .post(format!("{server_url}/api/remote/jobs/{job_id}/heartbeat"))
                .bearer_auth(&token)
                .json(&serde_json::json!({"lease_token": lease_token}))
                .send()
                .await;
            let hb_ok = hb.map(|r| r.status().is_success()).unwrap_or(false);
            if !hb_ok {
                eprintln!("heartbeat failed for job {job_id}; aborting conversion (NAS will requeue it)");
                break;
            }
            let (text, pct) = {
                let lock = progress_sink_for_task.lock().unwrap();
                (lock.text.clone(), lock.pct)
            };
            let _ = client
                .post(format!("{server_url}/api/remote/jobs/{job_id}/progress"))
                .bearer_auth(&token)
                .json(&serde_json::json!({"lease_token": lease_token, "progress_text": text, "progress_pct": pct}))
                .send()
                .await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    // hls runs synchronously (spawn_blocking so the tokio runtime can keep
    // the heartbeat task alive). No job_id — no cancellation.
    let hls_future = tokio::task::spawn_blocking({
        let src = source.clone();
        let hls_dir = hls_dir.clone();
        let settings = settings.clone();
        let duration = duration;
        let sink = progress_sink_for_hls.clone();
        let codec = codec.clone();
        let codec2 = codec.clone();
        move || hls(&src, &hls_dir, &codec2, &settings, duration, Some(sink), None)
    });
    let hls_result = hls_future.await;
    // Give the segment-poll/hls progress sink a moment to settle, send one
    // final progress post with the latest snapshot, then abort the loop.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (text, pct) = {
        let lock = progress.lock().unwrap();
        (lock.text.clone(), lock.pct)
    };
    let _ = client
        .post(format!("{server_url_final}/api/remote/jobs/{job_id}/progress"))
        .bearer_auth(&token_final)
        .json(&serde_json::json!({"lease_token": lease_token_final, "progress_text": text, "progress_pct": pct}))
        .send()
        .await;
    progress_task.abort();
    let hls_result = hls_result?;
    hls_result?;

    // Thumbnail + audio bake in parallel with the zip being optional.
    let thumb_result = thumbnail(&source, &thumb);
    let audio_rel = tokio::task::spawn_blocking({
        let src = source.clone();
        let audio_dir = audio_dir.clone();
        let id = job.video_id;
        move || bake_audio_file(&src, &audio_dir, id)
    })
    .await??;

    // Build the artifact zip — the NAS validates + unpacks it.
    let zip_future = tokio::task::spawn_blocking({
        let hls_dir = hls_dir.clone();
        let thumb = thumb.clone();
        let audio = audio.clone();
        let thumb_ok = thumb_result.is_ok();
        let audio_present = audio_rel.is_some();
        let video_id = job.video_id;
        move || {
            create_artifact_zip(
                &hls_dir,
                video_id,
                if thumb_ok { Some(&thumb) } else { None },
                if audio_present { Some(&audio) } else { None },
            )
        }
    });
    let zip_bytes = zip_future.await??;
    if zip_bytes.is_empty() {
        return Err(anyhow::anyhow!("artifact zip is empty"));
    }

    // Remove scratch files.
    let _ = std::fs::remove_dir_all(&tmp_video_dir);
    let _ = std::fs::remove_file(&source);

    // Upload the zip and let the NAS unpack + write to the DB.
    let complete_url = format!(
        "{}/api/remote/jobs/{}/complete",
        cli.nas_url.trim_end_matches('/'),
        job.id
    );
    let resp = client
        .post(&complete_url)
        .bearer_auth(&cli.token)
        .header("x-lease-token", job.lease_token.as_str())
        .body(zip_bytes)
        .send()
        .await?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("complete failed: {body}"));
    }

    Ok(())
}

async fn fail_job(client: &reqwest::Client, cli: &Cli, job: &ClaimResponse, error: &str) -> anyhow::Result<()> {
    let fail_url = format!("{}/api/remote/jobs/{}/fail", cli.nas_url.trim_end_matches('/'), job.id);
    let resp = client
        .post(&fail_url)
        .bearer_auth(&cli.token)
        .json(&serde_json::json!({
            "lease_token": job.lease_token,
            "error": error,
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        eprintln!("fail call failed: {status}", status = resp.status());
    }
    Ok(())
}
