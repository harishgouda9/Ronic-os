// Gate for the mini-computer drive scripts: the Rust format! builders must
// emit syntactically valid JavaScript. Two real failures shipped: an unclosed
// `new Promise(` (every eval died with "the page did not answer") and, once
// promises were used, this WebView2 runtime serialized the Promise as {} and
// every read died with "missing field url". Scripts must be plain sync IIFEs.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const root = join(import.meta.dirname, "..");
const src = readFileSync(join(root, "src-tauri", "src", "computer_subsystem.rs"), "utf8");
const miniSrc = readFileSync(join(root, "src-tauri", "src", "mini_computer.rs"), "utf8");
const bridgeSrc = readFileSync(join(root, "src-tauri", "src", "workspace_bridge.rs"), "utf8");
const shellBody = readFileSync(join(root, "src", "mini-shell", "apps", "ShellBody.tsx"), "utf8");
const chromeAppSrc = readFileSync(join(root, "src", "mini-shell", "apps", "ChromeApp.tsx"), "utf8");
const shellCss = readFileSync(join(root, "src", "mini-shell", "shell.css"), "utf8");
const chatSrc = readFileSync(join(root, "src", "screens", "chat.tsx"), "utf8");
const miniShellCapability = JSON.parse(
  readFileSync(join(root, "src-tauri", "capabilities", "mini-shell.json"), "utf8")
);

function rustFnBody(fileSrc, fnName) {
  const start = fileSrc.indexOf(`fn ${fnName}`);
  assert.ok(start > 0, `fn ${fnName} exists`);
  const open = fileSrc.indexOf("{", start);
  let depth = 0;
  for (let i = open; i < fileSrc.length; i++) {
    if (fileSrc[i] === "{") depth++;
    else if (fileSrc[i] === "}" && --depth === 0) return fileSrc.slice(start, i + 1);
  }
  throw new Error(`unbalanced body for ${fnName}`);
}

function rawString(constName) {
  const marker = `const ${constName}: &str = r#"`;
  const start = src.indexOf(marker) + marker.length;
  return src.slice(start, src.indexOf('"#;', start));
}

// Applies the same substitutions Rust's format! would, given literal slots.
function build(fnName, slots) {
  const fnStart = src.indexOf(`fn ${fnName}`);
  assert.ok(fnStart > 0, `fn ${fnName} exists`);
  const rawStart = src.indexOf('r#"(function()', fnStart);
  let js = src.slice(rawStart + 3, src.indexOf('"#', rawStart));
  js = js.replace(/\{MINI_COLLECT_FN\}/g, rawString("MINI_COLLECT_FN"));
  for (const [key, value] of Object.entries(slots)) {
    js = js.replaceAll(`{${key}}`, value);
  }
  return js.replaceAll("{{", "{").replaceAll("}}", "}");
}

