// State
let videos = [];
let playlists = [];
let currentVideo = null;
let currentPlaylist = null;
let filteredVideos = [];
let hls = null;
let session = { authenticated: false };
let settings = null;
let selectedIds = new Set();
let sortState = { by: "date", order: "desc" };
let favFilter = false;
let queue = [];
let speakers = [];
let castVolume = 50;
// Whether the cast panel below the player is open.
let castPanelOpen = false;

// Elements
const links = document.querySelectorAll(".tab-link");
const tabs = document.querySelectorAll(".tab");

// Home tab to highlight (and return to) when a detail view is active.
const AppLogic = window.AppLogic;

function activate(name) {
    const homeForDetail = AppLogic.homeForTab(name);
    links.forEach((l) => l.classList.toggle("active", l.dataset.tab === homeForDetail));
    tabs.forEach((t) => t.classList.toggle("active", t.id === "tab-" + name));
    // Persist the home tab so a refresh lands back on the same section
    // instead of on a blank page. Detail views (video/playback) restore to
    // their home on refresh.
    try {
        sessionStorage.setItem("active_tab", homeForDetail);
    } catch (e) {}
    if (name === "library") {
        renderLibrary();
        loadTagsAndFolders();
    }
    if (name === "playlist") loadPlaylists();
    if (name === "queue") loadConversionQueue();
    if (name === "admin") renderAdmin();
    updateDeleteButtons();
}

links.forEach((l) => {
    l.addEventListener("click", (e) => {
        e.preventDefault();
        activate(l.dataset.tab);
    });
});

// Back arrows (detail views return to their home tab).
document.getElementById("back-to-library").addEventListener("click", () => activate("library"));
document.getElementById("back-to-playlists").addEventListener("click", () => activate("playlist"));

// Logo links back to the home (Library) page (#10).
document.getElementById("logo-home").addEventListener("click", (e) => {
    e.preventDefault();
    activate("library");
});

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function esc(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) =>
        ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c])
    );
}

function formatDuration(d) {
    if (!d) return "0:00";
    const m = Math.floor(d / 60);
    const s = Math.floor(d % 60);
    return m + ":" + (s < 10 ? "0" : "") + s;
}

function formatBytes(n) {
    if (!n) return "0 B";
    const u = ["B", "KB", "MB", "GB"];
    let i = 0;
    while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
    return n.toFixed(1) + " " + u[i];
}

async function fetchJson(url) {
    const r = await fetch(url);
    if (!r.ok) throw new Error("HTTP " + r.status);
    return r.json();
}

// ---------------------------------------------------------------------------
// Player helpers (shared by the single-video and playlist views)
// ---------------------------------------------------------------------------

function renderVideoMeta(metaEl, v) {
    let html =
        "<p>Duration: " + formatDuration(v.duration) + "</p>" +
        "<p>Resolution: " + esc(v.resolution) + "</p>" +
        "<p>Codec: " + esc(v.codec) + "</p>";
    if (v.size) html += "<p>Size: " + formatBytes(v.size) + "</p>";
    if (v.bitrate) html += "<p>Bitrate: " + (v.bitrate / 1000).toFixed(0) + " kbps</p>";
    metaEl.innerHTML = html;
}

function loadPlayer(playerEl, v, metaEl) {
    if (!v.m3u8) {
        playerEl.style.display = "none";
        if (playerEl.id === "video-player") {
            document.getElementById("video-controls").style.display = "none";
        }
        metaEl.innerHTML +=
            "<p style='color:#ff5d5d;'>Not playable (conversion failed or unsupported codec).</p>";
        return;
    }
    if (hls) { hls.destroy(); hls = null; }
    playerEl.style.display = "block";
    if ( playerEl.id === "video-player" ) {
        document.getElementById("video-controls").style.display = "flex";
    }
    if (typeof Hls !== "undefined" && Hls.isSupported()) {
        hls = new Hls({ hlsPlayOnMuted: true });
        hls.loadSource(v.m3u8);
        hls.attachMedia(playerEl);
    } else if (playerEl.canPlayType("application/vnd.apple.mpegurl")) {
        playerEl.src = v.m3u8;
    } else {
        metaEl.innerHTML +=
            "<p style='color:#ff5d5d;'>HLS not supported in this browser.</p>";
    }
    playerEl.load();
}

// ── Auto-play (#25) ──
// Tag-similarity suggestion via the server's /api/videos/:id/next endpoint.
// Loop prevention: an in-memory session set of recently-played ids (never
// re-suggested). The toggle persists to localStorage as a user preference.
let autoPlayEnabled = false;
try { autoPlayEnabled = localStorage.getItem("auto-play-enabled") === "1"; } catch (e) {}
const recentlyPlayed = new Set();

function loadAutoPlayToggle() {
    const t = document.getElementById("auto-play-toggle");
    if (t) t.checked = autoPlayEnabled;
}

function setAutoPlayEnabled(v) {
    autoPlayEnabled = !!v;
    try { localStorage.setItem("auto-play-enabled", v ? "1" : "0"); } catch (e) {}
    const t = document.getElementById("auto-play-toggle");
    if (t) t.checked = !!v;
}

function markRecentlyPlayed(id) {
    recentlyPlayed.add(id);
    // Cap the set — forget the oldest entries.
    while (recentlyPlayed.size > 10) {
        const first = recentlyPlayed.values().next().value;
        recentlyPlayed.delete(first);
    }
}

function suggestNextFor(id) {
    return fetchJson("/api/videos/" + id + "/next")
        .then(function (j) { return (j && typeof j.video_id === "number") ? j.video_id : null; })
        .catch(function () { return null; });
}

function showVideoNextHint(msg) {
    const hint = document.getElementById("video-next-hint");
    if (!hint) return;
    hint.textContent = msg;
    hint.style.display = "block";
}

function hideVideoNextHint() {
    const hint = document.getElementById("video-next-hint");
    if (hint) { hint.textContent = ""; hint.style.display = "none"; }
}

// Video view: suggest the next video and play it if one qualifies.
function videoViewSuggestion(id) {
    markRecentlyPlayed(id);
    suggestNextFor(id).then(function (nid) {
        if (!nid || recentlyPlayed.has(nid)) {
            showVideoNextHint("No suggestion — nothing tag-similar.");
            return;
        }
        hideVideoNextHint();
        loadVideo(nid);
    });
}

// Playback view: advance to the next item positionally (playlist order),
// with a tag-similarity fallback at the end of the playlist.
function advancePlayback() {
    const listEl = document.getElementById("playback-list");
    const items = listEl ? listEl.querySelectorAll(".playback-item") : [];
    let idx = -1;
    items.forEach(function (el, i) {
        if (el.classList.contains("active")) idx = i;
    });
    if (idx >= 0 && idx + 1 < items.length) {
        markRecentlyPlayed(parseInt(items[idx].dataset.id, 10));
        playPlaybackItem(items[idx + 1]);
        return;
    }
    // End of playlist: fall back to a tag-similar video (like the video view).
    const currentId = currentPlayingCtx && currentPlayingCtx.kind === "playback"
        ? currentPlayingCtx.videoId : null;
    if (!currentId) return;
    markRecentlyPlayed(currentId);
    suggestNextFor(currentId).then(function (nid) {
        if (!nid || recentlyPlayed.has(nid)) return;
        activate("video");
        loadVideo(nid);
    });
}

// wire buttons once
document.getElementById("auto-play-toggle").addEventListener("change", function () {
    setAutoPlayEnabled(this.checked);
});
document.getElementById("video-next-btn").addEventListener("click", function () {
    if (!currentVideo) return;
    hideVideoNextHint();
    videoViewSuggestion(currentVideo.id);
});
document.getElementById("playback-next-btn").addEventListener("click", function () {
    if (!currentPlaylist) return;
    advancePlayback();
});

// ── Minimized "Now playing" bar (#26) ──
// A floating control in the bottom-right corner so the user can return to a
// playing (or paused) video instead of losing it by navigating away.
let currentPlayingCtx = null;   // { kind: "video"|"playback", videoId }

function setCurrentPlayingCtx(kind, videoId) {
    currentPlayingCtx = videoId ? { kind, videoId } : null;
    updateNowPlayingBar();
}

function getActivePlayer() {
    if (!currentPlayingCtx) return null;
    return currentPlayingCtx.kind === "video"
        ? document.getElementById("video-player")
        : document.getElementById("playback-player");
}

function getActiveVideoTitle() {
    if (!currentPlayingCtx) return "";
    const videoId = currentPlayingCtx.videoId;
    if (currentPlayingCtx.kind === "video") {
        const v = videos.find((x) => x.id === videoId);
        return v ? v.title : "";
    }
    if (currentPlaylist && currentPlaylist.items) {
        const item = currentPlaylist.items.find((x) => x.video_id === videoId);
        return item ? item.title : "";
    }
    return "";
}

function updateNowPlayingBar() {
    const bar = document.getElementById("now-playing-bar");
    if (!bar) return;
    if (!currentPlayingCtx) { bar.style.display = "none"; return; }
    const player = getActivePlayer();
    const title = getActiveVideoTitle();
    const titleEl = document.getElementById("now-playing-title");
    if (titleEl) titleEl.textContent = title || "(untitled)";
    const playing = !!(player && !player.paused && !player.ended);
    const btn = document.getElementById("now-playing-toggle");
    if (btn) btn.textContent = playing ? "Pause" : "Play";
    bar.style.display = "flex";
}

function backToPlayerFromBar() {
    if (!currentPlayingCtx) return;
    if (currentPlayingCtx.kind === "video") activate("video");
    else activate("playback");
    updateNowPlayingBar();
}

function wireNowPlayingBar(player, kind) {
    if (player.__nowPlayingWired) return;
    player.__nowPlayingWired = true;
    player.addEventListener("play", () => {
        // Re-read the id at event time so a re-load in the same view still
        // returns the correct video.
        if (currentPlayingCtx && currentPlayingCtx.kind === kind) {
            setCurrentPlayingCtx(kind, currentPlayingCtx.videoId);
        }
        updateNowPlayingBar();
    });
    player.addEventListener("pause", () => updateNowPlayingBar());
    player.addEventListener("ended", () => updateNowPlayingBar());
    player.addEventListener("loadedmetadata", () => updateNowPlayingBar());
}

// wire buttons once
document.getElementById("now-playing-back").addEventListener("click", backToPlayerFromBar);
document.getElementById("now-playing-toggle").addEventListener("click", function () {
    const player = getActivePlayer();
    if (!player) return;
    if (player.paused || player.ended) { player.play(); }
    else { player.pause(); }
    updateNowPlayingBar();
});

