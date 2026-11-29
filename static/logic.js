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

if (typeof window !== "undefined") {
    window.AppLogic = { DETAIL_HOME, VALID_TABS, restoreSavedTab, homeForTab, persistedHomeForTab, debounce, fitWidth, shouldCenter };
}

if (typeof module !== "undefined" && module.exports) {
    module.exports = { DETAIL_HOME, VALID_TABS, restoreSavedTab, homeForTab, persistedHomeForTab, debounce, fitWidth, shouldCenter };
}
