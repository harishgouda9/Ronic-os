import assert from "node:assert/strict";
import test from "node:test";
import { markMediaPaths, mediaKind, mediaPaths } from "../src/ui/chatMedia.ts";

const clip = "C:\\Users\\haris\\Downloads\\omni-launch.mp4";
const shot = "C:/Users/haris/Downloads/frame.png";

test("a local video or image path is recognized", () => {
  assert.equal(mediaKind(clip), "video");
  assert.equal(mediaKind(shot), "image");
  assert.equal(mediaKind("File: " + clip), null);
  assert.equal(mediaKind("https://example.com/a.mp4"), null);
  assert.equal(mediaKind("C:\\Users\\haris\\Downloads\\run.exe"), null);
});

test("a path already in code is left alone and a bare path is marked", () => {
  const coded = "File: `" + clip + "`";
  assert.equal(markMediaPaths(coded), coded);
  assert.deepEqual(mediaPaths("Saved " + shot + " and `" + clip + "`."), [shot, clip]);
  assert.equal(markMediaPaths("Saved " + shot + "."), "Saved `" + shot + "`.");
});