// Scale the player to fit its container while preserving aspect ratio.
// In fill mode the wrap CSS handles sizing (object-fit cover), so this
// is a no-op there.
function fitVideo(player) {
    if (!player || player.style.display === "none") return;
    const wrap = player.parentElement;
    if (!wrap || wrap.classList.contains("fill-active")) return;
    const containerWidth = wrap.clientWidth || window.innerWidth;
    const availableHeight = window.innerHeight * 0.78;
    const width = AppLogic.fitWidth(
        containerWidth,
        player.videoWidth || 0,
        player.videoHeight || 0,
        availableHeight
    );
    if (width === "100%") {
        player.style.width = "100%";
        player.style.marginLeft = "";
        player.style.marginRight = "";
    } else {
        player.style.width = width;
        player.style.marginLeft = "auto";
        player.style.marginRight = "auto";
    }
}

// ---------------------------------------------------------------------------
// Library
// ---------------------------------------------------------------------------

function renderLibraryCards() {
    const el = document.getElementById("library");
    // Folder cards first (file-manager style), then the video cards.
    const folderCards = AppLogic.childFolders(foldersData, currentFolder).map(folderCardHtml).join("");
    const cards = filteredVideos.map(function (v) {
        const badge = v.m3u8 ? "" : "<div class='card-badge'>Not playable</div>";
        const checked = selectedIds.has(v.id) ? "checked" : "";
        const fav = v.favorite ? "active" : "";
        return "<div class='card' data-id='" + v.id + "' draggable='true'>" +
            "<label class='card-checkbox-label'>" +
                "<input type='checkbox' class='card-checkbox' value='" + v.id + "'>" + checked +
            "</label>" +
            "<span class='fav-star' data-fav='" + v.id + "'>" + (v.favorite ? "\u2605" : "\u2606") + "</span>" +
            "<img src='" + (v.thumbnail || "/static/thumbnail/default.jpg") + "' alt='' loading='lazy'>" +
            badge +
            "<div class='card-title'>" + esc(v.title) + "</div>" +
            "<div class='card-sub'>" + formatDuration(v.duration) + " \u00b7 " + esc(v.codec) + "</div>" +
        "</div>";
    }).join("");
    el.innerHTML = folderCards + cards;
    const emptyEl = document.getElementById("empty");
    // The grid counts as non-empty when it holds folder cards too.
    if ((!filteredVideos || filteredVideos.length === 0) && AppLogic.childFolders(foldersData, currentFolder).length === 0) {
        const unfiledCount = videos.filter(function (v) { return v.folder_id == null; }).length;
        if (currentFolder !== null) {
            emptyEl.textContent = "This folder is empty.";
        } else if (unfiledCount > 0) {
            emptyEl.textContent = "No videos match your search.";
        } else if (videos.length > 0) {
            emptyEl.textContent = "Everything is filed — open a folder above to browse.";
        } else {
            emptyEl.textContent = "No videos yet. Add a watch dir in Admin and import a YouTube video.";
        }
        emptyEl.style.display = "block";
    } else {
        emptyEl.style.display = "none";
    }
    // Video cards only — folder cards have their own click/drop wiring below.
    el.querySelectorAll(".card:not(.folder-card)").forEach(function (card) {
        card.addEventListener("click", function (e) {
            // Don't trigger navigation when the checkbox or favorite star is clicked.
            if (e.target.classList.contains("card-checkbox") || e.target.classList.contains("fav-star")) return;
            loadVideo(parseInt(card.dataset.id));
        });
        // Drag a card onto a folder card (or the Library crumb) to file it.
        card.addEventListener("dragstart", function (e) {
            if (e.dataTransfer) {
                e.dataTransfer.setData("text/plain", card.dataset.id);
                e.dataTransfer.effectAllowed = "move";
            }
            card.classList.add("dragging");
            // Highlight every legal drop zone while the drag is in flight.
            document.body.classList.add("dragging-video");
        });
        card.addEventListener("dragend", function () {
            card.classList.remove("dragging");
            document.body.classList.remove("dragging-video");
        });
    });
    el.querySelectorAll(".card-checkbox").forEach(function (cb) {
        cb.addEventListener("change", function () {
            const id = parseInt(cb.value);
            if (cb.checked) selectedIds.add(id);
            else selectedIds.delete(id);
            updateSelectedCount();
        });
    });
    el.querySelectorAll(".fav-star").forEach(function (star) {
        star.addEventListener("click", function (e) {
            e.stopPropagation();
            const id = parseInt(star.dataset.fav);
            toggleFavorite(id);
        });
    });
    // Folder cards: click navigates in, drag-and-drop files videos into them,
    // and admins get rename/delete actions.
    el.querySelectorAll(".folder-card").forEach(function (card) {
        card.addEventListener("click", function (e) {
            if (e.target.closest(".tag-action-btn")) return;
            navigateToFolder(parseInt(card.dataset.folder));
        });
        card.addEventListener("dragover", function (e) {
            e.preventDefault();
            e.dataTransfer.dropEffect = "move";
            card.classList.add("drop-target");
        });
        card.addEventListener("dragleave", function (e) {
            // Only clear the highlight when the cursor truly leaves the card.
            // Crossing onto a child (thumbnail, title, action button) fires
            // dragleave with relatedTarget = that child; clearing there flickers
            // the blue box. See AppLogic.dropTargetLeaveClears.
            if (!AppLogic.dropTargetLeaveClears(e.relatedTarget, card)) return;
            card.classList.remove("drop-target");
        });
        card.addEventListener("drop", function (e) {
            e.preventDefault();
            card.classList.remove("drop-target");
            const videoId = parseInt(e.dataTransfer.getData("text/plain"));
            if (!videoId) return;
            moveVideoToFolder(videoId, parseInt(card.dataset.folder));
        });
    });
    el.querySelectorAll(".folder-card .tag-action-btn").forEach(function (btn) {
        btn.addEventListener("click", function (e) {
            e.stopPropagation();
            folderAction(btn.dataset.action, parseInt(btn.dataset.id));
        });
    });
    updateSelectedCount();
}

function toggleFavorite(id) {
    fetch("/api/videos/" + id + "/favorite", { method: "POST" }).then(function () {
        // Re-render to update the star and filters.
        applyFilters();
    }).catch(function () {});
}

// One folder card in the library grid — the first video's thumbnail (or a
// folder glyph), the name, and the direct video count. Admins get rename and
// delete buttons; the card itself navigates into the folder on click.
function folderCardHtml(f) {
    const first = videos.find(function (v) { return v.folder_id === f.id; });
    const visual = first && first.thumbnail
        ? "<img src='" + esc(first.thumbnail) + "' alt='' loading='lazy'>"
        : "<div class='folder-card-glyph'>&#128193;</div>";
    const actions = session.authenticated
        ? "<div class='folder-card-actions'>" +
            "<button type='button' class='tag-action-btn' data-action='rename' data-id='" + f.id + "' title='Rename folder'>&#9998;</button>" +
            "<button type='button' class='tag-action-btn' data-action='delete' data-id='" + f.id + "' title='Delete folder'>&#10008;</button>" +
          "</div>"
        : "";
    return "<div class='card folder-card' data-folder='" + f.id + "'>" +
        visual +
        actions +
        "<div class='card-title'>" + esc(f.name) + "</div>" +
        "<div class='card-sub'>" + f.count + " video" + (f.count === 1 ? "" : "s") + "</div>" +
    "</div>";
}

function renderLibrary() {
    updateSyncStatus("Syncing\u2026");
    const qs = new URLSearchParams({ sort: sortState.by, order: sortState.order }).toString();
    fetchJson("/api/videos?" + qs).then((data) => {
        videos = data;
        applyFilters();
        renderBreadcrumb();
        updateSyncStatus("Synced " + new Date().toLocaleTimeString());
        loadQueue();
    }).catch(() => {
        updateSyncStatus("Sync error");
    });
}

function loadQueue() {
    fetchJson("/api/queue").then(function (j) {
        queue = j.queue || [];
        renderQueue();
    }).catch(function () {});
}

// -------------------------------------------------------------------------------
// YouTube import queue (Conversion Queue page)
// -------------------------------------------------------------------------------

function loadConversionQueue() {
    fetchJson("/api/notifications").then(function (payload) {
        const inFlight = (payload && payload.in_flight) || [];
        const notifications = (payload && payload.notifications) || [];
        renderConversionQueue(inFlight, notifications);
    }).catch(function () {
        renderConversionQueue([], []);
    });
}

// The server persists done-dismissals server-side; the client renders rows
// as returned (dismissed done rows are excluded by the server).