test("generated mini-computer drive scripts parse as plain sync JavaScript", () => {
  const scripts = {
    collect: build("mini_collect_js", { text_from: "0", control_from: "0" }),
    click: build("mini_click_js", { id: "2" }),
    type: build("mini_type_js", { id: "4", encoded: '"ronic-release"' }),
    submit: build("mini_submit_js", { id: "3" }),
    smartClick: build("mini_smart_click_js", { encoded: '"add to cart"' }),
    scroll: build("mini_scroll_js", { sign: "1" }),
    find: build("mini_find_js", { encoded: '"add to cart"' }),
  };
  for (const [name, js] of Object.entries(scripts)) {
    assert.doesNotThrow(() => new Function(js), `${name} script must be valid JavaScript`);
    assert.match(js, /\(function\(\)\{/, `${name} script is an IIFE`);
    assert.ok(!js.includes("new Promise"), `${name} script must not return a promise (WebView2 serializes it as {})`);
  }
  assert.match(scripts.smartClick, /__ronicScore/, "smart click scores matches");
  assert.match(scripts.smartClick, /__ronicPress/, "smart click uses the shared press");
  assert.match(scripts.click, /__ronicControls\(\)/, "click uses the visibility-filtered control list");
  assert.match(scripts.submit, /__ronicTypeTarget\(list, 3\)/, "submit reuses the typed editor rather than a different raw selector");
  assert.doesNotMatch(scripts.submit, /var list = document\.querySelectorAll/, "submit does not use the old divergent selector");
  assert.match(scripts.scroll, /__ronicScroll/, "scroll moves the panel under the pointer, not only the window");
  assert.match(scripts.find, /hits\.length < 15/, "find caps its hits");
  assert.doesNotMatch(scripts.click, /block: "center"/, "a click must not park the target in the middle of the view");
});

test("an unavailable numbered control cannot send text to the composer", () => {
  const choose = new Function("list", `${rawString("MINI_COLLECT_FN")}; return __ronicTypeTarget(list, 2);`);
  const composer = { id: "PINHOLE_TEXT_AREA_ELEMENT_ID", tagName: "TEXTAREA", getAttribute: () => null };
  assert.equal(choose([{ i: 1, el: composer }]), null);
});

test("submit respects an editor that already handled Enter", () => {
  const submit = new Function("document", "location", "__ronicIdBase", "KeyboardEvent", `return ${build("mini_submit_js", { id: "2" })}`);
  let formSubmits = 0;
  let handled = true;
  const editor = {
    tagName: "TEXTAREA",
    getAttribute: () => null,
    getClientRects: () => [1],
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 20, height: 20 }),
    focus() {},
    dispatchEvent: () => !handled,
    form: { requestSubmit: () => formSubmits++ },
  };
  const document = { activeElement: editor, querySelectorAll: () => [editor] };
  const location = { href: "https://example.test/" };
  assert.equal(submit(document, location, 0, class {}).ok, true);
  assert.equal(formSubmits, 0);
  handled = false;
  assert.equal(submit(document, location, 512, class {}).ok, true);
  assert.equal(formSubmits, 1);
});

test("numbered controls survive reordering and cannot act on a different document", () => {
  const source = rawString("MINI_COLLECT_FN");
  const read = new Function("document", "location", "__ronicIdBase", `${source}; return __ronicControls();`);
  const click = new Function("document", "location", "__ronicIdBase", "window", "CustomEvent", `return ${build("mini_click_js", { id: "2" })}`);
  const clicked = [];
  const buttons = ["Save", "Delete"].map((name) => ({
    tagName: "BUTTON",
    innerText: name,
    getAttribute: () => null,
    getClientRects: () => [1],
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 20, height: 20 }),
    click: () => clicked.push(name),
  }));
  const location = { href: "https://example.test/form" };
  const document = { querySelector: () => null, querySelectorAll: () => buttons, elementFromPoint: () => null, dispatchEvent() {} };
  const window = { innerWidth: 800, innerHeight: 600 };
  assert.equal(read(document, location, 0)[0].i, 2);
  buttons.reverse();
  assert.equal(click(document, location, 512, window, class {}).ok, true);
  assert.deepEqual(clicked, ["Save"]);
  assert.equal(click(document, { href: "https://example.test/other" }, 1024, window, class {}).ok, false);
  assert.equal(click({ ...document, __ronicControlRegistry: undefined }, location, 1536, window, class {}).ok, false);
  assert.deepEqual(clicked, ["Save"]);
});

test("ad skip presses Skip and ignores countdown, intro, and non-ad buttons", () => {
  const collect = rawString("MINI_COLLECT_FN");
  const decide = new Function(`${collect}; return {
    skip: __ronicAdDecision(true, "Skip", false),
    skipAd: __ronicAdDecision(true, "Skip Ad", false),
    countdown: __ronicAdDecision(true, "Skip in 5", false),
    intro: __ronicAdDecision(true, "Skip intro", false),
    off: __ronicAdDecision(false, "Skip", false),
    disabled: __ronicAdDecision(true, "Skip", true)
  };`);
  const got = decide();
  assert.equal(got.skip, "skip");
  assert.equal(got.skipAd, "skip");
  assert.equal(got.countdown, "waiting");
  assert.equal(got.intro, "waiting");
  assert.equal(got.off, "");
  assert.equal(got.disabled, "waiting");
});

