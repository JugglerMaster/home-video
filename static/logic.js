// Pure helpers for the library tab logic, extracted from app.js so they can
// be unit-tested in Node without a DOM. Exposed as window.AppLogic in the
// browser and module.exports in Node.

const DETAIL_HOME = { video: "library", playback: "playlist" };
const VALID_TABS = ["library", "queue", "playlist", "admin"];

// Return the valid tab/section name for a saved value, falling back to "library".
function restoreSavedTab(saved) {
    return VALID_TABS.includes(saved) ? saved : "library";
}

// Home tab to highlight when a detail view is active.
function homeForTab(name) {
    return DETAIL_HOME[name] || name;
}

// Home tab persisted for a refresh.
function persistedHomeForTab(name) {
    return homeForTab(name);
}

// Simple trailing debounce.
function debounce(fn, ms) {
    let timer = null;
    return function () {
        if (timer) clearTimeout(timer);
        timer = setTimeout(fn, ms);
    };
}

// Fit mode: given the container width, the video's natural aspect ratio and
// the available height (as a fraction of the viewport), compute the CSS
// width to use. Returns a px-string for letterboxing (gallery-stage), or
// "100%" when the video is already wide enough to fill the container.
function fitWidth(containerWidth, naturalW, naturalH, availableHeight) {
    if (!containerWidth || naturalW <= 0 || naturalH <= 0) return "100%";
    const aspect = naturalW / naturalH;
    const maxW = Math.min(containerWidth, availableHeight * aspect);
    if (maxW < containerWidth) return maxW + "px";
    return "100%";
}

// Fit mode: whether the video should be letterboxed (center-aligned) or
// fill the container width.
function shouldCenter(containerWidth, naturalW, naturalH, availableHeight) {
    return fitWidth(containerWidth, naturalW, naturalH, availableHeight) !== "100%";
}

// --- Folder navigation (file-manager style) ---------------------------------

// Does a video belong in the current folder view? The root view (null) shows
// unfiled videos; inside a folder, only that folder's direct videos.
function folderMatches(video, currentFolder) {
    if (currentFolder == null) return video.folder_id == null;
    return video.folder_id === currentFolder;
}

// Folders shown as cards in the current view: direct children of the folder
// being viewed (top-level folders at the root).
function childFolders(folders, currentFolder) {
    return folders.filter(function (f) {
        return (f.parent_id || null) === (currentFolder || null);
    });
}

// Is folder `id` inside the subtree rooted at `rootId`? Walks parent_id up
// the folder list (guarded against cycles).
function isDescendantOf(folders, id, rootId) {
    let cur = folders.find(function (f) { return f.id === id; });
    let guard = 0;
    while (cur && cur.parent_id != null && guard++ < 100) {
        if (cur.parent_id === rootId) return true;
        cur = folders.find(function (f) { return f.id === cur.parent_id; });
    }
    return false;
}

// Breadcrumb chain: folders from the root down to the current folder
// (inclusive). An unknown currentFolder yields an empty chain.
function folderBreadcrumbChain(folders, currentFolder) {
    const chain = [];
    let cur = currentFolder == null ? null : folders.find(function (f) { return f.id === currentFolder; });
    let guard = 0;
    while (cur && guard++ < 100) {
        chain.unshift(cur);
        cur = cur.parent_id == null ? null : folders.find(function (f) { return f.id === cur.parent_id; });
    }
    return chain;
}

// --- Drag-and-drop highlight -------------------------------------------------

// Should a dragleave clear the drop target's highlight?
//
// During a drag, when the cursor crosses from a drop target onto one of its
// descendant elements (thumbnail, title, an admin action button), the browser
// fires dragleave on the drop target with relatedTarget set to that child —
// even though the cursor is still inside the drop target. Clearing the
// highlight there makes the blue drop-target box flicker.
//
// The highlight must only clear when the cursor truly leaves the drop target's
// subtree, or when the pointer left the window (relatedTarget is null).
// `dropTarget` is any node exposing contains() — a DOM element in the browser,
// or a stub in tests.
function dropTargetLeaveClears(relatedTarget, dropTarget) {
    if (!relatedTarget) return true;                 // pointer left the window
    return !dropTarget.contains(relatedTarget);      // true only if it left the subtree
}

if (typeof window !== "undefined") {
    window.AppLogic = { DETAIL_HOME, VALID_TABS, restoreSavedTab, homeForTab, persistedHomeForTab, debounce, fitWidth, shouldCenter, folderMatches, childFolders, isDescendantOf, folderBreadcrumbChain, dropTargetLeaveClears };
}

if (typeof module !== "undefined" && module.exports) {
    module.exports = { DETAIL_HOME, VALID_TABS, restoreSavedTab, homeForTab, persistedHomeForTab, debounce, fitWidth, shouldCenter, folderMatches, childFolders, isDescendantOf, folderBreadcrumbChain, dropTargetLeaveClears };
}