function renderConversionQueue(inFlight, notifications) {
    const list = document.getElementById("conversion-queue-list");
    const empty = document.getElementById("queue-empty");
    if (!list || !empty) return;

    // Merge in-flight entries (Downloading/Converting) and notification rows.
    const items = [];
    inFlight.forEach(function (j) {
        items.push({
            kind: "in_flight",
            id: j.id,
            video_id: j.video_id,
            job_id: j.id,
            title: j.title,
            url: j.url,
            status: j.status,
            progress_text: j.progress_text,
            progress_pct: j.progress_pct,
            error: j.error,
            source_exists: j.source_exists,
            source_path: j.source_path,
            remote: j.remote === true,
            remote_only: j.remote_only === true,
        });
    });
    (notifications || []).forEach(function (r) {
        items.push({
            kind: r.kind, // done | failed | cancelled | ...
            id: r.id,
            video_id: r.video_id,
            job_id: r.job_id,
            title: r.title,
            status: r.kind,
            progress_text: null,
            progress_pct: null,
            error: r.error,
            source_exists: r.source_exists,
            source_path: r.source_path,
            playable: r.playable,
            dismissed: r.dismissed,
            remote: r.remote === true,
        });
    });

    if (items.length === 0) {
        empty.style.display = "";
        list.innerHTML = "";
        return;
    }
    empty.style.display = "none";

    list.innerHTML = items.map(function (item) {
        const isInflight = item.kind === "in_flight";
        const status = (item.status || "unknown").toLowerCase();
        const isDownloading = status === "downloading";
        const isConverting = status === "converting";
        const isWaiting = status === "waiting";
        const isFailed = item.kind === "failed" || (status === "failed");
        const isCancelled = item.kind === "cancelled" || (status === "cancelled");
        const isDone = item.kind === "done" || (status === "done");
        const isDoneKind = item.kind === "done";

        const pct = (typeof item.progress_pct === "number") ? Math.round(item.progress_pct) : null;
        const raw = item.progress_text ? esc(item.progress_text) : "";

        const phase = isCancelled
            ? "Cancelled"
            : isWaiting
                ? "Waiting to convert"
                : isDownloading
                    ? (pct === null ? "Downloading…" : "Downloading " + pct + "%")
                    : isConverting
                        ? (pct === null ? "Converting…" : "Converting " + pct + "%")
                        : isDone
                            ? "Done"
                            : isFailed
                                ? "Failed"
                                : status;
        const phaseColor = isDoneKind ? "done" : (isFailed ? "failed" : (isCancelled ? "cancelled" : (isWaiting ? "waiting" : (isInflight ? "inflight" : "unknown"))));

        // Retry — only for failed/cancelled rows, with a Retry button.
        const hasRetry = (item.video_id && item.video_id > 0) || (item.job_id && item.job_id > 0);
        const retryBtn = (isFailed || isCancelled) && session.authenticated && hasRetry
            ? " <button class='small-btn' data-retry-video='" + (item.video_id || "") + "' data-retry-job='" + (item.job_id || "") + "' data-retry-notification='" + item.id + "'>Retry</button>"
            : "";

        // Delete — a destructive, confirm-before-delete action for failed/cancelled
        // rows (the same full-removal from Admin delete). Notifications rows carry id.
        const deleteBtn = (isFailed || isCancelled) && session.authenticated
            ? " <button class='small-btn cq-delete' data-delete-notification='" + item.id + "' title='Delete permanently (full cleanup)'>Delete</button>"
            : "";

        const cancelBtn = isInflight && item.remote_only !== true && session.authenticated
            ? " <button class='small-btn cq-cancel' data-cancel-job='" + (item.job_id || "") + "'>Cancel</button>"
            : "";

        const dismissBtn = isDoneKind && session.authenticated
            ? " <button class='small-btn cq-dismiss' data-dismiss-notification='" + item.id + "' title='Dismiss this done notification'>Dismiss</button>"
            : "";

        const bar = isInflight
            ? "<div class='cq-bar'><div class='cq-bar-fill' style='width:" + (pct || 0) + "%'></div></div>"
            : "";

        return "<li class='cq-item' data-job-id='" + (item.video_id || item.job_id || "") + "'>" +
            "<span class='cq-title'>" + esc(item.title || "(untitled)") + "</span>" +
            "<span class='cq-status cq-" + phaseColor + "'>" + esc(phase) + "</span>" +
            (item.remote ? "<span class='cq-remote-badge' title='File queued for remote compute'>remote</span>" : "") +
            bar +
            (raw ? "<div class='cq-progress'>" + raw + "</div>" : "") +
            (isFailed && item.error ? "<div class='cq-error'>" + esc(item.error) + "</div>" : "") +
            retryBtn +
            deleteBtn +
            cancelBtn +
            dismissBtn +
        "</li>";
    }).join("");

    // Retry — video-backed retry goes through /api/videos/:id/retry-conversion;
    // orphan jobs go through /api/queue/jobs/:id/retry. For video rows that are
    // orphan-keyed (stale/cancelled-orphan), fall through to the queue endpoint.
    list.querySelectorAll("[data-retry-video], [data-retry-job]").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const jobId = btn.dataset.retryJob;
            const vid = parseInt(btn.dataset.retryVideo, 10);
            const notifId = parseInt(btn.dataset.retryNotification, 10);
            btn.disabled = true;
            let url;
            if (jobId) {
                url = "/api/queue/jobs/" + jobId + "/retry";
            } else if (vid && !isNaN(vid) && vid > 0) {
                // Video-backed row — direct retry against the video. The queue
                // path is used only when a job_id is present (orphan job).
                url = "/api/videos/" + vid + "/retry-conversion";
            } else if (notifId) {
                // Orphan notification with no in-memory job — fall back to the
                // queue-jobs endpoint via the job id (if any).
                url = jobId ? "/api/queue/jobs/" + jobId + "/retry" : "";
            }
            if (!url) { return; }
            fetch(url, {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: "{}"
            }).then(function () {
                loadConversionQueue();
            }).catch(function () {
                btn.disabled = false;
            });
        });
    });

    // Delete — permanent notification removal (admin).
    list.querySelectorAll("[data-delete-notification]").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const notifId = parseInt(btn.dataset.deleteNotification, 10);
            const item = items.find(function (x) { return x.id === notifId; });
            if (!item) return;
            const confirmMsg = "Delete the notification for " + item.title + "?\n\n" +
                "This permanently removes the video and its generated artifacts (or the orphan notification and its files).";
            if (!confirm(confirmMsg)) return;
            btn.disabled = true;
            fetch("/api/notifications/" + notifId, {
                method: "DELETE",
                headers: { "Content-Type": "application/json" },
                body: "{}"
            }).then(function (r) {
                return r.ok ? r.json() : { error: "HTTP " + r.status };
            }).then(function (d) {
                if (d && d.error) {
                    alert("Delete failed: " + d.error);
                    btn.disabled = false;
                    return;
                }
                loadConversionQueue();
                if (typeof renderLibrary === "function") renderLibrary();
                if (typeof loadQueue === "function") loadQueue();
            }).catch(function () {
                alert("Delete failed: Network error");
                btn.disabled = false;
            });
        });
    });

    // Cancel — drop the in-flight job.
    list.querySelectorAll("[data-cancel-job]").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const jobId = btn.dataset.cancelJob;
            if (!jobId || !jobId.match(/^[0-9]+$/)) return;
            btn.disabled = true;
            fetch("/api/queue/jobs/" + jobId + "/cancel", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: "{}"
            }).then(function () {
                loadConversionQueue();
            }).catch(function () {
                btn.disabled = false;
            });
        });
    });

    // Dismiss — done-only: persist server-side; survives refreshes.
    list.querySelectorAll("[data-dismiss-notification]").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const notifId = btn.dataset.dismissNotification;
            if (!notifId) return;
            btn.disabled = true;
            fetch("/api/notifications/" + notifId + "/dismiss", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: "{}"
            }).then(function (r) {
                return r.ok ? r.json() : { error: "HTTP " + r.status };
            }).then(function (d) {
                if (d && d.error) {
                    alert("Dismiss failed: " + d.error);
                    btn.disabled = false;
                    return;
                }
                btn.classList.add("cq-dismiss");
                loadConversionQueue();
            }).catch(function () {
                btn.disabled = false;
            });
        });
    });
}

// Auto-refresh the queue while it has active jobs — re-fetch every 4s only
// while at least one job is actually downloading or converting.
setInterval(function () {
    const active = document.querySelectorAll("#conversion-queue-list li");
    let live = false;
    active.forEach(function (li) {
        const sel = li.querySelector(".cq-status");
        // Waiting rows count as live too — they transition to "converting"
        // once a worker claims them or the conversion slot frees up.
        if (sel && (sel.classList.contains("cq-inflight") || sel.classList.contains("cq-waiting"))) live = true;
    });
    if (live) {
        loadConversionQueue();
    }
}, 4000);

function renderQueue() {
    const section = document.getElementById("queue-section");
    const list = document.getElementById("queue-list");
    if (queue.length === 0) {
        section.style.display = "none";
        return;
    }
    section.style.display = "block";
    list.innerHTML = queue.map(function (v, i) {
        return "<li class='queue-item' data-id='" + v.id + "' data-pos='" + i + "'>" +
            "<span class='queue-item-title'>" + esc(v.title) + "</span>" +
            "<span class='sub'>" + formatDuration(v.duration) + "</span>" +
            "<button class='small-btn' data-remove-queue='" + v.id + "'>Remove</button>" +
        "</li>";
    }).join("");
    list.querySelectorAll(".queue-item").forEach(function (item) {
        item.addEventListener("click", function (e) {
            if (e.target.classList.contains("small-btn")) return;
            loadVideo(parseInt(item.dataset.id));
        });
    });
    list.querySelectorAll("[data-remove-queue]").forEach(function (btn) {
        btn.addEventListener("click", function (e) {
            e.stopPropagation();
            const id = parseInt(btn.dataset.removeQueue);
            fetch("/api/queue/" + id, { method: "DELETE" }).then(function () {
                loadQueue();
            });
        });
    });
}

function updateSyncStatus(text) {
    document.getElementById("sync-status").textContent = text;
}

function updateSelectedCount() {
    const el = document.getElementById("selected-count");
    if (el) el.textContent = selectedIds.size > 0 ? selectedIds.size + " selected" : "";
    const bulkBtn = document.getElementById("bulk-folder-btn");
    if (bulkBtn) {
        bulkBtn.style.display = selectedIds.size > 0 ? "inline-block" : "none";
        const countEl = document.getElementById("selected-count-btn");
        if (countEl) countEl.textContent = selectedIds.size;
    }
    const unfileBtn = document.getElementById("bulk-unfile-btn");
    if (unfileBtn) {
        unfileBtn.style.display = selectedIds.size > 0 ? "inline-block" : "none";
        const countEl = document.getElementById("unfile-count-btn");
        if (countEl) countEl.textContent = selectedIds.size;
    }
}

// "Select all" toggles every visible (filtered) video checkbox.
function toggleSelectAll(checked) {
    selectedIds.clear();
    if (checked) {
        filteredVideos.forEach(function (v) { selectedIds.add(v.id); });
    }
    document.querySelectorAll(".card-checkbox").forEach(function (cb) {
        cb.checked = checked;
    });
    updateSelectedCount();
}

document.getElementById("select-all").addEventListener("change", function (e) {
    toggleSelectAll(e.target.checked);
});

// Delete all selected videos (admin-only).
document.getElementById("delete-selected-btn").addEventListener("click", function () {
    if (!session.authenticated) return;
    if (selectedIds.size === 0) return;
    if (!confirm("Delete " + selectedIds.size + " video(s)?")) return;
    var err = document.getElementById("delete-selected-error");
    var ids = Array.from(selectedIds);
    var pending = ids.length;
    var failed = [];
    ids.forEach(function (id) {
        fetch("/api/videos/" + id, { method: "DELETE" }).then(function (r) {
            if (r.ok) {
                selectedIds.delete(id);
            } else {
                failed.push(id);
                r.json().catch(function () { return {}; }).then(function (d) {
                    if (err && d.error) err.textContent = "Delete failed: " + d.error;
                });
            }
            pending--;
            if (pending === 0) {
                if (failed.length && !err.textContent) {
                    err.textContent = failed.length + " video(s) could not be deleted.";
                }
                if (!failed.length && err) err.textContent = "";
                renderLibrary();
                loadTagsAndFolders();
            }
        });
    });
});

// ---------------------------------------------------------------------------
// Tags + Folders (Library management)
// ---------------------------------------------------------------------------

let activeTag = null;
let tagsData = [];
let foldersData = [];
// Folder navigation state (file-manager style): null = root view (top-level
// folder cards + unfiled videos), otherwise the id of the folder being viewed.
let currentFolder = null;

function loadTagsAndFolders() {
    fetchJson("/api/tags").then(function (list) {
        tagsData = list || [];
        renderTagsBar();
    }).catch(function () {
        tagsData = [];
        renderTagsBar();
    });
    loadFolders();
}

function loadFolders() {
    fetchJson("/api/folders").then(function (list) {
        foldersData = list || [];
        // If the folder being viewed was deleted (e.g. in another tab), fall
        // back to the root view.
        if (currentFolder !== null && !foldersData.some(function (f) { return f.id === currentFolder; })) {
            currentFolder = null;
        }
        renderBreadcrumb();
        applyFilters();
    }).catch(function () {
        foldersData = [];
        renderBreadcrumb();
    });
}

