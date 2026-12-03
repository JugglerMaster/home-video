# Remote Compute — Plan

Port the yoto-audio-manager pattern (remote helper worker, lease/requeue, Durable job queue) to home-video, so ffmpeg/thumbnail/audio conversion can run on an opportunistic remote machine instead of the NAS's 4-core Atom.

## Goal

Move the heavy conversion work off the NAS onto an opportunistic remote box (GPU/compute rig), with the NAS remaining the source of truth: windowing, library index, queue tracking, and playback.

- NAS: always-on server, source of truth
- Remote helper: opportunistic (can sleep), grabs jobs, runs ffmpeg locally, returns artifacts via HTTP
- Opportunistic model: if no worker comes, the NAS falls back to local conversion

## Why this is non-trivial

YouTube/local imports already go through one ingest pipeline today (`ingest.rs`) which runs ffmpeg+thumbnail+audio in-process. To get remote compute you must introduce a durable job model, a seam for "remote vs local", and a lease/requeue protocol — but YouTube downloads, playlist creation, notifications, and the queue UI all stay on the NAS and keep working unchanged.

## Hard constraints

- Source drives are **read-only** to the app; only `data/` is writable.
- Target NAS: Intel Atom C3558 (4× 2.2 GHz), low-power, ffmpeg 5.1.9, Docker, LAN-only.
- Playback must stay responsive: playback is copy-stream, cached on the NAS, no real-time transcode at play time.
- LAN-only (Tailscale: later); all endpoints gated by an auth token, not an internet surface.
- The remote helper must not require an always-on mount or SSH at all — HTTP-only.

## Architecture

### New module: remote_jobs.rs

Durable conversion job queue in SQLite:

```sql
CREATE TABLE IF NOT EXISTS conversion_jobs (
  id            INTEGER PRIMARY KEY,
  video_id      INTEGER NOT NULL REFERENCES videos(id),
  status        TEXT NOT NULL DEFAULT 'pending',  -- pending | leased | done | failed
  worker_id     TEXT,
  lease_token   TEXT UNIQUE,
  lease_expires_at TEXT,              -- epoch seconds
  progress_text TEXT,
  progress_pct  REAL,
  error         TEXT,
  created_at    TEXT,
  updated_at    TEXT
);
```

One active lease per video (a pending/leased job only exists while the video is unconverted).

### Endpoints (helper auth via bearer token in config — same pattern as yoto's HELPER_BEARER_TOKEN)

| Endpoint | Method | Body | Returns |
|---|---|---|---|
| `/api/remote/jobs/claim` | POST | `{worker_id}` | `{id, lease_token, video_id, source_url, codec, duration, convert_quality, default_convert_format, convert_threads, convert_all, lease_expires_at}` |
| `/api/remote/jobs/{id}/source` | GET (query `lease_token=`) | — | Streams the source file (Content-Length, one-shot download) |
| `/api/remote/jobs/{id}/progress` | POST | `{lease_token, progress_text?, progress_pct?}` | `{ok}` |
| `/api/remote/jobs/{id}/heartbeat` | POST | `{lease_token}` | `{ok, lease_expires_at}` |
| `/api/remote/jobs/{id}/complete` | POST | raw zip bytes (`application/zip`) + `X-Lease-Token` header | `{ok}` |
| `/api/remote/jobs/{id}/fail` | POST | `{lease_token, error}` | `{ok}` |

### Artifact return (the interesting design point)

Helper runs ffmpeg/thumbnail/audio **locally**, then uploads one **zip** containing:

```
hls/{video_id}/playlist.m3u8
hls/{video_id}/seg_*.ts
thumbnails/{video_id}.jpg
audio/{video_id}.m4a   (if baked)
```

NAS extracts into the data dir, writes the DB paths, refreshes notifications, and deletes the source file (same as the local pipeline).

**Why zips, not per-file uploads:** one HTTP request for a 1080p 10-minute video could produce ~300+ `.ts` files; a zip collapses that to one request. Gigabit LAN (≈100 MB/s) handles a 1–2 GB bundle in seconds.

Alternative considered: NAS-side `data_dir` mount on the helper — rejected (not opportunistic; requires a stable mount).

### NAS-side behavior change (`ingest.rs`)

```
fingerprint, ffprobe, thumbnail, hls →
  if remote_compute.enabled AND no existing done job for video_id:
    create conversion_jobs row (status=pending)
    SKIP local conversion entirely
  else:
    run local pipeline as today
```

