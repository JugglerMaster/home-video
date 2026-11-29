# Auto Play — Plan

Auto-play the next video based on what the current video is about (tags /
style). Think of it like YouTube's "Up Next", narrowed to the local library.

## Goal

When a video ends, the player plays the "next" video automatically based on
the current video's tags/style — e.g. if the current video is a music video,
play another video that is also tagged music; if it's a talk/interview,
play another interview. The feature is opt-in and per-context (playlist
playback vs. standalone video view).

## What this is NOT

- Not YouTube auto-play (no network suggestions; we only replay our own
  local library).
- Not a "queue" replacement (the manual queue is a deliberate FIFO list;
  auto-play is a separate, opt-in suggestion).
- Not a transcoder/encoder — we only serve existing HLS/files.
- Not a recommendation engine per se — we use a transparent, inspectable
  score rather than a black-box model.

## Current state (grounded in the code)

- **Video entity** (`db.rs`): `id, fingerprint, path, title, description,
  tags (comma-separated), duration, resolution, codec, size, bitrate,
  created_at, updated_at, hls_m3u8, thumbnail_path, playback_position,
  favorite (bool), audio_path`.
- **Playlist playback** view (`static/app.js`): `playPlaybackItem()` loads a
  playlist item into the `<video>` player; on `ended`, the position is saved
  and nothing else happens (no auto-advance).
- **Standalone video view**: `loadVideo()` registers an `ended` listener
  that just saves position (`savePosition`) — same gap.
- **Queue** (manual): a FIFO list of videos in the Library/Queue view;
  separate from playlists and unchanged.
- **Search**: FTS5 on `title, tags, description` (`db.rs`), exposed via
  `/api/search`.
- **Favorites**: boolean `favorite` flag, toggle endpoint exists.

## Requirements (from the issue)

- Auto-play the next video based on current video tags or style.
- A music video / music video → suggest another music-related video.
- Opt-in ("like if you are listening to music, suggest music").
- Whole thing must be shippable and tested.

## Design decisions

### D1 — Where the decision lives

**Server-side.** A new endpoint `GET /api/videos/:id/next` that returns the
next video id. Reasons:
- Deterministic, testable, and keeps the UI logic thin (one fetch).
- The full library view is already server-side (the Library/Playlist tabs
  are rendered from API data) — the "next" suggestion lives in the same
  place as search/playlist ordering.
- Lets us unit-test tag-similarity without a browser.

Response shape:
```
{"video_id": u64, "title": "...", "reason": "shared 3 tags", ...}
```
(or `{"video_id": null}` if there is nothing to suggest — e.g. the current
video is the only music-tagged video in the library).

Client-side fallback: if the fetch fails or returns null, behave as today
(stop at the end of the video). Never blink the video player or break it.

### D2 — Scoring algorithm (transparent, inspectable)

Score every other video in the library against the current video:

- **Shared tags** (the dominant signal): split both tag lists into a set;
  score `shared_count` per video, weighted by the number of distinct
  shared tags (so one shared tag doesn't beat 3 shared ones).
- **Favorite bonus**: +N (e.g. +2) for `favorite = true` — users explicitly
  want to keep these.
- **Recency bonus**: a small decaying bonus for recently-added or
  recently-touched videos (e.g. `updated_at` within 30 days → +1).
- **Not the same video** — exclude the current video itself and any video
  that is in the same playlist (it's already ordered).
- **Hard rule**: only suggest a video if it passes a minimum threshold
  (e.g. `score >= 1` — at least one shared tag). Otherwise return null —
  the feature should never auto-play a random unrelated video.

The scoring function lives in `db.rs` (or a new `auto_play.rs` module) and is
unit-tested with synthetic fixtures.

### D3 — What "related" means (and what it deliberately doesn't)

"Style" here is interpreted as **tags first, style second**. The current
library has no theme/mood/artist metadata — tags are the only style signal
available. The plan:

1. Shared tag match (primary).
2. Same codec/resolution/duration band as a secondary tiebreaker (which also
   groups "music vs. talk" without a dedicated field).
3. NOT: thumbnail similarity, audio fingerprinting, or classification of
   "music vs. interview" — that needs metadata that doesn't exist yet.

If the user wants richer "style" signals later, the right place is a new
`style` field on the Video row (or a tag-only regex over tags like
"music", "concert", "interview"). That is explicitly a phase 2.

### D4 — UI

- **Auto-play toggle** in the player controls / video meta panel: a
  checkbox or a small button "Auto-play" — persisted in `localStorage`
  (per-browser, not global). Disabled by default? Enabled? **Default:
  enabled**, because the user's stated goal is auto-play; the toggle stays
  available. (Open question below.)
- **End-of-video behavior**: on `ended`, if auto-play is on, fetch
  `/api/videos/:id/next`; play the returned video in place (same player,
  replace source). Show a tiny "Now playing after auto-play" toast/now-
  playing-bar state — honest, not a surprise.
- **Skip button**: a small "Next" button on the player (same as
  auto-play but on-demand) — useful even with auto-play off.
- **Prevent loops**: track recently-auto-played ids in-memory (session
  scope) and exclude them from the suggestions — otherwise the player can
  ping-pong "A→B→A→B".
- **Playlist playback view**: when the current playlist item ends, advance
  to the *next playlist item* (positional) — NOT tag-similarity — because
  the playlist is itself a deliberate order. Only fall back to tag-
  similarity when the playlist ends. This respects the distinction between
  "a playlist = intentional order" and "a video in the library = the next
  suggestible video".

### D5 — Where the code lives

- `src/auto_play.rs` (new module) — `suggest_next(db, current_video_id) -> Option<u64>`.
- `src/server.rs` — `GET /api/videos/:id/next` route (not admin-only; read
  is anonymous — same as `/api/videos/:id`).
- `static/app.js` — wire the `ended` handler + a "Next" button + the toggle.
- `static/index.html` — add the toggle + button next to the play controls.
- `static/style.css` — matching button/toggle styling.
- `tests/` — unit test for `suggest_next` (tag similarity, favorite bonus,
  no self-exclude, minimum threshold, exclude recently-played).

## Phases

### Phase 1 — Scoring (backend)

1. Implement `suggest_next()` in a new module with the scoring algorithm.
2. Unit tests for the scoring function (synthetic fixtures).
3. Wire `GET /api/videos/:id/next` returning `{"video_id": u64 | null}`.
4. Session-scoped loop prevention (exclude the current video and the last
   one auto-played) — state kept in-process; no persistence needed.

### Phase 2 — UI (end-to-end)

1. Add auto-play toggle to the video player + video meta panel.
2. On `ended`: if auto-play on, fetch next, play in place, show a "Now
   playing" hint.
3. Add a "Next" button (manual skip) next to play controls.
4. In playlist playback view: advance to the next playlist item on `ended`;
   only fall back to tag-similarity when the playlist ends.
5. Exclude the just-played video and the previous auto-played video from
   suggestions (in-memory session set) — prevents ping-pong loops.

### Phase 3 — Hardening

1. Integration test: end-to-end via `/api/videos/:id/next` against a small
   seeded library (same tags + a non-related video).
2. UI tour on the NAS (video view + playlist playback view).
3. Docs: README section "Auto-play", PLAN.md entry.

## Open questions (to confirm with the user)

1. **Default toggle state** — enabled or disabled? Enabled means auto-play
   is on by default, which may be surprising for a quick demo. Default
   recommendation: **enabled** (the issue's stated goal), togglable per
   browser.
2. **Scope of the suggestion** — should auto-play live only in the
   standalone video view, or also in the playlist playback view? Plan says
   playlist uses positional advance + tag-similarity fallback; confirm
   that's the right behavior.
3. **"Style" beyond tags** — should we add a `style` field (music /
   talk / etc.) to the Video model so the scoring can use it directly, or
   rely on tags alone? Tags are zero-cost; a new field requires a schema
   migration + ingest-time population. Recommend **tags-only for auto-play
   in Phase 1**; defer the `style` field to a later issue.
4. **How to track recently-played videos** — should loop-prevention state
   persist across browser sessions (localStorage) or stay in-memory (page
   session)? Recommend in-memory + a small localStorage fallback.

## Acceptance criteria

- `/api/videos/:id/next` returns a valid related video or null.
- Playing a music video ends → next music-related video plays automatically
  (or playback stops with a clear "No suggestions" hint — never a random
  unrelated video).
- Playlist playback view advances to the next item; falls back to tags at
  the end.
- Ping-pong loops are prevented (the just-played video is never suggested
  again within the same session).
- Unit tests + integration tests green; clippy clean; UI verified on NAS.

## Risks

- **Ping-pong loops** (A plays B, then A again): mitigated by session-scoped
  exclusion + a hard recommendation threshold.
- **"Not enough evidence"**: a library with 5 videos that share 1 tag
  produces a suggestion — that's honest behavior, but the plan makes it
  visible (e.g. surface the score in the response) so users can judge.
- **False "music" associations**: tags are self-reported by the user;
  mislabeled videos auto-play mislabeled music. That's acceptable and
  documented — not auto-tagging.