function renderTagsBar() {
    const el = document.getElementById("tags-bar");
    if (!el) return;
    if (!tagsData || tagsData.length === 0) {
        el.innerHTML = "<span class='tags-empty'>No tags yet</span>";
        return;
    }
    el.innerHTML = tagsData.map(function (t) {
        const cls = activeTag === t.name ? "tag-chip active" : "tag-chip";
        return "<span class='" + cls + "' data-tag='" + esc(t.name) + "'>" +
            "<button type='button' class='tag-chip-toggle' data-tag='" + esc(t.name) + "'>" +
                esc(t.name) + " <span class='tag-count'>" + t.count + "</span>" +
            "</button>" +
            (session.authenticated ?
                "<span class='tag-actions'>" +
                    "<button type='button' class='tag-action-btn' data-action='rename' data-tag='" + esc(t.name) + "' title='Rename tag'>&#9998;</button>" +
                    "<button type='button' class='tag-action-btn' data-action='merge' data-tag='" + esc(t.name) + "' title='Merge tag'>&#8666;</button>" +
                    "<button type='button' class='tag-action-btn' data-action='delete' data-tag='" + esc(t.name) + "' title='Delete tag'>&#10008;</button>" +
                "</span>"
            : "") +
        "</span>";
    }).join("");
    el.querySelectorAll(".tag-chip-toggle").forEach(function (chip) {
        chip.addEventListener("click", function () {
            const tag = chip.dataset.tag;
            activeTag = activeTag === tag ? null : tag;
            applyFilters();
            renderTagsBar();
        });
    });
    el.querySelectorAll(".tag-action-btn").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const tag = btn.dataset.tag;
            const action = btn.dataset.action;
            if (action === "delete") {
                if (!confirm("Delete tag '" + tag + "'? Videos will lose this tag.")) return;
                dropTagFromName(tag);
            } else if (action === "rename") {
                const newName = prompt("Rename '" + tag + "' to:", tag);
                if (newName && newName.trim() && newName.trim() !== tag) renameTag(tag, newName.trim());
            } else if (action === "merge") {
                const newName = prompt("Merge '" + tag + "' into which tag?", tag);
                if (newName && newName.trim()) mergeTag(tag, newName.trim());
            }
        });
    });
}

function dropTagFromName(name) {
    if (!session.authenticated) return;
    if (!confirm("Delete tag '" + name + "'? Videos will lose this tag.")) return;
    fetch("/api/tags/" + encodeURIComponent(name), { method: "DELETE" }).then(function (r) {
        if (r.ok) {
            loadTagsAndFolders();
            applyFilters();
        }
    }).catch(function () {});
}

function renameTag(oldName, newName) {
    if (!session.authenticated) return;
    fetch("/api/tags/rename", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ old: oldName, new: newName }),
    }).then(function (r) {
        if (r.ok) {
            loadTagsAndFolders();
            applyFilters();
        }
    }).catch(function () {});
}

function mergeTag(oldName, newName) {
    if (!session.authenticated) return;
    fetch("/api/tags/merge", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ old: oldName, new: newName }),
    }).then(function (r) {
        if (r.ok) {
            loadTagsAndFolders();
            applyFilters();
        }
    }).catch(function () {});
}

// --- Folders ----------------------------------------------------------------

// Breadcrumb: Library › parent › … › current folder. Clicking a crumb
// navigates there; "Library" doubles as the drop target that takes videos out
// of folders.
function renderBreadcrumb() {
    const el = document.getElementById("folder-breadcrumb");
    if (!el) return;
    // Chain from the root down to the current folder.
    const chain = AppLogic.folderBreadcrumbChain(foldersData, currentFolder);
    let html = "<button type='button' class='crumb" + (currentFolder === null ? " active" : "") + "' data-folder=''>Library</button>";
    chain.forEach(function (f, i) {
        const isLast = i === chain.length - 1;
        html += "<span class='crumb-sep'>\u203A</span>" +
            "<button type='button' class='crumb" + (isLast ? " active" : "") + "' data-folder='" + f.id + "'>" +
            esc(f.name) + "</button>";
    });
    el.innerHTML = html;

    el.querySelectorAll(".crumb").forEach(function (btn) {
        btn.addEventListener("click", function () {
            const raw = btn.dataset.folder;
            navigateToFolder(raw === "" ? null : parseInt(raw));
        });
    });

    // Dropping a video on the breadcrumb bar takes it out of any folder. The
    // whole bar is the drop target (not just the small "Library" button) so
    // the drag has a comfortable zone to land in.
    const rootCrumb = el.querySelector(".crumb[data-folder='']");
    el.addEventListener("dragover", function (e) {
        e.preventDefault();
        e.dataTransfer.dropEffect = "move";
        if (rootCrumb) rootCrumb.classList.add("drop-target");
    });
    el.addEventListener("dragleave", function (e) {
        if (!AppLogic.dropTargetLeaveClears(e.relatedTarget, el)) return;
        if (rootCrumb) rootCrumb.classList.remove("drop-target");
    });
    el.addEventListener("drop", function (e) {
        e.preventDefault();
        if (rootCrumb) rootCrumb.classList.remove("drop-target");
        const videoId = parseInt(e.dataTransfer.getData("text/plain"));
        if (!videoId) return;
        moveVideoToFolder(videoId, null);
    });
}

// Enter a folder (id) or go back to the root view (null).
function navigateToFolder(id) {
    if (id === currentFolder) return;
    currentFolder = id;
    applyFilters();
    renderBreadcrumb();
}

// Rename or delete a folder from its card's action buttons (admin only).
function folderAction(action, id) {
    const folder = foldersData.find(function (f) { return f.id === id; });
    const name = folder ? folder.name : String(id);
    if (action === "rename") {
        const newName = prompt("Rename folder '" + name + "' to:", name);
        if (newName === null) return;
        const trimmed = newName.trim();
        if (!trimmed || trimmed === name) return;
        fetch("/api/folders/" + id, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ name: trimmed }),
        }).then(function (r) {
            if (r.ok) loadFolders();
        }).catch(function () {});
    } else if (action === "delete") {
        if (!confirm("Delete folder '" + name + "' and everything inside it? Videos become unfiled — they are not deleted.")) return;
        fetch("/api/folders/" + id, { method: "DELETE" }).then(function (r) {
            if (!r.ok) return;
            // If we were viewing the deleted folder (or somewhere inside its
            // subtree), fall back to its parent — or the root if needed.
            const parentId = folder ? folder.parent_id : null;
            const wasInside = currentFolder === id || (folder && AppLogic.isDescendantOf(foldersData, currentFolder, id));
            if (wasInside) {
                currentFolder = parentId !== null && foldersData.some(function (f) { return f.id === parentId; })
                    ? parentId
                    : null;
            }
            loadFolders();
        }).catch(function () {});
    }
}



// Move a video into a folder (folder_id) or out of any folder (null). Open to
// every visitor — the folders hint in index.html is static for the same reason.
function moveVideoToFolder(videoId, folderId) {
    fetch("/api/videos/" + videoId + "/folder", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ folder_id: folderId }),
    }).then(function (r) {
        if (!r.ok) return;
        // Update local state, re-render, refresh folder counts.
        videos.forEach(function (v) {
            if (v.id === videoId) v.folder_id = folderId;
        });
        applyFilters();
        loadFolders();
    }).catch(function () {});
}

// Create a folder in the current view — inside a folder this makes a
// subfolder, at the root a top-level folder.
document.getElementById("folder-create-btn").addEventListener("click", function () {
    const input = document.getElementById("folder-name");
    const name = (input.value || "").trim();
    if (!name || !session.authenticated) return;
    fetch("/api/folders", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: name, parent_id: currentFolder }),
    }).then(function (r) {
        if (r.ok) {
            input.value = "";
            loadFolders();
        }
    }).catch(function () {});
});

// Create a folder from the current selection and file every selected video
// into it.
document.getElementById("bulk-folder-btn").addEventListener("click", function () {
    if (!session.authenticated) return;
    const ids = Array.from(selectedIds);
    if (ids.length === 0) return;
    const name = prompt("Folder name for selected videos:");
    if (!name || !name.trim()) return;
    // Created inside the current view (a subfolder when one is open).
    fetch("/api/folders", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: name.trim(), parent_id: currentFolder }),
    }).then(function (r) {
        return r.json();
    }).then(function (data) {
        const fid = data && data.id;
        if (!fid) return;
        return ids.reduce(function (chain, vid) {
            return chain.then(function () {
                return fetch("/api/videos/" + vid + "/folder", {
                    method: "POST",
                    headers: { "Content-Type": "application/json" },
                    body: JSON.stringify({ folder_id: fid }),
                });
            });
        }, Promise.resolve());
    }).then(function () {
        selectedIds.clear();
        updateSelectedCount();
        loadFolders();
        renderLibrary();
    }).catch(function () {});
});

// Take every selected video out of its folder (unfiled), the inverse of the
// "New folder from selection" bulk action and of dragging onto the Library bar.
document.getElementById("bulk-unfile-btn").addEventListener("click", function () {
    const ids = Array.from(selectedIds);
    if (ids.length === 0) return;
    Promise.all(ids.map(function (vid) {
        return fetch("/api/videos/" + vid + "/folder", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ folder_id: null }),
        });
    })).then(function () {
        selectedIds.clear();
        updateSelectedCount();
        loadFolders();
        renderLibrary();
    }).catch(function () {});
});

// Apply search/codec/favorite/tag filters plus the current folder view.
function applyFilters() {
    const q = document.getElementById("search-input").value.toLowerCase();
    const codec = document.getElementById("codec-filter").value.toLowerCase();
    const favOnly = document.getElementById("fav-filter").checked;
    filteredVideos = videos.filter(function (v) {
        const tagsArr = (v.tags || "").split(",").map(function (t) { return t.trim().toLowerCase(); }).filter(Boolean);
        return (!activeTag || tagsArr.includes(activeTag)) &&
            (v.title.toLowerCase().includes(q) ||
             v.description.toLowerCase().includes(q) ||
             v.tags.toLowerCase().includes(q)) &&
            (codec === "" || v.codec.toLowerCase().includes(codec)) &&
            (!favOnly || v.favorite) &&
            AppLogic.folderMatches(v, currentFolder);
    });
    renderLibraryCards();
}

// ---------------------------------------------------------------------------
// Single-video view
// ---------------------------------------------------------------------------