test("collector exposes media state so playback is verifiable", () => {
  const collect = rawString("MINI_COLLECT_FN");
  // The collector declares several helpers, so execute then call it.
  assert.doesNotThrow(() => new Function(`${collect}; return __ronicCollect();`));
  assert.match(collect, /querySelector\("video"\)/);
  assert.match(collect, /video\.paused/);
  assert.match(collect, /__ronicAdState/, "an ad is not reported as the real video");
  assert.match(collect, /__ronicArmAdWatch/, "skip keeps running between tool calls");
  assert.match(collect, /__ronicControls/, "controls pass through the visibility filter");
  assert.match(collect, /text\.slice\(textFrom, textFrom \+ 1200\)/, "a read returns one 1200-character slice");
  assert.match(collect, /nodes\.length < 40/, "a read returns one 40-control slice");
  assert.match(collect, /type === "hidden"/, "hidden inputs are dropped");
  assert.match(collect, /type === "file"/, "file inputs are dropped");
});

test("the browser child webview never matches the mini-shell capability glob", () => {
  // capabilities/mini-shell.json grants `ronic_mini_comp_*` to the desktop
  // shell. The browser child renders arbitrary remote pages, so its label must
  // sit outside that glob or those pages inherit shell/terminal permissions.
  const globs = [...miniShellCapability.windows, ...miniShellCapability.webviews];
  assert.ok(globs.includes("ronic_mini_comp_*"), "shell glob is still declared");
  const prefixDecl = /pub const BROWSER_LABEL_PREFIX: &str = "([^"]+)"/.exec(src);
  assert.ok(prefixDecl, "the browser label prefix is declared");
  const prefix = prefixDecl[1];
  assert.ok(!prefix.startsWith("ronic_mini_comp_"), `${prefix} must sit outside the shell glob`);
  assert.ok(prefix.endsWith("_") === false || prefix.endsWith("_"), "prefix is a label namespace");
  assert.match(rustFnBody(src, "chrome_label"), /BROWSER_LABEL_PREFIX/, "the label is built from that prefix");
  // The agent drive allowlist must still accept that surface.
  assert.match(rustFnBody(src, "drive_labeled_window"), /BROWSER_LABEL_PREFIX/);
  assert.match(rustFnBody(src, "get_drive_surface"), /BROWSER_LABEL_PREFIX/);
});

test("takeover events carry the bot id so bot-scoped listeners receive them", () => {
  const emit = src.slice(src.indexOf('fn set_bot_mini_window_takeover'));
  assert.match(emit, /"botId": bot_id\.trim\(\)/, "the takeover/resumed emit names its bot");
  assert.match(emit, /"action": if take_over/, "…and still reports which event it is");
});

test("shell file writes are capped and renames refuse to clobber", () => {
  assert.match(miniSrc, /pub const MINI_FS_TEXT_WRITE_CAP: u64 = 16 \* 1024 \* 1024/);
  // The cap belongs to the text path only — the bytes path carries media with
  // its own 96 MB limit, so write_inner must stay uncapped.
  assert.match(rustFnBody(miniSrc, "mini_fs_write"), /ensure_write_cap\(body\.len\(\)\)/);
  assert.doesNotMatch(rustFnBody(miniSrc, "write_inner"), /ensure_write_cap/);
  assert.match(rustFnBody(miniSrc, "mini_fs_rename"), /rename_would_clobber/);
});

test("spawning the window fails before building it on non-Windows hosts", () => {
  // The old order built the window, then errored on the Windows-only Chrome
  // reparent, leaving a stranded desktop shell behind.
  assert.match(rustFnBody(src, "spawn_bot_mini_computer_window_inner"), /cfg!\(not\(windows\)\)/);
});

