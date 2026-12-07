/**
 * Window geometry for the mini computer desktop. The dock panel is the narrow
 * case, so these bounds are what the shell must respect.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { MIN_WINDOW_H, MIN_WINDOW_W, chromeUrlToShow, windowOrigin, windowSize } from "../src/mini-shell/windowLayout.ts";

const AREA = { w: 1100, h: 640 };
const SIZE = { w: 640, h: 430 };

test("the first window lands clear of the desktop plaque", () => {
  const origin = windowOrigin(0, AREA, SIZE);
  assert.ok(origin.x >= 150, `x=${origin.x}`);
  assert.ok(origin.y >= 30, `y=${origin.y}`);
});

test("each new window cascades off the previous one", () => {
  const first = windowOrigin(0, AREA, SIZE);
  const second = windowOrigin(1, AREA, SIZE);
  const third = windowOrigin(2, AREA, SIZE);
  assert.ok(second.x > first.x && second.y > first.y);
  assert.ok(third.x > second.x && third.y > second.y);
});

test("a window wider than the desktop still lands inside it", () => {
  // The dock panel is 420x300; the biggest window nearly fills it.
  const dock = { w: 420, h: 300 };
  const size = windowSize("files", dock, { files: { w: 560, h: 380 } });
  const origin = windowOrigin(0, dock, size);
  assert.ok(size.w <= dock.w - 12, `w=${size.w}`);
  assert.ok(origin.x + size.w <= dock.w, `x=${origin.x} + w=${size.w} > ${dock.w}`);
  assert.ok(origin.y + size.h <= dock.h, `y=${origin.y} + h=${size.h} > ${dock.h}`);
});

test("a window is never smaller than its minimum, whatever the desktop", () => {
  const tiny = windowSize("chrome", { w: 180, h: 120 }, { chrome: { w: 640, h: 430 } });
  assert.ok(tiny.w >= MIN_WINDOW_W);
  assert.ok(tiny.h >= MIN_WINDOW_H);
});

test("an unknown app falls back to a default size", () => {
  const size = windowSize("nope", AREA, {});
  assert.deepEqual(size, { w: 520, h: 340 });
});

test("chrome opens only while rust is on an http page", () => {
  const tabs = [{ id: "t1", url: "https://www.youtube.com/watch?v=abc" }];
  assert.equal(chromeUrlToShow("chrome", tabs, "t1"), tabs[0].url);
  assert.equal(chromeUrlToShow("desktop", tabs, "t1"), "");
  assert.equal(chromeUrlToShow("chrome", [{ id: "t1", url: "about:blank" }], "t1"), "");
  assert.equal(chromeUrlToShow("chrome", tabs, "missing"), "");
});