function loadVideo(id) {
    const v = videos.find((x) => x.id === id);
    if (!v) return;
    currentVideo = v;
    const errEl = document.getElementById("video-delete-error");
    if (errEl) errEl.textContent = "";
    document.getElementById("video-title").textContent = v.title;
    document.getElementById("video-placeholder").style.display = "none";
    const player = document.getElementById("video-player");
    const meta = document.getElementById("video-meta");
    const edit = document.getElementById("video-edit");
    meta.style.display = "block";
    edit.style.display = "block";
    renderVideoMeta(meta, v);
    document.getElementById("video-title-input").value = v.title;
    document.getElementById("video-desc").value = v.description || "";
    document.getElementById("video-tags").value = v.tags || "";
    // Favorite star button.
    document.getElementById("fav-btn").textContent = v.favorite ? "\u2605 Favorited" : "\u2606 Favorite";
    document.getElementById("fav-btn").onclick = function () {
        toggleFavorite(v.id);
        document.getElementById("fav-btn").textContent = v.favorite ? "\u2605 Favorited" : "\u2606 Favorite";
    };
    // Add to queue button.
    document.getElementById("queue-btn").onclick = function () {
        fetch("/api/queue", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ video_id: v.id })
        }).then(function () {
            loadQueue();
        });
    };
    // Clicking the title near the top begins editing it (#15).
    document.getElementById("video-title").onclick = function () {
        document.getElementById("video-title-input").focus();
        document.getElementById("video-edit").scrollIntoView({ block: "nearest" });
    };
    document.getElementById("save-video-btn").onclick = function () {
        fetch("/api/videos/" + v.id, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
                title: document.getElementById("video-title-input").value,
                description: document.getElementById("video-desc").value,
                tags: document.getElementById("video-tags").value,
            })
        }).then(() => {
            activate("library");
        });
    };
    // Fit/fill modes (#12). Fit = contain the video centered; Fill = let it
    // fill the available space (object-fit cover).
    const wrap = document.getElementById("video-wrap");
    const fitBtn = document.getElementById("fit-btn");
    const fillBtn = document.getElementById("fill-btn");
    function setFill(fill) {
        wrap.classList.toggle("fill-active", fill);
        fitBtn.classList.toggle("active", !fill);
        fillBtn.classList.toggle("active", fill);
        fitBtn.setAttribute("aria-pressed", String(!fill));
        fillBtn.setAttribute("aria-pressed", String(fill));
        // Clear inline sizing from the fit-mode logic; CSS handles filling.
        player.style.width = "";
        player.style.height = "";
        player.style.marginLeft = "";
        player.style.marginRight = "";
        player.style.objectFit = "";
        if (!fill) fitVideo(player);
    }
    wrap.classList.remove("fill-active");
    castPanelOpen = false;
    document.getElementById("fit-btn").onclick = function () { setFill(false); };
    document.getElementById("fill-btn").onclick = function () { setFill(true); };
    setFill(false);
    document.getElementById("delete-video-btn").onclick = function () {
        if (!session.authenticated) return;
        if (!confirm("Delete " + v.title + "?")) return;
        var err = document.getElementById("video-delete-error");
        if (err) err.textContent = "";
        fetch("/api/videos/" + v.id, { method: "DELETE" }).then(function (r) {
            if (r.ok) {
                activate("library");
                return;
            }
            // Keep the video visible and surface the failure (e.g. the file
            // could not be removed — likely a permissions problem).
            r.json().catch(function () { return {}; }).then(function (d) {
                if (err) err.textContent = "Delete failed: " + (d.error || "unknown error");
            });
        });
    };
    // Resume playback from last position (resume playback feature).
    player.addEventListener("loadedmetadata", function () {
        fitVideo(player);
        if (v.playback_position > 5) {
            player.currentTime = v.playback_position;
        }
    });
    // Save playback position when paused or ended.
    player.addEventListener("pause", function () {
        savePosition(v.id, player.currentTime);
    });
    player.addEventListener("ended", function () {
        savePosition(v.id, v.duration || 0);
    });
    loadPlayer(player, v, meta);
    fitVideo(player);
    wireNowPlayingBar(player, "video");
    setCurrentPlayingCtx("video", v.id);
    if (!player.__autoPlayWired) {
        player.__autoPlayWired = true;
        player.addEventListener("ended", function () {
            if (!autoPlayEnabled) return;
            videoViewSuggestion(v.id);
        });
    }
    updateDeleteButtons();
    updateCastSection();
    loadAutoPlayToggle();
    activate("video");
}

// ---------------------------------------------------------------------------
// UPnP/Sonos casting (Phase 2)
// ---------------------------------------------------------------------------

// The currently-castable video, in either the video view or the playback view.
function castableVideoId() {
    const castView = document.getElementById("playback-cast");
    if (castView && currentPlaylist && currentPlaylist.items) {
        const activeItem = document.querySelector(".playback-item.active");
        if (activeItem) {
            const id = parseInt(activeItem.dataset.id, 10);
            const item = currentPlaylist.items.find(function (x) { return x.video_id === id; });
            if (item) return item.video_id;
        }
    }
    if (currentVideo) return currentVideo.id;
    return null;
}

// Load the list of discovered UPnP renderers and populate the speaker select.
function loadSpeakers() {
    fetchJson("/api/speakers").then(function (j) {
        speakers = j.speakers || [];
        renderSpeakerLists();
    }).catch(function () {
        speakers = [];
        renderSpeakerLists();
    });
}

// Populate every cast panel's speaker select.
function renderSpeakerLists() {
    ["cast-speaker", "playback-cast-speaker"].forEach(function (id) {
        const el = document.getElementById(id);
        if (!el) return;
        if (speakers.length === 0) {
            el.innerHTML = '<option value="">No speakers found</option>';
            el.disabled = false;
            return;
        }
        el.innerHTML = speakers.map(function (s) {
            const status = s.online ? "" : " (offline)";
            return '<option value="' + esc(s.id) + '">' + esc(s.name) + status + "</option>";
        }).join("");
        el.disabled = false;
    });
    updateCastSection();
}

// Show/hide both cast panels and refresh the last-seen/btn state.
function updateCastSection() {
    ["video-cast", "playback-cast"].forEach(function (castId) {
        const cast = document.getElementById(castId);
        if (!cast) return;
        const isVideo = castId === "video-cast";
        const toggleId = isVideo ? "cast-toggle-btn" : "playback-cast-toggle";
        const btnId = isVideo ? "cast-btn" : "playback-cast-btn";
        const seenId = isVideo ? "cast-last-seen" : "playback-cast-last-seen";
        const speakerId = isVideo ? "cast-speaker" : "playback-cast-speaker";
        const hintId = isVideo ? "cast-hint" : "playback-cast-hint";
        const toggle = document.getElementById(toggleId);
        const btn = document.getElementById(btnId);
        const seenEl = document.getElementById(seenId);
        const hintEl = document.getElementById(hintId);
        const canCast = session.authenticated && !!castableVideoId();
        if (toggle) {
            toggle.style.display = canCast ? "" : "none";
            const open = !!(canCast && castPanelOpen);
            toggle.classList.toggle("active", open);
            toggle.setAttribute("aria-pressed", String(open));
        }
        const showPanel = canCast && castPanelOpen;
        if (!showPanel) {
            cast.style.display = "none";
            if (btn) btn.disabled = false;
            if (seenEl) seenEl.textContent = "";
            if (hintEl) hintEl.style.display = "none";
            return;
        }
        cast.style.display = "block";
        const el = document.getElementById(speakerId);
        const id = el ? el.value : "";
        const s = speakers.find(function (x) { return x.id === id; });
        if (seenEl) {
            seenEl.textContent = s
                ? "Last seen: " + ago(s.last_seen) + (s.online ? " — online" : " — offline")
                : "";
        }
        if (btn) btn.disabled = !s || !s.online;
        if (hintEl) {
            if (speakers.length === 0) {
                hintEl.textContent = "No speakers found — check that UPnP is enabled in Admin and the speakers are on the same LAN, then press Refresh.";
                hintEl.style.display = "";
            } else if (!s) {
                hintEl.textContent = "Select a speaker.";
                hintEl.style.display = "";
            } else if (!s.online) {
                hintEl.textContent = "Selected speaker is offline.";
                hintEl.style.display = "";
            } else {
                hintEl.style.display = "none";
            }
        }
    });
}

function ago(epochSeconds) {
    const now = Math.floor(Date.now() / 1000);
    const secs = Math.max(0, now - epochSeconds);
    if (secs < 60) return secs + "s ago";
    if (secs < 3600) return Math.floor(secs / 60) + "m ago";
    return Math.floor(secs / 3600) + "h ago";
}

// Wire up the volume slider display.
function updateCastVolumeDisplay() {
    document.getElementById("cast-volume-value").textContent = castVolume;
}

// Cast the current video's pre-baked audio to the selected speaker.
function castToSpeaker(prefix) {
    const isVideo = prefix === "video";
    const speakerEl = document.getElementById(isVideo ? "cast-speaker" : "playback-cast-speaker");
    const btnId = isVideo ? "cast-btn" : "playback-cast-btn";
    const errorId = isVideo ? "cast-error" : "playback-cast-error";
    const vidId = castableVideoId();
    const speakerId = speakerEl ? speakerEl.value : "";
    const errorEl = document.getElementById(errorId);
    const btn = document.getElementById(btnId);
    if (!speakerId) {
        if (errorEl) errorEl.textContent = "Select a speaker.";
        return;
    }
    if (!vidId) {
        if (errorEl) errorEl.textContent = "No video selected.";
        return;
    }
    const oldText = btn ? btn.textContent : "";
    if (btn) { btn.textContent = "Casting…"; btn.disabled = true; }
    if (errorEl) errorEl.textContent = "";
    fetch("/api/cast/" + encodeURIComponent(vidId) + "/" + encodeURIComponent(speakerId), {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ volume: castVolume })
    }).then(function (r) {
        if (!r.ok) {
            if (r.status === 401) throw new Error("Casting requires admin login — log in first.");
            if (r.status === 409) throw new Error("That speaker is offline — try another or wait for it to wake up.");
            throw new Error("HTTP " + r.status);
        }
        return r.json();
    }).then(function () {
        if (errorEl) { errorEl.textContent = "Casting to speaker."; errorEl.className = "success"; }
    }).catch(function (e) {
        if (errorEl) { errorEl.textContent = e.message; errorEl.className = "error"; }
    }).finally(function () {
        if (btn) btn.textContent = oldText;
        updateCastSection();
    });
}

// Force a fresh SSDP discovery pass via the server and refresh the lists.
function refreshSpeakers() {
    fetch("/api/speakers/refresh", { method: "POST" }).then(function (r) {
        if (r.status === 401) {
            document.getElementById("cast-error").textContent = "Casting requires admin login — log in first.";
            return;
        }
        return r.json();
    }).then(function (j) {
        if (!j || !j.speakers) return;
        speakers = j.speakers || [];
        renderSpeakerLists();
    }).catch(function () {
        loadSpeakers();
    });
}

function savePosition(id, position) {
    if (!position) return;
    fetch("/api/videos/" + id + "/position", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ position })
    }).catch(function () {});
}