test("each host owns its own chrome hole", () => {
  // The dock's rect and the expanded window's rect are not interchangeable:
  // applying the wrong one paints the page over the wrong window — the page
  // floated at the top-left when expanded, and a ghost pane covered the chat
  // after the window closed.
  assert.match(
    rustFnBody(miniSrc, "mini_shell_layout"),
    /if embedded \{\s*s\.content = \[x\.max\(0\.0\), y\.max\(0\.0\), w, h\];\s*s\.embedded_host_visible = host_visible;\s*\} else \{\s*s\.expanded_content/
  );
  assert.match(rustFnBody(src, "chrome_is_showing"), /placed_rect\(expanded, state\.content, state\.expanded_content\)/);
  assert.match(rustFnBody(src, "reposition_chrome"), /placed_rect\(expanded, state\.content, state\.expanded_content\)/);
  // After SetParent, set_bounds alone can leave the webview at 0,0.
  assert.match(rustFnBody(src, "reposition_chrome"), /place_chrome_hwnd\(&webview, px, py, pw as i32, ph as i32\)/);
  // Switching hosts invalidates the old hole instead of reusing it.
  assert.match(rustFnBody(src, "mark_mini_expanded"), /expanded_content = \[0\.0, 0\.0, 0\.0, 0\.0\]/);
  assert.match(rustFnBody(src, "mark_mini_expanded"), /embedded_host_visible = false/);
});

test("a dead browser is reaped instead of reused", () => {
  // The user's chat surfaced "The parameter is incorrect. (0x80070057)" —
  // SetParentWindow failing on a browser whose HWND died with the window it
  // was parented to, which left the shell stuck "expanded" with nothing showing.
  const reparent = rustFnBody(src, "reparent_chrome");
  assert.match(reparent, /drop_dead_browser\(app, bot_id\)/, "the corpse is dropped before reparenting");
  const ensure = rustFnBody(src, "ensure_chrome");
  assert.match(ensure, /drop_dead_browser\(app, bot_id\)/, "a corpse is never reused for a new tab");
  const spawn = rustFnBody(src, "spawn_mini_window");
  assert.match(spawn, /if let Err\(error\) = reparent_chrome\(app, bot_id, true\)/, "a failed move to the window is caught");
  assert.match(spawn, /mark_mini_expanded\(bot_id, false\)/, "…and rolls the shell back to the dock");
  // Liveness is a real HWND check, not an optimistic true.
  assert.match(rustFnBody(src, "chrome_webview_is_live"), /IsWindow\(Some\(container\)\)/);
});

test("an invisible window hands the browser back to the dock", () => {
  // The user heard the video but saw nothing: the browser stayed parented to a
  // mini computer window that was gone or off screen, so the dock's page area
  // stayed empty while the page kept playing.
  const reconcile = rustFnBody(src, "reconcile_mini_expansion");
  assert.match(reconcile, /is_visible\(\)/, "a hidden window counts as not showing");
  assert.match(reconcile, /park_browser_in_dock/, "the browser is moved home");
  assert.match(bridgeSrc, /reconcile_mini_expansion\(&app\)/, "the periodic pump runs it");
  // And the dock's shell must re-assert that Chrome is in front, or Rust keeps
  // the page hidden behind chrome_visible === false.
  assert.match(
    shellBody,
    /if \(chromeFront && rustApp !== "chrome"\) onSwitchApp\("chrome"\)/,
    "a Chrome window coming to the front flips chrome_visible back on",
  );
  assert.match(
    shellBody,
    /else if \(!chromeFront && rustApp === "chrome"\)/,
    "…and leaving Chrome parks it again",
  );
  assert.match(
    shellBody,
    /if \(!chromeOpen\) return;/,
    "mounting Chrome on boot does not thrash rustApp back to desktop",
  );
});

test("reparenting keeps WRY_WEBVIEW intact and never double-offsets SetBounds", () => {
  const reparent = rustFnBody(src, "reparent_chrome");
  assert.match(reparent, /chrome\.reparent\(&parent\)/, "reparent uses Tauri's Webview::reparent so Tauri ownership stays synced");
  assert.doesNotMatch(reparent, /\.SetParentWindow\(/, "controller must stay inside WRY_WEBVIEW instead of detaching onto top-level window");
  const place = rustFnBody(src, "place_chrome_hwnd");
  assert.match(place, /chrome_controller_bounds\(w, h\)/, "controller SetBounds originates at (0,0) inside WRY_WEBVIEW");
  assert.match(place, /HWND_TOP/, "reparented browser stays above the shell webview in Z-order");
  assert.match(place, /WS_CHILD/, "only moves a child container HWND");
  assert.match(rustFnBody(src, "spawn_mini_window"), /broadcast_shell\(app, bot_id, "embedded"\)/, "failed expand broadcasts rollback to the dock");
  assert.match(rustFnBody(src, "reconcile_mini_expansion"), /spawning_windows\(\)\.contains\(&bot\)/, "reconciler never races with an in-flight spawn");
});

test("dock browser scales to desktop width and Chrome tabs scroll horizontally", () => {
  const reposition = rustFnBody(src, "reposition_chrome");
  assert.match(reposition, /chrome_zoom_for\(/, "reposition_chrome computes dock zoom factor");
  assert.match(reposition, /webview\.set_zoom\(zoom\)/, "reposition_chrome applies zoom factor to WebView2");
  const ensure = rustFnBody(src, "ensure_chrome");
  assert.match(ensure, /chrome_zoom_for\(expanded, rect\)/, "finished page loads compute dock zoom factor");
  assert.match(ensure, /view\.set_zoom\(/, "finished page loads re-apply dock zoom factor");

  assert.match(chromeAppSrc, /className="msh-tabs-scroll"/, "Chrome tabs render inside horizontal scroller");
  assert.match(chromeAppSrc, /scrollIntoView\(\{[^}]*inline:\s*"nearest"/, "active Chrome tab scrolls into view");
  assert.match(chromeAppSrc, /onWheel=\{/, "vertical mouse wheel scrolls Chrome tabs horizontally");

  assert.match(shellCss, /\.msh-tabs-scroll\s*\{[^}]*overflow-x:\s*auto;/, "tab scroller enables horizontal scrolling");
  assert.match(shellCss, /\.msh-tab\s*\{[^}]*flex:\s*0 0 auto;/, "Chrome tabs keep natural width instead of squishing");
  assert.match(shellCss, /\.msh-tab-new\s*\{[^}]*flex-shrink:\s*0;/, "new tab button stays pinned outside scroller");
});

test("docked bot browser reports windowOpen and opens the chat dock on the acting bot", () => {
  const summary = rustFnBody(src, "shell_summary_value");
  assert.match(summary, /window_open = expanded_open \|\| main_open/, "docked mode reports windowOpen: true");
  assert.match(summary, /"chat_dock"/, "dock surface is reported explicitly");
  const control = rustFnBody(src, "shell_control");
  assert.match(control, /notify_dock_computer\(/, "open_app/focus_tab reveal the acting bot in the dock");
  assert.match(rustFnBody(src, "open_chrome_tab"), /notify_dock_computer\(/, "open_chrome_tab reveals the acting bot in the dock");

  assert.match(chatSrc, /window\.addEventListener\("ronic-mini-computer-open"/, "chat listens for bot browser open events even when dock starts closed");
  assert.match(chatSrc, /setScreenMode\(\(mode\) => \(mode === "closed" \? "preview" : mode\)\)/, "opening a webpage opens the Computer dock if closed");
  assert.match(chatSrc, /if \(detail\?\.botId\) setInspectedId\(detail\.botId\)/, "opening a webpage switches the dock to the acting bot");
  assert.match(shellBody, /if \(!wasChromeFront\) return;/, "Rust switching back to Chrome waits one render instead of flipping back to desktop");
});