**Local fallback**: when a pending/leased job is still alive after `local_fallback_seconds` (default 60s), the NAS converts locally as today. Lease-expiry reaper also re-claims leased jobs with expired leases (status=pending).

### Helper binary (same crate)

`home-video-helper` (second bin in this crate, not a separate repo):

```bash
home-video-helper --nas-url http://192.168.1.33:8080 \
  --token <TOKEN> \
  --worker-id gpu-rig \
  --poll-interval 5 \
  [--once]
```

Loop: claim → download source (stream) → ffmpeg (same args as NAS local) → thumbnail (same helper logic) → audio bake (same logic) → zip → upload to `complete` → wait 1s → re-claim.

The helper reuses the exact same source modules (`ingest.rs`, `hls.rs`, `audio_bake.rs`) — same ffmpeg args, same quality, same threads. Any pipeline improvements on the NAS apply to remote the moment the image is rebuilt.

Optionally: `--heartbeat-interval` for long encodes.

### Config

```json
{
  "remote_compute": {
    "enabled": true,
    "token": "<secret>",
    "local_fallback_seconds": 60,
    "lease_seconds": 600,
    "max_jobs": 1
  }
}
```

Admin UI: toggle enabled/token/fallback/lease_seconds/max_jobs, show registered workers (last seen) and leased/pending counts. Token is shown masked; read-only for safe display.

### Components affected (new)

- `src/remote_jobs.rs` — schema, CRUD, leases, reaper, zip unpack (NAS side)
- `src/bin/home-video-helper.rs` (or a parallel target) — claim/download/convert/upload loop
- `src/server.rs` — remote endpoints + settings UI
- `static/index.html`, `static/app.js` — remote compute admin surface
- `src/ingest.rs` — branch ingest into remote-job creation vs local
- `src/config.rs` — `remote_compute` settings + validation
- `docs/plans/remote-compute.md` (this doc)
- `Dockerfile` / `compose.yml` — helper bin in image (or separate small image)

### Test plan

- `remote_jobs` unit tests (DB CRUD, lease expiry, requeue)
- Integration: mint job → claim → complete → video row marked playable (mirrors existing ingest pipeline test)
- HTTP endpoint tests: claim/unauthorized/complete/fail
- Manual verification on NAS: enable remote compute, install helper on a second machine, import a YouTube playlist, confirm the NAS idles during conversion and the HLS segments land on the NAS

## Risks & mitigations

| Severity | Risk | Mitigation |
|---|---|---|
| HIGH | Lost artifacts (helper dies mid-conversion) | Leases re-queue; jobs are idempotent; ingest is re-runnable |
| HIGH | Local fallback kills remote work | `local_fallback_seconds` configurable; remote-first with fallback |
| MED | YouTube download killed by NAS redeploy interrupts remote job | jobs persist on remote; on restart claim is new, old lease expires |
| MED | Artifact zip corruption (partial upload) | NAS verifies m3u8 + segment count; on failure, marks video unplayable and is re-runnable via admin retry |
| MED | Worker stuck in a slow disk/encode loop | `local_fallback_seconds` + lease_seconds caps the worst case |
| MED | Helper token leaks (it is a long-lived bearer token) | mask in admin UI; rotate per deployment; argon2 hash not required but recommended |
| LOW | FFmpeg arg drift between helper and NAS | share source modules across one crate — helper compiles the same `ingest.rs` |
| LOW | Upload storm / huge bundle / flaky CPU | zip streaming, `--stream`-friendly chunked reading, LAN |

## Open questions

1. **Artifact zip format**: zip vs tarball? I propose zip (portable, zip crate available) — could also use tar+gzip.
2. **Artifact bundle format**: should artifacts include audio? Yes (mirrors existing ingest).
3. **Local fallback timing**: `local_fallback_seconds` (default 60s) — is this enough, or should it be "queue forever"?
4. **Artifact unpack safety**: cap bundle size / validate entry count / reject path traversals in the zip.
5. **Helper delivery**: build the helper into the same Docker image (adds one binary to the image) vs. a separate image? — propose same image.

## Decided / resolved

- **Scope**: remote conversion only (no remote downloading) — YouTube downloads and playlists stay on the NAS.
- **HTTP-only**, no SSH.
- **Zip artifacts** for the return leg.
- **Local fallback** on, for crash-safety.