// ---------------------------------------------------------------------------
// Playlist playback view
// ---------------------------------------------------------------------------

function loadPlaylistPlayback(id) {
    activate("playback");
    const placeholder = document.getElementById("playback-placeholder");
    placeholder.style.display = "block";
    fetchJson("/api/playlists/" + id).then(function (p) {
        currentPlaylist = p;
        document.getElementById("playback-title").textContent = p.name;
        const listEl = document.getElementById("playback-list");
        const placeholder = document.getElementById("playback-placeholder");
        const wrap = document.getElementById("playback-wrap");
        const items = p.items || [];
        if (items.length === 0) {
            placeholder.style.display = "block";
            wrap.style.display = "none";
            listEl.innerHTML = "";
            return;
        }
        placeholder.style.display = "none";
        wrap.style.display = "block";
        listEl.innerHTML = items.map(function (i) {
            return "<div class='playback-item' data-id='" + i.video_id + "'>" +
                "<span class='playback-item-title'>" + esc(i.title) + "</span>" +
                "<span class='sub'>" + formatDuration(i.duration) + "</span>" +
            "</div>";
        }).join("");
        listEl.querySelectorAll(".playback-item").forEach(function (item) {
            item.addEventListener("click", function () {
                playPlaybackItem(item);
            });
        });
        playPlaybackItem(listEl.querySelector(".playback-item"));
    });
}

function playPlaybackItem(itemEl) {
    const id = parseInt(itemEl.dataset.id);
    const item = currentPlaylist && currentPlaylist.items
        ? currentPlaylist.items.find(function (x) { return x.video_id === id; })
        : null;
    if (!item) return;
    const listEl = document.getElementById("playback-list");
    listEl.querySelectorAll(".playback-item").forEach(function (el) { el.classList.remove("active"); });
    itemEl.classList.add("active");
    const player = document.getElementById("playback-player");
    const meta = document.getElementById("playback-meta");
    const wrap = document.getElementById("playback-wrap");
    wrap.style.display = "block";
    meta.style.display = "block";
    renderVideoMeta(meta, item);
    loadPlayer(player, item, meta);
    fitVideo(player);
    wireNowPlayingBar(player, "playback");
    setCurrentPlayingCtx("playback", item.video_id);
    if (!player.__autoPlayWired) {
        player.__autoPlayWired = true;
        player.addEventListener("ended", function () {
            if (!autoPlayEnabled) return;
            advancePlayback();
        });
    }
}

// Add/remove controls, shown from the playback view.
function renderPlaylistManage(containerEl, playlistId) {
    const list = containerEl.querySelector(".manage-list");
    const addUrl = containerEl.querySelector(".manage-add-url");
    const addBtn = containerEl.querySelector(".manage-add-btn");
    fetchJson("/api/playlists/" + playlistId).then(function (p) {
        list.innerHTML = (p.items || []).map(function (i) {
            return "<div class='playlist-detail-item' data-id='" + i.video_id + "'>" +
                "<span class='playlist-detail-title'>" + esc(i.title) + "</span>" +
                "<button class='small-btn' data-remove='" + i.video_id + "'>Remove</button>" +
            "</div>";
        }).join("");
        list.querySelectorAll("[data-remove]").forEach(function (btn) {
            btn.addEventListener("click", function () {
                const vid = parseInt(btn.dataset.remove);
                fetch("/api/playlists/" + playlistId + "/videos/" + vid, { method: "DELETE" }).then(function () {
                    renderPlaylistManage(containerEl, playlistId);
                });
            });
        });
        addBtn.onclick = function () {
            const url = addUrl.value.trim();
            if (!url) return;
            fetch("/api/playlists/" + playlistId + "/videos", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ url: url })
            }).then(function () {
                renderPlaylistManage(containerEl, playlistId);
            });
        };
    });
}

document.getElementById("manage-playlist").addEventListener("click", function () {
    const manage = document.getElementById("playback-manage");
    const isHidden = manage.style.display === "none";
    manage.style.display = isHidden ? "block" : "none";
    if (isHidden && currentPlaylist) {
        renderPlaylistManage(manage, currentPlaylist.id);
    }
});

// ---------------------------------------------------------------------------
// Playlists (list)
// ---------------------------------------------------------------------------

function loadPlaylists() {
    fetchJson("/api/playlists").then((list) => {
        playlists = list;
        const el = document.getElementById("playlist-list");
        el.innerHTML = playlists.map((p) =>
            "<li class='playlist-item' data-id='" + p.id + "'>" +
            "<span class='playlist-name'>" + esc(p.name) + "</span>" +
            "<span class='playlist-count'>" + p.video_count + " video(s)</span>" +
            "</li>"
        ).join("");
        el.querySelectorAll(".playlist-item").forEach(function (item) {
            item.addEventListener("click", function () {
                loadPlaylistPlayback(parseInt(item.dataset.id));
            });
        });
    });
}

// ---------------------------------------------------------------------------
// Admin (login + dashboard)
// ---------------------------------------------------------------------------

function renderAdmin() {
    fetchJson("/api/session").then(function (j) {
        session = j;
        const login = document.getElementById("admin-login");
        const dashboard = document.getElementById("admin-dashboard");
        if (j.authenticated) {
            login.style.display = "none";
            dashboard.style.display = "block";
            renderAdminDashboard();
        } else {
            login.style.display = "block";
            dashboard.style.display = "none";
        }
        updateDeleteButtons();
    });
}

function renderAdminDashboard() {
    loadSettings();
    fetch("/api/version").then(function (r) {
        r.json().then(function (j) {
            document.getElementById("version-banner").textContent =
                j.version + " \u2014 " + (j.outdated ? "Update available: " + j.latest : "up to date");
        });
    });
}

// Load the current settings and populate the form fields.
function loadSettings() {
    fetchJson("/api/settings").then(function (s) {
        settings = s;
        document.getElementById("watch-dirs").value = s.watch_dirs.join(", ");
        document.getElementById("data-dir").value = s.data_dir;
        document.getElementById("scan-interval").value = s.scan_interval_s;
        document.getElementById("youtube-download-dir").value = (s.youtube_download_dir || "");
        document.getElementById("anonymous-view").checked = s.anonymous_view;
        document.getElementById("convert-quality").value = s.convert_quality;
        document.getElementById("convert-format").value = s.default_convert_format;
        document.getElementById("convert-all").checked = s.convert_all;
        const maxCpu = s.max_cpu || 2;
        const auto = maxCpu - 1;
        const hint = document.getElementById("convert-threads-hint");
        hint.textContent = `Auto: ${auto} (leave 1 core free). Max ${maxCpu}.`;
        document.getElementById("convert-threads").max = String(maxCpu);
        document.getElementById("convert-threads").value = s.convert_threads == null ? "" : s.convert_threads;
        document.getElementById("convert-threads").placeholder = String(auto);
        document.getElementById("upnp-enabled").checked = s.upnp.enabled;
        document.getElementById("upnp-discovery-interval").value = s.upnp.discovery_interval_s;
        document.getElementById("upnp-server-ip").value = s.upnp.server_ip;
        document.getElementById("playback-formats").textContent = s.playback_supported_formats.join(", ");
        document.getElementById("target-formats").textContent = s.convert_target_formats.join(", ");
        const rc = s.remote_compute || { enabled: false };
        document.getElementById("remote-enabled").checked = !!rc.enabled;
        document.getElementById("remote-token").value = "";
        document.getElementById("remote-fallback").value = rc.local_fallback_seconds != null ? rc.local_fallback_seconds : "";
        document.getElementById("remote-lease").value = rc.lease_seconds != null ? rc.lease_seconds : "";
        document.getElementById("remote-max-jobs").value = rc.max_jobs != null ? rc.max_jobs : "";
        const disableLocal = document.getElementById("remote-disable-local-conversion");
        if (disableLocal) disableLocal.checked = rc.local_conversion_allowed == null ? false : !rc.local_conversion_allowed;
        refreshRemoteJobs();
    });
}

// Generate a strong random token for the remote-compute bearer field.
function fallbackCopy(text) {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try { document.execCommand("copy"); } catch (_) {}
    document.body.removeChild(ta);
}

function generateRemoteToken() {
    const bytes = new Uint8Array(24);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, function (b) { return b.toString(16).padStart(2, "0"); }).join("");
}

function currentSettingsFormValues() {
    const dirs = document.getElementById("watch-dirs").value
        .split(",").map(s => s.trim()).filter(Boolean);
    const ytd = document.getElementById("youtube-download-dir").value.trim();
    const upnpEnabled = document.getElementById("upnp-enabled").checked;
    const serverIp = document.getElementById("upnp-server-ip").value.trim();
    return {
        watch_dirs: dirs,
        data_dir: document.getElementById("data-dir").value.trim(),
        scan_interval_s: parseInt(document.getElementById("scan-interval").value, 10),
        anonymous_view: document.getElementById("anonymous-view").checked,
        youtube_download_dir: ytd || null,
        convert_quality: document.getElementById("convert-quality").value,
        default_convert_format: document.getElementById("convert-format").value,
        convert_all: document.getElementById("convert-all").checked,
        convert_threads: document.getElementById("convert-threads").value
            ? parseInt(document.getElementById("convert-threads").value, 10)
            : null,
        remote_compute: {
            enabled: document.getElementById("remote-enabled").checked,
            token: document.getElementById("remote-token").value,
            local_fallback_seconds: document.getElementById("remote-fallback").value
                ? parseInt(document.getElementById("remote-fallback").value, 10)
                : (settings && settings.remote_compute ? settings.remote_compute.local_fallback_seconds : 60),
            lease_seconds: document.getElementById("remote-lease").value
                ? parseInt(document.getElementById("remote-lease").value, 10)
                : (settings && settings.remote_compute ? settings.remote_compute.lease_seconds : 600),
            max_jobs: document.getElementById("remote-max-jobs").value
                ? parseInt(document.getElementById("remote-max-jobs").value, 10)
                : (settings && settings.remote_compute ? settings.remote_compute.max_jobs : 1),
            local_conversion_allowed: !document.getElementById("remote-disable-local-conversion").checked,
        },
        upnp: {
            enabled: upnpEnabled,
            discovery_interval_s: parseInt(document.getElementById("upnp-discovery-interval").value, 10),
            server_ip: upnpEnabled ? serverIp : ""
        }
    };
}

function refreshRemoteJobs() {
    fetchJson("/api/remote/jobs").then(function (payload) {
        const status = document.getElementById("remote-workers-status");
        const list = document.getElementById("remote-jobs");
        if (status) status.textContent = payload.enabled ? "Remote compute enabled — jobs below." : "Remote compute disabled.";
        if (list) {
            list.innerHTML = "";
            (payload.jobs || []).forEach(function (j) {
                const li = document.createElement("li");
                li.textContent = "Job " + j.id + " — " + (j.status || "pending") +
                    (j.worker_id ? " (" + esc(j.worker_id) + ")" : "") +
                    (j.progress_text ? ": " + esc(j.progress_text) : "");
                list.appendChild(li);
            });
        }
    }).catch(function () {
        const status = document.getElementById("remote-workers-status");
        if (status) status.textContent = "";
    });
}

