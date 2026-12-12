// Lightweight Node test for static/logic.js — extracted pure library logic.
// Run: node tests/logic.test.js
const assert = require("node:assert");
const logic = require("../static/logic.js");

// restoreSavedTab: valid values pass through, invalid/missing fall back.
assert.strictEqual(logic.restoreSavedTab("library"), "library");
assert.strictEqual(logic.restoreSavedTab("playlist"), "playlist");
assert.strictEqual(logic.restoreSavedTab("admin"), "admin");
assert.strictEqual(logic.restoreSavedTab("video"), "library");
assert.strictEqual(logic.restoreSavedTab("playlist"), "playlist"); // repeat
assert.strictEqual(logic.restoreSavedTab(""), "library");
assert.strictEqual(logic.restoreSavedTab(undefined), "library");
assert.strictEqual(logic.restoreSavedTab(null), "library");

// homeForTab: DETAIL_HOME mapping.
assert.strictEqual(logic.homeForTab("video"), "library");
assert.strictEqual(logic.homeForTab("playback"), "playlist");
assert.strictEqual(logic.homeForTab("library"), "library"); // passthrough
assert.strictEqual(logic.homeForTab("admin"), "admin");
assert.strictEqual(logic.homeForTab("unknown"), "unknown"); // fail open

// debounce: trailing call only after ms, repeated calls in window are ignored.
(async () => {
    let calls = 0;
    const debounced = logic.debounce(() => { calls++; }, 50);
    debounced();
    debounced();
    debounced();
    await new Promise((r) => setTimeout(r, 150));
    assert.strictEqual(calls, 1);

    let calls2 = 0;
    const debounced2 = logic.debounce(() => { calls2++; }, 50);
    debounced2();
    await new Promise((r) => setTimeout(r, 150));
    assert.strictEqual(calls2, 1);

    console.log("logic.test.js: debounce assertions passed");
})().catch((e) => { console.error(e); process.exit(1); });

// fitWidth: letterbox by preserving aspect ratio, fall back to 100% width.
function fitWidthPx(containerW, naturalW, naturalH, availH) {
    // Local reference model for the assertion.
    const aspect = naturalW / naturalH;
    const maxW = Math.min(containerW, availH * aspect);
    return maxW < containerW ? maxW + "px" : "100%";
}

assert.strictEqual(logic.fitWidth(0, 1920, 1080, 500), "100%");       // no container width
assert.strictEqual(logic.fitWidth(800, 0, 1080, 500), "100%");        // no natural dims

// Letterboxed (height-limited) width is shorter than the container.
const letterboxed = logic.fitWidth(800, 1920, 1080, 400);
assert.strictEqual(letterboxed, fitWidthPx(800, 1920, 1080, 400));
assert.ok(letterboxed.endsWith("px"));

// Wide-enough video fills the container width.
const wide = logic.fitWidth(800, 1920, 1080, 500);
assert.strictEqual(wide, "100%");

// Tall video: height-limited width is shorter than the container.
const tall = logic.fitWidth(800, 1200, 800, 400);
assert.strictEqual(tall, fitWidthPx(800, 1200, 800, 400));
assert.ok(tall.endsWith("px"));

// shouldCenter mirrors fitWidth (letterboxed => true).
assert.strictEqual(logic.shouldCenter(800, 1920, 1080, 400), true);
assert.strictEqual(logic.shouldCenter(800, 1920, 1080, 500), false);

// --- Folder navigation (file-manager style) ---------------------------------

// Fixture tree: 1 "Kids" (root) > 2 "Songs" (child of 1); 3 "Movies" (root).
const folders = [
    { id: 1, parent_id: null },
    { id: 2, parent_id: 1 },
    { id: 3, parent_id: null },
];

// Root view shows only unfiled videos; folder views show their direct videos.
assert.strictEqual(logic.folderMatches({ folder_id: null }, null), true);
assert.strictEqual(logic.folderMatches({ folder_id: 1 }, null), false);
assert.strictEqual(logic.folderMatches({ folder_id: 1 }, 1), true);
assert.strictEqual(logic.folderMatches({ folder_id: 2 }, 1), false); // not direct
assert.strictEqual(logic.folderMatches({ folder_id: 1 }, 2), false);

// Child folders: top level at root, direct children inside a folder.
assert.deepStrictEqual(logic.childFolders(folders, null).map(function (f) { return f.id; }), [1, 3]);
assert.deepStrictEqual(logic.childFolders(folders, 1).map(function (f) { return f.id; }), [2]);
assert.deepStrictEqual(logic.childFolders(folders, 2), []);

// Descendant checks walk the parent chain.
assert.strictEqual(logic.isDescendantOf(folders, 2, 1), true);
assert.strictEqual(logic.isDescendantOf(folders, 3, 1), false);
assert.strictEqual(logic.isDescendantOf(folders, 1, 2), false);
assert.strictEqual(logic.isDescendantOf(folders, 2, 3), false);

// Breadcrumb chain: root → current, inclusive; unknown current → empty.
assert.deepStrictEqual(logic.folderBreadcrumbChain(folders, null), []);
assert.deepStrictEqual(logic.folderBreadcrumbChain(folders, 2).map(function (f) { return f.id; }), [1, 2]);
assert.deepStrictEqual(logic.folderBreadcrumbChain(folders, 3).map(function (f) { return f.id; }), [3]);
assert.deepStrictEqual(logic.folderBreadcrumbChain(folders, 999), []);

// --- Drag-and-drop highlight (flicker guard) --------------------------------

// While dragging over a drop target, the browser fires dragleave on the target
// when the cursor crosses onto one of its children, with relatedTarget = that
// child. The highlight must stay in that case (else the blue box flickers); it
// clears only when the cursor truly leaves the subtree or left the window.
const dropChild = { name: "child" };
const dropOutside = { name: "outside" };
// Stub drop target whose contains() is true only for the child.
const dropTarget = { contains: function (el) { return el === dropChild; } };

// Cursor crossed onto a descendant -> keep the highlight (do NOT clear).
assert.strictEqual(logic.dropTargetLeaveClears(dropChild, dropTarget), false);
// Cursor truly left the subtree -> clear.
assert.strictEqual(logic.dropTargetLeaveClears(dropOutside, dropTarget), true);
// Pointer left the window (relatedTarget null/undefined) -> clear.
assert.strictEqual(logic.dropTargetLeaveClears(null, dropTarget), true);
assert.strictEqual(logic.dropTargetLeaveClears(undefined, dropTarget), true);

console.log("logic.test.js: all assertions passed");