// Save a modified copy of the current settings (the API expects a full object).
function saveSettings(payload, errorElId) {
    const err = document.getElementById(errorElId);
    err.textContent = "";
    return fetch("/api/settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload)
    }).then(function (r) {
        const text = r.text();
        return text.then(function (body) {
            let json = null;
            try { json = JSON.parse(body); } catch (_) {}
            if (!r.ok) {
                const msg = (json && json.error) || (r.statusText || "HTTP " + r.status);
                err.textContent = "Error: " + msg;
                throw new Error(msg);
            }
            loadSettings();
        });
    }).catch(function () {
        if (err.textContent === "") err.textContent = "Error: could not reach the server.";
    });
}

// ---------------------------------------------------------------------------
// Conversion queue notification (#11)
// ---------------------------------------------------------------------------

function pollConversions() {
    fetchJson("/api/notifications").then(function (payload) {
        const banner = document.getElementById("conversion-banner");
        const inFlight = (payload && payload.in_flight) || [];
        const notifications = (payload && payload.notifications) || [];

        // The banner surfaces in-flight work + the failed/cancelled rows.
        // Done rows are intentionally absent — the done notification lives in
        // the queue page (and can be dismissed from there).
        const failed = notifications.filter(function (r) {
            return r.kind === "failed" || r.kind === "cancelled";
        });

        const parts = [];
        // Split in-flight work into what is actively running and what is
        // queued ("waiting to convert") so the banner stays accurate.
        const waiting = inFlight.filter(function (i) { return i.status === "waiting"; });
        const active = inFlight.filter(function (i) { return i.status !== "waiting"; });
        function inflightLine(cls, verb, list) {
            const titles = list.slice(0, 5).map(function (i) { return esc(i.title || "(untitled)"); }).join(", ");
            const extra = list.length > 5 ? " + " + (list.length - 5) + " more" : "";
            return "<div class='queue-line'><span class='" + cls + "'>" + verb + " " + list.length + " video(s): " + titles + extra + "</span></div>";
        }
        if (active.length > 0) {
            parts.push(inflightLine("queue-inflight", "Converting", active));
        }
        if (waiting.length > 0) {
            parts.push(inflightLine("queue-waiting", "Waiting to convert", waiting));
        }
        if (failed.length > 0) {
            parts.push("<div class='queue-line queue-failed-head'>Failed / cancelled conversion" + (failed.length > 1 ? " (" + failed.length + ")" : "") + ":</div>");
            failed.forEach(function (item) {
                const deleteBtn = session.authenticated
                    ? "<button class='small-btn queue-delete' data-delete-failed='" + item.id + "' title='Delete the failed video permanently'>Delete</button>"
                    : "<span class='queue-delete-hint'>(not signed in)</span>";
                const hasRetry = (item.video_id && item.video_id > 0) || (item.job_id && item.job_id > 0);
                const retryBtn = session.authenticated && hasRetry
                    ? "<button class='small-btn queue-retry' data-retry-failed='" + item.id + "' title='Re-run conversion for this video'>Retry</button>"
                    : "";
                parts.push(
                    "<div class='queue-failed-item'>" +
                        "<span class='queue-failed-title'>" + esc(item.title || "(untitled)") + "</span>" +
                        "<span class='sub'>" + (item.kind === "cancelled" ? "Cancelled" : "Failed") + "</span>" +
                        retryBtn +
                        deleteBtn +
                    "</div>"
                );
            });
            parts.push("<div class='queue-hint'>Re-run conversion or delete the failed video</div>");
        }
        if (parts.length === 0) {
            banner.style.display = "none";
        } else {
            banner.style.display = "block";
            banner.innerHTML = parts.join("");
            banner.querySelectorAll("[data-retry-failed]").forEach(function (btn) {
                btn.addEventListener("click", function () {
                    const notifId = parseInt(btn.dataset.retryFailed, 10);
                    const item = failed.find(function (x) { return x.id === notifId; });
                    if (!item) return;
                    btn.disabled = true;
                    let url;
                    if (item.video_id) {
                        url = "/api/videos/" + item.video_id + "/retry-conversion";
                    } else if (item.job_id) {
                        url = "/api/queue/jobs/" + item.job_id + "/retry";
                    } else {
                        btn.disabled = false;
                        return;
                    }
                    fetch(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" }).then(function (r) {
                        return r.ok ? r.json() : { error: "HTTP " + r.status };
                    }).then(function (d) {
                        if (d && d.error) {
                            alert("Retry failed: " + d.error);
                            btn.disabled = false;
                        } else {
                            btn.textContent = "Converting...";
                            setTimeout(pollConversions, 1500);
                        }
                    }).catch(function () {
                        alert("Retry failed: Network error");
                        btn.disabled = false;
                    });
                });
            });
            banner.querySelectorAll("[data-delete-failed]").forEach(function (btn) {
                btn.addEventListener("click", function () {
                    const notifId = parseInt(btn.dataset.deleteFailed, 10);
                    const item = failed.find(function (x) { return x.id === notifId; });
                    if (!item) return;
                    const confirmMsg = "Delete the failed video \"" + item.title + "\"?\n\nThis removes the video, its DB row, and all generated artifacts.";
                    if (!confirm(confirmMsg)) return;
                    btn.disabled = true;
                    fetch("/api/notifications/" + notifId, { method: "DELETE" }).then(function (r) {
                        return r.ok ? r.json() : { error: "HTTP " + r.status };
                    }).then(function (d) {
                        if (d && d.error) {
                            alert("Delete failed: " + d.error);
                            btn.disabled = false;
                        } else {
                            pollConversions();
                            if (typeof renderLibrary === "function") renderLibrary();
                            if (typeof loadQueue === "function") loadQueue();
                        }
                    }).catch(function () {
                        alert("Delete failed: Network error");
                        btn.disabled = false;
                    });
                });
            });
        }
    }).catch(function () {
        document.getElementById("conversion-banner").style.display = "none";
    });
}

// Fullscreen
// ---------------------------------------------------------------------------

document.querySelectorAll("[data-fullscreen]").forEach(function (btn) {
    btn.addEventListener("click", function () {
        const target = document.getElementById(btn.dataset.fullscreen);
        if (!target) return;
        if (document.fullscreenElement === target) {
            document.exitFullscreen();
        } else {
            target.requestFullscreen().catch(function () {});
        }
    });
});

document.addEventListener("fullscreenchange", function () {
    const isFullscreen = document.fullscreenElement !== null;
    document.body.classList.toggle("fullscreen", isFullscreen);
    document.querySelectorAll("[data-fullscreen]").forEach(function (btn) {
        const target = document.getElementById(btn.dataset.fullscreen);
        if (target) {
            btn.textContent = document.fullscreenElement === target ? "Exit fullscreen" : "Fullscreen";
        }
    });
});

// ---------------------------------------------------------------------------
// Admin-only delete button visibility
// ---------------------------------------------------------------------------

function updateDeleteButtons() {
    const isAdmin = session.authenticated;
    document.getElementById("delete-selected-btn").style.display = isAdmin ? "" : "none";
    document.getElementById("delete-video-btn").style.display = isAdmin ? "" : "none";
    const bulkBtn = document.getElementById("bulk-folder-btn");
    if (bulkBtn) {
        bulkBtn.style.display = isAdmin && selectedIds.size > 0 ? "inline-block" : "none";
    }
    const unfileBtn = document.getElementById("bulk-unfile-btn");
    if (unfileBtn) {
        // Unfiling is a plain move — open to every visitor, like dragging a
        // card onto the Library bar (only bulk *folder* creation is admin-only).
        unfileBtn.style.display = selectedIds.size > 0 ? "inline-block" : "none";
    }
    // The import form lives on the Queue tab but is admin-only (the server
    // rejects unauthenticated imports anyway).
    const queueImport = document.getElementById("queue-import");
    if (queueImport) {
        queueImport.style.display = isAdmin ? "block" : "none";
    }
    updateCastSection();
}

// ---------------------------------------------------------------------------
// Init
// ---------------------------------------------------------------------------

function restoreTab() {
    let saved = "library";
    try {
        saved = sessionStorage.getItem("active_tab") || "library";
    } catch (e) {}
    saved = AppLogic.restoreSavedTab(saved);
    activate(saved);
}

function init() {
    loadAutoPlayToggle();
    restoreTab();
    // Fetch the session so admin-only controls can be shown/hidden.
    fetchJson("/api/session").then(function (j) {
        session = j;
        updateDeleteButtons();
    });

    const debouncedFilter = AppLogic.debounce(applyFilters, 150);
    document.getElementById("search-input").addEventListener("input", debouncedFilter);
    document.getElementById("codec-filter").addEventListener("input", debouncedFilter);
    document.getElementById("fav-filter").addEventListener("change", applyFilters);
    document.getElementById("sort-by").addEventListener("change", function () {
        sortState.by = this.value;
        renderLibrary();
    });
    document.getElementById("sort-order").addEventListener("click", function () {
        sortState.order = sortState.order === "desc" ? "asc" : "desc";
        this.textContent = sortState.order === "desc" ? "Desc \u25B8" : "Asc \u25B4";
        renderLibrary();
    });
    document.getElementById("admin-login-btn").addEventListener("click", () => {
        const password = document.getElementById("admin-password").value;
        if (!password) return;
        fetch("/admin/login", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ password })
        }).then(function (r) {
            if (!r.ok) throw new Error("Invalid password");
            return r.json();
        }).then(function () {
            document.getElementById("admin-login-error").textContent = "";
            renderAdmin();
        }).catch(function (e) {
            document.getElementById("admin-login-error").textContent = e.message;
        });
    });
    document.getElementById("new-playlist-btn").addEventListener("click", () => {
        const name = document.getElementById("new-playlist-name").value.trim();
        fetch("/api/playlists", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ name })
        }).then(() => {
            document.getElementById("new-playlist-name").value = "";
            loadPlaylists();
        });
    });
    // Playlist URL needs an explicit import mode — "whole" queues every
    // video, "first" queues only the video the URL points at (the indexed
    // video for a `?v=X&list=Y&index=N` share link, else the playlist's first
    // video), and "cancel" queues nothing. The server returns 409 when called
    // without a mode (any URL with list=); the modal below lets the user pick
    // one, then we POST the URL with the chosen mode.
    function queueImport(url, mode, btn, msgEl, skipDuplicates) {
        btn.textContent = "Importing\u2026";
        btn.disabled = true;
        msgEl.textContent = "";
        msgEl.className = "error";
        fetch("/api/import", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ url, mode: mode, skip_duplicates: skipDuplicates === true })
        }).then(function (r) {
            if (r.status === 409) {
                // No mode chosen — show the picker modal and re-POST with the
                // mode the user picks. Modal resolution is a Promise we await
                // before re-POSTing the URL.
                return r.json().then(function (j) {
                    const title = (j.playlist_title || "this playlist").trim();
                    const count = (j.count || 0);
                    const videoTitle = (j.video_title || "").trim();
                    const duplicates = (j.duplicates || 0);
                    return openImportPlaylistModal(title, count, videoTitle, duplicates).then(function (choice) {
                        if (choice.mode === "cancel") {
                            throw new Error("Cancelled.");
                        }
                        return queueImport(url, choice.mode, btn, msgEl, choice.skipDuplicates);
                    });
                });
            }
            if (!r.ok) {
                let msg = "Import failed (HTTP " + r.status + ")";
                if (r.status === 401) msg = "Import requires admin login \u2014 log in first.";
                throw new Error(msg);
            }
            return r.json();
        }).then(function (j) {
            if (!j || typeof j !== "object") return;
            const n = (j.jobs || []).length;
            const skipped = j.skipped || 0;
            if (n > 0) {
                msgEl.textContent = "Added to the queue (" + n + " video(s))." +
                    (skipped > 0 ? " " + skipped + " already in library \u2014 skipped." : "");
            } else if (skipped > 0) {
                msgEl.textContent = "All " + skipped + " video(s) are already in your library \u2014 nothing to download.";
            } else {
                msgEl.textContent = "No videos returned.";
            }
            msgEl.className = "success";
            document.getElementById("youtube-url").value = "";
            renderLibrary();
            activate("queue");
        }).catch(function (e) {
            if (e && e.message && e.message.indexOf("Cancelled") >= 0) {
                msgEl.textContent = "";
                msgEl.className = "error";
            } else {
                msgEl.textContent = e.message;
                msgEl.className = "error";
            }
        }).finally(function () {
            btn.textContent = "Import";
            btn.disabled = false;
        });
    }

    function openImportPlaylistModal(title, count, videoTitle, duplicates) {
        return new Promise(function (resolve) {
            const modal = document.getElementById("import-modal");
            const body = document.getElementById("import-modal-body");
            const wholeBtn = document.getElementById("import-whole-btn");
            const firstBtn = document.getElementById("import-first-btn");
            const cancelBtn = document.getElementById("import-cancel-btn");
            const skipCb = document.getElementById("import-skip-dups");
            const skipLabel = document.getElementById("import-skip-dups-label");
            const dupCount = duplicates || 0;
            modal.style.display = "flex";
            document.getElementById("import-modal-title").textContent =
                "Import \u201c" + title + "\u201d?";
            // Skip-duplicates checkbox: checked by default; the label names
            // how many entries are already in the library when known.
            skipCb.checked = true;
            skipLabel.textContent = dupCount > 0
                ? "Skip " + dupCount + " video(s) already in my library"
                : "Skip videos already in my library";
            if (videoTitle) {
                // Share link pointing at one video inside the playlist — name
                // that video and make "just this one" an explicit choice.
                body.textContent =
                    "This link points at \u201c" + videoTitle + "\u201d inside this " +
                    count + "-video playlist." +
                    (dupCount > 0 ? " " + dupCount + " already in your library." : "") +
                    " Choose how to import — downloads and conversion run in the background.";
                firstBtn.textContent = "Just this video";
            } else {
                body.textContent =
                    count + " videos in this playlist." +
                    (dupCount > 0 ? " " + dupCount + " already in your library." : "") +
                    " Choose how to import — downloads and conversion run in the background.";
                firstBtn.textContent = "Import only first video";
            }
            function close(mode) {
                modal.style.display = "none";
                wholeBtn.onclick = null;
                firstBtn.onclick = null;
                cancelBtn.onclick = null;
                resolve({ mode: mode, skipDuplicates: skipCb.checked });
            }
            wholeBtn.onclick = function () { close("whole"); };
            firstBtn.onclick = function () { close("first"); };
            cancelBtn.onclick = function () { close("cancel"); };
        });
    }

    document.getElementById("import-btn").addEventListener("click", () => {
        const url = document.getElementById("youtube-url").value.trim();
        if (!url) return;
        queueImport(url, null, document.getElementById("import-btn"), document.getElementById("import-error"));
    });
    // Remote compute: auto-generate a token the moment the user turns it on.
    const remoteEnabledToggle = document.getElementById("remote-enabled");
    remoteEnabledToggle.addEventListener("change", () => {
        if (remoteEnabledToggle.checked) {
            const field = document.getElementById("remote-token");
            if (!field.value.trim()) field.value = generateRemoteToken();
        }
    });
    // Install command: build it from the current page origin so it works
    // for whatever host/port this website is served from.
    const installOrigin = window.location.origin;
    const installCmd = "curl -fsSL https://raw.githubusercontent.com/JugglerMaster/home-video/main/scripts/install-helper.sh | bash -s -- --nas-url " + installOrigin;
    const installCode = document.getElementById("remote-install-command");
    if (installCode) installCode.textContent = installCmd;
    const installCopy = document.getElementById("remote-install-copy");
    if (installCopy) {
        installCopy.addEventListener("click", function () {
            const done = function () { installCopy.textContent = "Copied"; setTimeout(function () { installCopy.textContent = "Copy"; }, 1500); };
            if (navigator.clipboard && navigator.clipboard.writeText) {
                navigator.clipboard.writeText(installCmd).then(done).catch(function () { fallbackCopy(installCmd); done(); });
            } else {
                fallbackCopy(installCmd); done();
            }
        });
    }
    // Password-style reveal toggle: auto-generate is stored in a masked field.
    const revealBtn = document.getElementById("remote-token-reveal");
    const tokenField = document.getElementById("remote-token");
    revealBtn.addEventListener("click", () => {
        const reveal = tokenField.type === "password";
        tokenField.type = reveal ? "text" : "password";
        revealBtn.setAttribute("aria-pressed", String(reveal));
        revealBtn.title = reveal ? "Hide token" : "Reveal token";
        revealBtn.textContent = reveal ? "\u{1F648}" : "\u{1F441}";
        tokenField.focus();
    });

    document.getElementById("save-settings").addEventListener("click", () => {
        const payload = currentSettingsFormValues();
        if (!payload.data_dir || !payload.scan_interval_s || payload.watch_dirs.length === 0) {
            document.getElementById("settings-error").textContent =
                "Error: watch dirs, a data dir, and a scan interval are required.";
            return;
        }
        saveSettings(payload, "settings-error");
    });

    // Fit players when their metadata loads or the window resizes.
    const videoPlayer = document.getElementById("video-player");
    const playbackPlayer = document.getElementById("playback-player");
    videoPlayer.addEventListener("loadedmetadata", function () { fitVideo(this); });
    playbackPlayer.addEventListener("loadedmetadata", function () { fitVideo(this); });
    window.addEventListener("resize", function () {
        fitVideo(videoPlayer);
        fitVideo(playbackPlayer);
    });

    // Keyboard shortcuts (resume playback / speed / seek).
    document.addEventListener("keydown", function (e) {
        // Don't trigger shortcuts when typing in an input.
        const tag = e.target.tagName;
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
        // F11 toggles fullscreen on the active player view — handled before
        // the video-view gate below so it also works in the playback view.
        // preventDefault suppresses the browser's native fullscreen (Chrome
        // fires the F11 keydown even while entering native fullscreen;
        // Firefox delivers F11 normally, so the toggle covers both).
        if (e.key === "F11") {
            e.preventDefault();
            const playbackActive =
                document.getElementById("tab-playback").classList.contains("active");
            const target = document.getElementById(
                playbackActive ? "playback-wrap" : "video-wrap"
            );
            if (document.fullscreenElement === target) {
                document.exitFullscreen();
            } else if (target) {
                target.requestFullscreen().catch(function () {});
            }
            return;
        }
        const p = videoPlayer;
        if (p.style.display === "none") return;
        switch (e.key) {
            case " ":
                e.preventDefault();
                if (p.paused) p.play(); else p.pause();
                break;
            case "ArrowRight":
                e.preventDefault();
                p.currentTime = Math.min(p.duration, p.currentTime + 5);
                break;
            case "ArrowLeft":
                e.preventDefault();
                p.currentTime = Math.max(0, p.currentTime - 5);
                break;
            case "f":
            case "F":
                e.preventDefault();
                const target = document.getElementById("video-wrap");
                if (document.fullscreenElement === target) {
                    document.exitFullscreen();
                } else {
                    target.requestFullscreen().catch(function () {});
                }
                break;
            case "m":
            case "M":
                e.preventDefault();
                p.muted = !p.muted;
                break;
            case "s":
            case "S":
                e.preventDefault();
                const speeds = [1, 1.25, 1.5, 2];
                const idx = speeds.indexOf(p.playbackRate);
                p.playbackRate = speeds[(idx + 1) % speeds.length];
                break;
        }
    });

    setInterval(renderLibrary, 60000);
    // Conversion queue notification (#11).
    pollConversions();
    setInterval(pollConversions, 5000);

    // UPnP/Sonos casting (Phase 2): refresh speakers and wire the cast UI.
    loadSpeakers();
    setInterval(loadSpeakers, 15000);
    document.getElementById("cast-speaker").addEventListener("change", function () {
        updateCastSection();
    });
    document.getElementById("playback-cast-speaker").addEventListener("change", function () {
        updateCastSection();
    });
    document.getElementById("cast-volume").addEventListener("input", function () {
        castVolume = parseInt(this.value, 10);
        updateCastVolumeDisplay();
    });
    document.getElementById("playback-cast-volume").addEventListener("input", function () {
        castVolume = parseInt(this.value, 10);
        updateCastVolumeDisplay();
        const pw = document.getElementById("playback-cast-volume-value");
        if (pw) pw.textContent = castVolume;
    });
    document.getElementById("cast-btn").addEventListener("click", function () { castToSpeaker("video"); });
    document.getElementById("playback-cast-btn").addEventListener("click", function () { castToSpeaker("playback"); });
    document.getElementById("cast-refresh-btn").addEventListener("click", refreshSpeakers);
    document.getElementById("playback-cast-refresh-btn").addEventListener("click", refreshSpeakers);
    const toggleCast = document.getElementById("cast-toggle-btn");
    if (toggleCast) {
        toggleCast.addEventListener("click", function () {
            if (!session.authenticated || !castableVideoId()) return;
            castPanelOpen = !castPanelOpen;
            updateCastSection();
        });
    }
    const pbCastToggle = document.getElementById("playback-cast-toggle");
    if (pbCastToggle) {
        pbCastToggle.addEventListener("click", function () {
            if (!session.authenticated || !castableVideoId()) return;
            castPanelOpen = !castPanelOpen;
            updateCastSection();
        });
    }
}

init();
